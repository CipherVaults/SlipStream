// @vitest-environment jsdom
// @vitest-environment-options { "url": "https://media.example/watch?v=1" }
import {
  BROWSER_STORE_EXTENSION_IDS,
  DEFAULT_CHROMIUM_EXTENSION_ID,
  DEFAULT_EDGE_EXTENSION_ID,
  DEFAULT_FIREFOX_EXTENSION_ID,
  type NativeBridgeRequest,
  type NativeBridgeResponse,
  type NativeRequestEnvelope,
  type NativeResponseEnvelope,
} from "@slipstream/ipc-types";
import { afterEach, describe, expect, it, vi } from "vitest";
import chromeManifest from "../../manifest.json";
import firefoxManifest from "../../manifest.firefox.json";
import popupHtml from "../../popup.html?raw";
import {
  bypassKeyLabel,
  defaults,
  extractFileExtension,
  interceptionReason,
  isBypassKeyEvent,
  readBypassKey,
  readSettings,
  shouldIntercept,
  shouldMonitorOrigin,
  type BypassKey,
} from "./downloads";
import { ObservedNetwork } from "./network";
import { extractPlainTextUrls, findAnchorInEvent, isInlineOpen, selectedLinks } from "./pageTools";
import { SETTINGS_KEY, truncateTitle } from "./state";
import { isMediaStream, StreamNavigationState } from "./streams";

const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  document.body.replaceChildren();
  delete (globalThis as Record<string, unknown>).chrome;
});

describe("v4.2.0 configurable bypass key and Shadow DOM support", () => {
  it("persists and validates bypassKey with alt as default", () => {
    expect(defaults.bypassKey).toBe("alt");
    expect(readSettings(undefined).bypassKey).toBe("alt");
    for (const key of ["alt", "shift", "ctrl", "delete"] as const) {
      expect(readSettings({ bypassKey: key }).bypassKey).toBe(key);
      expect(readBypassKey(key)).toBe(key);
    }
    expect(readSettings({ bypassKey: "meta" }).bypassKey).toBe("alt");
    expect(readBypassKey(123)).toBe("alt");
  });

  it("detects each configured bypass key and reports the matching reason", () => {
    const item = { url: "https://cdn.example/archive.zip", filename: "archive.zip", fileSize: 1024 };
    const checks: Array<[BypassKey, Partial<KeyboardEvent>, boolean, string]> = [
      ["alt", { altKey: true }, false, "Alt held"],
      ["shift", { shiftKey: true }, false, "Shift held"],
      ["ctrl", { ctrlKey: true }, false, "Ctrl held"],
      ["delete", { type: "keydown", key: "Delete" }, false, "Delete held"],
      ["delete", {}, true, "Delete held"],
    ];
    for (const [key, eventInit, deleteHeld, expectedReason] of checks) {
      const event = { altKey: false, shiftKey: false, ctrlKey: false, ...eventInit };
      expect(isBypassKeyEvent(event, key, deleteHeld)).toBe(true);
      expect(isBypassKeyEvent({ altKey: false, shiftKey: false, ctrlKey: false }, key, false)).toBe(false);
      const settings = { ...defaults, bypassKey: key };
      expect(shouldIntercept(item, settings, { connected: true, bypassHeld: true })).toBe(false);
      expect(interceptionReason(item, settings, { connected: true, bypassHeld: true })).toBe(expectedReason);
      expect(bypassKeyLabel(key)).toBe(expectedReason.replace(" held", ""));
    }
    expect(isBypassKeyEvent({ altKey: false, shiftKey: false, ctrlKey: false, type: "keyup", key: "Delete" }, "delete", true)).toBe(false);
  });

  it("finds anchors inside open Shadow DOM web components via composedPath()", () => {
    const host = document.createElement("download-card");
    const shadow = host.attachShadow({ mode: "open" });
    const anchor = document.createElement("a");
    anchor.href = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    const span = document.createElement("span");
    span.textContent = "Magnet";
    anchor.append(span);
    shadow.append(anchor);
    document.body.append(host);

    const event = {
      target: host,
      composedPath: () => [span, anchor, shadow, host, document.body, document, window],
    } as unknown as Event;
    expect(findAnchorInEvent(event)).toBe(anchor);
  });

  it("loads and saves bypassKey from the popup UI", async () => {
    vi.resetModules();
    document.documentElement.innerHTML = popupHtml.replace(/^<!doctype html>/i, "");
    const saved: Record<string, unknown> = {
      [SETTINGS_KEY]: { ...defaults, bypassKey: "shift" },
    };
    const sendMessage = vi.fn(async (message: { kind: string; settings?: { bypassKey?: BypassKey } }) => {
      if (message.kind === "save-settings" && message.settings) {
        saved[SETTINGS_KEY] = message.settings;
        return { ok: true, message: "Settings saved." };
      }
      return { ok: true };
    });
    vi.stubGlobal("matchMedia", () => ({ matches: true, addEventListener: vi.fn() }));
    vi.stubGlobal("chrome", {
      runtime: { id: "ext-id", sendMessage },
      tabs: { query: vi.fn(async () => [{ id: 1, url: "https://media.example/page", incognito: false }]) },
      permissions: { contains: vi.fn(async () => false), onRemoved: { addListener: vi.fn() } },
      storage: {
        local: { get: vi.fn(async () => ({ ...saved })) },
        session: { get: vi.fn(async () => ({})) },
        onChanged: { addListener: vi.fn() },
      },
    });

    await import("../popup/index");
    await new Promise((resolve) => setTimeout(resolve, 20));
    const select = document.getElementById("bypass-key") as HTMLSelectElement;
    expect(select.value).toBe("shift");

    select.value = "delete";
    document.getElementById("settings")!.dispatchEvent(new Event("submit", { cancelable: true }));
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(sendMessage).toHaveBeenCalledWith(expect.objectContaining({
      kind: "save-settings",
      settings: expect.objectContaining({ bypassKey: "delete" }),
    }));
  });
});

describe("v4.2.0 media capture, percent-encoded extensions, and selection links", () => {
  it("supports WebM, FLAC, and Opus inline playback capture by path and MIME", () => {
    for (const url of [
      "https://media.example/trailer.webm",
      "https://media.example/track.flac",
      "https://media.example/voice.opus",
      "https://media.example/trailer%2Ewebm",
      "https://media.example/track%2eflac",
      "https://media.example/voice%2Eopus",
    ]) {
      expect(isMediaStream(url, "", 200_000)).toBe(true);
    }
    for (const mime of ["video/webm", "audio/webm", "audio/flac", "audio/x-flac", "audio/opus", "audio/ogg", "application/ogg"]) {
      expect(isMediaStream("https://media.example/stream", mime, 200_000)).toBe(true);
      expect(isInlineOpen({
        type: "main_frame",
        statusCode: 200,
        responseHeaders: [{ name: "Content-Type", value: mime }],
      })).toBe(true);
      expect(shouldIntercept(
        { url: "https://media.example/stream", filename: "", fileSize: 200_000, mime },
        defaults,
        { connected: true, bypassHeld: false },
      )).toBe(true);
    }
  });

  it("matches percent-encoded file extensions when classifying downloadable links", () => {
    expect(extractFileExtension("/files/Report%2Ezip")).toBe("zip");
    expect(extractFileExtension("/files/archive%2e7z")).toBe("7z");
    expect(extractFileExtension("/files/installer%2EEXE")).toBe("exe");
    expect(extractFileExtension("/files/track%2Eflac")).toBe("flac");
    expect(extractFileExtension("/files/100%25%20valid%2Ezip")).toBe("zip");

    const ctx = { connected: true, bypassHeld: false };
    expect(shouldIntercept({ url: "https://cdn.example/files/Report%2Ezip", filename: "", fileSize: 5000 }, defaults, ctx)).toBe(true);
    expect(shouldIntercept({ url: "https://cdn.example/files/archive%2e7z", filename: "", fileSize: 5000 }, defaults, ctx)).toBe(true);
    expect(shouldIntercept(
      { url: "https://cdn.example/files/Report%2Ezip", filename: "", fileSize: 5000 },
      { ...defaults, extensions: ["zip"] },
      ctx,
    )).toBe(true);
    expect(shouldIntercept(
      { url: "https://cdn.example/files/Report%2Etxt", filename: "", fileSize: 5000 },
      { ...defaults, extensions: ["zip"] },
      ctx,
    )).toBe(false);
  });

  it("extracts plain-text HTTP(S) URLs, HTML anchors, and inline SVG href / xlink:href links from selections", () => {
    expect(extractPlainTextUrls(
      "Grab https://cdn.example/one.zip, (https://cdn.example/two.tar.gz), and https://en.wikipedia.org/wiki/Foo_(bar).",
    )).toEqual([
      "https://cdn.example/one.zip",
      "https://cdn.example/two.tar.gz",
      "https://en.wikipedia.org/wiki/Foo_(bar)",
    ]);

    document.body.innerHTML = `
      <div id="wrap">
        <a href="https://cdn.example/html-link.zip">HTML</a>
        <p>Plain link: https://cdn.example/plain.7z.</p>
        <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">
          <a href="https://cdn.example/svg-href.mp4"><text>SVG href</text></a>
          <a xlink:href="https://cdn.example/svg-xlink.flac"><text>SVG xlink</text></a>
        </svg>
      </div>
    `;
    const range = document.createRange();
    range.selectNodeContents(document.getElementById("wrap")!);
    document.getSelection()?.removeAllRanges();
    document.getSelection()?.addRange(range);

    expect(selectedLinks(document)).toEqual([
      "https://cdn.example/html-link.zip",
      "https://cdn.example/svg-href.mp4",
      "https://cdn.example/svg-xlink.flac",
      "https://cdn.example/plain.7z",
    ]);
    document.getSelection()?.removeAllRanges();
  });
});

describe("v4.2.0 grapheme/surrogate-pair-safe title truncation", () => {
  it("never splits surrogate pairs or ZWJ grapheme clusters", () => {
    const emojiTitle = "🎬🚀🎵 Video with 👨‍👩‍👧‍👦 family and 🇺🇸 flag!";
    for (let max = 1; max <= 30; max++) {
      const result = truncateTitle(emojiTitle, max);
      expect(LONE_SURROGATE.test(result)).toBe(false);
    }
    expect(truncateTitle("🎬🚀🎵🎉🔥", 4)).toBe("🎬🚀🎵…");
    expect(truncateTitle("Short", 10)).toBe("Short");
    expect(truncateTitle("Anything", 0)).toBe("");
  });

  it("falls back safely to Array.from when Intl.Segmenter is unavailable", () => {
    const desc = Object.getOwnPropertyDescriptor(Intl, "Segmenter");
    try {
      Object.defineProperty(Intl, "Segmenter", { value: undefined, configurable: true, writable: true });
      const astral = "🎬🚀🎵🎉🔥";
      const truncated = truncateTitle(astral, 4);
      expect(truncated).toBe("🎬🚀🎵…");
      expect(LONE_SURROGATE.test(truncated)).toBe(false);
    } finally {
      if (desc) Object.defineProperty(Intl, "Segmenter", desc);
    }
  });
});

describe("v4.2.0 origin monitoring, multi-player isolation, manifests, and quick-asset handoff", () => {
  it("skips excluded, muted, and session-paused origins during page/stream monitoring", () => {
    const settings = { ...defaults, excludedSites: ["blocked.example"], mutedSites: ["muted.example"] };
    const paused = ["paused.example"];
    expect(shouldMonitorOrigin("https://sub.blocked.example/video", settings, paused)).toBe(false);
    expect(shouldMonitorOrigin("https://muted.example/video", settings, paused)).toBe(false);
    expect(shouldMonitorOrigin("https://cdn.paused.example/video", settings, paused)).toBe(false);
    expect(shouldMonitorOrigin("https://allowed.example/video", settings, paused)).toBe(true);
    expect(shouldMonitorOrigin("file:///tmp/video.mp4", settings, paused)).toBe(false);
  });

  it("isolates multiple video players on the same page without bleeding stream URLs or metadata", () => {
    const nav = new StreamNavigationState("https://store.example/game/123");
    const playerA = { id: "trailer-1" };
    const playerB = { id: "trailer-2" };

    // Direct video URLs always stay scoped to each player.
    expect(nav.resolvePlayerTarget(playerA, "https://cdn.store.example/trailer1.mp4", "https://store.example/game/123", true))
      .toBe("https://cdn.store.example/trailer1.mp4");
    expect(nav.resolvePlayerTarget(playerB, "https://cdn.store.example/trailer2.webm", "https://store.example/game/123", true))
      .toBe("https://cdn.store.example/trailer2.webm");

    // Blob players pin their own streams independently on multi-player pages.
    nav.pinPlayerStream(playerA, "https://cdn.store.example/hls1/master.m3u8");
    nav.pinPlayerStream(playerB, "https://cdn.store.example/hls2/master.m3u8");
    expect(nav.resolvePlayerTarget(playerA, "blob:https://store.example/a", "https://store.example/game/123", true))
      .toBe("https://cdn.store.example/hls1/master.m3u8");
    expect(nav.resolvePlayerTarget(playerB, "blob:https://store.example/b", "https://store.example/game/123", true))
      .toBe("https://cdn.store.example/hls2/master.m3u8");

    // Unpinned third blob player does not inherit another player's stream in multi-player mode.
    const playerC = { id: "trailer-3" };
    nav.update(nav.epoch, "https://store.example/game/123", "https://store.example/game/123", "https://cdn.store.example/hls2/master.m3u8");
    expect(nav.resolvePlayerTarget(playerC, "blob:https://store.example/c", "https://store.example/game/123", true))
      .toBe("https://store.example/game/123");

    // ObservedNetwork preserves per-URL metadata for multiple streams in the same frame.
    const network = new ObservedNetwork();
    const page = "https://store.example/game/123";
    network.recordStream(
      { tabId: 10, frameId: 0, requestId: "r1", url: "https://cdn.store.example/trailer1.mp4", initiator: page },
      page,
      [{ name: "Content-Type", value: "video/mp4" }, { name: "Content-Length", value: "5000000" }],
    );
    network.recordStream(
      { tabId: 10, frameId: 0, requestId: "r2", url: "https://cdn.store.example/trailer2.webm", initiator: page },
      page,
      [{ name: "Content-Type", value: "video/webm" }, { name: "Content-Length", value: "8000000" }],
    );
    expect(network.stream(10, page, 0, page, "https://cdn.store.example/trailer1.mp4")?.sizeBytes).toBe(5_000_000);
    expect(network.stream(10, page, 0, page, "https://cdn.store.example/trailer2.webm")?.sizeBytes).toBe(8_000_000);
  });

  it("sends structured subtitles_only and thumbnail_only modes to SlipStream desktop", async () => {
    vi.resetModules();
    const posted: NativeBridgeRequest[] = [];
    const wire: NativeRequestEnvelope[] = [];
    const messageListeners: Array<(msg: NativeResponseEnvelope) => void> = [];
    const runtimeListeners: Array<(msg: unknown, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => boolean | void> = [];
    const port = {
      postMessage: vi.fn((msg: NativeRequestEnvelope) => {
        wire.push(msg);
        const { request_id: _id, timeout_ms: _timeout, ...req } = msg;
        posted.push(req as NativeBridgeRequest);
        if (msg.type === "get_status") {
          for (const fn of messageListeners) {
            fn({
              request_id: msg.request_id,
              type: "status",
              theme: "dark",
              accent: "blue",
              batch: {
                aggregate_down_bps: 0, aggregate_up_bps: 0, active_count: 0, active_threads: 0,
                speed_limit_bps: null, transfers: [], timestamp: "2026-12-27T00:00:00Z",
              },
            });
          }
        } else if (msg.type === "add_media_download") {
          for (const fn of messageListeners) {
            fn({ request_id: msg.request_id, type: "transfer_created", transfer_id: "tr-asset" });
          }
        }
      }),
      disconnect: vi.fn(),
      onMessage: { addListener: vi.fn((fn: (msg: NativeResponseEnvelope) => void) => { messageListeners.push(fn); }) },
      onDisconnect: { addListener: vi.fn() },
    };

    const noopListener = () => ({ addListener: vi.fn() });
    vi.stubGlobal("chrome", {
      runtime: {
        id: "ext-id",
        getURL: (p: string) => "chrome-extension://ext-id/" + p,
        getManifest: () => ({ manifest_version: 3, background: { service_worker: "background.js" } }),
        connectNative: vi.fn(() => port),
        onMessage: { addListener: vi.fn((fn: typeof runtimeListeners[number]) => { runtimeListeners.push(fn); }) },
        onConnect: noopListener(),
        onInstalled: noopListener(),
      },
      storage: {
        local: { get: vi.fn(async () => ({})), set: vi.fn(async () => {}), remove: vi.fn(async () => {}) },
        session: { get: vi.fn(async () => ({})), set: vi.fn(async () => {}), remove: vi.fn(async () => {}) },
        onChanged: noopListener(),
      },
      alarms: { create: vi.fn(), onAlarm: noopListener() },
      action: { setBadgeText: vi.fn(async () => {}), setBadgeBackgroundColor: vi.fn(async () => {}) },
      tabs: {
        get: vi.fn(async () => ({ id: 5, url: "https://www.youtube.com/watch?v=abc" })),
        query: vi.fn(async () => []),
        sendMessage: vi.fn(async () => ({})),
        onRemoved: noopListener(),
        onUpdated: noopListener(),
      },
      webRequest: {
        onBeforeRequest: noopListener(),
        onBeforeRedirect: noopListener(),
        onSendHeaders: noopListener(),
        onHeadersReceived: noopListener(),
      },
      downloads: {
        search: vi.fn(async () => []),
        onCreated: noopListener(),
        onChanged: noopListener(),
        onErased: noopListener(),
      },
      contextMenus: { removeAll: vi.fn(async () => {}), create: vi.fn(), onClicked: noopListener() },
      permissions: { contains: vi.fn(async () => false), onRemoved: noopListener() },
    });

    await import("../background");
    await new Promise((resolve) => setTimeout(resolve, 10));

    const sender = {
      id: "ext-id",
      url: "https://www.youtube.com/watch?v=abc",
      origin: "https://www.youtube.com",
      frameId: 0,
      tab: { id: 5, url: "https://www.youtube.com/watch?v=abc", incognito: false },
    } as chrome.runtime.MessageSender;

    for (const action of ["subtitles_only", "thumbnail_only"] as const) {
      const reply = await new Promise<unknown>((resolve) => {
        runtimeListeners[0]({ kind: "media", action, url: "https://www.youtube.com/watch?v=abc" }, sender, resolve);
      });
      expect(reply).toEqual({ ok: true });
    }

    const mediaRequests = posted.filter(
      (req): req is Extract<NativeBridgeRequest, { type: "add_media_download" }> => req.type === "add_media_download",
    );
    expect(mediaRequests).toHaveLength(2);
    expect(mediaRequests[0].request.mode).toBe("subtitles_only");
    expect(mediaRequests[1].request.mode).toBe("thumbnail_only");
  });

  it("preserves optional cookies permission, v4.2.0 manifest versions, and Edge Add-ons store ID support", () => {
    expect(chromeManifest.version).toBe("4.2.0");
    expect(chromeManifest.optional_permissions).toEqual(["cookies"]);
    expect(firefoxManifest.version).toBe("4.2.0");
    expect(firefoxManifest.optional_permissions).toEqual(["cookies"]);

    expect(DEFAULT_EDGE_EXTENSION_ID).toBe(DEFAULT_CHROMIUM_EXTENSION_ID);
    expect(BROWSER_STORE_EXTENSION_IDS).toEqual({
      chrome: DEFAULT_CHROMIUM_EXTENSION_ID,
      edge: DEFAULT_EDGE_EXTENSION_ID,
      brave: DEFAULT_CHROMIUM_EXTENSION_ID,
      firefox: DEFAULT_FIREFOX_EXTENSION_ID,
    });
  });
});
