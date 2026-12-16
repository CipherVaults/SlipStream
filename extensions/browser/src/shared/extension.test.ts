// @vitest-environment jsdom
// @vitest-environment-options { "url": "https://media.example/watch?v=1" }
import type { NativeBridgeRequest, NativeBridgeResponse, NativeRequestEnvelope, NativeResponseEnvelope, TransferSnapshot } from "@slipstream/ipc-types";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";
import popupHtml from "../../popup.html?raw";
import { defaults, downloadLinks, magnetUri, readSettings, safeFilename, shouldIntercept, type InterceptionSettings } from "./downloads";
import {
  applyAppearance, canUseSiteStorage, emptyState, PAUSED_SITES_KEY, PILL_SPOTS_KEY, readPillSpot, readState,
  rememberPillSpot, SETTINGS_KEY, STATE_KEY, type BrowserMessage,
} from "./state";
import { resolveVideoPostUrl } from "./streams";

function makeTransfer(overrides: Partial<TransferSnapshot> = {}): TransferSnapshot {
  return {
    id: "tr-1",
    kind: "http",
    status: "active",
    filename: "ubuntu-26.04.iso",
    source_url: "https://cdn.example/ubuntu-26.04.iso",
    source_domain: "cdn.example",
    save_dir: "C:\\Downloads",
    total_bytes: 1000,
    downloaded_bytes: 500,
    uploaded_bytes: 0,
    download_speed_bps: 2048,
    upload_speed_bps: 0,
    eta_seconds: 10,
    active_connections: 8,
    active_peers: 0,
    protocol_label: "HTTP/2",
    format_tags: ["16-seg"],
    ui_segments: Array.from({ length: 16 }, (_, i) => (i < 8 ? 1 : 0.25)),
    segments: [],
    sha256_verified: null,
    resumable: true,
    queue_id: "default",
    error_message: null,
    created_at: "2026-11-20T00:00:00Z",
    updated_at: "2026-11-20T00:00:00Z",
    ...overrides,
  };
}

function makeFakePort(correlated = true) {
  const messageListeners: Array<(msg: NativeResponseEnvelope) => void> = [];
  const disconnectListeners: Array<() => void> = [];
  const posted: NativeBridgeRequest[] = [];
  const wire: NativeRequestEnvelope[] = [];
  let disconnected = false;
  const port = {
    postMessage: vi.fn((msg: NativeRequestEnvelope) => {
      wire.push(msg);
      const { request_id: _id, timeout_ms: _timeout, ...request } = msg;
      posted.push(request as NativeBridgeRequest);
    }),
    disconnect: vi.fn(() => {
      disconnected = true;
    }),
    onMessage: {
      addListener: vi.fn((fn: (msg: NativeResponseEnvelope) => void) => {
        messageListeners.push(fn);
      }),
    },
    onDisconnect: {
      addListener: vi.fn((fn: () => void) => {
        disconnectListeners.push(fn);
      }),
    },
    emitMessage(msg: NativeResponseEnvelope) {
      const request = [...wire].reverse().find((entry) => {
        if (msg.type === "status") return entry.type === "get_status";
        if (msg.type === "media_probed") return entry.type === "probe_media";
        return entry.type !== "cancel_native_request";
      });
      const response = correlated ? { request_id: request?.request_id, ...msg } : msg;
      for (const fn of [...messageListeners]) fn(response);
    },
    emitMalformedMessage() {
      for (const fn of [...messageListeners]) fn(null as unknown as NativeResponseEnvelope);
    },
    emitDisconnect() {
      disconnected = true;
      for (const fn of [...disconnectListeners]) fn();
    },
    get isDisconnected() {
      return disconnected;
    },
    posted, wire,
  };
  return port;
}

const listener = <T>() => ({ addListener: vi.fn<(callback: T) => void>() });
const fixtureStatus: NativeBridgeResponse = {
  type: "status", theme: "dark", accent: "blue",
  batch: {
    aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 0, active_threads: 0, speed_limit_bps: null,
    transfers: [], timestamp: "2026-11-26T00:00:00Z",
  },
};
const fixtureAck: NativeBridgeResponse = { type: "ack", ok: true, message: null };
const magnetLink = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Fedora";

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  document.body.replaceChildren();
  delete (globalThis as Record<string, unknown>).chrome;
});

describe("URL, filename, and preference guards", () => {
  it("validates magnet URIs for user-initiated torrent actions", () => {
    const b32 = "magnet:?xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    const v2 = `magnet:?xt=urn:btmh:1220${"a".repeat(64)}`;
    expect(magnetUri(magnetLink)).toBe(magnetLink);
    expect(magnetUri(b32)).toBe(b32);
    expect(magnetUri(v2)).toBe(v2);
    expect(magnetUri("magnet:?xt=urn:btih:invalid")).toBeUndefined();
    expect(magnetUri("https://example.com/file.torrent")).toBeUndefined();
    expect(magnetUri("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\n")).toBeUndefined();
  });

  it("rejects Windows reserved names, ADS colons, BiDi controls, and oversized filenames", () => {
    expect(safeFilename("C:\\Downloads\\Ubuntu-26.04.iso")).toBe("Ubuntu-26.04.iso");
    for (const bad of [
      "CON",
      "con.mp4",
      "NUL.txt",
      "LPT9.exe",
      "file.mp4:Zone.Identifier",
      "\u202Ecod.exe",
      " trailing.",
      "x".repeat(201),
    ]) {
      expect(safeFilename(bad)).toBeUndefined();
    }
  });

  it("deduplicates, strips fragments, and caps downloadable page links at 512", () => {
    expect(
      downloadLinks([
        "https://cdn.example/a.zip#part1",
        "https://cdn.example/a.zip#part2",
        "javascript:alert(1)",
        "file:///C:/Windows/win.ini",
        "https://user:pass@cdn.example/secret.zip",
        "http://cdn.example/b.mp4",
      ]),
    ).toEqual(["https://cdn.example/a.zip", "http://cdn.example/b.mp4"]);
    const many = Array.from({ length: 600 }, (_, index) => `https://cdn.example/file-${index}.zip`);
    expect(downloadLinks(many)).toHaveLength(512);
  });

  it("sanitizes persisted settings and state", () => {
    const settings = readSettings({ enabled: false, minBytes: -5, extensions: ["iso", 123] });
    expect(settings.enabled).toBe(false);
    expect(settings.interceptMagnets).toBe(true);
    expect(readSettings({ interceptMagnets: false }).interceptMagnets).toBe(false);
    expect(readSettings({ interceptMagnets: "false" }).interceptMagnets).toBe(true);
    expect(settings.minBytes).toBe(0);
    expect(settings.extensions).toEqual(["iso"]);
    expect(settings.showInFullscreen).toBe(false);
    expect(readSettings({ showInFullscreen: true }).showInFullscreen).toBe(true);
    expect(readState({ connected: true, batch: null })).toEqual(emptyState);
    const root = document.createElement("html");
    applyAppearance(root, { theme: "system", accent: "mono" }, true);
    expect(root.dataset.theme).toBe("dark");
    expect(root.dataset.accent).toBe("mono");
  });

  it("keeps 200 valid per-site positions in usage order and rejects incognito site storage", () => {
    const spot = { x: 1, y: 0.4 };
    const entries = Object.fromEntries(Array.from({ length: 200 }, (_, index) => ["site" + index + ".example", spot]));
    const reused = rememberPillSpot(entries, "site0.example", spot);
    const added = rememberPillSpot(reused, "new.example", { x: 0, y: 0 });
    expect(Object.keys(added)).toHaveLength(200);
    expect(added["site0.example"]).toEqual(spot);
    expect(added["site1.example"]).toBeUndefined();
    expect(readPillSpot({ x: -1, y: 0 })).toBeUndefined();
    expect(readPillSpot({ x: NaN, y: 0 })).toBeUndefined();
    expect(canUseSiteStorage(false, true)).toBe(false);
    expect(canUseSiteStorage(true, false)).toBe(false);
    expect(canUseSiteStorage(false, false)).toBe(true);
  });
});

describe("feed video links", () => {
  it.each([
    ["https://www.youtube.com/watch?v=42&si=tracking#time", "https://www.youtube.com/watch?v=42"],
    ["https://www.tiktok.com/@name/video/42?utm_source=feed", "https://www.tiktok.com/@name/video/42"],
    ["https://www.instagram.com/reel/abc/?igsh=tracking", "https://www.instagram.com/reel/abc/"],
    ["https://www.facebook.com/permalink.php?story_fbid=42&id=7&fbclid=x", "https://www.facebook.com/permalink.php?story_fbid=42&id=7"],
    ["https://x.com/name/status/42?utm_campaign=feed#media", "https://x.com/name/status/42"],
    ["https://vimeo.com/42#t=6", "https://vimeo.com/42"],
    ["https://www.dailymotion.com/video/abc", "https://www.dailymotion.com/video/abc"],
    ["https://www.reddit.com/r/example/comments/abc/post/", "https://www.reddit.com/r/example/comments/abc/post/"],
    ["https://www.twitch.tv/name/clip/abc", "https://www.twitch.tv/name/clip/abc"],
  ])("binds the video to its own %s link across a shadow boundary", (href, expected) => {
    document.body.innerHTML = '<section><article><div><span></span></div><a></a></article><a href="https://x.com/else/status/999"></a></section>';
    const root = document.querySelector("span")!.attachShadow({ mode: "open" });
    root.innerHTML = "<section><div><video></video></div></section>";
    const anchor = document.querySelector("article a") as HTMLAnchorElement;
    anchor.href = href;
    expect(resolveVideoPostUrl(root.querySelector("video")!)).toBe(expected);
    anchor.href = "https://youtube.com.example/watch?v=42";
    expect(resolveVideoPostUrl(root.querySelector("video")!)).toBeUndefined();
  });
});

describe("NativeClient reconnect and polling", () => {
  async function clientFixture(correlated = true) {
    vi.resetModules();
    vi.useFakeTimers();
    const ports: ReturnType<typeof makeFakePort>[] = [];
    vi.stubGlobal("chrome", { runtime: { connectNative: vi.fn(() => {
      const port = makeFakePort(correlated);
      ports.push(port);
      return port;
    }) } });
    const { NativeClient } = await import("./native");
    const client = new NativeClient(() => {});
    client.start();
    ports[0].emitMessage(fixtureStatus);
    await Promise.resolve();
    return { client, ports };
  }

  it("answers status and control before saturated work and correlates out-of-order replies", async () => {
    const { client, ports: [port] } = await clientFixture();
    const work = Array.from({ length: 6 }, (_, index) => client.send({
      type: "probe_media", url: "https://example.test/video/" + index,
    }));
    expect(await client.send({ type: "probe_media", url: "https://example.test/overflow" }))
      .toMatchObject({ type: "error", code: "busy" });
    const requests = port.wire.filter(({ type }) => type === "probe_media");
    const pause = client.send({ type: "pause_transfer", transfer_id: "fixture-id" });
    const pauseId = port.wire.at(-1)?.request_id;
    client.wake();
    port.emitMessage(fixtureStatus);
    port.emitMessage({ ...fixtureAck, request_id: pauseId });
    expect(await pause).toEqual(fixtureAck);
    expect(client.state.connected).toBe(true);
    for (const request of [...requests].reverse()) {
      port.emitMessage({ type: "transfer_created", transfer_id: request.request_id!, request_id: request.request_id });
    }
    expect(await Promise.all(work)).toEqual(requests.map(({ request_id }) => ({
      type: "transfer_created", transfer_id: request_id,
    })));
  });

  it("ignores stale, canceled, timed-out and duplicate replies", async () => {
    const { client, ports: [port] } = await clientFixture();
    const signal = new AbortController();
    const command = { type: "open_desktop_window" } as const;
    const aborted = client.send(command, { signal: signal.signal });
    const abortId = port.wire.at(-1)?.request_id;
    signal.abort();
    expect(await aborted).toMatchObject({ type: "error", code: "request_canceled" });
    expect(port.posted.at(-1)).toEqual({ type: "cancel_native_request", target_request_id: abortId });
    const timeout = client.send(command, { timeoutMs: 40 });
    const timeoutId = port.wire.at(-1)?.request_id;
    await vi.advanceTimersByTimeAsync(40);
    expect(await timeout).toMatchObject({ type: "error", code: "request_timeout" });
    const next = client.send(command);
    const nextId = port.wire.at(-1)?.request_id;
    let resolved = false;
    void next.then(() => { resolved = true; });
    for (const request_id of [abortId, timeoutId, "foreign-id"]) {
      port.emitMessage({ ...fixtureAck, request_id });
    }
    port.emitMalformedMessage();
    await Promise.resolve();
    expect(resolved).toBe(false);
    port.emitMessage({ ...fixtureAck, request_id: nextId });
    port.emitMessage({ type: "error", code: "duplicate", message: "", request_id: nextId });
    expect(await next).toEqual(fixtureAck);
  });

  it("isolates legacy uncorrelated commands from polling and accepts legacy replies", async () => {
    const { client, ports } = await clientFixture(false);
    const slow = client.send({ type: "probe_media", url: "https://example.test/video" });
    const urgent = client.send({ type: "open_desktop_window" });
    client.wake();
    expect(ports.map(({ posted }) => posted.map(({ type }) => type))).toEqual([
      ["get_status", "get_status"], ["probe_media"], ["open_desktop_window"],
    ]);
    ports[0].emitMessage(fixtureStatus);
    ports[2].emitMessage(fixtureAck);
    expect(await urgent).toEqual(fixtureAck);
    ports[1].emitMessage(fixtureAck);
    expect(await slow).toEqual(fixtureAck);
  });

  it("syncs status, forwards commands, and reconnects after disconnect", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const ports: Array<ReturnType<typeof makeFakePort>> = [];
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        lastError: undefined,
        connectNative: vi.fn(() => {
          const port = makeFakePort();
          ports.push(port);
          return port;
        }),
      },
    };
    const { NativeClient } = await import("./native");
    const changes: boolean[] = [];
    const client = new NativeClient((state) => changes.push(state.connected));
    client.start();
    expect(ports).toHaveLength(1);
    expect(ports[0].posted[0]).toEqual({ type: "get_status" });

    ports[0].emitMessage({
      type: "status",
      theme: "light",
      accent: "mono",
      batch: {
        aggregate_down_bps: 2048,
        aggregate_up_bps: 0,
        active_count: 1,
        active_threads: 8,
        speed_limit_bps: null,
        transfers: [makeTransfer()],
        timestamp: "2026-11-20T00:00:00Z",
      },
    });
    await Promise.resolve();
    expect(client.state.connected).toBe(true);
    expect(client.state.theme).toBe("light");
    expect(client.state.accent).toBe("mono");
    expect(changes).toEqual([true]);

    const pausePromise = client.send({ type: "pause_transfer", transfer_id: "tr-1" });
    expect(ports[0].posted[1]).toEqual({ type: "pause_transfer", transfer_id: "tr-1" });
    ports[0].emitMessage({ type: "ack", ok: true, message: null });
    expect(await pausePromise).toEqual({ type: "ack", ok: true, message: null });

    ports[0].emitDisconnect();
    expect(client.state.connected).toBe(false);
    expect(changes).toEqual([true, false]);

    vi.advanceTimersByTime(500);
    expect(ports).toHaveLength(2);
    expect(ports[1].posted[0]).toEqual({ type: "get_status" });

    // wake() cancels remaining backoff when disconnected and refreshes immediately when connected.
    ports[1].emitDisconnect();
    expect(ports).toHaveLength(2);
    client.wake();
    expect(ports).toHaveLength(3);
    expect(ports[2].posted[0]).toEqual({ type: "get_status" });

    ports[2].emitMessage({
      type: "status",
      theme: "dark",
      accent: "blue",
      batch: {
        aggregate_down_bps: 0,
        aggregate_up_bps: 0,
        active_count: 0,
        active_threads: 0,
        speed_limit_bps: null,
        transfers: [],
        timestamp: "2026-11-20T00:00:01Z",
      },
    });
    await Promise.resolve();
    client.wake();
    expect(ports[2].posted.filter((req) => req.type === "get_status")).toHaveLength(2);
  });
});

describe("toolbar popup", () => {
  it("syncs theme from Status, renders 16-segment bars, and dispatches controls", async () => {
    vi.resetModules();
    const bodyMatch = /<body>([\s\S]*)<\/body>/i.exec(popupHtml);
    document.body.innerHTML = bodyMatch ? bodyMatch[1] : "";
    const sent: unknown[] = [];
    const sessionState = {
      connected: true,
      theme: "light",
      accent: "mono",
      batch: {
        aggregate_down_bps: 1024 * 1024,
        aggregate_up_bps: 512,
        active_count: 1,
        active_threads: 8,
        speed_limit_bps: null,
        transfers: [makeTransfer()],
        timestamp: "2026-11-20T00:00:00Z",
      },
    };
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        sendMessage: vi.fn(async (msg: unknown) => {
          sent.push(msg);
          return { ok: true, message: "Dispatched" };
        }),
      },
      tabs: { query: vi.fn(async () => [{ incognito: false }]) },
      storage: {
        onChanged: { addListener: vi.fn() },
        session: { get: vi.fn(async () => ({ [STATE_KEY]: sessionState })) },
        local: { get: vi.fn(async () => ({})) },
      },
    };
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() })),
    });

    await import("../popup/index");
    await Promise.resolve();
    await Promise.resolve();

    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBe("mono");
    expect(document.getElementById("connection")?.textContent).toBe("Connected");
    expect(document.getElementById("down")?.textContent).toBe("1.0 MB/s");
    expect(document.getElementById("up")?.textContent).toBe("512 B/s");
    expect(document.querySelectorAll("#transfers .segments span")).toHaveLength(16);

    const pauseBtn = document.querySelector<HTMLButtonElement>("#transfers button")!;
    expect(pauseBtn.textContent).toBe("Pause");
    pauseBtn.click();
    await Promise.resolve();
    await Promise.resolve();
    expect(sent).toContainEqual({
      kind: "desktop",
      request: { type: "pause_transfer", transfer_id: "tr-1" },
    });

    const openBtn = document.getElementById("open-desktop") as HTMLButtonElement;
    openBtn.click();
    await Promise.resolve();
    await Promise.resolve();
    expect(sent[0]).toEqual({ kind: "wake" });
    expect(sent).toContainEqual({
      kind: "desktop",
      request: { type: "open_desktop_window" },
    });
    const fullscreen = document.getElementById("show-in-fullscreen") as HTMLInputElement;
    const magnets = document.getElementById("intercept-magnets") as HTMLInputElement;
    expect(fullscreen.checked).toBe(false);
    expect(magnets.checked).toBe(true);
    fullscreen.checked = true;
    magnets.checked = false;
    document.getElementById("settings")!.dispatchEvent(new Event("submit", { cancelable: true }));
    await vi.waitFor(() => expect(sent).toContainEqual(expect.objectContaining({
      kind: "save-settings", settings: expect.objectContaining({ showInFullscreen: true, interceptMagnets: false }),
    })));
  });

  it("hides settings and rejects a submit from a focused Chromium incognito tab", async () => {
    vi.resetModules();
    document.body.innerHTML = /<body>([\s\S]*)<\/body>/i.exec(popupHtml)![1];
    const sendMessage = vi.fn(async (_message: unknown) => ({ ok: true }));
    const query = vi.fn(async () => [{ incognito: true }]);
    const readPreferences = vi.fn(async () => ({}));
    vi.stubGlobal("chrome", {
      extension: { inIncognitoContext: false }, tabs: { query }, runtime: { sendMessage },
      storage: {
        onChanged: { addListener: vi.fn() }, session: { get: vi.fn(async () => ({})) }, local: { get: readPreferences },
      },
    });
    await import("../popup/index");
    expect(query).toHaveBeenCalledWith({ active: true, currentWindow: true });
    expect(document.getElementById("preferences")?.hidden).toBe(true);
    document.getElementById("settings")!.dispatchEvent(new Event("submit", { cancelable: true }));
    await Promise.resolve();
    expect(readPreferences).not.toHaveBeenCalled();
    expect(sendMessage.mock.calls).toEqual([[{ kind: "wake" }]]);
  });

  it("never lets delayed session.get or wake hydration clobber fresher storage.onChanged updates", async () => {
    vi.resetModules();
    const bodyMatch = /<body>([\s\S]*)<\/body>/i.exec(popupHtml);
    document.body.innerHTML = bodyMatch ? bodyMatch[1] : "";
    let resolveSession!: (val: Record<string, unknown>) => void;
    let resolveWake!: (val: unknown) => void;
    const onChangedListeners: Array<(changes: Record<string, { newValue?: unknown }>, area: string) => void> = [];
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        sendMessage: vi.fn(() => new Promise((resolve) => { resolveWake = resolve; })),
      },
      storage: {
        onChanged: {
          addListener: vi.fn((fn: (changes: Record<string, { newValue?: unknown }>, area: string) => void) => {
            onChangedListeners.push(fn);
          }),
        },
        session: { get: vi.fn(() => new Promise((resolve) => { resolveSession = resolve; })) },
        local: { get: vi.fn(async () => ({})) },
      },
    };
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() })),
    });

    await import("../popup/index");
    onChangedListeners[0]({
      [STATE_KEY]: {
        newValue: {
          connected: true,
          theme: "dark",
          accent: "blue",
          batch: {
            aggregate_down_bps: 4096,
            aggregate_up_bps: 0,
            active_count: 1,
            active_threads: 4,
            speed_limit_bps: null,
            transfers: [makeTransfer()],
            timestamp: "2026-11-20T00:00:00Z",
          },
        },
      },
    }, "session");
    expect(document.getElementById("connection")?.textContent).toBe("Connected");

    resolveSession({ [STATE_KEY]: { connected: false, theme: "light", accent: "mono", batch: null } });
    resolveWake({ ok: true, state: { connected: false, theme: "light", accent: "mono", batch: null } });
    await Promise.resolve();
    await Promise.resolve();

    expect(document.getElementById("connection")?.textContent).toBe("Connected");
    expect(document.documentElement.dataset.theme).toBe("dark");
  });
});

describe("SPA navigation stream cache invalidation", () => {
  it("clears stale streamUrl and refreshes on SPA navigation before dispatching", async () => {
    vi.resetModules();
    const sent: unknown[] = [];
    let currentStream: string | undefined = "https://cdn.example/video-1.m3u8";
    const storageListeners: Array<(...args: unknown[]) => void> = [];
    (globalThis as Record<string, unknown>).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() })),
    });
    window.history.replaceState({}, "", "/watch?v=1");
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id",
        sendMessage: vi.fn(async (msg: { kind?: string }) => {
          sent.push(msg);
          if (msg.kind === "stream") return { url: currentStream };
          return { ok: true };
        }),
        onMessage: { addListener: vi.fn() },
      },
      storage: {
        local: { get: vi.fn(async () => ({})) },
        onChanged: { addListener: vi.fn((fn: (...args: unknown[]) => void) => storageListeners.push(fn)) },
      },
    };
    const attachShadow = vi.spyOn(Element.prototype, "attachShadow");
    const video = document.createElement("video");
    Object.defineProperty(video, "getBoundingClientRect", {
      value: () => ({ left: 0, top: 0, right: 640, bottom: 360, width: 640, height: 360 }),
    });
    document.body.append(video);

    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      cb(0);
      return 1;
    });
    await import("../content");
    await vi.waitFor(() => expect(attachShadow).toHaveBeenCalledWith({ mode: "closed" }));
    currentStream = undefined;
    window.history.pushState({}, "", "/watch?v=2");
    window.dispatchEvent(new PopStateEvent("popstate"));
    await Promise.resolve();
    await Promise.resolve();

    expect(sent).toContainEqual({ kind: "frame-reset" });
    await vi.waitFor(() => expect(sent.filter((msg) => typeof msg === "object" && msg !== null && (msg as { kind?: string }).kind === "stream")).toHaveLength(2));
    delete (globalThis as Record<string, unknown>).ResizeObserver;
    vi.unstubAllGlobals();
  });
});

describe("magnet link click capture", () => {
  async function setupClick(tabOrigin?: string) {
    vi.resetModules();
    let loadSettings!: (values: Record<string, unknown>) => void;
    const savedSettings = new Promise<Record<string, unknown>>((resolve) => { loadSettings = resolve; });
    const magnetClick = vi.fn<() => Promise<{ handled: boolean } | undefined>>().mockResolvedValue({ handled: true });
    const sendMessage = vi.fn((message: BrowserMessage) => message.kind === "magnet-click"
      ? magnetClick() : Promise.resolve({ tabOrigin }));
    const onChanged = listener<Parameters<typeof chrome.storage.onChanged.addListener>[0]>();
    vi.stubGlobal("chrome", {
      runtime: { id: "ext-test-id", sendMessage, onMessage: listener() },
      storage: { local: { get: vi.fn(() => savedSettings) }, onChanged },
    });
    if (tabOrigin) vi.stubGlobal("window", { top: window });
    vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener: vi.fn() }));
    vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} });
    vi.stubGlobal("MutationObserver", class { observe() {} });
    const requestFrame = vi.fn((callback: FrameRequestCallback) => { callback(0); return 1; });
    vi.stubGlobal("requestAnimationFrame", requestFrame);
    const addListener = vi.spyOn(document, "addEventListener");
    document.body.innerHTML = `<a href="${magnetLink}"><span>Fedora</span></a>
      <a id="http" href="https://media.example/file.torrent">Torrent file</a>
      <a id="invalid" href="magnet:?xt=urn:btih:invalid">Invalid magnet</a>`;
    await import("../content");
    const registration = addListener.mock.calls.find(([type]) => type === "click");
    expect(registration).toEqual(["click", expect.any(Function), true]);
    const handleClick = registration![1] as EventListener;
    onTestFinished(() => document.removeEventListener("click", handleClick, true));

    const magnetTarget = document.querySelector("a span")!;
    const click = (target: Element, overrides: MouseEventInit & { isTrusted?: boolean } = {}) => {
      // jsdom marks dispatched clicks as untrusted, so call the registered handler with a trusted event fixture.
      const event = {
        target, isTrusted: true, button: 0, altKey: false, ctrlKey: false, metaKey: false, shiftKey: false,
        preventDefault: vi.fn(), stopImmediatePropagation: vi.fn(), ...overrides,
      };
      handleClick(event as unknown as MouseEvent);
      return event;
    };

    async function ready(preferences?: Partial<InterceptionSettings>) {
      requestFrame.mockClear();
      loadSettings({ [SETTINGS_KEY]: preferences });
      await vi.waitFor(() => expect(requestFrame).toHaveBeenCalled());
    }

    return { click, magnetTarget, ready, magnetClick, sendMessage, onChanged };
  }

  function expectIgnored({ preventDefault, stopImmediatePropagation }: ReturnType<Awaited<ReturnType<typeof setupClick>>["click"]>) {
    expect(preventDefault).not.toHaveBeenCalled();
    expect(stopImmediatePropagation).not.toHaveBeenCalled();
  }

  it("intercepts only trusted, unmodified left clicks on valid magnet anchors when enabled", async () => {
    const { click, magnetTarget, ready, sendMessage, onChanged } = await setupClick();
    expectIgnored(click(magnetTarget));
    await ready();

    for (const overrides of [
      { isTrusted: false }, { button: 1 }, { altKey: true }, { ctrlKey: true }, { metaKey: true }, { shiftKey: true },
    ]) expectIgnored(click(magnetTarget, overrides));
    expectIgnored(click(document.getElementById("http")!));
    expectIgnored(click(document.getElementById("invalid")!));

    const changeSettings = onChanged.addListener.mock.calls[0][0];
    for (const newValue of [{ enabled: false }, { interceptMagnets: false }, { mutedSites: [location.hostname] }]) {
      changeSettings({ [SETTINGS_KEY]: { newValue } }, "local");
      expectIgnored(click(magnetTarget));
    }
    expect(sendMessage.mock.calls.filter(([message]) => message.kind === "magnet-click")).toEqual([]);

    changeSettings({ [SETTINGS_KEY]: { newValue: { interceptMagnets: true } } }, "local");
    const event = click(magnetTarget);
    expect(event.preventDefault).toHaveBeenCalledOnce();
    expect(event.stopImmediatePropagation).toHaveBeenCalledOnce();
    expect(sendMessage.mock.calls.filter(([message]) => message.kind === "magnet-click")).toEqual([
      [{ kind: "magnet-click", url: magnetLink }],
    ]);
  });

  it.each([
    { failure: "declined", respond: async () => ({ handled: false }) },
    { failure: "missing", respond: async () => undefined },
    { failure: "rejected", respond: async () => { throw new Error("Message channel closed"); } },
    { failure: "unavailable", respond: () => { throw new Error("Extension context invalidated"); } },
  ])("lets the browser navigate once when the magnet handoff response is $failure", async ({ respond }) => {
    const { click, magnetTarget, ready, magnetClick } = await setupClick();
    await ready();
    magnetClick.mockImplementationOnce(respond);
    const navigate = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
      expect(this.href).toBe(magnetLink);
      expect(click(this).preventDefault).not.toHaveBeenCalled();
    });

    const event = click(magnetTarget);
    expect(event.preventDefault).toHaveBeenCalledOnce();
    await vi.waitFor(() => expect(navigate).toHaveBeenCalledOnce());
    expect(magnetClick).toHaveBeenCalledOnce();
  });

  it("leaves a magnet click untouched in an iframe on an excluded top-level site", async () => {
    const { click, magnetTarget, ready, magnetClick } = await setupClick("https://container.example");
    await ready({ excludedSites: ["container.example"] });

    expectIgnored(click(magnetTarget));
    expect(magnetClick).not.toHaveBeenCalled();
  });

  it("skips browser navigation when the magnet handoff succeeds", async () => {
    const { click, magnetTarget, ready, magnetClick } = await setupClick();
    await ready();
    const navigate = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});

    expect(click(magnetTarget).preventDefault).toHaveBeenCalledOnce();
    expect(magnetClick).toHaveBeenCalledOnce();
    await magnetClick.mock.results[0].value;
    await Promise.resolve();
    expect(navigate).not.toHaveBeenCalled();
  });
});

describe("download handoff", () => {
  const page = "https://vidtube.example/watch?video=1";
  const start = "https://vidtube.example/download";
  const cdn = "https://s42.cdn.example/file.mp4?signature=test";
  const browserAgent = "Fixture Browser/1.0";
  const captured = [
    { name: "Referer", value: page },
    { name: "Origin", value: "https://vidtube.example" },
    { name: "User-Agent", value: "Captured Browser/2.0" },
    { name: "Cookie", value: "private=session" },
    { name: "Authorization", value: "Bearer private" },
  ];

  async function setup(preferences?: Partial<InterceptionSettings>, firefox = false, filenameEvent = false) {
    vi.resetModules();
    vi.useFakeTimers();
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(browserAgent);
    const onCreated = listener<(item: { id: number }) => void>();
    const onFilename = listener<(item: object, suggest: () => void) => boolean | undefined>();
    const onBeforeRequest = listener<(details: object) => void>();
    const onHeaders = listener<(details: object) => void>();
    const onResponse = listener<(details: object) => void>();
    const sendMessage = vi.fn(async () => ({ viewer: false }));
    const goBack = vi.fn(async () => {});
    const onMenu = listener<(info: object, tab: object) => void>();
    const onMessage = listener<(message: object, sender: object, reply: (value: unknown) => void) => true | undefined>();
    const port = makeFakePort();
    const tab = { id: 7, url: page, incognito: false, cookieStoreId: "firefox-default" };
    const item = {
      id: 13, url: start, finalUrl: cdn, filename: "file.mp4", fileSize: 500_000, referrer: page,
      state: "in_progress", paused: false, incognito: false, cookieStoreId: tab.cookieStoreId,
    };
    const cancel = vi.fn(async (_id: number) => {
      search.mockResolvedValueOnce([{ ...item, state: "interrupted", error: "USER_CANCELED" }]);
    });
    const search = vi.fn(async (): Promise<Array<typeof item & { error?: string }>> => [item]);
    const values: Record<string, unknown> = {};
    const localValues: Record<string, unknown> = { [SETTINGS_KEY]: preferences };
    const sessionGet = vi.fn(async (key: string | null) => key === null ? { ...values } : { [key]: values[key] });
    const sessionRemove = vi.fn(async (key: string) => { delete values[key]; });
    const localRemove = vi.fn(async (key: string) => { delete localValues[key]; });
    const permission = vi.fn(async () => false);
    const getCookies = vi.fn(async ({ url, storeId }: { url: string; storeId?: string }) => {
      if (new URL(url).origin !== new URL(start).origin) return [];
      return [
        { name: "fixture", value: "synthetic", storeId, sameSite: "lax", secure: true },
        { name: "other", value: "fixture", storeId: "another-store", sameSite: "lax", secure: true },
        { name: "invalid\r\n", value: "fixture", storeId, sameSite: "lax", secure: true },
      ];
    });
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id", getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
        getManifest: () => ({ background: firefox ? { scripts: ["background.js"] } : { service_worker: "background.js" } }),
        onMessage, onConnect: listener(), onInstalled: listener(), connectNative: vi.fn(() => port),
      },
      downloads: { onCreated, search, cancel, ...(filenameEvent ? { onDeterminingFilename: onFilename } : {}) },
      cookies: { getAll: getCookies },
      permissions: { contains: permission },
      contextMenus: { onClicked: onMenu },
      alarms: { onAlarm: listener(), create: vi.fn() },
      tabs: { get: vi.fn(async () => tab), query: vi.fn(async () => [tab]), onUpdated: listener(), onRemoved: listener(), sendMessage, goBack },
      webRequest: { onBeforeRequest, onSendHeaders: onHeaders, onHeadersReceived: onResponse },
      storage: {
        onChanged: listener(), local: {
          get: vi.fn(async (key: string | null) => key === null ? { ...localValues } : { [key]: localValues[key] }),
          set: vi.fn(async (entries: Record<string, unknown>) => { Object.assign(localValues, entries); }),
          remove: localRemove,
        },
        session: { get: sessionGet, set: vi.fn(async (entries) => { Object.assign(values, entries); }), remove: sessionRemove },
      },
    };
    await import("../background");
    port.emitMessage({ type: "status", theme: "light", accent: "blue", batch: {
      aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 1, active_threads: 8,
      speed_limit_bps: null, transfers: [makeTransfer()], timestamp: "2026-11-20T00:00:00Z",
    } });
    await Promise.resolve();

    async function observe(url: string, details: object = {}) {
      onHeaders.addListener.mock.calls[0][0]({
        tabId: tab.id, frameId: 0, requestId: url, url, initiator: page, documentUrl: page,
        requestHeaders: captured, ...details,
      });
      await Promise.resolve();
      await Promise.resolve();
    }

    async function intercept(overrides: Partial<typeof item> = {}) {
      const previousPosts = port.posted.length;
      if (filenameEvent) {
        onFilename.addListener.mock.calls[0][0]({ ...item, ...overrides }, vi.fn());
      } else {
        search.mockResolvedValueOnce([{ ...item, ...overrides }]);
        onCreated.addListener.mock.calls[0][0](item);
      }
      await vi.waitFor(() => expect(port.posted).toHaveLength(previousPosts + 1));
      const posted = port.posted.at(-1);
      expect(cancel).not.toHaveBeenCalled();
      if (posted?.type !== "prepare_http_handoff") throw new Error("Expected a reservation");
      port.emitMessage({ type: "ack", ok: true, message: null });
      await vi.waitFor(() => expect(port.posted.at(-1)).toEqual({ type: "commit_http_handoff", handoff_id: posted.handoff_id }));
      port.emitMessage({ type: "transfer_created", transfer_id: posted.handoff_id });
      await vi.waitFor(() => expect(cancel).toHaveBeenCalledWith(item.id));
      const removed = posted.request.browser?.private_window ? sessionRemove : localRemove;
      await vi.waitFor(() => expect(removed).toHaveBeenCalledWith("downloadHandoff:" + item.id));
      sessionRemove.mockClear();
      localRemove.mockClear();
      cancel.mockClear();
      return { type: posted.type, request: posted.request };
    }

    return { intercept, observe, onCreated, onFilename, item, cancel, onMenu, onMessage, port, sessionGet, tab, permission, getCookies,
      onBeforeRequest, onResponse, sendMessage, goBack };
  }

  it("keeps automatic downloads in the browser and still sends a manual download in manual mode", async () => {
    const { item, cancel, onCreated, onMenu, port, tab } = await setup({ enabled: false });
    onCreated.addListener.mock.calls[0][0](item);
    await vi.advanceTimersByTimeAsync(100);
    expect(port.posted).toEqual([{ type: "get_status" }]);
    expect(cancel).not.toHaveBeenCalled();
    onMenu.addListener.mock.calls[0][0]({ menuItemId: "download", linkUrl: start, pageUrl: page }, tab);
    await vi.waitFor(() => expect(port.posted.at(-1)).toMatchObject({ type: "add_http_download", request: { url: start } }));
    port.emitMessage(fixtureAck);
  });

  it("hands off without cookies when permission is denied or revoked", async () => {
    const { intercept, permission, getCookies } = await setup({ shareCookies: true });
    const first = await intercept({ finalUrl: start });
    expect(first.request.browser?.cookies).toEqual([]);
    expect(getCookies).not.toHaveBeenCalled();
    permission.mockResolvedValue(true);
    const consented = await intercept({ finalUrl: start });
    expect(consented.request.browser?.cookies).toEqual([{ url: start, value: "fixture=synthetic" }]);
    getCookies.mockClear();
    permission.mockResolvedValue(false);
    const revoked = await intercept({ finalUrl: start });
    expect(revoked.request.browser?.cookies).toEqual([]);
    expect(getCookies).not.toHaveBeenCalled();
  });

  it("does not share cookies without opt-in or from private browser contexts", async () => {
    const manualConsent = await setup();
    manualConsent.permission.mockResolvedValue(true);
    expect((await manualConsent.intercept()).request.browser?.cookies).toEqual([]);
    expect(manualConsent.getCookies).not.toHaveBeenCalled();
    const optedIn = await setup({ shareCookies: true });
    optedIn.permission.mockResolvedValue(true);
    for (const overrides of [{ incognito: true }, { cookieStoreId: "firefox-private" }]) {
      expect((await optedIn.intercept(overrides)).request.browser).toMatchObject({ private_window: true, cookies: [] });
    }
    expect(optedIn.getCookies).not.toHaveBeenCalled();
  });

  it("scopes cookie lookup to the destination and attributed browser store", async () => {
    const { intercept, permission, getCookies, item } = await setup({ shareCookies: true });
    permission.mockResolvedValue(true);
    const replay = await intercept();
    expect(replay.request.browser?.cookies).toEqual([{ url: start, value: "fixture=synthetic" }]);
    expect(getCookies).toHaveBeenCalledWith(expect.objectContaining({ url: cdn, storeId: item.cookieStoreId }));
    expect(getCookies.mock.calls.every(([query]) => query.storeId === item.cookieStoreId)).toBe(true);
    expect(replay.request.headers).not.toHaveProperty("Cookie");
  });

  it("rejects cookie opt-in and desktop commands from untrusted page messages", async () => {
    const { onMessage, port, tab, permission } = await setup();
    const receive = onMessage.addListener.mock.calls[0][0];
    const reply = vi.fn();
    for (const from of [{ id: "page-id", url: page, tab }, { id: chrome.runtime.id, url: page, tab }]) {
      expect(receive({ kind: "share-cookies", enabled: true }, from, reply)).toBeUndefined();
      expect(receive({ kind: "desktop", request: { type: "open_desktop_window" } }, from, reply)).toBeUndefined();
    }
    expect(reply).not.toHaveBeenCalled();
    expect(permission).not.toHaveBeenCalled();
    expect(port.posted).toEqual([{ type: "get_status" }]);
  });

  it("releases Chromium’s filename event at 3500 ms and rejects a stale reservation acknowledgment", async () => {
    const { item, cancel, onFilename, port } = await setup(undefined, false, true);
    const suggest = vi.fn();
    expect(onFilename.addListener.mock.calls[0][0]({ ...item, fileSize: 0 }, suggest)).toBe(true);
    await vi.waitFor(() => expect(port.wire.at(-1)?.type).toBe("prepare_http_handoff"));
    const prepare = port.wire.at(-1);
    expect(prepare).toMatchObject({ request: { filename: "file.mp4" } });
    expect(prepare?.type === "prepare_http_handoff" && prepare.request).not.toHaveProperty("expected_size_bytes");
    await vi.advanceTimersByTimeAsync(3500);
    expect(suggest).toHaveBeenCalledOnce();
    port.emitMessage({ ...fixtureAck, request_id: prepare?.request_id });
    expect(cancel).not.toHaveBeenCalled();
    expect(port.posted.some(({ type }) => type === "commit_http_handoff")).toBe(false);
    expect(port.posted).toContainEqual(expect.objectContaining({ type: "cancel_http_handoff" }));
  });

  describe("magnet links", () => {
    const picker = { type: "open_desktop_window", open_picker_url: magnetLink };

    function clickMagnet(
      { onMessage, tab }: Awaited<ReturnType<typeof setup>>,
      url: unknown,
      topUrl = page,
    ) {
      return new Promise((resolve) => {
        const sender = { id: "ext-test-id", url: page, tab: { ...tab, url: topUrl }, frameId: topUrl === page ? 0 : 1 };
        const handled = onMessage.addListener.mock.calls[0][0]({ kind: "magnet-click", url }, sender, resolve);
        if (!handled) resolve(undefined);
      });
    }

    it("opens the desktop picker with the validated URI from a content-script message", async () => {
      const context = await setup();
      const reply = clickMagnet(context, ` ${magnetLink} `);
      await vi.waitFor(() => expect(context.port.posted).toEqual([{ type: "get_status" }, picker]));
      context.port.emitMessage({ type: "ack", ok: true, message: null });
      expect(await reply).toEqual({ handled: true });
    });

    it("reports an unsuccessful handoff when the native host rejects the picker", async () => {
      const context = await setup();
      const reply = clickMagnet(context, magnetLink);
      await vi.waitFor(() => expect(context.port.posted).toEqual([{ type: "get_status" }, picker]));
      context.port.emitMessage({ type: "ack", ok: false, message: "Picker rejected" });
      expect(await reply).toEqual({ handled: false });
    });

    it("reports an unsuccessful handoff when desktop is disconnected", async () => {
      const context = await setup();
      context.port.emitDisconnect();
      vi.mocked(chrome.runtime.connectNative).mockImplementationOnce(() => { throw new Error("Native host unavailable"); });
      expect(await clickMagnet(context, magnetLink)).toEqual({ handled: false });
      expect(context.port.posted).toEqual([{ type: "get_status" }]);
    });

    it.each([
      { guard: "download interception disabled", preferences: { enabled: false } },
      { guard: "magnet interception disabled", preferences: { interceptMagnets: false } },
      { guard: "an excluded frame site", preferences: { excludedSites: ["vidtube.example"] }, reason: "excluded" },
      { guard: "a muted frame site", preferences: { mutedSites: ["vidtube.example"] }, reason: "excluded" },
      { guard: "an excluded top-level site", preferences: { excludedSites: ["container.example"] }, reason: "excluded" },
      { guard: "a muted top-level site", preferences: { mutedSites: ["container.example"] }, reason: "excluded" },
    ])("ignores magnet-click with $guard", async ({ preferences, reason }) => {
      const context = await setup(preferences);
      const expected = reason ? { handled: false, reason } : { handled: false };
      expect(await clickMagnet(context, magnetLink, "https://container.example/feed")).toEqual(expected);
      expect(context.port.posted).toEqual([{ type: "get_status" }]);
    });

    it("rejects invalid magnet-click URLs", async () => {
      const context = await setup();
      for (const url of ["magnet:?xt=urn:btih:invalid", "https://vidtube.example/file.torrent", 42]) {
        expect(await clickMagnet(context, url)).toEqual({ handled: false });
      }
      expect(context.port.posted).toEqual([{ type: "get_status" }]);
    });

    it("opens the desktop picker from the context menu with automatic interception disabled", async () => {
      const { onMenu, port, tab } = await setup({ interceptMagnets: false });
      onMenu.addListener.mock.calls[0][0]({ menuItemId: "download", linkUrl: magnetLink, pageUrl: page }, tab);
      await vi.waitFor(() => expect(port.posted).toEqual([{ type: "get_status" }, picker]));
      port.emitMessage({ type: "ack", ok: true, message: null });
    });
  });

  it("keeps the clicked URL and supplies the browser's final URL after a cross-origin redirect", async () => {
    const { observe, intercept } = await setup();
    await observe(start);
    await observe(cdn);
    expect(await intercept()).toEqual({ type: "prepare_http_handoff", request: {
      url: start, browser: { finalUrl: cdn, cookies: [] }, filename: "file.mp4", referrer: page, expected_size_bytes: 500_000,
      headers: { Referer: page, Origin: "https://vidtube.example", "User-Agent": "Captured Browser/2.0", "Accept-Language": "en-US,en;q=0.9" },
    } });
  });

  it("reports why an onCreated download stayed in the browser when the desktop is disconnected", async () => {
    const { onCreated, item, cancel, onMessage, port } = await setup();
    port.emitDisconnect();
    vi.mocked(chrome.runtime.connectNative).mockImplementationOnce(() => { throw new Error("Native host unavailable"); });
    onCreated.addListener.mock.calls[0][0](item);
    await vi.waitFor(async () => {
      const reply = await new Promise((resolve) => onMessage.addListener.mock.calls[0][0](
        { kind: "diagnostic" }, { id: chrome.runtime.id, url: chrome.runtime.getURL("popup.html") }, resolve,
      ));
      expect(reply).toEqual({ ok: true, message: "Desktop disconnected" });
    });
    expect(cancel).not.toHaveBeenCalled();
  });

  it("hands off a Firefox inline navigation without pendingUrl and skips a JavaScript PDF viewer", async () => {
    const { onBeforeRequest, onResponse, sendMessage, goBack, port, tab } = await setup({ interceptInlineOpen: true }, true);
    const url = new URL("/manual.pdf", page).href;
    const navigation = { type: "main_frame", method: "GET", tabId: tab.id, frameId: 0, requestId: "inline", url, documentUrl: page };
    const response = { ...navigation, statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "application/pdf" }, { name: "Content-Length", value: "500000" }] };
    const before = onBeforeRequest.addListener.mock.calls[0][0];
    const headers = onResponse.addListener.mock.calls[0][0];

    sendMessage.mockResolvedValueOnce({ viewer: true });
    before({ ...navigation, type: "sub_frame", requestId: "subframe", frameId: 2 });
    headers({ ...response, type: "sub_frame", requestId: "subframe", frameId: 2, parentFrameId: 0 });
    await vi.waitFor(() => expect(sendMessage).toHaveBeenCalledTimes(1));
    expect(port.posted).toEqual([{ type: "get_status" }]);

    before(navigation);
    headers(response);
    await vi.waitFor(() => expect(port.posted.at(-1)).toMatchObject({ type: "add_http_download", request: { url, filename: "manual.pdf" } }));
    tab.url = url;
    port.emitMessage({ type: "transfer_created", transfer_id: "inline-id" });
    await vi.waitFor(() => expect(goBack).toHaveBeenCalledWith(tab.id));
    expect(port.posted).toHaveLength(2);
  });

  it("uses the browser's referrer and agent when the clicked URL has no exact capture", async () => {
    const { observe, intercept } = await setup();
    await observe(start + "-different");
    await observe(cdn + "-different");
    expect(await intercept({ referrer: page + "#private" })).toEqual({ type: "prepare_http_handoff", request: {
      url: start, browser: { finalUrl: cdn, cookies: [] }, filename: "file.mp4", referrer: page, expected_size_bytes: 500_000, headers: { "User-Agent": browserAgent, "Accept-Language": "en-US,en;q=0.9" },
    } });
  });

  it("drops captured and fallback page headers when a download downgrades to HTTP", async () => {
    const { observe, intercept } = await setup();
    const insecure = cdn.replace("https:", "http:");
    await observe(insecure);
    expect(await intercept({ finalUrl: insecure })).toEqual({ type: "prepare_http_handoff", request: {
      url: start, browser: { finalUrl: insecure, cookies: [] }, filename: "file.mp4", referrer: page, expected_size_bytes: 500_000, headers: { "User-Agent": browserAgent, "Accept-Language": "en-US,en;q=0.9" },
    } });
  });

  it("isolates incognito, container, and initiator mismatches from page headers", async () => {
    const { observe, intercept } = await setup();
    await observe(cdn);
    for (const overrides of [{ incognito: true }, { cookieStoreId: "firefox-container-1" }]) {
      expect(await intercept(overrides)).toEqual({ type: "prepare_http_handoff", request: {
        url: start, browser: { finalUrl: cdn, cookies: [], private_window: "incognito" in overrides ? true : undefined }, filename: "file.mp4", referrer: page, expected_size_bytes: 500_000, headers: { "User-Agent": browserAgent, "Accept-Language": "en-US,en;q=0.9" },
      } });
    }
    const unrelated = cdn + "-unrelated";
    await observe(unrelated, { initiator: "https://unrelated.example" });
    expect(await intercept({ finalUrl: unrelated, referrer: "" })).toEqual({ type: "prepare_http_handoff", request: {
      url: start, browser: { finalUrl: unrelated, cookies: [] }, filename: "file.mp4", referrer: undefined, expected_size_bytes: 500_000, headers: { "User-Agent": browserAgent, "Accept-Language": "en-US,en;q=0.9" },
    } });
  });

  it("keeps observed cookie headers out of the generic replay headers", async () => {
    const { observe, intercept } = await setup();
    await observe(start);
    const publicHeaders = { Referer: page, Origin: "https://vidtube.example", "User-Agent": "Captured Browser/2.0", "Accept-Language": "en-US,en;q=0.9" };
    const requestHeaders = async (overrides: Parameters<typeof intercept>[0]) => {
      const response = await intercept(overrides);
      return response?.type === "prepare_http_handoff" ? response.request.headers : undefined;
    };
    expect(await requestHeaders({ finalUrl: start })).toEqual(publicHeaders);
    expect(await requestHeaders({ finalUrl: start, referrer: "" })).toEqual(publicHeaders);
    expect(await requestHeaders({ url: cdn, finalUrl: start })).not.toHaveProperty("Cookie");
  });

  it("uses a scoped referrer and browser agent for context menu downloads and refreshes", async () => {
    const { onMenu, onMessage, port, sessionGet, tab } = await setup();
    onMenu.addListener.mock.calls[0][0]({ menuItemId: "download", linkUrl: cdn, pageUrl: page }, tab);
    const originReferrer = "https://vidtube.example/";
    await vi.waitFor(() => expect(port.posted.at(-1)).toEqual({ type: "add_http_download", request: {
      url: cdn, browser: { finalUrl: cdn, cookies: [] }, filename: undefined, referrer: originReferrer, headers: { "User-Agent": browserAgent, "Accept-Language": "en-US,en;q=0.9" },
    } }));
    port.emitMessage({ type: "transfer_created", transfer_id: "http-id" });

    sessionGet.mockResolvedValueOnce({ "refresh:menu": { url: cdn, tabId: tab.id, origin: new URL(page).origin, expires: Date.now() + 60_000 } });
    const result = new Promise((resolve) => onMessage.addListener.mock.calls[0][0](
      { kind: "refresh", id: "menu", transferId: "tr-1" },
      { id: "ext-test-id", url: "chrome-extension://ext-test-id/popup.html" }, resolve,
    ));
    await vi.waitFor(() => expect(port.posted.at(-1)).toEqual({ type: "refresh_download_url", request: {
      transfer_id: "tr-1", new_url: cdn, referrer: originReferrer, headers: { "User-Agent": browserAgent, "Accept-Language": "en-US,en;q=0.9" },
    } }));
    port.emitMessage({ type: "ack", ok: true, message: null });
    expect(await result).toEqual({ ok: true });

    sessionGet.mockResolvedValueOnce({
      "refresh:priv": { url: cdn, tabId: tab.id, origin: new URL(page).origin, incognito: true, expires: Date.now() + 60_000 },
    });
    const mismatch = new Promise((resolve) => onMessage.addListener.mock.calls[0][0](
      { kind: "refresh", id: "priv", transferId: "tr-1" },
      { id: "ext-test-id", url: "chrome-extension://ext-test-id/popup.html" }, resolve,
    ));
    expect(await mismatch).toEqual({ ok: false, message: "This refresh link belongs to a different browsing context." });
  });
});

describe("frame-scoped media handoff", () => {
  it("discovers formats only when the pill opens and keeps explicit actions responsive", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => true | undefined>();
    const onHeaders = listener<(details: object) => void>();
    const onResponse = listener<(details: object) => void>();
    const port = makeFakePort();
    const probes = () => port.posted.filter((request) => request.type === "probe_media");
    const tabUpdated = listener<(id: number, change: object) => void>();
    let focusedIncognito = false;
    const query = vi.fn(async () => [{ incognito: focusedIncognito }]);
    const localGet = vi.fn(async (_key: string) => ({}));
    const localSet = vi.fn(async (_values: object) => {});
    const push = vi.fn(async (_id: number, _message: object, _options: object) => {});
    const page = "https://media.example/watch";
    const top = "https://container.example/feed";
    const url = "https://media.example/video.mp4";
    const tab = { id: 7, url: top, incognito: false } as chrome.tabs.Tab;
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id", getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
        getManifest: () => ({ background: { service_worker: "background.js" } }),
        onMessage, onConnect: listener(), onInstalled: listener(),
        connectNative: vi.fn(() => port),
      },
      downloads: { onCreated: listener() },
      contextMenus: { onClicked: listener() },
      alarms: { onAlarm: listener(), create: vi.fn() },
      tabs: { get: vi.fn(async () => tab), query, onUpdated: tabUpdated, onRemoved: listener(), sendMessage: push },
      webRequest: { onSendHeaders: onHeaders, onHeadersReceived: onResponse },
      storage: {
        onChanged: listener(),
        session: { get: vi.fn(async () => ({})), set: vi.fn(async () => {}) },
        local: { get: localGet, set: localSet },
      },
    };
    const { fetchManifest: loadManifest } = await import("../background");
    port.emitMessage({ type: "status", theme: "light", accent: "blue", batch: {
      aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 0, active_threads: 0,
      speed_limit_bps: null, transfers: [], timestamp: "2026-11-20T00:00:00Z",
    } });
    await Promise.resolve();

    const sender = { id: "ext-test-id", url: page, origin: new URL(page).origin, frameId: 3, tab };
    const receive = onMessage.addListener.mock.calls[0][0];
    const request = (msg: object, from: chrome.runtime.MessageSender = sender) => new Promise((resolve) => {
      if (receive(msg, from, resolve) !== true) resolve(undefined);
    });
    const privateSender = { ...sender, tab: { ...tab, incognito: true } };
    expect(await request({ kind: "pill-spot", spot: { x: 1, y: 0 } }, privateSender)).toBeUndefined();
    expect(await request({ kind: "pill-spot" }, privateSender)).toBeUndefined();
    expect(await request({ kind: "pill-open", url, requestId: 1 }, privateSender)).toBeUndefined();
    expect(await request({ kind: "pill-open", url, requestId: 1 }, { ...sender, origin: "null" })).toBeUndefined();
    expect(await request({ kind: "pill-open", url: "https://other.example/video", requestId: 1 })).toEqual({ ok: false });
    expect(localGet).not.toHaveBeenCalledWith(PILL_SPOTS_KEY);
    expect(localSet.mock.calls.every(([values]) => !Object.hasOwn(values, PILL_SPOTS_KEY))).toBe(true);

    const master = "https://media.example/hls/master.m3u8";
    const fetchManifest = vi.fn(async (_url: string, _options?: RequestInit) => new Response(
      "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720\n720.m3u8",
    ));
    vi.stubGlobal("fetch", fetchManifest);
    const detect = onResponse.addListener.mock.calls[0][0];
    const hlsResponse = {
      tabId: 7, frameId: 3, initiator: page, url: master, statusCode: 200, requestId: "hls",
      responseHeaders: [{ name: "Content-Type", value: "application/x-mpegurl" }],
    };
    detect({ ...hlsResponse, statusCode: 206 });
    detect({ ...hlsResponse, responseHeaders: [{ name: "Content-Range", value: "bytes 0-10/50" }] });
    await Promise.resolve();
    expect(await request({ kind: "stream" })).toMatchObject({ url: undefined });
    detect(hlsResponse);
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({ url: master }));
    expect(fetchManifest).not.toHaveBeenCalled();
    expect(probes()).toHaveLength(0);
    expect(await request({ kind: "pill-open", url: master })).toEqual({ ok: true });
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({
      url: master,
      formats: [{ id: "hls:https://media.example/hls/720.m3u8", label: "720p · HLS" }],
    }));
    expect(fetchManifest).toHaveBeenCalledWith(master, expect.objectContaining({
      credentials: "omit",
      redirect: "manual",
      referrerPolicy: "origin",
      referrer: "https://media.example/",
    }));
    fetchManifest.mockClear().mockResolvedValueOnce(new Response(null, {
      status: 302, headers: { Location: "http://127.0.0.1/master.m3u8" },
    }));
    expect(await loadManifest(master, new AbortController().signal, page)).toBeUndefined();
    expect(fetchManifest).toHaveBeenCalledTimes(1);
    const publicTarget = "http://cdn.media.example/redirected.m3u8";
    fetchManifest.mockClear().mockResolvedValueOnce(new Response(null, {
      status: 302, headers: { Location: publicTarget },
    }));
    expect(await loadManifest(master, new AbortController().signal, page))
      .toMatchObject({ finalUrl: publicTarget });
    expect(fetchManifest).toHaveBeenNthCalledWith(2, publicTarget, expect.objectContaining({
      redirect: "manual", referrerPolicy: "no-referrer",
    }));
    expect(fetchManifest.mock.calls[1][1]).not.toHaveProperty("referrer");
    fetchManifest.mockClear().mockImplementation(async () => new Response(null, {
      status: 302, headers: { Location: "/next.m3u8" },
    }));
    expect(await loadManifest(master, new AbortController().signal, page)).toBeUndefined();
    expect(fetchManifest).toHaveBeenCalledTimes(6);
    expect(await request({ kind: "stream" }, privateSender)).toMatchObject({ url: undefined });
    expect(probes()).toHaveLength(0);

    expect(await request({ kind: "pill-open", url, requestId: 1 })).toEqual({ ok: true, probing: true });
    expect(await request({ kind: "pill-open", url, requestId: 2 })).toEqual({ ok: true, probing: true });
    expect(probes()).toHaveLength(1);
    expect(probes()).toEqual([{
      type: "probe_media",
      url,
      playlist: false,
      headers: expect.objectContaining({
        Referer: page,
        Origin: "https://media.example",
        "Accept-Language": "en-US,en;q=0.9",
      }),
    }]);
    const playlist = request({ kind: "media", action: "playlist", url: page });
    await Promise.resolve();
    expect(port.posted.at(-1)).toEqual({
      type: "open_desktop_window",
      open_picker_url: page,
      headers: expect.objectContaining({
        Referer: page,
        Origin: "https://media.example",
        "Accept-Language": "en-US,en;q=0.9",
      }),
    });
    port.emitMessage({ type: "ack", ok: true, message: null });
    expect(await playlist).toMatchObject({ ok: true });
    port.emitMessage({ type: "media_probed", probe: {
      title: "Video", source_url: url, extractor: "generic", duration_seconds: 10, thumbnail_url: null,
      is_playlist: false, playlist_count: null, subtitles: [],
      formats: [{ format_id: "137", label: "1080p · MP4", container: "mp4", video_codec: "avc1", audio_codec: "aac",
        height: 1080, fps: 60, filesize_bytes: 1_000_000, is_audio_only: false, has_audio: true, has_video: true }],
    } });
    await vi.waitFor(() => expect(push).toHaveBeenCalledWith(7, expect.objectContaining({
      kind: "pill-formats",
      requestId: 2,
      formats: [
        expect.objectContaining({ id: `direct:${url}` }),
        expect.objectContaining({ id: "format:137" }),
      ],
    }), { frameId: 3 }));

    onHeaders.addListener.mock.calls[0][0]({
      tabId: 7, frameId: 3, initiator: page, url, requestId: "get",
      requestHeaders: [{ name: "Referer", value: page }, { name: "Cookie", value: "secret" }, { name: "Accept-Language", value: "en" }],
    });
    await Promise.resolve();
    await Promise.resolve();
    const action = request({ kind: "media", action: "format:137", url });
    await Promise.resolve();
    expect(port.posted.at(-1)).toEqual({
      type: "add_media_download",
      request: {
        url, format_id: "137", lossless_remux: true, normalize_audio: false,
        audio_only_preset: undefined, embed_subtitles_langs: [],
        headers: expect.objectContaining({
          Referer: page,
          Origin: "https://media.example",
          "Accept-Language": "en",
        }),
      },
    });
    port.emitMessage({ type: "ack", ok: true, message: null });
    expect(await action).toMatchObject({ ok: true });
    expect(probes()).toHaveLength(1);
    expect(await request({ kind: "pill-open", url: page, requestId: 3 })).toEqual({ ok: true, probing: true });
    tabUpdated.addListener.mock.calls[0][0](7, { status: "loading" });
    expect(port.posted.at(-1)).toMatchObject({ type: "cancel_native_request" });
    expect(await request({ kind: "stream" })).toMatchObject({ url: undefined });

    focusedIncognito = true;
    const popupSender = { id: "ext-test-id", url: "chrome-extension://ext-test-id/popup.html" };
    expect(await request({ kind: "save-settings", settings: { enabled: false } }, popupSender)).toEqual({
      ok: false, message: "Settings cannot be changed from an incognito window.",
    });
    expect(query).toHaveBeenCalledWith({ active: true, currentWindow: true });
    expect(localSet.mock.calls.every(([values]) => !Object.hasOwn(values, SETTINGS_KEY))).toBe(true);

    // F-03: cross-origin known video page is allowed for pillOpen, private mediaAction probe is blocked, and oversized URLs are rejected.
    const youtube = "https://youtu.be/dQw4w9WgXcQ";
    expect(await request({ kind: "pill-open", url: youtube, requestId: 4 })).toEqual({ ok: true, probing: true });
    const youtubeProbe = probes().at(-1)!;
    expect(youtubeProbe).toMatchObject({ type: "probe_media", url: youtube });
    expect(youtubeProbe.type === "probe_media" && youtubeProbe.headers).not.toHaveProperty("User-Agent");
    const youtubeAction = request({ kind: "media", action: "format:137", url: youtube });
    await vi.waitFor(() => expect(port.posted.at(-1)).toMatchObject({ type: "add_media_download", request: { url: youtube } }));
    const youtubeDownload = port.posted.at(-1);
    expect(youtubeDownload?.type === "add_media_download" && youtubeDownload.request.headers).not.toHaveProperty("User-Agent");
    port.emitMessage({ type: "ack", ok: true, message: null });
    expect(await youtubeAction).toMatchObject({ ok: true });
    expect(await request({ kind: "media", action: "1080p", url }, privateSender)).toEqual({
      ok: false, message: "Automatic format probing is disabled in private windows.",
    });
    expect(await request({ kind: "media", action: "1080p", url: "https://media.example/" + "a".repeat(8200) })).toEqual({
      ok: false, message: "Media URL is too long.",
    });

  });

  it("waits for native readiness, probes the watch video and hands off its full playlist", async () => {
    vi.resetModules();
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => true | undefined>();
    const port = makeFakePort();
    const connectNative = vi.fn(() => port);
    const push = vi.fn(async (_id: number, _message: object, _options: object) => {});
    const url = "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PL_fixture&index=2";
    const tab = { id: 12, url, incognito: false } as chrome.tabs.Tab;
    vi.stubGlobal("chrome", {
      runtime: {
        id: "ext-test-id", getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
        getManifest: () => ({ background: { service_worker: "background.js" } }),
        onMessage, onConnect: listener(), onInstalled: listener(), connectNative,
      },
      downloads: { onCreated: listener() },
      contextMenus: { onClicked: listener() },
      alarms: { onAlarm: listener(), create: vi.fn() },
      tabs: { get: vi.fn(async () => tab), onUpdated: listener(), onRemoved: listener(), sendMessage: push },
      webRequest: { onSendHeaders: listener(), onHeadersReceived: listener() },
      storage: {
        onChanged: listener(),
        session: { get: async () => ({}), set: async () => {} },
        local: { get: async () => ({}), set: async () => {} },
      },
    });
    await import("../background");
    const receive = onMessage.addListener.mock.calls[0][0];
    const request = (message: object) => new Promise((resolve) => {
      const sender = { id: "ext-test-id", url, origin: new URL(url).origin, frameId: 0, documentId: "watch-document", tab };
      if (receive(message, sender, resolve) !== true) resolve(undefined);
    });
    let answered = false;
    const opened = request({ kind: "pill-open", url, isPlaylist: true, requestId: 1 }).then((result) => {
      answered = true;
      return result;
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(port.posted).toEqual([{ type: "get_status" }]);
    expect(connectNative).toHaveBeenCalledTimes(1);
    expect(answered).toBe(false);
    port.emitMessage({ type: "status", theme: "dark", accent: "blue", batch: {
      aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 0, active_threads: 0,
      speed_limit_bps: null, transfers: [], timestamp: "2026-11-20T00:00:00Z",
    } });
    expect(await opened).toEqual({ ok: true, probing: true });
    expect(port.posted.filter((request) => request.type === "probe_media")).toEqual([expect.objectContaining({ type: "probe_media", url, playlist: false })]);
    port.emitMessage({ type: "media_probed", probe: {
      source_url: url, title: "Video in playlist", extractor: "youtube",
      is_playlist: false, playlist_count: null, duration_seconds: 20, thumbnail_url: null, subtitles: [],
      formats: [{
        format_id: "18", label: "360p · MP4 · ~5.0 MiB", container: "mp4", video_codec: "avc1",
        audio_codec: "aac", height: 360, fps: 30, filesize_bytes: 5 * 1024 * 1024,
        is_audio_only: false, has_audio: true, has_video: true,
      }],
    } });
    await vi.waitFor(() => expect(push).toHaveBeenCalledWith(12, {
      kind: "pill-formats", url, requestId: 1, isPlaylist: true,
      formats: [{ id: "format:18", label: "360p · MP4", sub: "5.0 MB" }],
    }, { frameId: 0, documentId: "watch-document" }));
    for (const source of [url, "https://youtu.be/jNQXAC9IVRw?list=PL_fixture&si=ignored"]) {
      const previous = port.posted.length;
      const handoff = request({ kind: "media", action: "playlist", url: source });
      await vi.waitFor(() => expect(port.posted[previous]).toMatchObject({
        type: "open_desktop_window", open_picker_url: "https://www.youtube.com/playlist?list=PL_fixture",
      }));
      port.emitMessage({ type: "ack", ok: true, message: null });
      expect(await handoff).toEqual({ ok: true });
    }
    port.emitDisconnect();
  });

  it("auto-connects NativeClient.send() when service worker wakes disconnected", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const ports: Array<ReturnType<typeof makeFakePort>> = [];
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        lastError: undefined,
        connectNative: vi.fn(() => {
          const port = makeFakePort();
          ports.push(port);
          return port;
        }),
      },
    };
    const { NativeClient } = await import("./native");
    const client = new NativeClient(() => {});
    const sendPromise = client.send({ type: "open_desktop_window" });
    expect(ports).toHaveLength(1);
    expect(ports[0].posted[0]).toEqual({ type: "get_status" });

    ports[0].emitMessage({
      type: "status",
      theme: "dark",
      accent: "blue",
      batch: {
        aggregate_down_bps: 0,
        aggregate_up_bps: 0,
        active_count: 0,
        active_threads: 0,
        speed_limit_bps: null,
        transfers: [],
        timestamp: "2026-11-26T00:00:00Z",
      },
    });
    await vi.waitFor(() => expect(ports[0].posted[1]).toEqual({ type: "open_desktop_window" }));
    ports[0].emitMessage({ type: "ack", ok: true, message: null });
    expect(await sendPromise).toEqual({ type: "ack", ok: true, message: null });
  });

  it("sniffs 206 Partial Content direct MP4 via Content-Range (>= 300KB) and downloads cross-origin video with cookies and origin-scoped Referer", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Fixture Browser/1.0");
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => true | undefined>();
    const onResponse = listener<(details: object) => void>();
    const port = makeFakePort();
    const push = vi.fn(async (_id: number, _message: object, _options: object) => {});
    const page = "https://vidtube.example/watch/123";
    const cdnVideo = "https://cdn-video.xyz/streams/movie.mp4?token=abc";
    const smallVideo = "https://cdn-video.xyz/streams/preview.mp4";
    const wildcardRangeVideo = "https://cdn-video.xyz/streams/live.mp4";
    const tab = { id: 12, url: page, incognito: false, cookieStoreId: "fixture-store" } as chrome.tabs.Tab & { cookieStoreId: string };
    const getAllCookies = vi.fn(async ({ url }: { url: string }) =>
      url.startsWith("https://cdn-video.xyz/")
        ? [
            { storeId: tab.cookieStoreId, name: "cdn_sid", value: "xyz789", sameSite: "no_restriction", secure: true },
            { storeId: tab.cookieStoreId, name: "strict_sid", value: "withheld", sameSite: "strict", secure: true },
          ]
        : [],
    );
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id",
        getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
        getManifest: () => ({ background: { service_worker: "background.js" } }),
        onMessage,
        onConnect: listener(),
        onInstalled: listener(),
        connectNative: vi.fn(() => port),
      },
      downloads: { onCreated: listener() },
      cookies: { getAll: getAllCookies },
      permissions: { contains: vi.fn(async () => true) },
      contextMenus: { onClicked: listener() },
      alarms: { onAlarm: listener(), create: vi.fn() },
      tabs: { get: vi.fn(async () => tab), query: vi.fn(async () => [tab]), onUpdated: listener(), onRemoved: listener(), sendMessage: push },
      webRequest: { onSendHeaders: listener(), onHeadersReceived: onResponse },
      storage: {
        onChanged: listener(),
        local: { get: vi.fn(async () => ({ [SETTINGS_KEY]: { shareCookies: true } })), set: vi.fn(async () => {}) },
        session: { get: vi.fn(async () => ({})), set: vi.fn(async () => {}) },
      },
    };
    await import("../background");
    port.emitMessage({
      type: "status", theme: "dark", accent: "blue",
      batch: { aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 0, active_threads: 0, speed_limit_bps: null, transfers: [], timestamp: "2026-11-26T00:00:00Z" },
    });
    await Promise.resolve();

    const sender = { id: "ext-test-id", url: page, origin: new URL(page).origin, frameId: 0, tab };
    const receive = onMessage.addListener.mock.calls[0][0];
    const request = (msg: object, from: chrome.runtime.MessageSender = sender) => new Promise((resolve) => {
      if (receive(msg, from, resolve) !== true) resolve(undefined);
    });

    const detect = onResponse.addListener.mock.calls[0][0];
    // 206 Partial Content < 300KB is rejected
    detect({
      tabId: 12, frameId: 0, initiator: page, url: smallVideo, statusCode: 206, requestId: "small-206",
      responseHeaders: [
        { name: "Content-Type", value: "video/mp4" },
        { name: "Content-Range", value: "bytes 0-65535/250000" },
      ],
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(await request({ kind: "stream" })).toMatchObject({ url: undefined });

    // 206 with Content-Range /* keeps total size unknown instead of reporting chunk length as file size.
    detect({
      tabId: 12, frameId: 0, initiator: page, url: wildcardRangeVideo, statusCode: 206, requestId: "wild-206",
      responseHeaders: [
        { name: "Content-Type", value: "video/mp4" },
        { name: "Content-Length", value: "500000" },
        { name: "Content-Range", value: "bytes 0-499999/*" },
      ],
    });
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({
      url: wildcardRangeVideo,
      formats: [{ id: `direct:${wildcardRangeVideo}`, label: "Download Video", sub: "MP4" }],
    }));

    // 206 Partial Content >= 300KB is accepted and exposes direct Download Video choice
    detect({
      tabId: 12, frameId: 0, initiator: page, url: cdnVideo, statusCode: 206, requestId: "big-206",
      responseHeaders: [
        { name: "Content-Type", value: "video/mp4" },
        { name: "Content-Range", value: "bytes 0-65535/1500000000" },
      ],
    });
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({
      url: cdnVideo,
      formats: [{ id: `direct:${cdnVideo}`, label: "Download Video", sub: "MP4 · 1.4 GB" }],
    }));

    // Clicking direct: on cross-origin <video src> sends add_http_download with origin-only Referer, Origin, UA, Accept-Language, expected_size_bytes, and cross-site Cookie (filtering out SameSite=Strict).
    const downloadPromise = request({ kind: "media", action: `direct:${cdnVideo}`, url: cdnVideo, embedded: true });
    await vi.waitFor(() => expect(port.posted.at(-1)).toEqual({
      type: "add_http_download",
      request: {
        url: cdnVideo,
        filename: "movie.mp4",
        referrer: "https://vidtube.example/",
        expected_size_bytes: 1_500_000_000,
        headers: {
          Referer: "https://vidtube.example/",
          Origin: "https://vidtube.example",
          "User-Agent": "Fixture Browser/1.0",
          "Accept-Language": "en-US,en;q=0.9",
          Cookie: "cdn_sid=xyz789",
        },
      },
    }));
    port.emitMessage({ type: "transfer_created", transfer_id: "vid-1" });
    expect(await downloadPromise).toEqual({ ok: true });
  });

  it("supports expanded extensions, new downloadable MIMEs, and script endpoint MIME fallback", () => {
    const ctx = { connected: true, altHeld: false, tabUrl: "https://files.example/page" };
    for (const ext of ["epub", "docx", "xlsx", "pptx", "jar", "whl", "gguf", "safetensors", "meta4", "m3u8"]) {
      expect(defaults.extensions).toContain(ext);
      expect(shouldIntercept({
        url: `https://files.example/item.${ext}`, filename: `item.${ext}`, fileSize: 1024,
      }, defaults, ctx)).toBe(true);
    }
    for (const mime of [
      "application/force-download",
      "application/x-download",
      "application/epub+zip",
      "application/java-archive",
      "application/msword",
      "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
      "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
      "application/vnd.openxmlformats-officedocument.presentationml.presentation",
      "application/x-rar",
      "application/x-ms-installer",
      "application/metalink4+xml",
    ]) {
      expect(shouldIntercept({
        url: "https://files.example/download.php?id=1", filename: "", fileSize: 1024, mime,
      }, defaults, ctx)).toBe(true);
    }
    expect(shouldIntercept({
      url: "https://files.example/download.php?id=1", filename: "download.php", fileSize: 1024, mime: "application/zip",
    }, defaults, ctx)).toBe(true);
    expect(shouldIntercept({
      url: "https://files.example/download.php?id=1", filename: "", fileSize: 1024, mime: "text/html",
    }, defaults, ctx)).toBe(false);
    expect(shouldIntercept({
      url: "https://files.example/readme.txt", filename: "readme.txt", fileSize: 1024, mime: "application/octet-stream",
    }, defaults, ctx)).toBe(false);
  });

  it("forwards same-site subdomain cookies on file-host redirects, keeps streams on hash changes, and accepts 206 wildcard ranges", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Fixture Browser/1.0");
    const onDeterminingFilename = listener<(item: object, suggest: () => void) => boolean | undefined>();
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => true | undefined>();
    const onResponse = listener<(details: object) => void>();
    const tabUpdated = listener<(id: number, change: object, tab?: object) => void>();
    const port = makeFakePort();
    const cancel = vi.fn(async (_id: number) => {});
    const erase = vi.fn(async (_query: object) => []);
    const page = "https://filehost.example/files/123";
    const tab = { id: 21, url: page, incognito: false, cookieStoreId: "fixture-store" } as chrome.tabs.Tab & { cookieStoreId: string };
    const getAllCookies = vi.fn(async ({ url }: { url: string }) =>
      url.includes("filehost.example") ? [
        { storeId: tab.cookieStoreId, name: "sid", value: "subtok", sameSite: "lax", secure: true },
        { storeId: tab.cookieStoreId, name: "strict", value: "withheld", sameSite: "strict", secure: true },
      ] : [],
    );
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id",
        getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
        getManifest: () => ({ background: { service_worker: "background.js" } }),
        onMessage,
        onConnect: listener(),
        onInstalled: listener(),
        connectNative: vi.fn(() => port),
      },
      downloads: { onDeterminingFilename, onCreated: listener(), cancel, erase, search: vi.fn(async () => []) },
      cookies: { getAll: getAllCookies },
      permissions: { contains: vi.fn(async () => true) },
      contextMenus: { onClicked: listener() },
      alarms: { onAlarm: listener(), create: vi.fn() },
      tabs: { get: vi.fn(async () => tab), query: vi.fn(async () => [tab]), onUpdated: tabUpdated, onRemoved: listener(), sendMessage: vi.fn(async () => {}) },
      webRequest: { onSendHeaders: listener(), onHeadersReceived: onResponse },
      storage: {
        onChanged: listener(),
        local: { get: vi.fn(async () => ({ [SETTINGS_KEY]: { shareCookies: true } })), set: vi.fn(async () => {}), remove: vi.fn(async () => {}) },
        session: { get: vi.fn(async () => ({})), set: vi.fn(async () => {}), remove: vi.fn(async () => {}) },
      },
    };
    await import("../background");
    port.emitMessage({
      type: "status", theme: "dark", accent: "blue",
      batch: { aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 0, active_threads: 0, speed_limit_bps: null, transfers: [], timestamp: "2026-11-26T00:00:00Z" },
    });
    await Promise.resolve();

    // Same-site subdomain redirect forwards cookies.
    const suggestSub = vi.fn();
    onDeterminingFilename.addListener.mock.calls[0][0]({
      id: 201,
      url: "https://filehost.example/dl/123",
      finalUrl: "https://fs21.filehost.example/archive.zip",
      filename: "archive.zip",
      mime: "application/zip",
      fileSize: 2_000_000,
      referrer: page,
      incognito: false, cookieStoreId: tab.cookieStoreId,
    }, suggestSub);
    await vi.waitFor(() => expect(port.posted.at(-1)).toMatchObject({
      type: "prepare_http_handoff",
      request: {
        url: "https://filehost.example/dl/123",
        browser: { finalUrl: "https://fs21.filehost.example/archive.zip", cookies: expect.arrayContaining([
          { url: "https://fs21.filehost.example/archive.zip", value: "sid=subtok" },
        ]) },
      },
    }));
    port.emitMessage({ type: "ack", ok: false, message: null });
    await vi.waitFor(() => expect(port.posted.at(-1)?.type).toBe("cancel_http_handoff"));
    port.emitMessage({ type: "ack", ok: true, message: null });
    await vi.waitFor(() => expect(suggestSub).toHaveBeenCalledOnce());

    // Same-site subdomain HTTPS -> HTTP downgrade blocks cookies.
    const suggestDowngrade = vi.fn();
    onDeterminingFilename.addListener.mock.calls[0][0]({
      id: 202,
      url: "https://filehost.example/dl/123",
      finalUrl: "http://fs21.filehost.example/archive.zip",
      filename: "archive.zip",
      mime: "application/zip",
      fileSize: 2_000_000,
      referrer: page,
      incognito: false, cookieStoreId: tab.cookieStoreId,
    }, suggestDowngrade);
    await vi.waitFor(() => expect(port.posted.at(-1)).toMatchObject({
      type: "prepare_http_handoff",
      request: { url: "https://filehost.example/dl/123", browser: { finalUrl: "http://fs21.filehost.example/archive.zip" } },
    }));
    const downgradeReq = port.posted.at(-1);
    expect(downgradeReq?.type === "prepare_http_handoff" ? downgradeReq.request.headers : {}).not.toHaveProperty("Cookie");
    port.emitMessage({ type: "ack", ok: false, message: null });
    await vi.waitFor(() => expect(port.posted.at(-1)?.type).toBe("cancel_http_handoff"));
    port.emitMessage({ type: "ack", ok: true, message: null });
    await vi.waitFor(() => expect(suggestDowngrade).toHaveBeenCalledOnce());

    // 206 video/mp4 with Content-Range /* and missing Content-Length is accepted; video/mp2t is rejected.
    const sender = { id: "ext-test-id", url: page, origin: new URL(page).origin, frameId: 0, tab };
    const receive = onMessage.addListener.mock.calls[0][0];
    const request = (msg: object) => new Promise((resolve) => {
      if (receive(msg, sender, resolve) !== true) resolve(undefined);
    });
    const detect = onResponse.addListener.mock.calls[0][0];
    detect({
      tabId: 21, frameId: 0, initiator: page, url: "https://cdn.filehost.example/seg.ts", statusCode: 206, requestId: "ts-206",
      responseHeaders: [
        { name: "Content-Type", value: "video/mp2t" },
        { name: "Content-Range", value: "bytes 0-65535/*" },
      ],
    });
    await Promise.resolve();
    expect(await request({ kind: "stream" })).toMatchObject({ url: undefined });

    const noLenVideo = "https://cdn.filehost.example/stream.mp4";
    detect({
      tabId: 21, frameId: 0, initiator: page, url: noLenVideo, statusCode: 206, requestId: "nolen-206",
      responseHeaders: [
        { name: "Content-Type", value: "video/mp4" },
        { name: "Content-Range", value: "bytes 0-65535/*" },
      ],
    });
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({ url: noLenVideo }));

    // Hash-only tab update does NOT clear captured streams.
    tabUpdated.addListener.mock.calls[0][0](21, { url: page + "#section-2" }, tab);
    expect(await request({ kind: "stream" })).toMatchObject({ url: noLenVideo });

    // Real URL change clears captured streams.
    tabUpdated.addListener.mock.calls[0][0](21, { url: "https://filehost.example/files/456" }, tab);
    expect(await request({ kind: "stream" })).toMatchObject({ url: undefined });
  });

  it("collectLinks gathers img[src], [data-src], [data-href], and source[srcset]", async () => {
    vi.resetModules();
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => void>();
    const sendMessage = vi.fn(async (_message: object) => ({}));
    vi.stubGlobal("chrome", {
      runtime: { id: "ext-test-id", sendMessage, onMessage },
      storage: { local: { get: vi.fn(async () => ({})) }, onChanged: listener() },
    });
    vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener: vi.fn() }));
    vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} });
    vi.stubGlobal("MutationObserver", class { observe() {} });
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => { cb(0); return 1; });
    document.body.innerHTML = `
      <a href="https://media.example/a.zip">A</a>
      <img src="https://media.example/pic.png" data-src="/lazy.png" data-srcset="/w_800,q_auto/lazy.webp 800w">
      <div data-href="/extra.pdf"></div>
      <picture><source srcset="/v1.webp 1x, https://media.example/v2.webp 2x"></picture>
    `;
    await import("../content");
    const original = location.href;
    try {
      history.replaceState(null, "", "#chapter");
      window.dispatchEvent(new HashChangeEvent("hashchange"));
      expect(sendMessage).not.toHaveBeenCalledWith({ kind: "frame-reset" });
      history.replaceState(null, "", "?video=2#chapter");
      window.dispatchEvent(new Event("popstate"));
      expect(sendMessage).toHaveBeenCalledWith({ kind: "frame-reset" });
    } finally {
      history.replaceState(null, "", original);
    }
    let collected: unknown;
    onMessage.addListener.mock.calls[0][0]({ kind: "collect-links" }, { id: "ext-test-id" }, (val) => { collected = val; });
    expect(collected).toEqual([
      "https://media.example/a.zip",
      "https://media.example/pic.png",
      "https://media.example/lazy.png",
      "https://media.example/extra.pdf",
      "https://media.example/w_800,q_auto/lazy.webp",
      "https://media.example/v1.webp",
      "https://media.example/v2.webp",
    ]);
  });
});

describe("session-scoped site pause and video-only adaptive formats", () => {
  it("exposes Pause on this site (until browser closes) / Resume on this site in the popup and hides it in incognito", async () => {
    vi.resetModules();
    document.body.innerHTML = /<body>([\s\S]*)<\/body>/i.exec(popupHtml)![1];
    const onChangedListeners: Array<(changes: Record<string, { newValue?: unknown }>, area: string) => void> = [];
    const sent: unknown[] = [];
    let paused = false;
    vi.stubGlobal("chrome", {
      extension: { inIncognitoContext: false },
      runtime: {
        sendMessage: vi.fn(async (msg: BrowserMessage) => {
          sent.push(msg);
          if (msg.kind === "wake") return { ok: true, state: emptyState, pausedSites: [] };
          if (msg.kind === "toggle-pause-site") {
            paused = !paused;
            return {
              ok: true,
              paused,
              pausedSites: paused ? ["media.example"] : [],
              message: paused ? "Paused on this site until browser closes." : "Resumed on this site.",
            };
          }
          return { ok: true };
        }),
      },
      tabs: { query: vi.fn(async () => [{ id: 1, url: "https://media.example/watch?v=1", incognito: false }]) },
      storage: {
        onChanged: {
          addListener: vi.fn((fn: (changes: Record<string, { newValue?: unknown }>, area: string) => void) => {
            onChangedListeners.push(fn);
          }),
        },
        session: { get: vi.fn(async () => ({ [PAUSED_SITES_KEY]: [] })) },
        local: { get: vi.fn(async () => ({})) },
      },
    });
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() })),
    });

    await import("../popup/index");
    const pauseBtn = document.getElementById("pause-site") as HTMLButtonElement;
    await vi.waitFor(() => expect(pauseBtn.hidden).toBe(false));
    expect(pauseBtn.textContent).toBe("Pause on this site (until browser closes)");
    expect(pauseBtn.getAttribute("aria-pressed")).toBe("false");

    pauseBtn.click();
    await vi.waitFor(() => expect(pauseBtn.textContent).toBe("Resume on this site"));
    expect(pauseBtn.getAttribute("aria-pressed")).toBe("true");
    expect(sent).toContainEqual({ kind: "toggle-pause-site" });

    pauseBtn.click();
    await vi.waitFor(() => expect(pauseBtn.textContent).toBe("Pause on this site (until browser closes)"));
    expect(pauseBtn.getAttribute("aria-pressed")).toBe("false");

    // Storage session push from another tab updates the button immediately.
    onChangedListeners[0]({ [PAUSED_SITES_KEY]: { newValue: ["media.example"] } }, "session");
    expect(pauseBtn.textContent).toBe("Resume on this site");
    expect(pauseBtn.getAttribute("aria-pressed")).toBe("true");

    // Private window hides the pause toggle.
    vi.resetModules();
    document.body.innerHTML = /<body>([\s\S]*)<\/body>/i.exec(popupHtml)![1];
    vi.stubGlobal("chrome", {
      extension: { inIncognitoContext: false },
      runtime: { sendMessage: vi.fn(async () => ({ ok: true })) },
      tabs: { query: vi.fn(async () => [{ id: 2, url: "https://media.example/watch?v=1", incognito: true }]) },
      storage: {
        onChanged: { addListener: vi.fn() },
        session: { get: vi.fn(async () => ({})) },
        local: { get: vi.fn(async () => ({})) },
      },
    });
    await import("../popup/index");
    await Promise.resolve();
    expect(document.getElementById("pause-site")?.hidden).toBe(true);
  });

  it("pauses downloads, magnets, and pill probing in storage.session independently of permanent exclusions and enforces private isolation", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => true | undefined>();
    const onDeterminingFilename = listener<(item: object, suggest: () => void) => boolean | undefined>();
    const port = makeFakePort();
    const push = vi.fn(async () => {});
    const page = "https://vidtube.example/watch?v=1";
    const tab = { id: 31, url: page, incognito: false };
    const privateTab = { id: 32, url: page, incognito: true };
    const sessionValues: Record<string, unknown> = {};
    const localValues: Record<string, unknown> = { [SETTINGS_KEY]: { excludedSites: ["permanent.example"] } };

    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id",
        getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
        getManifest: () => ({ background: { service_worker: "background.js" } }),
        onMessage,
        onConnect: listener(),
        onInstalled: listener(),
        connectNative: vi.fn(() => port),
      },
      downloads: { onDeterminingFilename, onCreated: listener(), cancel: vi.fn(async () => {}), erase: vi.fn(async () => []), search: vi.fn(async () => []) },
      cookies: { getAll: vi.fn(async () => []) },
      permissions: { contains: vi.fn(async () => false) },
      contextMenus: { onClicked: listener() },
      alarms: { onAlarm: listener(), create: vi.fn() },
      tabs: { get: vi.fn(async () => tab), query: vi.fn(async () => [tab]), onUpdated: listener(), onRemoved: listener(), sendMessage: push },
      webRequest: { onSendHeaders: listener(), onHeadersReceived: listener() },
      storage: {
        onChanged: listener(),
        local: {
          get: vi.fn(async (key: string | null) => key === null ? { ...localValues } : { [key]: localValues[key] }),
          set: vi.fn(async (entries: Record<string, unknown>) => { Object.assign(localValues, entries); }),
          remove: vi.fn(async () => {}),
        },
        session: {
          get: vi.fn(async (key: string | null) => key === null ? { ...sessionValues } : { [key]: sessionValues[key] }),
          set: vi.fn(async (entries: Record<string, unknown>) => { Object.assign(sessionValues, entries); }),
          remove: vi.fn(async (key: string) => { delete sessionValues[key]; }),
        },
      },
    };

    await import("../background");
    port.emitMessage(fixtureStatus);
    await Promise.resolve();

    const receive = onMessage.addListener.mock.calls[0][0];
    const popupSender = { id: "ext-test-id", url: "chrome-extension://ext-test-id/popup.html" } as chrome.runtime.MessageSender;
    const pageSender = { id: "ext-test-id", url: page, origin: new URL(page).origin, frameId: 0, tab } as chrome.runtime.MessageSender;
    const privatePageSender = { id: "ext-test-id", url: page, origin: new URL(page).origin, frameId: 0, tab: privateTab } as chrome.runtime.MessageSender;
    const request = (msg: object, sender: chrome.runtime.MessageSender) => new Promise<unknown>((resolve) => {
      if (receive(msg, sender, resolve) !== true) resolve(undefined);
    });

    // Private frame cannot mutate session paused sites.
    expect(await request({ kind: "media", action: "pause-site", url: page }, privatePageSender)).toEqual({ ok: false });
    expect(sessionValues[PAUSED_SITES_KEY]).toBeUndefined();

    // Pause current site from popup -> stored in storage.session, permanent excludedSites untouched.
    const pausedRes = await request({ kind: "toggle-pause-site" }, popupSender);
    expect(pausedRes).toMatchObject({ ok: true, paused: true, pausedSites: ["vidtube.example"] });
    expect(sessionValues[PAUSED_SITES_KEY]).toEqual(["vidtube.example"]);
    expect((localValues[SETTINGS_KEY] as { excludedSites: string[] }).excludedSites).toEqual(["permanent.example"]);
    await vi.waitFor(() => expect(push).toHaveBeenCalledWith(31, { kind: "paused-sites-changed", pausedSites: ["vidtube.example"] }));

    // Magnet click and pill-open on paused site are suppressed.
    expect(await request({ kind: "magnet-click", url: magnetLink }, pageSender)).toEqual({ handled: false, reason: "excluded" });
    expect(await request({ kind: "pill-open", url: page, requestId: 1 }, pageSender)).toEqual({ ok: false });

    // Automatic download on subdomain of paused site is suppressed and releases filename immediately.
    const suggestPaused = vi.fn();
    const postsBefore = port.posted.length;
    onDeterminingFilename.addListener.mock.calls[0][0]({
      id: 301, url: "https://dl.vidtube.example/archive.zip", filename: "archive.zip",
      fileSize: 500_000, referrer: page, incognito: false,
    }, suggestPaused);
    await vi.waitFor(() => expect(suggestPaused).toHaveBeenCalledOnce());
    expect(port.posted).toHaveLength(postsBefore);

    // Resume on this site clears session pause and restores magnet + download interception.
    const resumedRes = await request({ kind: "toggle-pause-site" }, popupSender);
    expect(resumedRes).toMatchObject({ ok: true, paused: false, pausedSites: [] });
    expect(sessionValues[PAUSED_SITES_KEY]).toEqual([]);

    const magnetPromise = request({ kind: "magnet-click", url: magnetLink }, pageSender);
    await vi.waitFor(() => expect(port.posted.at(-1)).toEqual({ type: "open_desktop_window", open_picker_url: magnetLink }));
    port.emitMessage(fixtureAck);
    expect(await magnetPromise).toEqual({ handled: true });

    // Probing adaptive video + separate audio emits both combined +bestaudio and Video only (no audio) entries,
    // and clicking the video-only format hands off the raw format_id without +bestaudio.
    expect(await request({ kind: "pill-open", url: page, requestId: 9 }, pageSender)).toEqual({ ok: true, probing: true });
    port.emitMessage({
      type: "media_probed",
      probe: {
        title: "Adaptive", source_url: page, extractor: "generic", duration_seconds: 90, thumbnail_url: null,
        is_playlist: false, playlist_count: null, subtitles: [],
        formats: [
          { format_id: "313", label: "2160p60 · VP9 · WebM", container: "webm", video_codec: "vp9", audio_codec: null,
            height: 2160, fps: 60, filesize_bytes: 10_000_000, is_audio_only: false, has_video: true, has_audio: false },
          { format_id: "251", label: "Opus audio", container: "webm", video_codec: null, audio_codec: "opus",
            height: null, fps: null, filesize_bytes: 500_000, is_audio_only: true, has_video: false, has_audio: true },
        ],
      },
    });
    await vi.waitFor(() => expect(push).toHaveBeenCalledWith(31, expect.objectContaining({
      kind: "pill-formats",
      requestId: 9,
      formats: [
        expect.objectContaining({ id: "format:313+bestaudio", label: "2160p60 · VP9 · WebM" }),
        expect.objectContaining({ id: "format:313", label: "2160p60 · VP9 · WebM", group: "video-only" }),
      ],
    }), { frameId: 0 }));

    const videoOnlyDownload = request({ kind: "media", action: "format:313", url: page }, pageSender);
    await Promise.resolve();
    expect(port.posted.at(-1)).toMatchObject({
      type: "add_media_download",
      request: { url: page, format_id: "313", audio_only_preset: undefined, lossless_remux: true },
    });
    port.emitMessage({ type: "transfer_created", transfer_id: "vo-1" });
    expect(await videoOnlyDownload).toEqual({ ok: true });
  });

  it("hides the floating media pill in content.ts when paused-sites-changed pauses the site and restores it on resume", async () => {
    vi.resetModules();
    const onMessage = listener<(message: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => void>();
    (globalThis as Record<string, unknown>).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: vi.fn(() => ({ matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() })),
    });
    window.history.replaceState({}, "", "/watch?v=1");
    (globalThis as Record<string, unknown>).chrome = {
      runtime: {
        id: "ext-test-id",
        sendMessage: vi.fn(async (msg: { kind?: string }) => {
          if (msg.kind === "stream") return { url: "https://cdn.example/video.m3u8", pausedSites: [] };
          return { ok: true };
        }),
        onMessage,
      },
      storage: {
        local: { get: vi.fn(async () => ({})) },
        onChanged: { addListener: vi.fn() },
      },
    };
    const attachShadow = vi.spyOn(Element.prototype, "attachShadow");
    const video = document.createElement("video");
    Object.defineProperty(video, "getBoundingClientRect", {
      value: () => ({ left: 0, top: 0, right: 640, bottom: 360, width: 640, height: 360 }),
    });
    document.body.append(video);
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => { cb(0); return 1; });

    await import("../content");
    await vi.waitFor(() => expect(attachShadow).toHaveBeenCalledTimes(1));
    expect(document.documentElement.querySelectorAll("div").length).toBeGreaterThan(0);

    // Pause current site -> pill is removed immediately.
    const deliver = onMessage.addListener.mock.calls[0][0];
    deliver({ kind: "paused-sites-changed", pausedSites: ["media.example"] }, { id: "ext-test-id" }, vi.fn());
    expect(document.documentElement.querySelectorAll("div")).toHaveLength(0);

    // Resume current site -> pill reappears.
    deliver({ kind: "paused-sites-changed", pausedSites: [] }, { id: "ext-test-id" }, vi.fn());
    expect(attachShadow).toHaveBeenCalledTimes(2);
    delete (globalThis as Record<string, unknown>).ResizeObserver;
  });
});
