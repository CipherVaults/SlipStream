import {
  NATIVE_HOST_NAME, type NativeBridgeRequest, type NativeBridgeResponse, type NativeResponseEnvelope,
} from "@slipstream/ipc-types";
import { extension } from "./browser";
import { emptyState, type BridgeState, type Status } from "./state";

type Lane = "status" | "control" | "handoff" | "work";
const limits: Record<Lane, number> = { status: 1, control: 4, handoff: 4, work: 6 };
const deadlines: Record<Lane, number> = { status: 4000, control: 10_000, handoff: 10_000, work: 40_000 };
type Options = { timeoutMs?: number; signal?: AbortSignal };
type Pending = { finish: (response: NativeBridgeResponse) => void; port: chrome.runtime.Port };

const error = (code: string, message: string): NativeBridgeResponse => ({ type: "error", code, message });
const disconnected = error("pipe_unavailable", "SlipStream desktop is disconnected.");
const timedOut = error("request_timeout", "SlipStream request timed out.");
const canceled = error("request_canceled", "SlipStream request was canceled.");
const busy = error("busy", "SlipStream is busy. Try again shortly.");

function laneFor({ type }: NativeBridgeRequest): Lane {
  switch (type) {
    case "get_status":
    case "ping":
      return "status";
    case "pause_transfer":
    case "resume_transfer":
    case "open_desktop_window":
      return "control";
    case "prepare_http_handoff":
    case "commit_http_handoff":
    case "cancel_http_handoff":
      return "handoff";
    default:
      return "work";
  }
}

export class NativeClient {
  state: BridgeState = emptyState;
  private port?: chrome.runtime.Port;
  private correlated?: boolean;
  private statusId?: string;
  private pending = new Map<string, Pending>();
  private active = { status: 0, control: 0, handoff: 0, work: 0 };
  private pollTimer?: ReturnType<typeof setTimeout>;
  private retryTimer?: ReturnType<typeof setTimeout>;
  private activePoll?: Promise<void>;
  private backoff = 500;

  constructor(private readonly changed: (state: BridgeState) => void) {}

  start(): void {
    if (this.port || this.retryTimer !== undefined) return;
    try {
      const port = extension.runtime.connectNative(NATIVE_HOST_NAME);
      this.port = port;
      this.correlated = undefined;
      port.onMessage.addListener((message: NativeResponseEnvelope) => {
        if (this.port !== port || !message || typeof message.type !== "string") return;
        // The first status reply negotiates with an older host that ignores metadata.
        const id = message.request_id ?? (this.correlated !== true ? this.statusId : undefined);
        const waiting = id === undefined ? undefined : this.pending.get(id);
        if (!waiting || waiting.port !== port) return;
        if (id === this.statusId && this.correlated === undefined && isStatus(message)) {
          this.correlated = message.request_id !== undefined;
        }
        const { request_id: _requestId, ...response } = message;
        waiting.finish(response as NativeBridgeResponse);
      });
      port.onDisconnect.addListener(() => {
        void extension.runtime.lastError;
        if (this.port === port) this.losePort(false);
      });
      void this.poll();
    } catch {
      this.losePort();
    }
  }

  wake(): void {
    if (!this.port) {
      clearTimeout(this.retryTimer);
      this.retryTimer = undefined;
      this.start();
    } else if (!this.activePoll) {
      clearTimeout(this.pollTimer);
      void this.poll();
    }
  }

  async ensureConnected(timeoutMs = 1500): Promise<boolean> {
    if (this.state.connected) return true;
    this.wake();
    const pending = this.activePoll;
    if (!pending) return this.state.connected;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        pending,
        new Promise<void>((resolve) => { timer = setTimeout(resolve, timeoutMs); }),
      ]);
    } finally {
      clearTimeout(timer);
    }
    return this.state.connected;
  }

  send(request: NativeBridgeRequest, options: Options = {}): Promise<NativeBridgeResponse> {
    return this.submit(request, laneFor(request), options, false);
  }

  probe(request: Extract<NativeBridgeRequest, { type: "probe_media" }>, signal: AbortSignal): Promise<NativeBridgeResponse> {
    return this.send(request, { signal });
  }

  private submit(request: NativeBridgeRequest, lane: Lane, options: Options, poll: boolean): Promise<NativeBridgeResponse> {
    const { signal } = options;
    if (signal?.aborted) return Promise.resolve(canceled);
    const timeoutMs = Math.floor(Math.min(options.timeoutMs ?? deadlines[lane], deadlines[lane]));
    if (!Number.isFinite(timeoutMs) || timeoutMs < 1) return Promise.resolve(timedOut);
    if (this.active[lane] >= limits[lane]) return Promise.resolve(busy);
    this.active[lane]++;
    const id = crypto.randomUUID();
    const deadline = Date.now() + timeoutMs;
    return new Promise((resolve) => {
      let port: chrome.runtime.Port | undefined;
      let isolated = false;
      let done = false;
      const finish = (response: NativeBridgeResponse) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", abort);
        this.pending.delete(id);
        this.active[lane]--;
        if (poll) this.statusId = undefined;
        if (isolated) port?.disconnect();
        resolve(response);
      };
      const abandon = (response: NativeBridgeResponse) => {
        if (port && !isolated && this.correlated === true) {
          try { port.postMessage({ type: "cancel_native_request", target_request_id: id }); } catch { /* port already closed */ }
        }
        finish(response);
      };
      const abort = () => abandon(canceled);
      const timer = setTimeout(() => abandon(timedOut), timeoutMs);
      signal?.addEventListener("abort", abort, { once: true });

      const post = () => {
        if (done) return;
        const remaining = deadline - Date.now();
        if (remaining < 1) return finish(timedOut);
        if (!this.port || (!poll && !this.state.connected)) return finish(disconnected);
        try {
          isolated = !poll && this.correlated !== true;
          port = isolated ? extension.runtime.connectNative(NATIVE_HOST_NAME) : this.port;
          if (poll) this.statusId = id;
          if (isolated) {
            port.onMessage.addListener((response: NativeResponseEnvelope) => {
              if (response && typeof response.type === "string" && (response.request_id === undefined || response.request_id === id)) {
                const { request_id: _requestId, ...payload } = response;
                finish(payload as NativeBridgeResponse);
              }
            });
            port.onDisconnect.addListener(() => {
              void extension.runtime.lastError;
              finish(disconnected);
            });
          }
          this.pending.set(id, { port, finish });
          port.postMessage({ ...request, request_id: id, timeout_ms: remaining });
        } catch {
          finish(disconnected);
        }
      };

      if (poll || this.state.connected) post();
      else void this.ensureConnected(timeoutMs).then(post);
    });
  }

  private poll(): Promise<void> {
    const port = this.port;
    let run: Promise<void>;
    run = this.submit({ type: "get_status" }, "status", {}, true).then((response) => {
      if (this.activePoll === run) this.activePoll = undefined;
      if (this.port !== port || !port) return;
      if (isStatus(response)) {
        this.backoff = 500;
        this.state = { connected: true, theme: response.theme, accent: response.accent, batch: response.batch };
        this.changed(this.state);
      } else if (!this.state.connected || this.correlated !== true
        || response.type === "error" && response.code === "pipe_unavailable") {
        this.losePort();
        return;
      }
      this.pollTimer = setTimeout(() => void this.poll(), 1500);
    });
    this.activePoll = run;
    return run;
  }

  private losePort(disconnect = true): void {
    clearTimeout(this.pollTimer);
    const port = this.port;
    this.port = undefined;
    if (disconnect) port?.disconnect();
    for (const pending of this.pending.values()) {
      if (pending.port === port) pending.finish(disconnected);
    }
    if (this.state.connected) {
      this.state = { ...this.state, connected: false };
      this.changed(this.state);
    }
    if (this.retryTimer === undefined) {
      this.retryTimer = setTimeout(() => {
        this.retryTimer = undefined;
        this.start();
      }, this.backoff);
      this.backoff = Math.min(this.backoff * 2, 30_000);
    }
  }
}

function isStatus(response: NativeBridgeResponse): response is Status {
  return response.type === "status"
    && ["dark", "light", "system"].includes(response.theme)
    && ["blue", "mono"].includes(response.accent)
    && Boolean(response.batch)
    && Array.isArray(response.batch.transfers);
}
