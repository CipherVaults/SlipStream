// @vitest-environment jsdom
// @vitest-environment-options { "url": "https://media.example/watch?v=1" }
import type {
  MediaProbeResult,
  NativeBridgeRequest,
  NativeRequestEnvelope,
  NativeResponseEnvelope,
} from "@slipstream/ipc-types";
import { afterEach, describe, expect, it, vi } from "vitest";
import { defaults, shouldIntercept } from "./downloads";
import { ObservedNetwork } from "./network";
import { isDirectMediaUrl, isMediaStream, selectPillFormatId } from "./streams";

const listener = <T>() => ({ addListener: vi.fn<(callback: T) => void>() });

function makePort() {
  const messageListeners: Array<(msg: NativeResponseEnvelope) => void> = [];
  const posted: NativeBridgeRequest[] = [];
  const wire: NativeRequestEnvelope[] = [];
  return {
    postMessage: vi.fn((msg: NativeRequestEnvelope) => {
      wire.push(msg);
      const { request_id: _id, timeout_ms: _timeout, ...req } = msg;
      posted.push(req as NativeBridgeRequest);
    }),
    disconnect: vi.fn(),
    onMessage: { addListener: vi.fn((fn: (msg: NativeResponseEnvelope) => void) => { messageListeners.push(fn); }) },
    onDisconnect: { addListener: vi.fn() },
    emit(msg: NativeResponseEnvelope) {
      const request = [...wire].reverse().find((entry) => {
        if (msg.type === "status") return entry.type === "get_status";
        if (msg.type === "media_probed") return entry.type === "probe_media";
        return entry.type !== "cancel_native_request";
      });
      const response = { request_id: request?.request_id, ...msg };
      for (const fn of [...messageListeners]) fn(response);
    },
    posted,
    wire,
  };
}

async function loadBackgroundFixture(options: { shareCookies?: boolean } = {}) {
  vi.resetModules();
  const port = makePort();
  const onMessage = listener<(msg: unknown, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => boolean | void>();
  const onMenu = listener<(info: chrome.contextMenus.OnClickData, tab?: chrome.tabs.Tab) => void>();
  const onHeaders = listener<(details: chrome.webRequest.OnSendHeadersDetails) => void>();
  const onResponse = listener<(details: chrome.webRequest.OnHeadersReceivedDetails) => void>();
  const sendMessage = vi.fn(async () => ({}));
  const tab: chrome.tabs.Tab & { cookieStoreId?: string } = {
    id: 42,
    url: "https://media.example/watch?v=1",
    incognito: false,
    cookieStoreId: "store-1",
    index: 0,
    pinned: false,
    highlighted: true,
    windowId: 1,
    active: true,
    selected: true,
    discarded: false,
    autoDiscardable: true,
    groupId: -1,
    frozen: false,
  };
  const localValues: Record<string, unknown> = options.shareCookies
    ? { settings: { ...defaults, shareCookies: true } }
    : {};

  vi.stubGlobal("chrome", {
    extension: { inIncognitoContext: false },
    runtime: {
      id: "ext-test-id",
      getURL: (file: string) => "chrome-extension://ext-test-id/" + file,
      getManifest: () => ({ manifest_version: 3, background: { service_worker: "background.js" } }),
      connectNative: vi.fn(() => port),
      onMessage,
      onConnect: listener(),
      onInstalled: listener(),
    },
    storage: {
      local: {
        get: vi.fn(async (key?: string | null) => (typeof key === "string" ? { [key]: localValues[key] } : { ...localValues })),
        set: vi.fn(async () => {}),
        remove: vi.fn(async () => {}),
      },
      session: {
        get: vi.fn(async () => ({})),
        set: vi.fn(async () => {}),
        remove: vi.fn(async () => {}),
      },
      onChanged: listener(),
    },
    alarms: { create: vi.fn(), onAlarm: listener() },
    action: { setBadgeText: vi.fn(async () => {}), setBadgeBackgroundColor: vi.fn(async () => {}) },
    tabs: {
      get: vi.fn(async () => tab),
      query: vi.fn(async () => [tab]),
      sendMessage,
      onUpdated: listener(),
      onRemoved: listener(),
    },
    webRequest: {
      onBeforeRequest: listener(),
      onBeforeRedirect: listener(),
      onSendHeaders: onHeaders,
      onHeadersReceived: onResponse,
    },
    downloads: {
      search: vi.fn(async () => []),
      onCreated: listener(),
      onChanged: listener(),
      onErased: listener(),
    },
    cookies: {
      getAll: vi.fn(async () => [{ name: "sid", value: "abc", domain: "media.example", path: "/", secure: true, httpOnly: true }]),
      getAllCookieStores: vi.fn(async () => [{ id: "store-1", tabIds: [42] }]),
    },
    permissions: { contains: vi.fn(async () => Boolean(options.shareCookies)), onRemoved: listener() },
    contextMenus: { removeAll: vi.fn(async () => {}), create: vi.fn(), onClicked: onMenu },
  });

  await import("../background");
  port.emit({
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
      timestamp: "2026-12-30T00:00:00Z",
    },
  });
  await Promise.resolve();

  const sender: chrome.runtime.MessageSender = {
    id: "ext-test-id",
    url: tab.url,
    origin: "https://media.example",
    frameId: 0,
    tab,
  };
  const receive = onMessage.addListener.mock.calls[0][0];
  const request = (msg: object, from: chrome.runtime.MessageSender = sender) => new Promise<unknown>((resolve) => {
    if (receive(msg, from, resolve) !== true) resolve(undefined);
  });

  return {
    port,
    tab,
    sender,
    request,
    onMenu: onMenu.addListener.mock.calls[0][0],
    onHeaders: onHeaders.addListener.mock.calls[0][0],
    onResponse: onResponse.addListener.mock.calls[0][0],
    sendMessage,
  };
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  document.body.replaceChildren();
  delete (globalThis as Record<string, unknown>).chrome;
});

describe("browser extension audit fixes", () => {
  it("routes media pill 'Grab Page Links' through grab_browser_links with page referrer instead of grab_batch_urls", async () => {
    const { port, request, sender } = await loadBackgroundFixture();
    const pending = request({
      kind: "media",
      action: "links",
      url: "https://media.example/watch?v=1",
      links: [
        "https://media.example/files/archive.zip",
        "https://cdn.other.example/video.mp4",
      ],
    });

    await vi.waitFor(() => expect(port.posted.some((req) => req.type === "grab_browser_links")).toBe(true));
    expect(port.posted.some((req) => req.type === "grab_batch_urls")).toBe(false);
    const grabbed = port.posted.find(
      (req): req is Extract<NativeBridgeRequest, { type: "grab_browser_links" }> => req.type === "grab_browser_links",
    )!;
    expect(grabbed.links).toEqual([
      {
        url: "https://media.example/files/archive.zip",
        referrer: "https://media.example/watch?v=1",
        browser: { cookies: [], private_window: undefined },
      },
      {
        url: "https://cdn.other.example/video.mp4",
        referrer: "https://media.example/",
        browser: { cookies: [], private_window: undefined },
      },
    ]);
    port.emit({ type: "ack", ok: true, message: null });
    expect(await pending).toEqual({ ok: true, message: "Sent 2 links to SlipStream." });

    // Private window marks private_window=true and never sends grab_batch_urls.
    const privatePending = request(
      {
        kind: "media",
        action: "links",
        url: "https://media.example/watch?v=1",
        links: ["https://media.example/files/private.zip"],
      },
      { ...sender, tab: { ...sender.tab!, incognito: true } },
    );
    await vi.waitFor(() => expect(port.posted.filter((req) => req.type === "grab_browser_links")).toHaveLength(2));
    const privateGrab = port.posted.at(-1) as Extract<NativeBridgeRequest, { type: "grab_browser_links" }>;
    expect(privateGrab.links[0].browser).toEqual({ cookies: [], private_window: true });
    port.emit({ type: "ack", ok: true, message: null });
    expect(await privatePending).toMatchObject({ ok: true });
  });

  it("routes context menu 'Download with SlipStream' on manifests and video pages to desktop picker while keeping direct files on HTTP", async () => {
    const { port, tab, onMenu } = await loadBackgroundFixture();

    const mediaTargets = [
      "https://cdn.example/live/master.m3u8",
      "https://cdn.example/stream/manifest.mpd",
      "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
      "https://vimeo.com/76979871",
    ];
    for (const target of mediaTargets) {
      const before = port.posted.length;
      onMenu(
        { menuItemId: "download", linkUrl: target, pageUrl: tab.url } as chrome.contextMenus.OnClickData,
        tab,
      );
      await vi.waitFor(() => expect(port.posted).toHaveLength(before + 1));
      const req = port.posted.at(-1)!;
      expect(req).toMatchObject({
        type: "open_desktop_window",
        open_picker_url: target,
      });
      if (req.type === "open_desktop_window" && target.includes("youtube.com")) {
        expect(req.headers).not.toHaveProperty("User-Agent");
      }
      port.emit({ type: "ack", ok: true, message: null });
    }
    expect(port.posted.some((req) => req.type === "add_http_download")).toBe(false);

    // Direct file links still route through add_http_download.
    const beforeHttp = port.posted.length;
    onMenu(
      { menuItemId: "download", linkUrl: "https://cdn.example/files/release.zip", pageUrl: tab.url } as chrome.contextMenus.OnClickData,
      tab,
    );
    await vi.waitFor(() => expect(port.posted).toHaveLength(beforeHttp + 1));
    expect(port.posted.at(-1)).toMatchObject({
      type: "add_http_download",
      request: { url: "https://cdn.example/files/release.zip" },
    });
    port.emit({ type: "ack", ok: true, message: null });
  });

  it("falls back to desktop probe_media when HLS readHls fails (403) or parses 0 master variants (single-quality playlist)", async () => {
    const { port, tab, request, onHeaders, onResponse, sendMessage } = await loadBackgroundFixture();

    const authHls = "https://cdn.media.example/private/stream.m3u8";
    onHeaders({
      tabId: tab.id!,
      frameId: 0,
      requestId: "req-auth",
      url: authHls,
      initiator: tab.url,
      documentUrl: tab.url,
      requestHeaders: [
        { name: "Referer", value: tab.url! },
        { name: "Origin", value: "https://media.example" },
      ],
    } as unknown as chrome.webRequest.OnSendHeadersDetails);
    await Promise.resolve();
    await Promise.resolve();
    onResponse({
      tabId: tab.id!,
      frameId: 0,
      requestId: "req-auth",
      url: authHls,
      initiator: tab.url,
      statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }],
    } as unknown as chrome.webRequest.OnHeadersReceivedDetails);
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({ url: authHls }));

    // Auth-gated manifest returns 403 when fetched without credentials -> must fall back to probe_media.
    const fetchMock = vi.fn(async () => new Response("Forbidden", { status: 403 }));
    vi.stubGlobal("fetch", fetchMock);

    const openAuth = await request({ kind: "pill-open", url: authHls, requestId: 11 });
    expect(openAuth).toEqual({ ok: true, probing: true });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const probeReq1 = port.posted.find(
      (req): req is Extract<NativeBridgeRequest, { type: "probe_media" }> =>
        req.type === "probe_media" && req.url === authHls,
    );
    expect(probeReq1).toBeDefined();
    expect(probeReq1!.headers).toMatchObject({
      Referer: tab.url,
      Origin: "https://media.example",
    });

    port.emit({
      type: "media_probed",
      probe: {
        title: "Auth HLS",
        source_url: authHls,
        extractor: "generic",
        duration_seconds: 120,
        thumbnail_url: null,
        is_playlist: false,
        playlist_count: null,
        subtitles: [],
        formats: [{
          format_id: "hls-720",
          label: "720p · MP4",
          container: "mp4",
          video_codec: "H.264",
          audio_codec: "AAC",
          height: 720,
          fps: 30,
          filesize_bytes: null,
          is_audio_only: false,
          has_audio: true,
          has_video: true,
        }],
      },
    });
    await vi.waitFor(() => expect(sendMessage).toHaveBeenCalledWith(
      tab.id,
      expect.objectContaining({
        kind: "pill-formats",
        url: authHls,
        requestId: 11,
        formats: [expect.objectContaining({ id: "format:hls-720" })],
      }),
      { frameId: 0 },
    ));

    // Single-quality media playlist (0 #EXT-X-STREAM-INF variants) -> also falls back to probe_media.
    const singleHls = "https://cdn.media.example/single/index.m3u8";
    onResponse({
      tabId: tab.id!,
      frameId: 0,
      requestId: "req-single",
      url: singleHls,
      initiator: tab.url,
      statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "application/x-mpegurl" }],
    } as unknown as chrome.webRequest.OnHeadersReceivedDetails);
    await vi.waitFor(async () => expect(await request({ kind: "stream" })).toMatchObject({ url: singleHls }));

    fetchMock.mockClear().mockResolvedValueOnce(new Response(
      "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg0.ts\n#EXT-X-ENDLIST\n",
      { status: 200 },
    ));
    const openSingle = await request({ kind: "pill-open", url: singleHls, requestId: 12 });
    expect(openSingle).toEqual({ ok: true, probing: true });
    expect(port.posted.some((req) => req.type === "probe_media" && req.url === singleHls)).toBe(true);
  });

  it("retains captured stream headers in ObservedNetwork even after request cache eviction", () => {
    const net = new ObservedNetwork();
    const page = "https://media.example/player";
    const manifest = "https://cdn.media.example/master.m3u8";
    net.recordHeaders(
      { tabId: 1, frameId: 0, requestId: "manifest-req", url: manifest, initiator: page },
      [{ name: "Referer", value: page }, { name: "Origin", value: "https://media.example" }],
      page,
    );
    net.recordStream(
      { tabId: 1, frameId: 0, requestId: "manifest-req", url: manifest, initiator: page },
      page,
      [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }],
    );
    // Evict manifest-req from the 250-entry request LRU via segment traffic.
    for (let i = 0; i < 260; i++) {
      net.recordHeaders(
        { tabId: 1, frameId: 0, requestId: `seg-${i}`, url: `https://cdn.media.example/seg-${i}.ts`, initiator: page },
        [{ name: "Referer", value: page }],
        page,
      );
    }
    expect(net.mediaHeaders(1, manifest, page, 0, page)).toEqual({
      Referer: page,
      Origin: "https://media.example",
    });
  });

  it("selectPillFormatId falls back to lowest available height above cap when withinCap is empty", () => {
    const probe: MediaProbeResult = {
      title: "High-Res Only",
      source_url: "https://media.example/watch?v=4k",
      extractor: "generic",
      duration_seconds: 60,
      thumbnail_url: null,
      is_playlist: false,
      playlist_count: null,
      subtitles: [],
      formats: [
        { format_id: "v2160", label: "2160p", container: "mp4", video_codec: "av01", audio_codec: null, height: 2160, fps: 60, filesize_bytes: 5000, is_audio_only: false, has_video: true, has_audio: false },
        { format_id: "v1440-30", label: "1440p30", container: "mp4", video_codec: "vp9", audio_codec: null, height: 1440, fps: 30, filesize_bytes: 3000, is_audio_only: false, has_video: true, has_audio: false },
        { format_id: "v1440-60", label: "1440p60", container: "mp4", video_codec: "vp9", audio_codec: null, height: 1440, fps: 60, filesize_bytes: 3500, is_audio_only: false, has_video: true, has_audio: false },
        { format_id: "a128", label: "Audio", container: "m4a", video_codec: null, audio_codec: "aac", height: null, fps: null, filesize_bytes: 500, is_audio_only: true, has_video: false, has_audio: true },
      ],
    };
    expect(selectPillFormatId(probe, 1080)).toBe("v1440-60+bestaudio");
    expect(selectPillFormatId({ ...probe, formats: [probe.formats[0]] }, 1080)).toBe("v2160");
  });

  it("includes expanded audio/video extensions in DIRECT_MEDIA_EXTENSIONS and mpd in defaults.extensions", () => {
    for (const ext of ["mp3", "m4a", "aac", "wav", "ogg", "avi", "ogv"]) {
      const url = `https://cdn.example/media/sample.${ext}`;
      expect(isMediaStream(url, "", 200_000), `isMediaStream(${ext})`).toBe(true);
      expect(isDirectMediaUrl(url), `isDirectMediaUrl(${ext})`).toBe(true);
    }
    expect(defaults.extensions).toContain("mpd");
    expect(shouldIntercept(
      { url: "https://cdn.example/stream/manifest.mpd", filename: "", fileSize: 4096 },
      defaults,
      { connected: true, bypassHeld: false },
    )).toBe(true);
  });

  it("collectLinks gathers iframe[src], embed[src], object[data], [data-url], and img[data-original]", async () => {
    vi.resetModules();
    const onMessage = listener<(msg: object, sender: chrome.runtime.MessageSender, reply: (value: unknown) => void) => void>();
    vi.stubGlobal("chrome", {
      runtime: { id: "ext-test-id", sendMessage: vi.fn(async () => ({})), onMessage },
      storage: { local: { get: vi.fn(async () => ({})) }, onChanged: listener() },
    });
    vi.stubGlobal("matchMedia", () => ({ matches: false, addEventListener: vi.fn() }));
    vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} });
    vi.stubGlobal("MutationObserver", class { observe() {} });
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => { cb(0); return 1; });

    document.body.innerHTML = `
      <iframe src="https://player.example/embed/123"></iframe>
      <embed src="/media/clip.mp4">
      <object data="/docs/spec.pdf"></object>
      <div data-url="https://cdn.example/stream/master.m3u8"></div>
      <img data-original="/images/full.jpg">
    `;
    await import("../content");
    let collected: unknown;
    onMessage.addListener.mock.calls[0][0]({ kind: "collect-links" }, { id: "ext-test-id" }, (val) => { collected = val; });
    expect(collected).toEqual([
      "https://player.example/embed/123",
      "https://media.example/media/clip.mp4",
      "https://media.example/docs/spec.pdf",
      "https://cdn.example/stream/master.m3u8",
      "https://media.example/images/full.jpg",
    ]);
  });
});
