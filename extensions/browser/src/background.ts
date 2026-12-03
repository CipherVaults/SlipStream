import type { BrowserHandoff, BrowserLink, NativeBridgeResponse } from "@slipstream/ipc-types";
import { browserHandoff, cleanUrl, DownloadTraces, scopedCookie } from "./shared/handoff";
import { isInlineOpen } from "./shared/pageTools";
import { extension as api } from "./shared/browser";
import {
  blockedSite, canAttributeTab, defaults, downloadLinks, httpUrl, magnetUri, matchesSite,
  interceptionReason, isYouTubeHostname, readSettings, safeFilename, toggleExcludedSite, type InterceptionSettings,
} from "./shared/downloads";
import { NativeClient } from "./shared/native";
import { isPublicHttpUrl, ObservedNetwork } from "./shared/network";
import {
  APPEARANCE_KEY, canUseSiteStorage, formatBytes, isRefreshableHttpTransfer, PILL_SPOTS_KEY, PLAYER_PORT,
  readPillSpot, readState, rememberPillSpot, SETTINGS_KEY, STATE_KEY, toolbarBadge,
  type ActionResult, type BrowserMessage, type MediaAction, type PillFormat, type PillFormatsMessage,
} from "./shared/state";
import {
  isDirectMediaUrl, isHls, isKnownVideoPage, isManifest, isMediaStream, isPlaylistPage,
  mediaLength, mediaMime, parseContentRangeTotal, parseHlsMaster, probeFormats, selectPillFormatId, validFormatId,
} from "./shared/streams";

const popupUrl = api.runtime.getURL("popup.html");
const refreshKey = (id: string) => "refresh:" + id;
const network = new ObservedNetwork();
const traces = new DownloadTraces();
const topRequests = new Map<number, string>();
const diagnostics = new Map<number, string>();
const heldAlt = new Set<number>();
let settings = defaults;
let settingsWrites: Promise<unknown> = Promise.resolve();
const settingsReady = api.storage.local.get(SETTINGS_KEY).then((values) => {
  settings = readSettings(values[SETTINGS_KEY]);
  updateBadge();
}).catch(report);
api.storage.onChanged.addListener((values, area) => {
  if (area === "local" && SETTINGS_KEY in values) {
    settings = readSettings(values[SETTINGS_KEY].newValue);
    updateBadge();
  }
});

let appearance = "";
let stateWrites: Promise<unknown> = Promise.resolve();
const native = new NativeClient((state) => {
  network.prune();
  updateBadge();
  stateWrites = stateWrites.then(async () => {
    await api.storage.session.set({ [STATE_KEY]: state });
    const { theme, accent } = state;
    if (appearance !== theme + accent) {
      await api.storage.local.set({ [APPEARANCE_KEY]: { theme, accent } });
      appearance = theme + accent;
    }
  }).catch(report);
});
stateWrites = api.storage.session.get(STATE_KEY).then((values) => {
  const previous = readState(values[STATE_KEY]);
  if (previous.connected && !native.state.connected) {
    return api.storage.session.set({ [STATE_KEY]: { ...previous, connected: false } });
  }
}).catch(report);

function report(error: unknown): void {
  console.warn("SlipStream extension:", error);
}

api.alarms.onAlarm.addListener(({ name }) => {
  if (name === "slipstream-connect") {
    network.prune();
    native.start();
  }
});
api.alarms.create("slipstream-connect", { periodInMinutes: 1 });
native.start();
updateBadge();

function updateBadge(): void {
  const badge = toolbarBadge(native.state, settings.enabled);
  void api.action?.setBadgeText({ text: badge.text }).catch(report);
  void api.action?.setBadgeBackgroundColor({ color: badge.color }).catch(report);
}

type Frame = {
  page: URL;
  tabId: number;
  tabUrl: string;
  frameId: number;
  documentId?: string;
  cookieStoreId?: string;
  private: boolean;
};
type Probe = { frame: Frame; expires: number; controller: AbortController; response: Promise<NativeBridgeResponse>; settled: boolean };
const probes = new Map<string, Probe>();
const childPlayers = new Map<number, Set<chrome.runtime.Port>>();
const hlsRequests = new Map<string, AbortController>();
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
  if (frameId === undefined || frameId === 0) heldAlt.delete(tabId);
  network.clear(tabId, frameId);
  tabLookups.delete(tabId);
  for (const [key, probe] of probes) {
    if (probe.frame.tabId === tabId && (frameId === undefined || probe.frame.frameId === frameId)) {
      probes.delete(key);
      probe.controller.abort();
    }
  }
  const prefix = frameId === undefined ? tabId + ":" : tabId + ":" + frameId + ":";
  for (const [key, controller] of hlsRequests) {
    if (key.startsWith(prefix)) {
      hlsRequests.delete(key);
      controller.abort();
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
  traces.sent(details.requestId, details.url, details.requestHeaders ?? []);
  const origin = details as typeof details & RequestOrigin;
  if (details.tabId < 0 || origin.incognito || !details.requestHeaders?.length || !requestPage(origin)) return;
  void observedTab(details.tabId).then((tab) => {
    if (tab?.url) network.recordHeaders(origin, details.requestHeaders ?? [], tab.url);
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
function readHls(stream: Stream): void {
  const { tabId, frameId, url } = stream;
  const key = tabId + ":" + frameId + ":" + url;
  if (!isPublicHttpUrl(url) || hlsRequests.has(key) || hlsRequests.size >= 3) return;
  const controller = new AbortController();
  hlsRequests.set(key, controller);
  void fetchManifest(url, controller.signal, stream.origin).then((manifest) => {
    if (!manifest || hlsRequests.get(key) !== controller) return;
    const { text, finalUrl } = manifest;
    const variants = parseHlsMaster(text, finalUrl).slice(0, 20);
    const separateAudio = text.split(/\r?\n/).some((line) =>
      /^\s*#EXT-X-MEDIA:/.test(line) && /\bTYPE=AUDIO\b/.test(line) && /\bURI\s*=/.test(line));
    if (variants.length && network.setHlsVariants(stream, variants, separateAudio)) notifyStream(tabId, frameId);
  }).catch(() => {}).finally(() => {
    if (hlsRequests.get(key) === controller) hlsRequests.delete(key);
  });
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
    if (network.recordStream(origin, tab.url, headers)) notifyStream(details.tabId, Math.max(0, details.frameId));
  }).catch(() => {});
  return undefined;
}, webFilter, ["responseHeaders"]);

type StoreTab = chrome.tabs.Tab & { cookieStoreId?: string };

async function replayContext(
  initial: URL, final: URL, trace: ReturnType<DownloadTraces["take"]>, site: URL | undefined,
  tab: StoreTab | undefined, privateContext = false, storeId?: string, isSubresource = false,
): Promise<BrowserHandoff> {
  const privateWindow = !!(privateContext || tab?.incognito || api.extension?.inIncognitoContext
    || storeId?.startsWith("firefox-private"));
  if (privateWindow && !tab?.incognito && !storeId?.startsWith("firefox-private")) storeId = undefined;
  if (!privateWindow || tab?.incognito) storeId ??= tab?.cookieStoreId;
  if (!storeId && tab?.id !== undefined && (!privateWindow || tab.incognito) && api.cookies?.getAllCookieStores) {
    const stores = await api.cookies.getAllCookieStores().catch(() => []);
    storeId = stores.find(({ tabIds }) => tabIds.includes(tab.id!))?.id;
  }
  const topSite = cleanUrl(tab?.url) ?? site;
  return browserHandoff(initial, final, trace, site, { storeId, privateWindow, topSite, firefox, isSubresource },
    (query) => (tab || storeId) && api.cookies?.getAll ? api.cookies.getAll(query) : Promise.resolve([]));
}

function safeReferrer(target: URL, page?: URL): URL | undefined {
  if (!page || page.protocol === "https:" && target.protocol === "http:") return;
  return page.origin === target.origin ? page : new URL(page.origin);
}

async function interceptInline(details: RequestOrigin & {
  url: string; requestId: string; tabId: number; frameId: number; parentFrameId?: number; type: string;
  method: string; responseHeaders?: { name: string; value?: string }[];
}): Promise<void> {
  if (!settings.interceptInlineOpen || details.method !== "GET") return;
  const url = cleanUrl(details.url);
  if (!url) return;
  const trace = traces.byRequest(details.requestId);
  if (trace?.post) return;
  const initial = cleanUrl(trace?.hops[0]) ?? url;
  const tab = await api.tabs.get(details.tabId).catch(() => undefined);
  if (!tab || blockedSite(cleanUrl(tab.url), settings)) return;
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
    settings, { connected: native.state.connected || await native.ensureConnected(), altHeld: heldAlt.has(details.tabId), tabUrl: tab.url });
  if (why) {
    diagnostics.set(details.tabId, why);
    return;
  }
  const context = httpHandoffContext(initial, tab, safeReferrer(initial, source), false);
  const browser = await replayContext(initial, url, trace, source, tab, !!details.incognito, undefined, !top);
  if (top && !currentRequest()) return;
  const accepted = result(await handoffHttp(initial, context, safeFilename(url.pathname), size, browser));
  if (!accepted.ok) {
    diagnostics.set(details.tabId, "Desktop did not accept the inline file");
    return;
  }
  diagnostics.delete(details.tabId);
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

function httpHandoffContext(url: URL, tab: chrome.tabs.Tab | undefined, fallback?: URL, allowCookie = true) {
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
  if (!allowCookie || httpUrl(referrer)?.origin !== url.origin) delete headers.Cookie;
  return { headers, referrer };
}

function tabReferrer(url: URL, tab: chrome.tabs.Tab | undefined): URL | undefined {
  const page = httpUrl(tab?.url);
  // A tab URL can contain private paths and queries. Cross-origin fallback needs only the origin.
  return page && (page.origin === url.origin ? page : new URL(page.origin));
}

function handoffHttp(
  url: URL,
  context: ReturnType<typeof httpHandoffContext>,
  filename?: string,
  expectedSizeBytes?: number,
  browser?: BrowserHandoff,
): Promise<NativeBridgeResponse> {
  return native.send({
    type: "add_http_download",
    request: {
      url: url.href,
      filename,
      browser,
      ...context,
      ...(typeof expectedSizeBytes === "number" && Number.isFinite(expectedSizeBytes) && expectedSizeBytes > 0
        ? { expected_size_bytes: Math.floor(expectedSizeBytes) }
        : {}),
    },
  });
}

const handledDownloads = new Set<number>();

async function tryInterceptDownload(
  current: chrome.downloads.DownloadItem,
  isExpired?: () => boolean,
): Promise<boolean> {
  await settingsReady;
  const [active] = await api.tabs.query({ active: true, lastFocusedWindow: true });
  const download = current as typeof current & { cookieStoreId?: string };
  const tabContext = active as (typeof active & { cookieStoreId?: string }) | undefined;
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
  const why = interceptionReason(current, settings, {
    connected,
    altHeld: sourceTab?.id !== undefined && heldAlt.has(sourceTab.id),
    tabUrl: sourceTab?.url,
  });
  if (why || !initial || !final) {
    setReason(why ?? "Unsupported URL");
    return false;
  }
  if (trace?.post && trace.body === undefined) {
    setReason("Form upload or unavailable POST body");
    return false;
  }
  const referrer = cleanUrl(current.referrer) ?? trace?.page;
  const browser = await replayContext(initial, final, trace, referrer, sourceTab, !!current.incognito, download.cookieStoreId);
  if (isExpired?.()) return false;
  const context = httpHandoffContext(initial, sourceTab, safeReferrer(initial, referrer), false);
  const response = await handoffHttp(initial, context, safeFilename(current.filename), current.fileSize, browser);
  const accepted = !isExpired?.() && result(response).ok;
  setReason(accepted ? undefined : "Desktop did not accept the download");
  return accepted;
}

if (api.downloads.onDeterminingFilename) {
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    let suggested = false;
    let expired = false;
    const finishSuggest = () => {
      if (suggested) return;
      suggested = true;
      clearTimeout(safetyTimer);
      try {
        suggest();
      } catch {
        // Ignore if Chromium already finalized the download.
      }
    };
    const safetyTimer = setTimeout(() => {
      expired = true;
      finishSuggest();
    }, 3500);
    if (handledDownloads.has(item.id)) {
      finishSuggest();
      return true;
    }
    handledDownloads.add(item.id);
    void (async () => {
      try {
        const intercepted = await tryInterceptDownload(item, () => expired);
        if (expired) return;
        finishSuggest();
        if (intercepted) {
          const canceled = await api.downloads.cancel(item.id).then(() => true, () => false);
          if (canceled && api.downloads.erase) {
            await api.downloads.erase({ id: item.id }).catch(() => {});
          }
        }
      } catch (error) {
        report(error);
        finishSuggest();
      } finally {
        handledDownloads.delete(item.id);
      }
    })();
    return true;
  });
}

api.downloads.onCreated.addListener((item) => {
  if (api.downloads.onDeterminingFilename) return;
  if (handledDownloads.has(item.id)) return;
  handledDownloads.add(item.id);
  void (async () => {
    try {
      await settingsReady;
      const [current] = await api.downloads.search({ id: item.id });
      if (!current || current.state !== "in_progress" || current.paused) return;
      const intercepted = await tryInterceptDownload(current);
      if (intercepted) {
        const canceled = await api.downloads.cancel(item.id).then(() => true, () => false);
        if (canceled && api.downloads.erase) {
          await api.downloads.erase({ id: item.id }).catch(() => {});
        }
      }
    } catch (error) {
      report(error);
    } finally {
      handledDownloads.delete(item.id);
    }
  })();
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
      if (!response.ok) return response;
    }
    return { ok: true };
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

function observedStream(frame: Frame): Stream | undefined {
  if (!frame.private) return network.stream(frame.tabId, frame.tabUrl, frame.frameId, frame.page.href);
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
  if (!url || url.href.length > MAX_URL_LENGTH || blockedSite(url, settings)) return;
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
  const extMatch = parsed ? /\.([a-z0-9]+)$/i.exec(parsed.pathname)?.[1]?.toUpperCase() : undefined;
  const mimeExt = mime.startsWith("video/") || mime.startsWith("audio/")
    ? mime.split("/")[1]?.replace(/^x-/, "").replace("matroska", "mkv").replace("quicktime", "mov").toUpperCase()
    : undefined;
  const container = extMatch || mimeExt || "VIDEO";
  const sub = sizeBytes && sizeBytes > 0 ? `${container} · ${formatBytes(sizeBytes)}` : container;
  return { id: `direct:${url}`, label: "Download Video", sub };
}

async function handoffDirectVideo(frame: Frame, target: URL, sizeBytes?: number): Promise<ActionResult> {
  if (blockedSite(target, settings)) {
    return { ok: false, message: "SlipStream is disabled for this site." };
  }
  const headers = buildMediaHeaders(frame, target);
  const downgrade = frame.page.protocol === "https:" && target.protocol === "http:";
  const captured = frame.private ? {} : network.headers(frame.tabId, target.href, frame.tabUrl);
  if (!frame.private && !downgrade && frame.page.origin === target.origin && captured.Cookie) {
    headers.Cookie = captured.Cookie;
  } else if (!frame.private && !downgrade && !frame.cookieStoreId?.startsWith("firefox-private")) {
    const cookie = await scopedCookie((query) => api.cookies?.getAll ? api.cookies.getAll(query) : Promise.resolve([]), target,
      { storeId: frame.cookieStoreId, site: frame.page, isSubresource: true, strict: frame.page.origin === target.origin, firefox });
    if (cookie) headers.Cookie = cookie;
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
      ...(playlist ? { playlist: true } : {}),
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

function pillOpen(frame: Frame, message: Extract<BrowserMessage, { kind: "pill-open" }>): ActionResult {
  const stream = observedStream(frame);
  const url = parseMediaTarget(frame, message.url, stream, message.embedded === true);
  if (frame.private || !url || (message.requestId !== undefined && !Number.isSafeInteger(message.requestId)) || blockedSite(frame.page, settings)
    || blockedSite(httpUrl(frame.tabUrl), settings) || blockedSite(url, settings)) return { ok: false };
  if (stream?.frameId === frame.frameId && stream.url === url.href && isHls(url, stream.mime)) {
    if (!stream.variants) readHls(stream);
    return { ok: true };
  }
  const streamAllowed = stream?.kind === "direct" && !blockedSite(httpUrl(stream.url), settings)
    && (stream.url === url.href || (url.href === frame.page.href && !isKnownVideoPage(url.href)));
  const directTarget = streamAllowed
    ? { url: stream!.url, mime: stream!.mime, sizeBytes: stream!.sizeBytes }
    : isDirectMediaUrl(url.href)
      ? { url: url.href, mime: "", sizeBytes: undefined }
      : undefined;
  const directChoice = directTarget ? directStreamChoice(directTarget.url, directTarget.mime, directTarget.sizeBytes) : undefined;
  if (directChoice) {
    const immediate: PillFormatsMessage = {
      kind: "pill-formats",
      url: url.href,
      requestId: message.requestId,
      formats: [directChoice],
      isPlaylist: false,
    };
    postToFrame(frame.tabId, frame.frameId, immediate, frame.documentId);
  }
  const playlist = message.isPlaylist === true && isPlaylistPage(url.href);
  const key = probeKey(frame, url.href, playlist);
  const active = startOrReuseProbe(frame, url.href, playlist, 12_000);
  if (!active) return { ok: Boolean(directChoice) };
  void active.response.then((response) => {
    if (probes.get(key) !== active || !response || response.type !== "media_probed") return;
    const formats = probeFormats(response.probe);
    if (!formats.length && directChoice) return;
    const mergedFormats = directChoice ? [directChoice, ...formats] : formats;
    const update: PillFormatsMessage = {
      kind: "pill-formats", url: url.href, requestId: message.requestId,
      formats: mergedFormats, isPlaylist: playlist || response.probe.is_playlist,
    };
    postToFrame(frame.tabId, frame.frameId, update, frame.documentId);
  }).catch(() => {});
  return { ok: true };
}

async function mediaAction(action: MediaAction, source: string, links: unknown[], frame: Frame, embedded = false): Promise<ActionResult> {
  const { page, tabId, tabUrl, frameId } = frame;
  if (action === "mute") {
    if (frame.private) return { ok: false };
    await updateSettings((current) => matchesSite(page, current.mutedSites)
      ? current : { ...current, mutedSites: [...current.mutedSites, page.hostname] });
    return { ok: true };
  }
  if ([page, httpUrl(tabUrl)].some((url) => blockedSite(url, settings))) {
    return { ok: false, message: "SlipStream is disabled for this site." };
  }
  if (action === "links") return grabLinks(links);
  if (source.length > MAX_URL_LENGTH) return { ok: false, message: "Media URL is too long." };
  const observed = observedStream(frame);
  const parsedSource = source ? parseMediaTarget(frame, source, observed, embedded) : undefined;
  if (source && !parsedSource) return { ok: false, message: "SlipStream cannot use this media URL." };
  let url = parsedSource?.href ?? observed?.url ?? page.href;
  if (url.length > MAX_URL_LENGTH) return { ok: false, message: "Media URL is too long." };
  if (blockedSite(httpUrl(url), settings)) return { ok: false, message: "SlipStream is disabled for this site." };
  if (action === "picker" || action === "playlist") {
    const targetUrl = httpUrl(url);
    const headers = !frame.private && targetUrl ? buildMediaHeaders(frame, targetUrl) : undefined;
    return result(await native.send({
      type: "open_desktop_window",
      open_picker_url: url,
      ...(headers && Object.keys(headers).length ? { headers } : {}),
    }), ["ack"]);
  }
  if (action.startsWith("direct:")) {
    const directUrl = httpUrl(action.slice("direct:".length));
    if (!directUrl || blockedSite(directUrl, settings)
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
    if (!variant || blockedSite(httpUrl(variant.url), settings)) return { ok: false, message: "That stream quality is unavailable." };
    if (observed?.separateAudio) height = variant.height ?? 0;
    else url = variant.url;
  } else if (action === "4k" || action === "1080p") {
    if (frame.private) {
      return { ok: false, message: "Automatic format probing is disabled in private windows." };
    }
    const useObservedDirect = observed?.kind === "direct" && !blockedSite(httpUrl(observed.url), settings)
      && (observed.url === url || (url === page.href && !isKnownVideoPage(url)));
    const directTarget = useObservedDirect
      ? httpUrl(observed!.url)
      : isDirectMediaUrl(url)
        ? httpUrl(url)
        : undefined;
    if (directTarget && !blockedSite(directTarget, settings)) {
      const sizeBytes = useObservedDirect ? observed!.sizeBytes : undefined;
      return handoffDirectVideo(frame, directTarget, sizeBytes);
    }
    height = action === "4k" ? 2160 : 1080;
  }

  if (height !== undefined) {
    if (frame.private) {
      return { ok: false, message: "Automatic format probing is disabled in private windows." };
    }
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

const actions = new Set<MediaAction>(["4k", "1080p", "mp3_320", "flac", "picker", "playlist", "mute", "links"]);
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
  if (message.kind === "alt" && frame?.frameId === 0 && typeof message.held === "boolean") {
    if (message.held) heldAlt.add(frame.tabId);
    else heldAlt.delete(frame.tabId);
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
    });
    return;
  }

  if (message.kind === "magnet-click") {
    void settingsReady.then(async () => {
      const magnet = typeof message.url === "string" ? magnetUri(message.url) : undefined;
      if (!frame || !magnet) return { handled: false };
      if (blockedSite(frame.page, settings) || blockedSite(httpUrl(frame.tabUrl), settings)) {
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
    reply({ ok: true, state: native.state });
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
  } else if (fromPopup && ["toggle-site", "find-images", "diagnostic"].includes(message.kind)) {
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
      await updateSettings((current) => toggleExcludedSite(current, page));
      const excluded = settings.excludedSites.includes(page.hostname.replace(/\.$/, ""));
      return { ok: true, excluded, message: excluded ? "Site excluded." : "Site exclusion removed." };
    })();
  } else if (fromPopup && message.kind === "save-settings") {
    response = (async () => {
      const [activeTab] = sender.tab ? [sender.tab] : await api.tabs.query({ active: true, currentWindow: true });
      if (!canUseSiteStorage(api.extension?.inIncognitoContext, sender.tab?.incognito ?? activeTab?.incognito)) {
        return { ok: false, message: "Settings cannot be changed from an incognito window." };
      }
      await updateSettings(() => readSettings(message.settings));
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
  const response = result(await native.send({ type: "refresh_download_url", request: {
    transfer_id: transferId, new_url: target.href, ...httpHandoffContext(target, tabInScope, tabReferrer(target, tabInScope)),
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
      const browser = await replayContext(url, url, undefined, page, tab);
      await handoffHttp(url, httpHandoffContext(url, tabInScope, safeReferrer(url, page), false), undefined, undefined, browser);
    } else if (["links", "selected-links", "page-images"].includes(String(info.menuItemId)) && tab?.id !== undefined) {
      if (page) {
        const kind = info.menuItemId === "selected-links" ? "collect-selected" : info.menuItemId === "page-images" ? "collect-images" : "collect-links";
        const links = await api.tabs.sendMessage(tab.id, { kind }, { frameId: info.frameId ?? 0 });
        if (Array.isArray(links)) await grabLinks(links, page, tab);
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
        // Chrome spanning mode disallows extension tabs inside incognito windows.
        await api.tabs.create({ url: targetUrl });
      }
    }
  })().catch(report);
});

api.alarms.onAlarm.addListener(({ name }) => {
  if (name.startsWith("refresh:")) void api.storage.session.remove(name).catch(report);
});
