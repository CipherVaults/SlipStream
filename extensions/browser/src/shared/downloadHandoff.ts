import type { AddHttpDownloadRequest, NativeBridgeRequest, NativeBridgeResponse } from "@slipstream/ipc-types";

export const BROWSER_DEADLINE_MS = 3500;
export const HANDOFF_ISSUE_KEY = "downloadHandoffNeedsAttention";
const RESERVATION_MS = 120_000;
const CONFIRMATION_MS = 15 * 60_000;
const PREFIX = "downloadHandoff:";

type Handoff = {
  downloadId: number;
  handoffId: string;
  expires: number;
  phase: "preparing" | "canceling" | "committing" | "confirming" | "recovery";
};

type Send = (
  request: NativeBridgeRequest,
  options?: { timeoutMs?: number; signal?: AbortSignal },
) => Promise<NativeBridgeResponse>;

export class BrowserDownloadHandoffs {
  private active = new Set<number>();
  private reconciliation?: Promise<void>;

  constructor(
    private readonly session: chrome.storage.StorageArea,
    private readonly downloads: typeof chrome.downloads,
    private readonly send: Send,
    private readonly attention: (value: boolean) => void,
    private readonly durable?: chrome.storage.StorageArea,
  ) {}

  async run(
    downloadId: number, deadline: number, signal: AbortSignal,
    buildRequest: () => Promise<AddHttpDownloadRequest | undefined>,
    releaseBrowser: () => void,
  ): Promise<void> {
    if (this.active.has(downloadId)) return;
    this.active.add(downloadId);
    const key = PREFIX + downloadId;
    try {
      if ((await this.session.get(key))[key]) return;
      const request = await buildRequest();
      if (!request || signal.aborted || Date.now() >= deadline) return;
      // Persist only the recovery ID, phase, and deadline for regular windows.
      const storage = request.browser?.private_window ? this.session : this.durable ?? this.session;
      if (storage !== this.session && (await storage.get(key))[key]) return;
      let entry: Handoff = {
        downloadId, handoffId: crypto.randomUUID(), expires: Date.now() + RESERVATION_MS, phase: "preparing",
      };
      await this.save(storage, entry);
      const response = await this.send({
        type: "prepare_http_handoff", handoff_id: entry.handoffId, expires_at_ms: entry.expires, request,
      }, { signal, timeoutMs: deadline - Date.now() });
      if (response.type !== "ack" || !response.ok || signal.aborted || Date.now() >= deadline) {
        releaseBrowser();
        await this.abandon(storage, entry);
        return;
      }
      const [current] = await this.downloads.search({ id: downloadId }).catch(() => []);
      if (current?.state !== "in_progress" || current.paused || signal.aborted || Date.now() >= deadline) {
        releaseBrowser();
        await this.abandon(storage, entry);
        return;
      }
      entry = { ...entry, phase: "canceling" };
      await this.save(storage, entry);
      if (signal.aborted || Date.now() >= deadline) {
        releaseBrowser();
        await this.abandon(storage, entry);
        return;
      }
      // Send cancellation before releasing the filename event. The browser can
      // finish while processing either request, so the reply alone is insufficient.
      try {
        const cancellation = this.downloads.cancel(downloadId);
        releaseBrowser();
        await cancellation;
      } catch {
        await this.abandon(storage, entry);
        return;
      }
      await this.reconcileEntry(storage, entry);
    } finally {
      this.active.delete(downloadId);
      releaseBrowser();
    }
  }

  reconcile(): Promise<void> {
    if (!this.reconciliation) {
      this.reconciliation = this.reconcileAll().finally(() => { this.reconciliation = undefined; });
    }
    return this.reconciliation;
  }

  private async reconcileAll(): Promise<void> {
    const stores = this.durable ? [this.session, this.durable] : [this.session];
    const flags = await Promise.all(stores.map(async (storage) => {
      const entries = Object.entries(await storage.get(null));
      await Promise.allSettled(entries.filter(([key]) => key.startsWith(PREFIX)).map(async ([key, value]) => {
        const entry = value as Handoff;
        if (key !== PREFIX + entry?.downloadId || this.active.has(entry.downloadId)) return;
        this.active.add(entry.downloadId);
        try {
          await this.reconcileEntry(storage, entry);
        } finally {
          this.active.delete(entry.downloadId);
        }
      }));
      return Object.entries(await storage.get(null)).some(([key, value]) => {
        if (!key.startsWith(PREFIX)) return false;
        const entry = value as Handoff;
        return entry.phase === "recovery"
          || (entry.phase === "committing" || entry.phase === "canceling" || entry.phase === "confirming")
            && Date.now() >= entry.expires;
      });
    }));
    const attention = flags.some(Boolean);
    await this.session.set({ [HANDOFF_ISSUE_KEY]: attention });
    this.attention(attention);
  }

  private async reconcileEntry(storage: chrome.storage.StorageArea, entry: Handoff): Promise<void> {
    if (entry.phase === "preparing") return this.abandon(storage, entry);
    if (entry.phase === "recovery") {
      const [item] = await this.downloads.search({ id: entry.downloadId });
      if (!item || item.state === "in_progress" || item.state === "complete") {
        await storage.remove(PREFIX + entry.downloadId);
      }
      return;
    }
    if (entry.phase === "canceling") {
      const [item] = await this.downloads.search({ id: entry.downloadId });
      if (item?.state !== "interrupted" || item.error !== "USER_CANCELED") {
        if (item?.state === "complete" || Date.now() >= entry.expires && item?.state === "in_progress") {
          await this.abandon(storage, entry);
        }
        // A missing entry after cancel is ambiguous. Do not start a duplicate.
        return;
      }
      entry = { ...entry, phase: "committing" };
      await this.save(storage, entry);
    }
    const response = await this.send({ type: "commit_http_handoff", handoff_id: entry.handoffId });
    const created = response.type === "transfer_created" && response.transfer_id === entry.handoffId;
    const code = response.type === "error" ? response.code : undefined;
    if (created || code === "handoff_canceled") {
      await this.downloads.erase?.({ id: entry.downloadId }).catch(() => {});
      await storage.remove(PREFIX + entry.downloadId);
    } else if (code === "handoff_pending" && entry.phase !== "confirming") {
      await this.save(storage, { ...entry, phase: "confirming", expires: Date.now() + CONFIRMATION_MS });
    } else if (code === "handoff_unavailable" || code === "handoff_failed") {
      // Ownership was definitively rejected. Resume when the browser supports
      // it and leave an actionable indicator if the original download cannot resume.
      const [item] = await this.downloads.search({ id: entry.downloadId });
      if (item?.canResume) {
        await this.downloads.resume(entry.downloadId).catch(() => {});
        const [current] = await this.downloads.search({ id: entry.downloadId });
        if (current?.state === "in_progress" || current?.state === "complete") {
          await storage.remove(PREFIX + entry.downloadId);
          return;
        }
      }
      await this.save(storage, { ...entry, phase: "recovery" });
      await this.session.set({ [HANDOFF_ISSUE_KEY]: true });
      this.attention(true);
    }
  }

  private save(storage: chrome.storage.StorageArea, entry: Handoff): Promise<void> {
    return storage.set({ [PREFIX + entry.downloadId]: entry });
  }

  private async abandon(storage: chrome.storage.StorageArea, entry: Handoff): Promise<void> {
    // Removing the record is safe: without an observed browser cancellation
    // the desktop reservation cannot start and it expires even if this fails.
    await storage.remove(PREFIX + entry.downloadId);
    await this.send({
      type: "cancel_http_handoff", handoff_id: entry.handoffId, expires_at_ms: entry.expires,
    }, { timeoutMs: 2000 });
  }
}
