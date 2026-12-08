import type { NativeBridgeRequest, NativeBridgeResponse } from "@slipstream/ipc-types";
import { afterEach, expect, it, vi } from "vitest";
import { BROWSER_DEADLINE_MS, BrowserDownloadHandoffs, HANDOFF_ISSUE_KEY } from "./downloadHandoff";

const ack: NativeBridgeResponse = { type: "ack", ok: true, message: null };
const disconnected: NativeBridgeResponse = { type: "error", code: "pipe_unavailable", message: "Disconnected" };
const request = { url: "https://example.test/archive.zip", headers: {} };

function fixture() {
  const saved: Record<string, unknown> = {};
  const session = {
    get: async (key: string | null) => key === null ? { ...saved } : { [key]: saved[key] },
    set: async (entries: Record<string, unknown>) => { Object.assign(saved, entries); },
    remove: async (key: string) => { delete saved[key]; },
  };
  let state = "in_progress";
  const downloads = {
    search: vi.fn(async () => [{ id: 42, state, error: state === "interrupted" ? "USER_CANCELED" : undefined, canResume: false }]),
    cancel: vi.fn(async () => { state = "interrupted"; }),
    erase: vi.fn(async () => []),
    resume: vi.fn(async () => {}),
  };
  const send = vi.fn<(message: NativeBridgeRequest) => Promise<NativeBridgeResponse>>().mockResolvedValue(ack);
  const attention = vi.fn();
  const reopen = () => new BrowserDownloadHandoffs(
    session as unknown as chrome.storage.StorageArea, downloads as unknown as typeof chrome.downloads, send, attention,
  );
  const release = vi.fn();
  const deadline = () => Date.now() + BROWSER_DEADLINE_MS;
  const run = (handoffs = reopen()) => handoffs.run(42, deadline(), new AbortController().signal, async () => request, release);
  return { saved, downloads, send, attention, reopen, run, release };
}

afterEach(() => vi.useRealTimers());

it("recovers regular browser downloads after session storage is cleared", async () => {
  const { send, downloads, attention } = fixture();
  const storage = () => {
    const records: Record<string, unknown> = {};
    return {
      records,
      api: {
        get: async (key: string | null) => key === null ? { ...records } : { [key]: records[key] },
        set: async (entries: Record<string, unknown>) => { Object.assign(records, entries); },
        remove: async (key: string) => { delete records[key]; },
      } as unknown as chrome.storage.StorageArea,
    };
  };
  const durable = storage();
  const initial = storage();
  const reopen = (session: chrome.storage.StorageArea) => new BrowserDownloadHandoffs(
    session, downloads as unknown as typeof chrome.downloads, send, attention, durable.api,
  );
  send.mockImplementation(async (message) => message.type === "commit_http_handoff" ? disconnected : ack);
  await reopen(initial.api).run(42, Date.now() + BROWSER_DEADLINE_MS,
    new AbortController().signal, async () => request, () => {});
  expect(initial.records).toEqual({});
  expect(durable.records).toMatchObject({ "downloadHandoff:42": { phase: "committing" } });
  expect(JSON.stringify(durable.records)).not.toContain(request.url);

  send.mockImplementation(async (message) => message.type === "commit_http_handoff"
    ? { type: "transfer_created", transfer_id: message.handoff_id }
    : ack);
  await reopen(storage().api).reconcile();
  expect(downloads.cancel).toHaveBeenCalledTimes(1);
  expect(downloads.erase).toHaveBeenCalledWith({ id: 42 });
  expect(durable.records).toEqual({});
});

it("keeps the browser download when a reservation reply arrives beyond 3500 ms", async () => {
  vi.useFakeTimers();
  const { run, send, downloads, saved } = fixture();
  let respond!: (value: NativeBridgeResponse) => void;
  send.mockImplementationOnce(() => new Promise((resolve) => { respond = resolve; }));
  const running = run();
  await vi.advanceTimersByTimeAsync(BROWSER_DEADLINE_MS);
  respond(ack);
  await running;
  const [prepare, cancel] = send.mock.calls.map(([message]) => message);
  expect(prepare).toMatchObject({ type: "prepare_http_handoff", expires_at_ms: expect.any(Number) });
  expect(cancel).toMatchObject({ type: "cancel_http_handoff", handoff_id: "handoff_id" in prepare && prepare.handoff_id });
  expect(downloads.cancel).not.toHaveBeenCalled();
  expect(send).toHaveBeenCalledTimes(2);
  expect(saved).toEqual({});
});

it("abandons the reservation when browser cancellation fails", async () => {
  const { run, send, downloads, saved } = fixture();
  downloads.cancel.mockRejectedValueOnce(new Error("fixture cancellation failure"));
  await run();
  expect(send.mock.calls.map(([message]) => message.type)).toEqual(["prepare_http_handoff", "cancel_http_handoff"]);
  expect(downloads.erase).not.toHaveBeenCalled();
  expect(await downloads.search()).toMatchObject([{ state: "in_progress" }]);
  expect(saved).toEqual({});
});

it("keeps a download that finishes before the browser processes cancellation", async () => {
  const { run, send, downloads } = fixture();
  downloads.search.mockResolvedValueOnce([{ id: 42, state: "in_progress", error: undefined, canResume: false }])
    .mockResolvedValueOnce([{ id: 42, state: "complete", error: undefined, canResume: false }]);
  await run();
  expect(send.mock.calls.map(([message]) => message.type)).toEqual(["prepare_http_handoff", "cancel_http_handoff"]);
  expect(downloads.erase).not.toHaveBeenCalled();
});

it("retries a lost commit acknowledgment after worker and native host restart", async () => {
  const { run, reopen, send, downloads, saved } = fixture();
  const owned = new Set<string>();
  let connected = true;
  send.mockImplementation(async (message) => {
    if (message.type !== "commit_http_handoff") return ack;
    if (!connected) return disconnected;
    const duplicate = owned.has(message.handoff_id);
    owned.add(message.handoff_id);
    if (!duplicate) {
      connected = false;
      return disconnected;
    }
    return { type: "transfer_created", transfer_id: message.handoff_id };
  });
  await run();
  expect(owned.size).toBe(1);
  expect(downloads.erase).not.toHaveBeenCalled();
  expect(Object.values(saved)).toEqual([expect.objectContaining({ phase: "committing" })]);
  await reopen().reconcile();
  expect(downloads.erase).not.toHaveBeenCalled();
  connected = true;
  await reopen().reconcile();
  expect(downloads.cancel).toHaveBeenCalledTimes(1);
  expect(downloads.erase).toHaveBeenCalledWith({ id: 42 });
  const commits = send.mock.calls.flatMap(([message]) => message.type === "commit_http_handoff" ? [message.handoff_id] : []);
  expect(commits).toHaveLength(3);
  expect(new Set(commits)).toEqual(owned);
  expect(saved).toEqual({ [HANDOFF_ISSUE_KEY]: false });
});

it("reconciles browser cancellation after the worker stops before recording its outcome", async () => {
  const { run, reopen, send, downloads } = fixture();
  downloads.search.mockResolvedValueOnce([{ id: 42, state: "in_progress", error: undefined, canResume: false }])
    .mockRejectedValueOnce(new Error("fixture worker stopped"));
  await expect(run()).rejects.toThrow("fixture worker stopped");
  expect(send.mock.calls.map(([message]) => message.type)).toEqual(["prepare_http_handoff"]);
  send.mockImplementationOnce(async (message) => {
    if (message.type !== "commit_http_handoff") throw new Error("Expected commit");
    return { type: "transfer_created", transfer_id: message.handoff_id };
  });
  await reopen().reconcile();
  expect(downloads.cancel).toHaveBeenCalledTimes(1);
  expect(downloads.erase).toHaveBeenCalledWith({ id: 42 });
});

it.each(["created", "handoff_canceled", "handoff_unavailable"])(
  "keeps the browser entry until desktop confirmation resolves as %s", async (outcome) => {
    vi.useFakeTimers();
    const { run, reopen, send, downloads, saved, attention } = fixture();
    send.mockResolvedValueOnce(ack).mockResolvedValueOnce({
      type: "error", code: "handoff_pending", message: "Awaiting confirmation",
    });
    await run();
    expect(downloads.erase).not.toHaveBeenCalled();
    const journal = Object.values(saved)[0];
    expect(journal).toEqual(expect.objectContaining({ phase: "confirming" }));

    await vi.advanceTimersByTimeAsync(2 * 60_000);
    send.mockResolvedValueOnce({ type: "error", code: "handoff_pending", message: "Awaiting confirmation" });
    await reopen().reconcile();
    expect(Object.values(saved)[0]).toEqual(journal);
    expect(attention).toHaveBeenLastCalledWith(false);

    send.mockImplementationOnce(async (message) => {
      if (message.type !== "commit_http_handoff") throw new Error("Expected commit");
      return outcome === "created"
        ? { type: "transfer_created", transfer_id: message.handoff_id }
        : { type: "error", code: outcome, message: "Fixture confirmation result" };
    });
    await reopen().reconcile();
    if (outcome === "handoff_unavailable") {
      expect(downloads.erase).not.toHaveBeenCalled();
      expect(attention).toHaveBeenLastCalledWith(true);
    } else {
      expect(downloads.erase).toHaveBeenCalledWith({ id: 42 });
      expect(saved).toEqual({ [HANDOFF_ISSUE_KEY]: false });
    }
  },
);

it("surfaces a canceled browser download when the desktop definitively rejects it and it cannot resume", async () => {
  const { run, send, downloads, saved, attention } = fixture();
  send.mockResolvedValueOnce(ack).mockResolvedValueOnce({ type: "error", code: "handoff_unavailable", message: "Expired" });
  await run();
  expect(downloads.erase).not.toHaveBeenCalled();
  expect(saved[HANDOFF_ISSUE_KEY]).toBe(true);
  expect(attention).toHaveBeenLastCalledWith(true);
});
