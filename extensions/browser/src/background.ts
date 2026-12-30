import type { AddHttpDownloadRequest, BrowserHandoff, BrowserLink, NativeBridgeResponse } from "@slipstream/ipc-types";
import { browserHandoff, cleanUrl, DownloadTraces, scopedCookie } from "./shared/handoff";
import { isInlineOpen } from "./shared/pageTools";
import { extension as api } from "./shared/browser";
import {
  blockedSite, canAttributeTab, createSessionSitePauseStore, defaults, downloadLinks, extractFileExtension, httpUrl,
  magnetUri, matchesSite, interceptionReason, isYouTubeHostname, readSettings, safeFilename, shouldMonitorOrigin,
  toggleExcludedSite, togglePausedSite, type InterceptionSettings,
} from "./shared/downloads";
import { NativeClient } from "./shared/native";
import { BROWSER_DEADLINE_MS, BrowserDownloadHandoffs } from "./shared/downloadHandoff";
import { isPublicHttpUrl, ObservedNetwork } from "./shared/network";
import {
  APPEARANCE_KEY, canUseSiteStorage, formatBytes, isRefreshableHttpTransfer, PAUSED_SITES_KEY, PILL_SPOTS_KEY,
  PLAYER_PORT, readPillSpot, readState, rememberPillSpot, SETTINGS_KEY, STATE_KEY, toolbarBadge,
  type ActionResult, type BrowserMessage, type MediaAction, type PillFormat, type PillFormatsMessage,
} from "./shared/state";
import {
  isDirectMediaUrl, isHls, isKnownVideoPage, isManifest, isMediaStream, isPlaylistPage,
  mediaLength, mediaMime, parseContentRangeTotal, parseHlsMaster, probeFormats, selectPillFormatId, validFormatId,
  youtubePlaylistUrl,
} from "./shared/streams";

const popupUrl = api.runtime.getURL("popup.html");
const refreshKey = (id: string) => "refresh:" + id;
const network = new ObservedNetwork();
const traces = new DownloadTraces();
const topRequests = new Map<number, string>();
const diagnostics = new Map<number, string>();
const heldBypass = new Map<number, Set<number>>();
function setBypassHeld(tabId: number, frameId: number, held: boolean): void {
  if (held) {
    let frames = heldBypass.get(tabId);
    if (!frames) heldBypass.set(tabId, frames = new Set());
    frames.add(frameId);
  } else {
    const frames = heldBypass.get(tabId);
    if (!frames) return;
    frames.delete(frameId);
    if (!frames.size) heldBypass.delete(tabId);
  }
}
function isBypassHeld(tabId: number | undefined): boolean {
  return tabId !== undefined && (heldBypass.get(tabId)?.size ?? 0) > 0;
}
let settings = defaults;
let settingsWrites: Promise<unknown> = Promise.resolve();
const pausedSiteStore = createSessionSitePauseStore(api.storage?.session);
const pausedSites = () => pausedSiteStore.current;
const settingsReady = api.storage.local.get(SETTINGS_KEY).then((values) => {
  settings = readSettings(values[SETTINGS_KEY]);
  updateBadge();
}).catch(report);
api.storage.onChanged.addListener((values, area) => {
  if (area === "local" && SETTINGS_KEY in values) {
    settings = readSettings(values[SETTINGS_KEY].newValue);
    updateBadge();
  } else if (area === "session" && PAUSED_SITES_KEY in values) {
    pausedSiteStore.sync(values[PAUSED_SITES_KEY].newValue);
  }
});

let appearance = "";
let handoffNeedsAttention = false;
let lastReconcile = -Infinity;
let stateWrites: Promise<unknown> = Promise.resolve();
const native = new NativeClient((state) => {
  network.prune();
  updateBadge();
  if (state.connected && Date.now() - lastReconcile >= 3000) {
    lastReconcile = Date.now();
    void handoffs.reconcile().catch(report);
  }
  stateWrites = stateWrites.then(async () => {
    await api.storage.session.set({ [STATE_KEY]: state });
    const { theme, accent } = state;
    if (appearance !== theme + accent) {
      await api.storage.local.set({ [APPEARANCE_KEY]: { theme, accent } });
      appearance = theme + accent;
    }
  }).catch(report);
});
const handoffs = new BrowserDownloadHandoffs(api.storage.session, api.downloads,
  (request, options) => native.send(request, options), (attention) => {
    handoffNeedsAttention = attention;
    updateBadge();
  }, api.extension?.inIncognitoContext ? undefined : api.storage.local);
void handoffs.reconcile().catch(report);
api.downloads.onChanged?.addListener(() => void handoffs.reconcile().catch(report));
api.downloads.onErased?.addListener(() => void handoffs.reconcile().catch(report));
stateWrites = api.storage.session.get(STATE_KEY).then((values) => {
  const previous = readState(values[STATE_KEY]);
  if (previous.connected && !native.state.connected) {
    return api.storage.session.set({ [STATE_KEY]: { ...previous, connected: false } });
  }
}).catch(report);

function report(_error: unknown): void {
  console.warn("SlipStream could not complete a browser integration operation.");
}

api.alarms.onAlarm.addListener(({ name }) => {
  if (name === "slipstream-connect") {
    network.prune();
    native.start();
    void handoffs.reconcile().catch(report);
  }
});
api.alarms.create("slipstream-connect", { periodInMinutes: 1 });
native.start();
updateBadge();

function updateBadge(): void {
  const badge = handoffNeedsAttention
    ? { text: "!", color: "#c9363e" }
    : toolbarBadge(native.state, settings.enabled);
  void api.action?.setBadgeText({ text: badge.text }).catch(report);
  void api.action?.setBadgeBackgroundColor({ color: badge.color }).catch(report);
}

type StoreTab = chrome.tabs.Tab & { cookieStoreId?: string };
type Frame = {
  page: URL;
  tabId: number;
  tabUrl: string;
  frameId: number;
  documentId?: string;
  cookieStoreId?: string;
  private: boolean;
  tab?: StoreTab;
};
type Probe = { frame: Frame; expires: number; controller: AbortController; response: Promise<NativeBridgeResponse>; settled: boolean };
type HlsReadOutcome = "loaded" | "fallback" | "aborted";
const probes = new Map<string, Probe>();
const childPlayers = new Map<number, Set<chrome.runtime.Port>>();
const hlsRequests = new Map<string, { controller: AbortController; promise: Promise<HlsReadOutcome> }>();
const tabLookups = new Map<number, Promise<chrome.tabs.Tab | undefined>>();
const tabUrls = new Map<number, string>();

function urlWithoutHash(raw: string | undefined): string | undefined {
  const parsed = httpUrl(raw);
  if (!parsed) return raw?.split("#", 1)[0];
  parsed.hash = "";
  return parsed.href;
}

function getFrame(sender: chrome.runtime.MessageSender): Frame | undefined {
  const page = httpUrl(sender.url);
  const tab = sender.tab as (chrome.tabs.Tab & { cookieStoreId?: string }) | undefined;
  const top = httpUrl(tab?.url);
  const frameId = sender.frameId;
  if (sender.id !== api.runtime.id || !page || !top || tab?.id === undefined || frameId === undefined || frameId < 0
    || (sender.origin !== undefined && sender.origin !== page.origin) || (frameId === 0 && top.origin !== page.origin)
    || (sender.documentLifecycle !== undefined && sender.documentLifecycle !== "active")) return;
  return {
    page, tabId: tab.id, tabUrl: top.href, frameId, documentId: sender.documentId,
    cookieStoreId: tab.cookieStoreId,
    private: !canUseSiteStorage(api.extension?.inIncognitoContext, tab.incognito),
    tab,
  };
}

function postToFrame(tabId: number, frameId: number, message: object, documentId?: string): void {
  void api.tabs.sendMessage(tabId, message, { frameId, ...(documentId && { documentId }) }).catch(() => {});
}

function childChanged(tabId: number): void {
  postToFrame(tabId, 0, { kind: "child-player-changed" });
}

api.runtime.onConnect.addListener((port) => {
  const frame = port.sender && getFrame(port.sender);
  if (port.name !== PLAYER_PORT || !frame || frame.frameId === 0) return;
  const ports = childPlayers.get(frame.tabId) ?? new Set();
  const first = !ports.size;
  ports.add(port);
  childPlayers.set(frame.tabId, ports);
  if (first) childChanged(frame.tabId);
  port.onDisconnect.addListener(() => {
    if (!ports.delete(port) || ports.size || childPlayers.get(frame.tabId) !== ports) return;
    childPlayers.delete(frame.tabId);
    childChanged(frame.tabId);
  });
});

function clearFrame(tabId: number, frameId?: number): void {
  if (frameId === undefined) heldBypass.delete(tabId);
  else setBypassHeld(tabId, frameId, false);
  network.clear(tabId, frameId);
  tabLookups.delete(tabId);
  for (const [key, probe] of probes) {
    if (probe.frame.tabId === tabId && (frameId === undefined || probe.frame.frameId === frameId)) {
      probes.delete(key);
      probe.controller.abort();
    }
  }
  const prefix = frameId === undefined ? tabId + ":" : tabId + ":" + frameId + ":";
  for (const [key, request] of hlsRequests) {
    if (key.startsWith(prefix)) {
      hlsRequests.delete(key);
      request.controller.abort();
    }
  }
}
api.tabs.onRemoved.addListener((id) => {
  tabUrls.delete(id);
  topRequests.delete(id);
  traces.clear(id);
  diagnostics.delete(id);
  clearFrame(id);
  childPlayers.delete(id);
});
api.tabs.onUpdated.addListener((id, change, tab) => {
  if (change.status === "loading") {
    const next = urlWithoutHash(change.url ?? tab?.url);
    if (next !== undefined) tabUrls.set(id, next);
    clearFrame(id);
    return;
  }
  if (change.url) {
    const next = urlWithoutHash(change.url);
    const previous = tabUrls.get(id);
    if (next !== undefined) tabUrls.set(id, next);
    if (previous !== undefined && next === previous) return;
    clearFrame(id);
  }
});

function observedTab(tabId: number): Promise<chrome.tabs.Tab | undefined> {
  const pending = tabLookups.get(tabId);
  if (pending) return pending;
  const lookup = api.tabs.get(tabId).then((tab): chrome.tabs.Tab | undefined => {
    if (tabLookups.get(tabId) !== lookup) return;
    tabLookups.delete(tabId);
    const normalized = urlWithoutHash(tab?.url);
    if (normalized !== undefined) tabUrls.set(tabId, normalized);
    if (canUseSiteStorage(api.extension?.inIncognitoContext, tab.incognito)) return tab;
  }, (): undefined => {
    if (tabLookups.get(tabId) === lookup) tabLookups.delete(tabId);
    return undefined;
  });
  tabLookups.set(tabId, lookup);
  return lookup;
}

const webFilter = { urls: ["http://*/*", "https://*/*"] };
const firefox = Array.isArray((api.runtime.getManifest().background as { scripts?: string[] } | undefined)?.scripts);
type RequestOrigin = { initiator?: string; documentUrl?: string; originUrl?: string; incognito?: boolean };
function requestPage(details: RequestOrigin): URL | undefined {
  return httpUrl(details.documentUrl ?? details.initiator ?? details.originUrl);
}

api.webRequest.onBeforeRequest?.addListener((details) => {
  if (!settings.enabled) return;
  if (details.type === "main_frame" && details.tabId >= 0) {
    topRequests.set(details.tabId, details.requestId);
  }
  traces.start(details as typeof details & RequestOrigin, details.requestBody);
  return undefined;
}, webFilter, ["requestBody"]);
api.webRequest.onBeforeRedirect?.addListener(({ requestId, redirectUrl }) => {
  traces.redirect(requestId, redirectUrl);
}, webFilter);

api.webRequest.onSendHeaders.addListener((details) => {
  const headers = (details.requestHeaders ?? []).filter(({ name }) => name.toLowerCase() !== "cookie");
  traces.sent(details.requestId, details.url, headers);
  const origin = details as typeof details & RequestOrigin;
  if (details.tabId < 0 || origin.incognito || !headers.length || !requestPage(origin)) return;
  void observedTab(details.tabId).then((tab) => {
    if (tab?.url) network.recordHeaders(origin, headers, tab.url);
  });
}, webFilter, firefox ? ["requestHeaders"] : ["requestHeaders", "extraHeaders"]);

function notifyStream(tabId: number, frameId: number): void {
  postToFrame(tabId, frameId, { kind: "stream-changed" });
  if (frameId !== 0) postToFrame(tabId, 0, { kind: "stream-changed" });
}

export async function fetchManifest(
  url: string,
  signal: AbortSignal,
  pageOrigin?: string,
): Promise<{ text: string; finalUrl: string } | undefined> {
  const origin = httpUrl(pageOrigin);
  const deadline = AbortSignal.any([signal, AbortSignal.timeout(2500)]);
  let target = httpUrl(url);
  let referrer = origin;
  let response: Response;
  for (let hops = 0; ; hops++) {
    if (!target || !isPublicHttpUrl(target.href)) return;
    if (referrer?.protocol === "https:" && target.protocol === "http:") referrer = undefined;
    response = await fetch(target.href, {
      credentials: "omit",
      redirect: "manual",
      referrerPolicy: referrer ? "origin" : "no-referrer",
      ...(referrer ? { referrer: `${referrer.origin}/` } : {}),
      cache: "no-store",
      signal: deadline,
    });
    // Fetch hides Location on opaque redirects. Stop if there is no target to validate.
    if (response.type === "opaqueredirect") return;
    if (![301, 302, 303, 307, 308].includes(response.status)) break;
    const location = response.headers.get("Location");
    await response.body?.cancel();
    if (!location || hops >= 5) return;
    let next: URL | undefined;
    try {
      next = httpUrl(new URL(location, target).href);
    } catch {
      return;
    }
    if (target.protocol === "https:" && next?.protocol === "http:") referrer = undefined;
    target = next;
  }
  url = target.href;
  const finalUrl = response.url || url;
  if (!isPublicHttpUrl(finalUrl)) {
    await response.body?.cancel();
    return;
  }
  if (!response.ok || !response.body) return;
  if (response.status === 206 || response.headers.has("Content-Range")) {
    await response.body.cancel();
    return;
  }
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let text = "";
  let bytes = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) return { text: text + decoder.decode(), finalUrl };
      bytes += value.byteLength;
      if (bytes > 512 * 1024) {
        await reader.cancel();
        return;
      }
      text += decoder.decode(value, { stream: true });
    }
  } finally {
    reader.releaseLock();
  }
}

type Stream = NonNullable<ReturnType<ObservedNetwork["stream"]>>;
function readHls(stream: Stream): Promise<HlsReadOutcome> {
  const { tabId, frameId, url } = stream;
  const key = tabId + ":" + frameId + ":" + url;
  const existing = hlsRequests.get(key);
  if (existing) return existing.promise;
  if (!isPublicHttpUrl(url) || hlsRequests.size >= 3) return Promise.resolve("fallback");
  const controller = new AbortController();
  const promise = fetchManifest(url, controller.signal, stream.origin).then((manifest): HlsReadOutcome => {
    if (controller.signal.aborted) return "aborted";
    if (!manifest || hlsRequests.get(key)?.controller !== controller) return "fallback";
    const { text, finalUrl } = manifest;
    const variants = parseHlsMaster(text, finalUrl).slice(0, 20);
    const separateAudio = text.split(/\r?\n/).some((line) =>
      /^\s*#EXT-X-MEDIA:/.test(line) && /\bTYPE=AUDIO\b/.test(line) && /\bURI\s*=/.test(line));
    if (variants.length && network.setHlsVariants(stream, variants, separateAudio)) {
      notifyStream(tabId, frameId);
      return "loaded";
    }
    return "fallback";
  }).catch((): HlsReadOutcome => (controller.signal.aborted ? "aborted" : "fallback")).finally(() => {
    if (hlsRequests.get(key)?.controller === controller) hlsRequests.delete(key);
  });
  hlsRequests.set(key, { controller, promise });
  return promise;
}

api.webRequest.onHeadersReceived.addListener((details): undefined => {
  const headers = details.responseHeaders ?? [];
  if (details.tabId >= 0 && isInlineOpen(details)) {
    void settingsReady.then(() => interceptInline(details as typeof details & RequestOrigin)).catch(report);
  }
  const mime = mediaMime(headers);
  const origin = details as typeof details & RequestOrigin;
  const page = requestPage(origin);
  const target = httpUrl(details.url);
  if (details.tabId < 0 || origin.incognito || !page || !target || details.statusCode < 200 || details.statusCode >= 300) return;
  const hasContentRange = headers.some(({ name }) => name.toLowerCase() === "content-range");
  if (isManifest(target, mime)) {
    if (details.statusCode === 206 || hasContentRange) return;
  } else {
    const totalLength = parseContentRangeTotal(headers) ?? (details.statusCode === 200 && !hasContentRange ? mediaLength(headers) : undefined);
    const isRangeResponse = details.statusCode === 206 || hasContentRange;
    if (isRangeResponse) {
      if (totalLength !== undefined && totalLength < 300_000) return;
      const isDirectAudioVideo = /^(video|audio)\/[\w.+-]+$/.test(mime) && mime !== "video/mp2t";
      if (totalLength === undefined && !isDirectAudioVideo) {
        const chunkLength = mediaLength(headers);
        if (chunkLength === undefined || chunkLength < 300_000) return;
      }
    }
    const minCheckLength = totalLength ?? (isRangeResponse ? undefined : mediaLength(headers));
    if (!isMediaStream(details.url, mime, minCheckLength)) return;
  }
  void observedTab(details.tabId).then((tab) => {
    if (!tab?.url) return;
    if (!shouldMonitorOrigin(tab.url, settings, pausedSites())
      || !shouldMonitorOrigin(page, settings, pausedSites())
      || !shouldMonitorOrigin(target, settings, pausedSites())) return;
    if (network.recordStream(origin, tab.url, headers)) notifyStream(details.tabId, Math.max(0, details.frameId));
  }).catch(() => {});
  return undefined;
}, webFilter, ["responseHeaders"]);

const cookiePermission: chrome.permissions.Permissions = { permissions: ["cookies"] };

async function canShareCookies(privateWindow: boolean): Promise<boolean> {
  return !privateWindow && settings.shareCookies === true
    && (await api.permissions?.contains(cookiePermission).catch(() => false)) === true
    && settings.shareCookies === true;
}

api.permissions?.onRemoved?.addListener(({ permissions }) => {
  if (permissions?.includes("cookies")) {
    void updateSettings((current) => ({ ...current, shareCookies: false })).catch(report);
  }
});

async function cookieStore(tab: Pick<StoreTab, "id" | "cookieStoreId"> | undefined, explicit?: string): Promise<string | undefined> {
  if (explicit && tab?.cookieStoreId && explicit !== tab.cookieStoreId) return;
  if (explicit || tab?.cookieStoreId) return explicit ?? tab?.cookieStoreId;
  if (tab?.id === undefined) return;
  const stores = await api.cookies?.getAllCookieStores?.().catch(() => []);
  return stores?.find(({ tabIds }) => tabIds.includes(tab.id!))?.id;
}

const readScopedCookies: Parameters<typeof scopedCookie>[0] = async (query) => {
  if (!query.storeId || query.storeId.startsWith("firefox-private") || !await canShareCookies(false)) return [];
  return await api.cookies?.getAll(query).catch(() => []) ?? [];
};

async function replayContext(
  initial: URL, final: URL, trace: ReturnType<DownloadTraces["take"]>, site: URL | undefined,
  tab: StoreTab | undefined, privateContext = false, storeId?: string, isSubresource = false,
): Promise<BrowserHandoff> {
  await settingsReady;
  let privateWindow = !!(privateContext || trace?.incognito || tab?.incognito || api.extension?.inIncognitoContext
    || storeId?.startsWith("firefox-private") || tab?.cookieStoreId?.startsWith("firefox-private")
    || trace?.storeId?.startsWith("firefox-private"));
  const allow = await canShareCookies(privateWindow);
  storeId = allow ? await cookieStore(tab, storeId ?? trace?.storeId) : undefined;
  privateWindow ||= !!storeId?.startsWith("firefox-private");
  const topSite = cleanUrl(tab?.url) ?? site;
  const context = await browserHandoff(initial, final, trace, site, { storeId, privateWindow, topSite, firefox, isSubresource },
    allow && storeId && !privateWindow ? readScopedCookies : async () => []);
  if (context.cookies?.length && !await canShareCookies(privateWindow)) context.cookies = [];
  return context;
}

function safeReferrer(target: URL, page?: URL): URL | undefined {
  if (!page || page.protocol === "https:" && target.protocol === "http:") return;
  return page.origin === target.origin ? page : new URL(page.origin);
}

async function interceptInline(details: RequestOrigin & {
  url: string; requestId: string; tabId: number; frameId: number; parentFrameId?: number; type: string;
  method: string; responseHeaders?: { name: string; value?: string }[];
}): Promise<void> {
  await pausedSiteStore.ready;
  if (!settings.enabled || !settings.interceptInlineOpen || details.method !== "GET") return;
  const url = cleanUrl(details.url);
  if (!url) return;
  const trace = traces.byRequest(details.requestId);
  if (trace?.post) return;
  const initial = cleanUrl(trace?.hops[0]) ?? url;
  const tab = await api.tabs.get(details.tabId).catch(() => undefined);
  if (!tab || blockedSite(cleanUrl(tab.url), settings, pausedSites())) return;
  const source = trace?.page ?? cleanUrl(requestPage(details)?.href);
  const top = details.type === "main_frame";
  const parent = top ? 0 : details.parentFrameId ?? 0;
  const viewer = await api.tabs.sendMessage(details.tabId, { kind: "inline-viewer" }, { frameId: parent })
    .catch(() => undefined) as { viewer?: boolean } | undefined;
  if (viewer?.viewer || !top && viewer?.viewer !== false) return;
  const latest = () => topRequests.get(details.tabId);
  const currentRequest = () => latest() === undefined || latest() === details.requestId;
  if (top && (!currentRequest() || (
    cleanUrl(tab.pendingUrl ?? tab.url)?.href !== url.href
    && !(firefox && latest() === details.requestId && trace?.hops.at(-1) === url.href)
  ))) return;
  const size = mediaLength(details.responseHeaders ?? []);
  const mime = mediaMime(details.responseHeaders ?? []);
  const why = interceptionReason({ url: initial.href, finalUrl: url.href, filename: "", fileSize: size ?? -1, mime, referrer: source?.href },
    settings, {
      connected: native.state.connected || await native.ensureConnected(),
      bypassHeld: isBypassHeld(details.tabId),
      tabUrl: tab.url,
      pausedSites: pausedSites(),
    });
  if (why) {
    diagnostics.set(details.tabId, why);
    return;
  }
  const context = httpHandoffContext(initial, tab, safeReferrer(initial, source));
  const browser = await replayContext(initial, url, trace, source, tab, !!details.incognito, undefined, !top);
  if (top && !currentRequest()) return;
  const response = await handoffHttp(initial, context, safeFilename(url.pathname), size, browser);
  const accepted = result(response);
  if (!accepted.ok) {
    diagnostics.set(details.tabId, "Desktop did not accept the inline file");
    return;
  }
  diagnostics.delete(details.tabId);
  // An acknowledgement can mean the desktop is still asking for confirmation.
  if (response.type !== "transfer_created") return;
  if (top) {
    const current = await api.tabs.get(details.tabId).catch(() => undefined);
    if (currentRequest() && cleanUrl(current?.url)?.href === url.href
      && (!current?.pendingUrl || cleanUrl(current.pendingUrl)?.href === url.href)) {
      await api.tabs.goBack(details.tabId).catch(() => {});
    }
  } else {
    await api.tabs.sendMessage(details.tabId, { kind: "inline-close-frame", url: initial.href }, { frameId: parent }).catch(() => {});
  }
}

function httpHandoffContext(url: URL, tab: chrome.tabs.Tab | undefined, fallback?: URL) {
  const canUsePageHeaders = canUseSiteStorage(api.extension?.inIncognitoContext, tab?.incognito);
  const headers = canUsePageHeaders ? { ...network.headers(tab?.id, url.href, tab?.url) } : {};
  const userAgent = typeof navigator === "undefined" ? undefined : navigator.userAgent;
  if (!headers["User-Agent"] && userAgent?.trim() && !/[\u0000-\u001f\u007f]/.test(userAgent)) {
    headers["User-Agent"] = userAgent;
  }
  if (!headers["Accept-Language"]) {
    headers["Accept-Language"] = "en-US,en;q=0.9";
  }
  let referrer = headers.Referer;
  if (!referrer && canUsePageHeaders && fallback && !(fallback.protocol === "https:" && url.protocol === "http:")) {
    const clean = new URL(fallback.href);
    clean.hash = "";
    referrer = clean.href;
  }
  delete headers.Cookie;
  return { headers, referrer };
}

function tabReferrer(url: URL, tab: chrome.tabs.Tab | undefined): URL | undefined {
  const page = httpUrl(tab?.url);
  // A tab URL can contain private paths and queries. Cross-origin fallback needs only the origin.
  return page && (page.origin === url.origin ? page : new URL(page.origin));
}

function httpRequest(
  url: URL,
  context: ReturnType<typeof httpHandoffContext>,
  filename?: string,
  expectedSizeBytes?: number,
  browser?: BrowserHandoff,
): AddHttpDownloadRequest {
  return {
    url: url.href, filename, browser, ...context,
    ...(typeof expectedSizeBytes === "number" && Number.isFinite(expectedSizeBytes) && expectedSizeBytes > 0
      ? { expected_size_bytes: Math.floor(expectedSizeBytes) }
      : {}),
  };
}

function handoffHttp(...args: Parameters<typeof httpRequest>): Promise<NativeBridgeResponse> {
  return native.send({ type: "add_http_download", request: httpRequest(...args) });
}

async function interceptionRequest(
  current: chrome.downloads.DownloadItem, signal: AbortSignal,
): Promise<AddHttpDownloadRequest | undefined> {
  await Promise.all([settingsReady, pausedSiteStore.ready]);
  if (!settings.enabled || signal.aborted) return;
  const [active] = await api.tabs.query({ active: true, lastFocusedWindow: true });
  const download = current as typeof current & { cookieStoreId?: string };
  const tabContext = active as StoreTab | undefined;
  const tab = canAttributeTab(download, tabContext) ? active : undefined;
  const initial = cleanUrl(current.url);
  const final = cleanUrl(current.finalUrl || current.url);
  const trace = traces.take(download, tab?.id);
  const sourceTab = trace && trace.tabId !== tab?.id
    ? await api.tabs.get(trace.tabId).catch(() => undefined) : tab;
  const setReason = (reason?: string) => {
    if (sourceTab?.id === undefined) return;
    if (reason) diagnostics.set(sourceTab.id, reason);
    else diagnostics.delete(sourceTab.id);
  };
  const connected = native.state.connected || await native.ensureConnected();
  if (signal.aborted) return;
  const why = interceptionReason(current, settings, {
    connected,
    bypassHeld: isBypassHeld(sourceTab?.id),
    tabUrl: sourceTab?.url,
    pausedSites: pausedSites(),
  });
  if (why || !initial || !final) {
    setReason(why ?? "Unsupported URL");
    return;
  }
  if (trace?.post && trace.body === undefined) {
    setReason("Form upload or unavailable POST body");
    return;
  }
  const referrer = cleanUrl(current.referrer) ?? trace?.page;
  const browser = await replayContext(initial, final, trace, referrer, sourceTab, !!current.incognito, download.cookieStoreId);
  if (signal.aborted || !settings.enabled) return;
  setReason();
  const context = httpHandoffContext(initial, sourceTab, safeReferrer(initial, referrer));
  return httpRequest(initial, context, safeFilename(current.filename), current.fileSize, browser);
}

function interceptDownload(item: chrome.downloads.DownloadItem, suggest?: () => void): void {
  const deadline = Date.now() + BROWSER_DEADLINE_MS;
  const abort = new AbortController();
  let released = false;
  const release = () => {
    if (released) return;
    released = true;
    clearTimeout(timer);
    try { suggest?.(); } catch { /* the browser already released the filename */ }
  };
  const timer = setTimeout(() => {
    abort.abort();
    release();
  }, BROWSER_DEADLINE_MS);
  void handoffs.run(item.id, deadline, abort.signal, async () => {
    if (suggest) return interceptionRequest(item, abort.signal);
    await settingsReady;
    if (!settings.enabled || abort.signal.aborted) return;
    const [current] = await api.downloads.search({ id: item.id });
    if (current?.state === "in_progress" && !current.paused) return interceptionRequest(current, abort.signal);
  }, release).catch(report).finally(release);
}

if (api.downloads.onDeterminingFilename) {
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    interceptDownload(item, suggest);
    return true;
  });
}

api.downloads.onCreated.addListener((item) => {
  if (!api.downloads.onDeterminingFilename) interceptDownload(item);
});

function result(
  response: NativeBridgeResponse,
  expected: ReadonlyArray<NativeBridgeResponse["type"]> = ["ack", "transfer_created"],
): ActionResult {
  if (response.type === "error") return { ok: false, message: response.message };
  if (!expected.includes(response.type)) {
    return { ok: false, message: "Unexpected response from SlipStream." };
  }
  if (response.type === "ack") return { ok: response.ok, message: response.message ?? undefined };
  return { ok: true };
}

async function grabLinks(links: unknown[], page?: URL, tab?: chrome.tabs.Tab): Promise<ActionResult> {
  const urls = downloadLinks(links).filter(isPublicHttpUrl);
  if (!urls.length) return { ok: false, message: "No downloadable links found." };
  if (page) {
    for (let offset = 0; offset < urls.length; offset += 12) {
      const requests = await Promise.all(urls.slice(offset, offset + 12).map(async (raw): Promise<BrowserLink> => {
        const url = new URL(raw);
        const { cookies, private_window } = await replayContext(url, url, undefined, page, tab);
        return { url: raw, referrer: safeReferrer(url, page)?.href, browser: { cookies, private_window } };
      }));
      const response = result(await native.send({ type: "grab_browser_links", links: requests }));
      if (!response.ok) return { ok: false, message: `Sent ${offset} of ${urls.length} links. ${response.message ?? "SlipStream could not accept the remaining links."}` };
    }
    return { ok: true, message: `Sent ${urls.length} links to SlipStream.` };
  }
  // At most 100 URLs of up to 8192 bytes each fit comfortably in a native frame.
  for (let offset = 0; offset < urls.length; offset += 100) {
    const response = result(await native.send({
      type: "grab_batch_urls", urls: urls.slice(offset, offset + 100),
    }));
    if (!response.ok) return response;
  }
  return { ok: true };
}

function updateSettings(update: (current: InterceptionSettings) => InterceptionSettings): Promise<unknown> {
  const written = settingsWrites.then(async () => {
    await settingsReady;
    settings = update(settings);
    await api.storage.local.set({ [SETTINGS_KEY]: settings });
  });
  settingsWrites = written.catch(report);
  return written;
}

function broadcastPausedSites(sites: readonly string[]): void {
  if (!api.tabs?.query || !api.tabs?.sendMessage) return;
  const payload = { kind: "paused-sites-changed", pausedSites: [...sites] };
  void api.tabs.query({}).then((tabs) => {
    for (const tab of tabs) {
      if (tab.id !== undefined) void api.tabs.sendMessage(tab.id, payload).catch(() => {});
    }
  }).catch(() => {});
}

async function updatePausedSites(updater: (current: readonly string[]) => readonly string[]): Promise<string[]> {
  const next = await pausedSiteStore.update(updater);
  broadcastPausedSites(next);
  return next;
}

let spotWrites: Promise<unknown> = Promise.resolve();
function siteSpot(frame: Frame, value: unknown): Promise<{ ok: true; spot?: ReturnType<typeof readPillSpot> }> {
  const site = frame.page.hostname;
  const operation = spotWrites.then(async () => {
    const saved = (await api.storage.local.get(PILL_SPOTS_KEY))[PILL_SPOTS_KEY] as Record<string, unknown> | undefined;
    const next = readPillSpot(value);
    const spot = next ?? readPillSpot(saved && Object.hasOwn(saved, site) ? saved[site] : undefined);
    if (spot && (next || Object.keys(saved ?? {}).at(-1) !== site)) {
      await api.storage.local.set({ [PILL_SPOTS_KEY]: rememberPillSpot(saved, site, spot) });
    }
    return { ok: true as const, spot };
  });
  spotWrites = operation.catch(report);
  return operation;
}

function observedStream(frame: Frame, preferredUrl?: string): Stream | undefined {
  if (!frame.private) return network.stream(frame.tabId, frame.tabUrl, frame.frameId, frame.page.href, preferredUrl);
}

function probeKey(frame: Frame, url: string, playlist: boolean): string {
  return JSON.stringify([frame.tabId, frame.frameId, frame.documentId, frame.page.href, url, playlist]);
}

function cachedProbe(frame: Frame, url: string, playlist: boolean): Probe | undefined {
  if (frame.private) return;
  const key = probeKey(frame, url, playlist);
  const probe = probes.get(key);
  if (probe && (!probe.settled || probe.expires > Date.now())) return probe;
  probes.delete(key);
}

const MAX_URL_LENGTH = 8192;
const MAX_CONCURRENT_PROBES = 3;

function activeProbeCount(): number {
  let count = 0;
  for (const entry of probes.values()) {
    if (!entry.settled) count++;
  }
  return count;
}

function parseMediaTarget(frame: Frame, rawUrl: unknown, stream: Stream | undefined, embedded: boolean): URL | undefined {
  if (typeof rawUrl !== "string" || rawUrl.length > MAX_URL_LENGTH) return;
  const url = httpUrl(rawUrl);
  if (!url || url.href.length > MAX_URL_LENGTH || blockedSite(url, settings, pausedSites())) return;
  if (url.origin === frame.page.origin || stream?.url === url.href) return url;
  if (isPublicHttpUrl(url.href) && (isKnownVideoPage(url.href) || isDirectMediaUrl(url.href) || embedded)) return url;
}

function buildMediaHeaders(frame: Frame, target: URL): Record<string, string> {
  if (frame.private) return {};
  const headers = { ...network.mediaHeaders(frame.tabId, target.href, frame.tabUrl, frame.frameId, frame.page.href) };
  const downgrade = frame.page.protocol === "https:" && target.protocol === "http:";
  if (downgrade) {
    delete headers.Referer;
    delete headers.Origin;
  } else {
    if (!headers.Referer) {
      if (target.origin === frame.page.origin) {
        const clean = new URL(frame.page.href);
        clean.hash = "";
        headers.Referer = clean.href;
      } else {
        headers.Referer = `${frame.page.origin}/`;
      }
    }
    if (!headers.Origin) {
      headers.Origin = frame.page.origin;
    }
  }
  const userAgent = typeof navigator === "undefined" ? undefined : navigator.userAgent;
  if (isYouTubeHostname(target.hostname)) {
    delete headers["User-Agent"];
  } else if (!headers["User-Agent"] && userAgent?.trim() && !/[\u0000-\u001f\u007f]/.test(userAgent)) {
    headers["User-Agent"] = userAgent;
  }
  if (!headers["Accept-Language"]) {
    headers["Accept-Language"] = "en-US,en;q=0.9";
  }
  return headers;
}

function directStreamChoice(url: string, mime = "", sizeBytes?: number): PillFormat {
  const parsed = httpUrl(url);
  const extMatch = parsed ? extractFileExtension(parsed.pathname)?.toUpperCase() : undefined;
  const mimeExt = mime.startsWith("video/") || mime.startsWith("audio/")
    ? mime.split("/")[1]?.replace(/^x-/, "").replace("matroska", "mkv").replace("quicktime", "mov").toUpperCase()
    : mime === "application/ogg" ? "OGG" : undefined;
  const container = extMatch || mimeExt || "VIDEO";
  const sub = sizeBytes && sizeBytes > 0 ? `${container} · ${formatBytes(sizeBytes)}` : container;
  return { id: `direct:${url}`, label: "Download Video", sub };
}

async function handoffDirectVideo(frame: Frame, target: URL, sizeBytes?: number): Promise<ActionResult> {
  if (blockedSite(target, settings, pausedSites())) {
    return { ok: false, message: "SlipStream is disabled for this site." };
  }
  const headers = buildMediaHeaders(frame, target);
  const downgrade = frame.page.protocol === "https:" && target.protocol === "http:";
  if (!downgrade && await canShareCookies(frame.private)) {
    const storeId = await cookieStore({ id: frame.tabId, cookieStoreId: frame.cookieStoreId });
    if (storeId && !storeId.startsWith("firefox-private")) {
      const cookie = await scopedCookie(readScopedCookies, target, {
        storeId, site: frame.page, topSite: httpUrl(frame.tabUrl), isSubresource: true,
        strict: frame.page.origin === target.origin, firefox,
      });
      if (cookie && await canShareCookies(frame.private)) headers.Cookie = cookie;
    }
  }
  const referrer = headers.Referer;
  let filename: string | undefined;
  try {
    filename = safeFilename(decodeURIComponent(target.pathname));
  } catch {
    filename = safeFilename(target.pathname);
  }
  const expectedSize = typeof sizeBytes === "number" && sizeBytes > 0 ? sizeBytes : undefined;
  return result(
    await handoffHttp(target, { headers, referrer }, filename, expectedSize),
    ["transfer_created", "ack"],
  );
}

function startOrReuseProbe(frame: Frame, url: string, playlist: boolean, timeoutMs: number): Probe | undefined {
  if (frame.private) return;
  const key = probeKey(frame, url, playlist);
  const existing = cachedProbe(frame, url, playlist);
  if (existing) return existing;
  if (!native.state.connected || activeProbeCount() >= MAX_CONCURRENT_PROBES) return;
  if (probes.size >= 64) {
    const oldest = [...probes].find(([, entry]) => entry.settled);
    if (oldest) probes.delete(oldest[0]);
  }
  const controller = new AbortController();
  const targetUrl = httpUrl(url);
  const headers = targetUrl ? buildMediaHeaders(frame, targetUrl) : undefined;
  const response = native.probe(
    {
      type: "probe_media",
      url,
      playlist,
      ...(headers && Object.keys(headers).length ? { headers } : {}),
    },
    AbortSignal.any([controller.signal, AbortSignal.timeout(timeoutMs)]),
  );
  const active: Probe = { frame, expires: Date.now() + 120_000, controller, response, settled: false };
  probes.set(key, active);
  void response.then((res) => {
    if (
      probes.get(key) === active
      && (!res || res.type !== "media_probed" || !res.probe || typeof res.probe !== "object" || !Array.isArray(res.probe.formats))
    ) {
      probes.delete(key);
    }
  }).catch(() => {
    if (probes.get(key) === active) probes.delete(key);
  }).finally(() => {
    active.settled = true;
  });
  return active;
}

async function pillOpen(frame: Frame, message: Extract<BrowserMessage, { kind: "pill-open" }>): Promise<ActionResult & { probing?: boolean }> {
  if (!pausedSiteStore.hydrated) await pausedSiteStore.ready;
  const stream = observedStream(frame, typeof message.url === "string" ? message.url : undefined);
  const url = parseMediaTarget(frame, message.url, stream, message.embedded === true);
  if (frame.private || !url || (message.requestId !== undefined && !Number.isSafeInteger(message.requestId))
    || blockedSite(frame.page, settings, pausedSites())
    || blockedSite(httpUrl(frame.tabUrl), settings, pausedSites())
    || blockedSite(url, settings, pausedSites())) return { ok: false };
  if (stream?.frameId === frame.frameId && stream.url === url.href && isHls(url, stream.mime)) {
    if (stream.variants?.length) return { ok: true };
    if (!cachedProbe(frame, url.href, false)) {
      const outcome = await readHls(stream);
      if (outcome === "loaded") return { ok: true };
      if (outcome === "aborted") return { ok: false };
    }
  }
  const streamAllowed = stream?.kind === "direct" && !blockedSite(httpUrl(stream.url), settings, pausedSites())
    && (stream.url === url.href || (url.href === frame.page.href && !isKnownVideoPage(url.href)));
  const directTarget = streamAllowed
    ? { url: stream!.url, mime: stream!.mime, sizeBytes: stream!.sizeBytes }
    : isDirectMediaUrl(url.href)
      ? { url: url.href, mime: "", sizeBytes: undefined }
      : undefined;
  const directChoice = directTarget ? directStreamChoice(directTarget.url, directTarget.mime, directTarget.sizeBytes) : undefined;
  const hasPlaylist = isPlaylistPage(url.href);
  const playlist = hasPlaylist && !isKnownVideoPage(url.href);
  const publish = (formats: PillFormat[], isPlaylist: boolean, loading = false) => {
    const update: PillFormatsMessage = {
      kind: "pill-formats", url: url.href, requestId: message.requestId,
      formats, isPlaylist, ...(loading && { loading }),
    };
    postToFrame(frame.tabId, frame.frameId, update, frame.documentId);
  };
  if (directChoice) {
    publish([directChoice], hasPlaylist, true);
  }
  if (!native.state.connected) await native.ensureConnected(2500);
  const key = probeKey(frame, url.href, playlist);
  const active = startOrReuseProbe(frame, url.href, playlist, 30_000);
  const base = directChoice ? [directChoice] : [];
  if (!active) {
    if (directChoice) publish(base, hasPlaylist);
    return { ok: Boolean(directChoice) };
  }
  void active.response.then((response) => {
    if (probes.get(key) === active && response?.type === "media_probed") {
      publish([...base, ...probeFormats(response.probe)], hasPlaylist || response.probe.is_playlist);
    } else {
      publish(base, hasPlaylist);
    }
  }).catch(() => publish(base, hasPlaylist));
  return { ok: true, probing: true };
}

async function mediaAction(action: MediaAction, source: string, links: unknown[], frame: Frame, embedded = false): Promise<ActionResult> {
  if (!pausedSiteStore.hydrated) await pausedSiteStore.ready;
  const { page, tabId, tabUrl, frameId } = frame;
  if (action === "mute") {
    if (frame.private) return { ok: false };
    await updateSettings((current) => matchesSite(page, current.mutedSites)
      ? current : { ...current, mutedSites: [...current.mutedSites, page.hostname] });
    return { ok: true };
  }
  if (action === "pause-site") {
    if (frame.private) return { ok: false };
    const host = page.hostname.toLowerCase().replace(/\.$/, "");
    await updatePausedSites((current) => matchesSite(page, current) ? current : [...current, host]);
    return { ok: true, paused: true, message: "Paused on this site until browser closes." };
  }
  if ([page, httpUrl(tabUrl)].some((url) => blockedSite(url, settings, pausedSites()))) {
    return { ok: false, message: "SlipStream is disabled for this site." };
  }
  if (action === "links") return grabLinks(links, page, frame.tab);
  if (source.length > MAX_URL_LENGTH) return { ok: false, message: "Media URL is too long." };
  const observed = observedStream(frame, source || undefined);
  const parsedSource = source ? parseMediaTarget(frame, source, observed, embedded) : undefined;
  if (source && !parsedSource) return { ok: false, message: "SlipStream cannot use this media URL." };
  let url = parsedSource?.href ?? observed?.url ?? page.href;
  if (url.length > MAX_URL_LENGTH) return { ok: false, message: "Media URL is too long." };
  if (blockedSite(httpUrl(url), settings, pausedSites())) return { ok: false, message: "SlipStream is disabled for this site." };
  if (action === "subtitles_only" || action === "thumbnail_only") {
    const mediaTarget = httpUrl(url);
    const mediaHeaders = frame.private
      ? {}
      : mediaTarget
        ? buildMediaHeaders(frame, mediaTarget)
        : network.mediaHeaders(tabId, url, tabUrl, frameId, page.href);
    return result(await native.send({
      type: "add_media_download",
      request: {
        url,
        mode: action,
        embed_subtitles_langs: [],
        lossless_remux: false,
        normalize_audio: false,
        headers: mediaHeaders,
      },
    }), ["transfer_created", "ack"]);
  }
  if (action === "picker" || action === "playlist") {
    if (action === "playlist") url = youtubePlaylistUrl(url) ?? url;
    const targetUrl = httpUrl(url);
    if (blockedSite(targetUrl, settings, pausedSites())) return { ok: false, message: "SlipStream is disabled for this site." };
    const headers = !frame.private && targetUrl ? buildMediaHeaders(frame, targetUrl) : undefined;
    return result(await native.send({
      type: "open_desktop_window",
      open_picker_url: url,
      ...(headers && Object.keys(headers).length ? { headers } : {}),
    }), ["ack"]);
  }
  if (action.startsWith("direct:")) {
    const directUrl = httpUrl(action.slice("direct:".length));
    if (!directUrl || blockedSite(directUrl, settings, pausedSites())
      || (directUrl.href !== url && observed?.url !== directUrl.href && !isPublicHttpUrl(directUrl.href))) {
      return { ok: false, message: "That video stream is unavailable." };
    }
    const sizeBytes = observed?.url === directUrl.href ? observed.sizeBytes : undefined;
    return handoffDirectVideo(frame, directUrl, sizeBytes);
  }

  const audio = action === "mp3_320" || action === "flac" ? action : undefined;
  let formatId: string | undefined;
  let height: number | undefined;
  if (action.startsWith("format:")) {
    formatId = action.slice("format:".length);
  } else if (action.startsWith("hls:")) {
    const variant = observed?.url === url ? observed.variants?.find((entry) => entry.url === action.slice(4)) : undefined;
    if (!variant || blockedSite(httpUrl(variant.url), settings, pausedSites())) return { ok: false, message: "That stream quality is unavailable." };
    if (observed?.separateAudio) height = variant.height ?? 0;
    else url = variant.url;
  } else if (action === "4k" || action === "1080p") {
    if (frame.private) {
      return { ok: false, message: "Automatic format probing is disabled in private windows." };
    }
    const useObservedDirect = observed?.kind === "direct" && !blockedSite(httpUrl(observed.url), settings, pausedSites())
      && (observed.url === url || (url === page.href && !isKnownVideoPage(url)));
    const directTarget = useObservedDirect
      ? httpUrl(observed!.url)
      : isDirectMediaUrl(url)
        ? httpUrl(url)
        : undefined;
    if (directTarget && !blockedSite(directTarget, settings, pausedSites())) {
      const sizeBytes = useObservedDirect ? observed!.sizeBytes : undefined;
      return handoffDirectVideo(frame, directTarget, sizeBytes);
    }
    height = action === "4k" ? 2160 : 1080;
  }

  if (height !== undefined) {
    if (frame.private) {
      return { ok: false, message: "Automatic format probing is disabled in private windows." };
    }
    if (!native.state.connected) await native.ensureConnected(2500);
    const active = startOrReuseProbe(frame, url, false, 30_000);
    if (!active) {
      return {
        ok: false,
        message: native.state.connected ? "Too many probes in progress. Try again shortly." : "SlipStream desktop is disconnected.",
      };
    }
    const response = await active.response;
    if (!response || response.type !== "media_probed") {
      return response?.type === "error" ? result(response, ["media_probed"]) : { ok: false, message: "SlipStream returned no formats." };
    }
    formatId = height > 0 ? selectPillFormatId(response.probe, height) : "best";
    if (!formatId) return { ok: false, message: "That quality is unavailable. Open the format picker for more options." };
  }
  if (formatId !== undefined && !validFormatId(formatId)) return { ok: false, message: "Invalid media format." };
  const mediaTarget = httpUrl(url);
  const mediaHeaders = frame.private
    ? {}
    : mediaTarget
      ? buildMediaHeaders(frame, mediaTarget)
      : network.mediaHeaders(tabId, url, tabUrl, frameId, page.href);
  return result(await native.send({
    type: "add_media_download",
    request: {
      url, format_id: formatId, audio_only_preset: audio,
      embed_subtitles_langs: [], lossless_remux: !audio, normalize_audio: false,
      headers: mediaHeaders,
    },
  }), ["transfer_created", "ack"]);
}

const actions = new Set<MediaAction>(["4k", "1080p", "mp3_320", "flac", "subtitles_only", "thumbnail_only", "picker", "playlist", "pause-site", "mute", "links"]);
function isMediaAction(value: unknown): value is MediaAction {
  return typeof value === "string" && (actions.has(value as MediaAction)
    || (value.startsWith("format:") && validFormatId(value.slice(7)))
    || (value.startsWith("hls:") && value.length <= 8196 && !!httpUrl(value.slice(4)))
    || (value.startsWith("direct:") && value.length <= 8199 && !!httpUrl(value.slice(7))));
}

api.runtime.onMessage.addListener((message: BrowserMessage, sender, reply) => {
  if (sender.id !== api.runtime.id || !message || typeof message !== "object") return;
  const frame = getFrame(sender);

  if (message.kind === "frame-reset" && frame) {
    clearFrame(frame.tabId, frame.frameId === 0 ? undefined : frame.frameId);
    reply({ ok: true });
    return;
  }
  if ((message.kind === "bypass" && frame || message.kind === "alt" && frame?.frameId === 0) && typeof message.held === "boolean") {
    setBypassHeld(frame.tabId, frame.frameId, message.held);
    reply({ ok: true });
    return;
  }
  if (message.kind === "stream" && frame) {
    const stream = observedStream(frame);
    const formats: PillFormat[] | undefined = stream?.variants?.length
      ? stream.variants.map(({ url, label }) => ({ id: ("hls:" + url) as MediaAction, label }))
      : stream?.kind === "direct"
        ? [directStreamChoice(stream.url, stream.mime, stream.sizeBytes)]
        : undefined;
    reply({
      url: stream?.url,
      formats,
      childActive: frame.frameId === 0 && childPlayers.has(frame.tabId),
      tabOrigin: frame.frameId === 0 ? undefined : httpUrl(frame.tabUrl)?.origin,
      pausedSites: [...pausedSites()],
    });
    return;
  }

  if (message.kind === "magnet-click") {
    void Promise.all([settingsReady, pausedSiteStore.ready]).then(async () => {
      const magnet = typeof message.url === "string" ? magnetUri(message.url) : undefined;
      if (!frame || !magnet) return { handled: false };
      if (blockedSite(frame.page, settings, pausedSites()) || blockedSite(httpUrl(frame.tabUrl), settings, pausedSites())) {
        return { handled: false, reason: "excluded" };
      }
      if (!settings.enabled || !settings.interceptMagnets) return { handled: false };
      const handoff = await native.send({ type: "open_desktop_window", open_picker_url: magnet });
      return { handled: handoff.type === "ack" && handoff.ok === true };
    }).then(reply, () => reply({ handled: false }));
    return true;
  }

  const fromPopup = sender.url?.split(/[?#]/, 1)[0] === popupUrl;
  if (fromPopup && message.kind === "wake") {
    native.wake();
    reply({ ok: true, state: native.state, pausedSites: [...pausedSites()] });
    return;
  }
  let response: Promise<ActionResult> | undefined;
  if (message.kind === "media" && frame && isMediaAction(message.action) && typeof message.url === "string") {
    response = settingsReady.then(() => mediaAction(
      message.action, message.url, Array.isArray(message.links) ? message.links : [], frame, message.embedded === true,
    ));
  } else if (message.kind === "pill-open" && frame && !frame.private) {
    response = settingsReady.then(() => pillOpen(frame, message));
  } else if (message.kind === "pill-spot" && frame && !frame.private) {
    response = siteSpot(frame, message.spot);
  } else if (fromPopup && message.kind === "desktop") {
    const request = message.request;
    if (request?.type === "open_desktop_window") {
      response = native.send({ type: request.type }).then((res) => result(res, ["ack"]));
    } else if ((request?.type === "pause_transfer" || request?.type === "resume_transfer")
      && typeof request.transfer_id === "string") {
      response = native.send({ type: request.type, transfer_id: request.transfer_id }).then((res) => result(res, ["ack"]));
    }
  } else if (fromPopup && ["toggle-site", "toggle-pause-site", "find-images", "diagnostic"].includes(message.kind)) {
    response = (async () => {
      const [tab] = await api.tabs.query({ active: true, currentWindow: true });
      const page = httpUrl(tab?.url);
      if (tab?.id === undefined || !page) return { ok: false, message: "No web page is open." };
      if (message.kind === "diagnostic") return { ok: true, message: diagnostics.get(tab.id) };
      if (message.kind === "find-images") {
        const images = await api.tabs.sendMessage(tab.id, { kind: "collect-images" }, { frameId: 0 });
        return grabLinks(Array.isArray(images) ? images : [], page, tab);
      }
      if (!canUseSiteStorage(api.extension?.inIncognitoContext, tab.incognito)) {
        return { ok: false, message: "Settings cannot be changed from a private window." };
      }
      if (message.kind === "toggle-pause-site") {
        const next = await updatePausedSites((current) => togglePausedSite(current, page));
        const paused = matchesSite(page, next);
        return {
          ok: true,
          paused,
          pausedSites: next,
          message: paused ? "Paused on this site until browser closes." : "Resumed on this site.",
        };
      }
      await updateSettings((current) => toggleExcludedSite(current, page));
      const excluded = settings.excludedSites.includes(page.hostname.replace(/\.$/, ""));
      return { ok: true, excluded, message: excluded ? "Site excluded." : "Site exclusion removed." };
    })();
  } else if (fromPopup && message.kind === "share-cookies" && typeof message.enabled === "boolean") {
    response = (async () => {
      const [tab] = await api.tabs.query({ active: true, currentWindow: true });
      if (!canUseSiteStorage(api.extension?.inIncognitoContext, tab?.incognito)) {
        return { ok: false, message: "Cookie sharing cannot be changed from a private window." };
      }
      const granted = message.enabled && (await api.permissions?.contains(cookiePermission).catch(() => false)) === true;
      await updateSettings((current) => ({ ...current, shareCookies: granted }));
      if (!message.enabled) await api.permissions?.remove(cookiePermission).catch(() => false);
      return { ok: !message.enabled || granted, message: granted ? "Cookie sharing enabled."
        : message.enabled ? "Cookie permission was declined." : "Cookie sharing disabled." };
    })();
  } else if (fromPopup && message.kind === "save-settings") {
    response = (async () => {
      const [activeTab] = sender.tab ? [sender.tab] : await api.tabs.query({ active: true, currentWindow: true });
      if (!canUseSiteStorage(api.extension?.inIncognitoContext, sender.tab?.incognito ?? activeTab?.incognito)) {
        return { ok: false, message: "Settings cannot be changed from an incognito window." };
      }
      await updateSettings((current) => ({ ...readSettings(message.settings), shareCookies: current.shareCookies }));
      return { ok: true, message: "Settings saved." };
    })();
  } else if (fromPopup && message.kind === "refresh" && typeof message.id === "string" && typeof message.transferId === "string") {
    const senderIncognito = Boolean(api.extension?.inIncognitoContext || sender.tab?.incognito);
    response = refreshDownload(message.id, message.transferId, senderIncognito);
  }
  if (!response) return;
  void response.then(reply, () => reply({ ok: false, message: "SlipStream could not complete the request." }));
  return true;
});

const REFRESH_TTL = 5 * 60_000;
type RefreshIntent = { url: string; tabId?: number; origin?: string; incognito?: boolean; expires: number };

async function refreshDownload(id: string, transferId: string, senderIncognito: boolean): Promise<ActionResult> {
  const key = refreshKey(id);
  const entry = (await api.storage.session.get(key))[key] as RefreshIntent | undefined;
  if (!entry || Date.now() > entry.expires) return { ok: false, message: "This refresh link expired. Open it again from the context menu." };
  if (Boolean(entry.incognito) !== senderIncognito) {
    return { ok: false, message: "This refresh link belongs to a different browsing context." };
  }
  const target = httpUrl(entry.url);
  if (!target) return { ok: false, message: "This refresh link is invalid." };
  const transfer = native.state.batch?.transfers.find((item) => item.id === transferId && isRefreshableHttpTransfer(item));
  if (!transfer) return { ok: false, message: "Select an active or failed HTTP transfer to refresh." };
  const tab = entry.tabId === undefined ? undefined : await api.tabs.get(entry.tabId).catch(() => undefined);
  const tabInScope = entry.origin === httpUrl(tab?.url)?.origin ? tab : undefined;
  const context = httpHandoffContext(target, tabInScope, tabReferrer(target, tabInScope));
  if (!senderIncognito && entry.origin === target.origin) {
    const browser = await replayContext(target, target, undefined, httpUrl(tabInScope?.url), tabInScope);
    const cookie = browser.cookies?.find(({ url }) => url === target.href);
    if (cookie) context.headers.Cookie = cookie.value;
  }
  const response = result(await native.send({ type: "refresh_download_url", request: {
    transfer_id: transferId, new_url: target.href, ...context,
  } }), ["ack"]);
  if (response.ok) await api.storage.session.remove(key);
  return response;
}

api.runtime.onInstalled.addListener(() => {
  void api.contextMenus.removeAll().then(() => {
    api.contextMenus.create({ id: "download", title: "Download with SlipStream", contexts: ["link", "video", "audio"] });
    api.contextMenus.create({ id: "links", title: "Download all links", contexts: ["page", "link", "frame"] });
    api.contextMenus.create({ id: "selected-links", title: "Download selected links", contexts: ["selection"] });
    api.contextMenus.create({ id: "page-images", title: "Find images on this page", contexts: ["page", "image", "frame"] });
    api.contextMenus.create({ id: "refresh", title: "Refresh expired link", contexts: ["link", "video", "audio"] });
  }).catch(report);
});

function buildContextMenuMediaHeaders(
  target: URL,
  page: URL | undefined,
  tab: StoreTab | undefined,
  frameId: number,
): Record<string, string> | undefined {
  if (!canUseSiteStorage(api.extension?.inIncognitoContext, tab?.incognito)) return undefined;
  if (page && tab?.id !== undefined && tab.url) {
    const headers = buildMediaHeaders({
      page,
      tabId: tab.id,
      tabUrl: tab.url,
      frameId,
      cookieStoreId: tab.cookieStoreId,
      private: false,
      tab,
    }, target);
    return Object.keys(headers).length ? headers : undefined;
  }
  const headers: Record<string, string> = {};
  const downgrade = page?.protocol === "https:" && target.protocol === "http:";
  if (page && !downgrade) {
    const clean = new URL(page.href);
    clean.hash = "";
    headers.Referer = target.origin === page.origin ? clean.href : `${page.origin}/`;
    headers.Origin = page.origin;
  }
  const userAgent = typeof navigator === "undefined" ? undefined : navigator.userAgent;
  if (!isYouTubeHostname(target.hostname) && userAgent?.trim() && !/[\u0000-\u001f\u007f]/.test(userAgent)) {
    headers["User-Agent"] = userAgent;
  }
  headers["Accept-Language"] = "en-US,en;q=0.9";
  return headers;
}

api.contextMenus.onClicked.addListener((info, tab) => {
  void (async () => {
    const rawLink = info.linkUrl ?? info.srcUrl;
    const url = httpUrl(rawLink);
    const magnet = info.menuItemId === "download" ? magnetUri(info.linkUrl) : undefined;
    const page = httpUrl(info.frameUrl ?? info.pageUrl);
    const tabInScope = page && page.origin === httpUrl(tab?.url)?.origin ? tab : undefined;
    if (info.menuItemId === "download" && magnet) {
      await settingsReady;
      if (native.state.connected || await native.ensureConnected()) {
        await native.send({ type: "open_desktop_window", open_picker_url: magnet });
      }
    } else if (info.menuItemId === "download" && url) {
      const frameId = Math.max(0, info.frameId ?? 0);
      const privateContext = !canUseSiteStorage(api.extension?.inIncognitoContext, tab?.incognito);
      const observed = !privateContext && page && tab?.id !== undefined && tab.url
        ? network.stream(tab.id, tab.url, frameId, page.href, url.href)
        : undefined;
      const isObservedManifest = observed?.url === url.href && isManifest(url, observed.mime);
      if (isManifest(url, "") || isObservedManifest || isKnownVideoPage(url.href) || isPlaylistPage(url.href)) {
        await settingsReady;
        if (native.state.connected || await native.ensureConnected()) {
          const headers = buildContextMenuMediaHeaders(url, page, tab as StoreTab | undefined, frameId);
          await native.send({
            type: "open_desktop_window",
            open_picker_url: url.href,
            ...(headers ? { headers } : {}),
          });
        }
      } else {
        const browser = await replayContext(url, url, undefined, page, tab);
        await handoffHttp(url, httpHandoffContext(url, tabInScope, safeReferrer(url, page)), undefined, undefined, browser);
      }
    } else if (["links", "selected-links", "page-images"].includes(String(info.menuItemId)) && tab?.id !== undefined) {
      if (page) {
        const kind = info.menuItemId === "selected-links" ? "collect-selected" : info.menuItemId === "page-images" ? "collect-images" : "collect-links";
        const links = await api.tabs.sendMessage(tab.id, { kind }, { frameId: info.frameId ?? 0 });
        if (Array.isArray(links)) {
          const outcome = await grabLinks(links, page, tab);
          if (outcome.message) diagnostics.set(tab.id, outcome.message);
        }
      }
    } else if (info.menuItemId === "refresh" && url) {
      const id = crypto.randomUUID();
      const incognito = Boolean(api.extension?.inIncognitoContext || tab?.incognito);
      const intent: RefreshIntent = {
        url: url.href, tabId: tabInScope?.id, origin: page?.origin, incognito, expires: Date.now() + REFRESH_TTL,
      };
      const key = refreshKey(id);
      await api.storage.session.set({ [key]: intent });
      api.alarms.create(key, { when: intent.expires });
      const targetUrl = popupUrl + "?refresh=" + id;
      try {
        await api.tabs.create({ url: targetUrl, ...(tab?.windowId !== undefined && { windowId: tab.windowId }) });
      } catch {
        if (incognito) {
          await api.storage.session.remove(key);
          if (tab?.id !== undefined) diagnostics.set(tab.id, "Open the extension's refresh page in the same private window or refresh the link in SlipStream.");
          return;
        }
        await api.tabs.create({ url: targetUrl });
      }
    }
  })().catch(report);
});

api.alarms.onAlarm.addListener(({ name }) => {
  if (name.startsWith("refresh:")) void api.storage.session.remove(name).catch(report);
});
