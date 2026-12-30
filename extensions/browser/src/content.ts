import { anchorHref, findAnchorInEvent, isJsPdfViewer, pageImages, selectedLinks } from "./shared/pageTools";
import { extension as api } from "./shared/browser";
import {
  blockedSite, defaults, downloadLinks, httpUrl, isBypassKeyEvent, magnetUri, readPausedSites, readSettings,
  shouldMonitorOrigin, srcsetUrls,
} from "./shared/downloads";
import { createMediaPill, pillAnchor, PILL_HEIGHT, PILL_WIDTH } from "./shared/pill";
import { isPillHost } from "./shared/pillGuard";
import {
  APPEARANCE_KEY, canUseSiteStorage, PAUSED_SITES_KEY, PLAYER_PORT, readAppearance, SETTINGS_KEY,
  type ActionResult, type BrowserMessage, type PillFormat, type PillFormatsMessage, type PillSpot,
} from "./shared/state";
import { isKnownVideoPage, isPlaylistPage, resolveVideoPostUrl, StreamNavigationState, withoutFragment } from "./shared/streams";

type Player = HTMLVideoElement | HTMLIFrameElement;
type Pill = ReturnType<typeof createMediaPill>;
type Entry = {
  pill: Pill;
  corner?: PillSpot;
  url?: string;
  requestId?: number;
  formats?: PillFormat[];
  isPlaylist?: boolean;
};

const topFrame = window === window.top;
const siteStorage = canUseSiteStorage(api.extension?.inIncognitoContext);
const systemTheme = matchMedia("(prefers-color-scheme: dark)");
const pills = new Map<Player, Entry>();
const navigation = new StreamNavigationState(location.href);
const observedPlayers = new Set<Player>();
let dismissed = new WeakMap<Player, string>();
let appearance = readAppearance(undefined);
let settings = defaults;
let pausedSites: string[] = [];
let savedSpot: PillSpot | undefined;
let hlsFormats: PillFormat[] = [];
let playerPort: chrome.runtime.Port | undefined;
let childActive = false;
let privateMuted = false;
let nextRequestId = 0;
let lastStreamRequest = 0;
let scheduled = false;
let bypassHeld = false;
let deleteKeyHeld = false;
let activeBlobPlayer: HTMLVideoElement | undefined;
let optionsReady = false;
let tabOrigin: URL | undefined;
let fallbackMagnetLink: HTMLAnchorElement | undefined;
let lastScan = -Infinity;
let lastMutationLayout = -Infinity;
let needsScan = false;
let videos: HTMLVideoElement[] = [];
let frames: HTMLIFrameElement[] = [];
let roots: ShadowRoot[] = [];
let scanTimer: ReturnType<typeof setTimeout> | undefined;
const postLinks = new WeakMap<HTMLVideoElement, { scan: number; url?: string }>();

function send<T>(message: BrowserMessage): Promise<T> {
  return api.runtime.sendMessage(message);
}

function resolveAttrUrl(raw: string | null): string {
  const trimmed = raw?.trim();
  if (!trimmed) return "";
  try {
    return new URL(trimmed, document.baseURI).href;
  } catch {
    return "";
  }
}

function collectSrcsetUrls(raw: string | null): string[] {
  return srcsetUrls(raw ?? "")
    .map((candidate) => resolveAttrUrl(candidate))
    .filter(Boolean);
}

function collectLinks(): string[] {
  return downloadLinks([
    ...Array.from(document.querySelectorAll("a"), (anchor) => anchorHref(anchor, document.baseURI)),
    ...Array.from(
      document.querySelectorAll<HTMLMediaElement | HTMLSourceElement | HTMLImageElement>("video[src], audio[src], source[src], img[src]"),
      (el) => el.src,
    ),
    ...Array.from(document.querySelectorAll("iframe[src], embed[src]"), (el) => resolveAttrUrl(el.getAttribute("src"))),
    ...Array.from(document.querySelectorAll("object[data]"), (el) => resolveAttrUrl(el.getAttribute("data"))),
    ...Array.from(document.querySelectorAll("[data-src]"), (el) => resolveAttrUrl(el.getAttribute("data-src"))),
    ...Array.from(document.querySelectorAll("[data-href]"), (el) => resolveAttrUrl(el.getAttribute("data-href"))),
    ...Array.from(document.querySelectorAll("[data-url]"), (el) => resolveAttrUrl(el.getAttribute("data-url"))),
    ...Array.from(document.querySelectorAll("img[data-original]"), (el) => resolveAttrUrl(el.getAttribute("data-original"))),
    ...Array.from(document.querySelectorAll("img[srcset], source[srcset], img[data-srcset], source[data-srcset]"), (el) =>
      [...collectSrcsetUrls(el.getAttribute("srcset")), ...collectSrcsetUrls(el.getAttribute("data-srcset"))]).flat(),
  ]);
}

function reportBypass(held: boolean): void {
  if (bypassHeld === held) return;
  bypassHeld = held;
  void send({ kind: "bypass", held }).catch(() => {});
}

function keyEvent(event: KeyboardEvent | MouseEvent): void {
  if (!event.isTrusted) return;
  if ("key" in event && (event.key === "Delete" || event.code === "Delete")) {
    deleteKeyHeld = event.type === "keydown";
  }
  reportBypass(isBypassKeyEvent(event, settings.bypassKey, deleteKeyHeld));
}

addEventListener("keydown", keyEvent, true);
addEventListener("keyup", keyEvent, true);
addEventListener("mousedown", keyEvent, true);
document.addEventListener("click", async (event) => {
  if (event.target === fallbackMagnetLink) {
    fallbackMagnetLink = undefined;
    event.stopImmediatePropagation();
    return;
  }
  if (!event.isTrusted || event.button !== 0 || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey
    || isBypassKeyEvent(event, settings.bypassKey, deleteKeyHeld)) return;
  const anchor = findAnchorInEvent(event);
  if (!anchor || event.defaultPrevented) return;
  const magnet = magnetUri(anchorHref(anchor, document.baseURI));
  if (!magnet) return;
  const page = httpUrl(location.href);
  if (!optionsReady || !settings.enabled || !settings.interceptMagnets || !page || blockedSite(page, settings, pausedSites)
    || (!topFrame && (!tabOrigin || blockedSite(tabOrigin, settings, pausedSites)))) return;

  const fallback = document.createElement("a");
  fallback.href = magnet;
  for (const name of ["target", "rel", "referrerpolicy"]) {
    const value = anchor.getAttribute(name);
    if (value !== null) fallback.setAttribute(name, value);
  }
  event.preventDefault();
  event.stopImmediatePropagation();
  let response: { handled?: boolean } | undefined;
  try {
    response = await send({ kind: "magnet-click", url: magnet });
  } catch {
    // A closed message channel also falls back to browser navigation.
  }
  if (response?.handled === true) return;

  // Scope the bypass to this synthetic click and clear it even if the event never reaches us.
  fallbackMagnetLink = fallback;
  try {
    document.documentElement.append(fallback);
    fallback.click();
  } finally {
    fallbackMagnetLink = undefined;
    fallback.remove();
  }
}, true);
addEventListener("blur", () => {
  deleteKeyHeld = false;
  reportBypass(false);
});
addEventListener("pagehide", () => {
  deleteKeyHeld = false;
  reportBypass(false);
  reportPlayer(false);
});
addEventListener("pageshow", schedule);
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    deleteKeyHeld = false;
    reportBypass(false);
  }
  schedule();
});

function videoFromEvent(event: Event): HTMLVideoElement | undefined {
  const path = typeof event.composedPath === "function" ? event.composedPath() : [event.target];
  for (const node of path) {
    if (node instanceof HTMLVideoElement) return node;
  }
  return event.target instanceof HTMLVideoElement ? event.target : undefined;
}

function updateStream(): void {
  if (optionsReady && (!shouldMonitorOrigin(location.href, settings, pausedSites)
    || (!topFrame && tabOrigin && !shouldMonitorOrigin(tabOrigin, settings, pausedSites)))) return;
  const href = location.href;
  const epoch = navigation.epoch;
  const requestId = ++lastStreamRequest;
  void send<{ url?: string; formats?: PillFormat[]; childActive?: boolean; tabOrigin?: string; pausedSites?: string[] }>({ kind: "stream" }).then((reply) => {
    if (withoutFragment(href) !== withoutFragment(location.href) || epoch !== navigation.epoch || requestId !== lastStreamRequest) return;
    navigation.update(epoch, href, location.href, reply?.url);
    hlsFormats = reply?.formats ?? [];
    tabOrigin = httpUrl(reply?.tabOrigin);
    if (Array.isArray(reply?.pausedSites)) pausedSites = readPausedSites(reply.pausedSites);
    if (topFrame && typeof reply?.childActive === "boolean") childActive = reply.childActive;
    if (reply?.url) {
      const blobVideos = videos.filter((video) => video.isConnected && !httpUrl(videoSourceUrl(video)));
      const owner = (activeBlobPlayer?.isConnected && !httpUrl(videoSourceUrl(activeBlobPlayer)) ? activeBlobPlayer : undefined)
        ?? blobVideos.find((video) => !video.paused)
        ?? (blobVideos.length === 1 ? blobVideos[0] : undefined);
      if (owner) navigation.pinPlayerStream(owner, reply.url);
    }
    schedule();
  }).catch(() => {});
}

function syncNavigation(): void {
  if (!navigation.sync(location.href)) return;
  hlsFormats = [];
  activeBlobPlayer = undefined;
  dismissed = new WeakMap();
  for (const [player, entry] of pills) removePill(player, entry);
  void send({ kind: "frame-reset" }).catch(() => {}).then(updateStream);
}

api.runtime.onMessage.addListener((message, sender, reply) => {
  if (sender.id !== api.runtime.id || sender.tab) return;
  if (message.kind === "stream-changed" || message.kind === "child-player-changed") updateStream();
  if (message.kind === "paused-sites-changed" && Array.isArray(message.pausedSites)) {
    pausedSites = readPausedSites(message.pausedSites);
    schedule();
  }
  if (message.kind === "collect-links") reply(collectLinks());
  if (message.kind === "collect-selected") reply(selectedLinks(document));
  if (message.kind === "collect-images") reply(pageImages(document));
  if (message.kind === "inline-viewer") reply({ viewer: isJsPdfViewer(document) });
  if (message.kind === "inline-close-frame" && !isJsPdfViewer(document)) {
    const matches = Array.from(document.querySelectorAll<HTMLIFrameElement>("iframe[src], frame[src]"))
      .filter((frame) => frame.src === message.url);
    if (matches.length === 1) matches[0].src = "about:blank";
  }
  if (message.kind === "pill-formats") {
    const update = message as PillFormatsMessage;
    for (const entry of pills.values()) {
      if (entry.requestId !== update.requestId || entry.url !== update.url) continue;
      entry.formats = update.formats;
      entry.isPlaylist = update.isPlaylist;
      entry.pill.setLoading(update.loading === true);
      renderFormats(entry);
    }
  }
});

function reportPlayer(active: boolean): void {
  if (topFrame) return;
  if (!active) {
    const old = playerPort;
    playerPort = undefined;
    old?.disconnect();
  } else if (!playerPort && api.runtime.connect) {
    const port = api.runtime.connect({ name: PLAYER_PORT });
    playerPort = port;
    port.onDisconnect.addListener(() => {
      if (playerPort !== port) return;
      playerPort = undefined;
      // A restarted background can recover ownership at the next layout.
      setTimeout(schedule, 500);
    });
  }
}

const resizeObserver = new ResizeObserver(schedule);
const mutations = new MutationObserver((records) => {
  let relayout = false;
  for (const record of records) {
    if (record.type === "childList") {
      if ([...record.addedNodes, ...record.removedNodes].some((node) => !isPillHost(node))) {
        requestScan();
        return;
      }
    } else if (!isPillHost(record.target)) {
      if (record.attributeName === "src" || record.attributeName === "href") {
        requestScan();
        return;
      }
      relayout = true;
    }
  }
  if (relayout && observedPlayers.size) requestScan(false);
});
const observerOptions = { childList: true, subtree: true, attributes: true, attributeFilter: ["src", "href", "class", "style", "hidden"] };

function scanPlayers(): void {
  lastScan = performance.now();
  const foundRoots: ShadowRoot[] = [];
  const foundVideos: HTMLVideoElement[] = [];
  function scan(root: Document | ShadowRoot, depth: number): void {
    foundVideos.push(...root.querySelectorAll("video"));
    if (depth >= 6) return;
    for (const element of root.querySelectorAll("*")) {
      if (!element.shadowRoot) continue;
      foundRoots.push(element.shadowRoot);
      scan(element.shadowRoot, depth + 1);
    }
  }
  scan(document, 0);
  videos = foundVideos;
  frames = topFrame ? [...document.querySelectorAll("iframe")] : [];
  if (foundRoots.length !== roots.length || foundRoots.some((root, index) => root !== roots[index])) {
    roots = foundRoots;
    mutations.disconnect();
    mutations.observe(document.documentElement, observerOptions);
    for (const root of roots) mutations.observe(root, observerOptions);
  }
  const current = new Set<Player>([...videos, ...frames]);
  for (const player of observedPlayers) {
    if (!current.has(player)) {
      resizeObserver.unobserve(player);
      observedPlayers.delete(player);
    }
  }
  for (const player of current) {
    if (!observedPlayers.has(player)) {
      observedPlayers.add(player);
      resizeObserver.observe(player);
    }
  }
}

function requestScan(deep = true): void {
  needsScan ||= deep;
  if (scanTimer !== undefined) return;
  scanTimer = setTimeout(() => {
    scanTimer = undefined;
    lastMutationLayout = performance.now();
    if (needsScan) {
      needsScan = false;
      scanPlayers();
    }
    schedule();
  }, Math.max(0, 300 - (performance.now() - Math.max(lastScan, lastMutationLayout))));
}

function visibleBox(player: Player): DOMRect | undefined {
  const bounds = player.getBoundingClientRect();
  if (Math.min(innerWidth, bounds.right) - Math.max(0, bounds.left) < 220
    || Math.min(innerHeight, bounds.bottom) - Math.max(0, bounds.top) < 120) return;
  const style = getComputedStyle(player);
  if (style.display === "none" || style.visibility !== "visible" || Number(style.opacity || 1) === 0
    || (player.checkVisibility && !player.checkVisibility({ opacityProperty: true, visibilityProperty: true }))) return;
  return bounds;
}

function pickCorner(player: Player, bounds: DOMRect): PillSpot {
  const right = { x: 1, y: 0 };
  const left = { x: 0, y: 0 };
  const obstructed = (spot: PillSpot) => {
    const { x, y } = pillAnchor(bounds, spot);
    for (const offset of [4, PILL_WIDTH / 2, PILL_WIDTH - 4]) {
      for (const hit of document.elementsFromPoint?.(x + offset, y + PILL_HEIGHT / 2) ?? []) {
        if (isPillHost(hit)) continue;
        if (hit === player || hit.contains(player)) break;
        const control = hit.closest("button, [role=button], a[href], input, select");
        if (control && !control.contains(player)) {
          const box = control.getBoundingClientRect();
          if (box.width * box.height < bounds.width * bounds.height / 5) return true;
        }
      }
    }
    return false;
  };
  return obstructed(right) && !obstructed(left) ? left : right;
}

function* coveredPlayers(): Generator<[HTMLIFrameElement, DOMRect]> {
  for (const frame of frames) {
    const bounds = visibleBox(frame);
    if (!bounds || bounds.width < 300 || bounds.height < 170) continue;
    const x = bounds.right - 40;
    const y = bounds.top + 16;
    const hits = document.elementsFromPoint?.(x, y) ?? [];
    const top = document.elementFromPoint?.(x, y);
    const overlay = top && (isPillHost(top) ? hits.find((hit) => !isPillHost(hit)) : top);
    if (!overlay || overlay === frame || !hits.includes(frame) || overlay.contains(frame)) continue;
    const style = getComputedStyle(overlay);
    const isTransparentBg = style.backgroundImage === "none"
      && /^(transparent|rgba\([^)]*,\s*0(?:\.0+)?\))$/.test(style.backgroundColor);
    const overlayRect = overlay.getBoundingClientRect();
    const isClickShield = !overlay.textContent?.trim()
      && overlayRect.width >= bounds.width * 0.8
      && overlayRect.height >= bounds.height * 0.8;
    if (!overlay.matches("video, img, canvas, iframe")
      && (style.pointerEvents === "none" || style.opacity === "0" || isTransparentBg || isClickShield)) {
      yield [frame, bounds];
    }
  }
}

function videoSourceUrl(video: HTMLVideoElement): string {
  for (const candidate of [video.currentSrc, video.src]) {
    if (httpUrl(candidate)) return candidate;
  }
  for (const source of video.querySelectorAll<HTMLSourceElement>("source[src]")) {
    if (httpUrl(source.src)) return source.src;
  }
  return video.currentSrc || video.src;
}

function sourceIdentity(player: Player): string {
  return player instanceof HTMLVideoElement ? videoSourceUrl(player) : player.src;
}

function resolveTarget(player: Player): string {
  if (player instanceof HTMLIFrameElement) return httpUrl(player.src)?.href ?? location.href;
  if (isKnownVideoPage(location.href) || isPlaylistPage(location.href)) return location.href;
  let post = postLinks.get(player);
  if (post?.scan !== lastScan) {
    post = { scan: lastScan, url: resolveVideoPostUrl(player) };
    postLinks.set(player, post);
  }
  return post.url ?? navigation.resolvePlayerTarget(player, sourceIdentity(player), location.href, videos.length > 1);
}

function renderFormats(entry: Entry): void {
  entry.pill.updateFormats(entry.formats?.length ? entry.formats : entry.url === navigation.streamUrl ? hlsFormats : [],
    entry.isPlaylist ?? isPlaylistPage(entry.url ?? ""));
}

function updateTarget(entry: Entry, url: string): void {
  if (entry.url !== url) {
    entry.url = url;
    entry.formats = undefined;
    entry.isPlaylist = undefined;
    entry.requestId = undefined;
    entry.pill.setLoading(false);
  }
  renderFormats(entry);
}

function removePill(player: Player, entry: Entry): void {
  entry.pill.destroy();
  pills.delete(player);
}

function composedContains(ancestor: Element, element: Element): boolean {
  for (let node: Node | null = element; node;) {
    if (node === ancestor) return true;
    node = node instanceof ShadowRoot ? node.host : node.parentNode;
  }
  return false;
}

function showPlayer(player: Player, bounds: DOMRect, fullscreen: Element | null): boolean {
  if (dismissed.get(player) === sourceIdentity(player)) return false;
  let entry = pills.get(player);
  const spot = savedSpot ?? entry?.corner ?? pickCorner(player, bounds);
  const { x, y } = pillAnchor(bounds, spot);
  if (x < 0 || y < 0 || x + PILL_WIDTH > innerWidth || y + PILL_HEIGHT > innerHeight) return false;
  if (!entry) {
    const pill = createMediaPill(document, async (action) => {
      if ((action === "mute" || action === "pause-site") && !siteStorage) {
        privateMuted = true;
        schedule();
        return { ok: true };
      }
      const url = pills.get(player)?.url ?? resolveTarget(player);
      const embedded = player instanceof HTMLIFrameElement || Boolean(httpUrl(sourceIdentity(player)));
      return send<ActionResult>({
        kind: "media", action, url,
        links: action === "links" ? collectLinks() : undefined,
        ...(embedded && { embedded: true }),
      });
    }, {
      onOpen() {
        const current = pills.get(player);
        const url = current?.url;
        if (!siteStorage || !current || !url) return;
        const requestId = ++nextRequestId;
        current.requestId = requestId;
        current.pill.setLoading(true);
        const embedded = player instanceof HTMLIFrameElement || Boolean(httpUrl(sourceIdentity(player)));
        const clearLoading = () => {
          if (current.requestId === requestId) current.pill.setLoading(false);
        };
        void send<ActionResult & { probing?: boolean }>({
          kind: "pill-open", url, isPlaylist: isPlaylistPage(url), requestId,
          ...(embedded && { embedded: true }),
        }).then((result) => {
          if (!result?.probing) clearLoading();
        }, clearLoading);
      },
      onDismiss() {
        dismissed.set(player, sourceIdentity(player));
        const current = pills.get(player);
        if (current) removePill(player, current);
        schedule();
      },
      onMove(next) {
        savedSpot = next;
        if (siteStorage) void send({ kind: "pill-spot", spot: next }).catch(() => {});
        schedule();
      },
      onInteractionEnd: schedule,
      onVisibilityChange: schedule,
    });
    entry = { pill, corner: spot };
    pills.set(player, entry);
  }
  const { pill } = entry;
  const nativeFullscreen = fullscreen instanceof HTMLVideoElement;
  const container = nativeFullscreen ? document.documentElement : fullscreen ?? document.documentElement;
  if (!pill.isLocked()) {
    entry.corner ??= spot;
    if (pill.host.parentElement !== container) container.append(pill.host);
    if (nativeFullscreen && typeof pill.host.showPopover === "function") {
      if (!pill.host.hasAttribute("popover")) pill.host.setAttribute("popover", "manual");
    } else if (!nativeFullscreen && pill.host.hasAttribute("popover")) {
      pill.host.removeAttribute("popover");
    }
  }
  pill.appearance(appearance, systemTheme.matches);
  pill.position(x, y, innerHeight - y < 250 && y > innerHeight / 2, bounds);
  if (nativeFullscreen && pill.isVisible() && typeof pill.host.showPopover === "function") {
    try {
      if (!pill.host.matches(":popover-open")) pill.host.showPopover();
    } catch {
      // Ignore InvalidStateError if the document or host transitioned mid-frame.
    }
  }
  updateTarget(entry, entry.pill.isLocked() && entry.url ? entry.url : resolveTarget(player));
  return true;
}

function layout(): void {
  syncNavigation();
  const page = httpUrl(location.href);
  const enabled = optionsReady && !!page && !privateMuted && !blockedSite(page, settings, pausedSites)
    && (topFrame || !tabOrigin || !blockedSite(tabOrigin, settings, pausedSites));
  for (const [player, entry] of pills) {
    if (!enabled || !player.isConnected) removePill(player, entry);
  }
  const fullscreen = document.fullscreenElement;
  if (!enabled || document.hidden || (fullscreen && !settings.showInFullscreen)) {
    for (const { pill } of pills.values()) pill.hide(true);
    reportPlayer(false);
    return;
  }

  const active = new Set<Player>();
  let directPlayer = false;
  const knownPage = isKnownVideoPage(location.href);
  for (const video of videos) {
    if (!video.isConnected || (fullscreen && !composedContains(fullscreen, video))) continue;
    const bounds = visibleBox(video);
    const playerStream = navigation.pinnedPlayerStream(video) ?? (videos.length === 1 ? navigation.streamUrl : undefined);
    const blobWithStream = Boolean(playerStream)
      && (video.currentSrc.startsWith("blob:") || video.src.startsWith("blob:"));
    if (!bounds || !(httpUrl(sourceIdentity(video)) || video.readyState >= 1 || video.videoWidth > 0
      || blobWithStream || (Number.isFinite(video.duration) && video.duration > 3)
      || playerStream || knownPage)) continue;
    directPlayer = true;
    if (showPlayer(video, bounds, fullscreen)) active.add(video);
  }
  if (topFrame && !directPlayer && !childActive && !fullscreen) {
    for (const [frame, bounds] of coveredPlayers()) {
      if (showPlayer(frame, bounds, fullscreen)) active.add(frame);
    }
  }
  for (const [player, entry] of pills) {
    if (!active.has(player)) {
      entry.pill.requestHide();
    }
  }
  reportPlayer([...pills].some(([player, { pill }]) => player instanceof HTMLVideoElement && pill.isVisible()));
}

function schedule(): void {
  if (scheduled) return;
  scheduled = true;
  requestAnimationFrame(() => {
    scheduled = false;
    layout();
  });
}

mutations.observe(document.documentElement, observerOptions);
scanPlayers();
addEventListener("scroll", schedule, { capture: true, passive: true });
addEventListener("resize", () => {
  for (const entry of pills.values()) entry.corner = undefined;
  schedule();
});
addEventListener("popstate", schedule);
addEventListener("hashchange", schedule);
document.addEventListener("fullscreenchange", schedule);
for (const type of ["loadedmetadata", "loadstart", "playing"]) document.addEventListener(type, (event) => {
  const video = videoFromEvent(event);
  if (video && !httpUrl(videoSourceUrl(video))) {
    activeBlobPlayer = video;
    if (navigation.streamUrl && (type === "playing" || !navigation.pinnedPlayerStream(video))) {
      navigation.pinPlayerStream(video, navigation.streamUrl);
    }
  }
  requestScan();
  schedule();
}, true);
systemTheme.addEventListener("change", schedule);
updateStream();

const loadLocal = api.storage.local.get([APPEARANCE_KEY, SETTINGS_KEY]).then((values) => {
  appearance = readAppearance(values[APPEARANCE_KEY]);
  settings = readSettings(values[SETTINGS_KEY]);
}).catch(() => {});
const loadSession = typeof api.storage?.session?.get === "function"
  ? api.storage.session.get(PAUSED_SITES_KEY).then((values) => {
    if (values && PAUSED_SITES_KEY in values) pausedSites = readPausedSites(values[PAUSED_SITES_KEY]);
  }).catch(() => {})
  : Promise.resolve();
void Promise.all([loadLocal, loadSession]).finally(() => {
  optionsReady = true;
  schedule();
});
if (siteStorage) void send<{ spot?: PillSpot }>({ kind: "pill-spot" }).then((reply) => {
  savedSpot ??= reply?.spot;
  schedule();
}).catch(() => {});
api.storage.onChanged.addListener((changes, area) => {
  if (area === "session" && PAUSED_SITES_KEY in changes) {
    pausedSites = readPausedSites(changes[PAUSED_SITES_KEY].newValue);
    schedule();
    return;
  }
  if (area !== "local") return;
  if (APPEARANCE_KEY in changes) appearance = readAppearance(changes[APPEARANCE_KEY].newValue);
  if (SETTINGS_KEY in changes) {
    const previousBypass = settings.bypassKey;
    settings = readSettings(changes[SETTINGS_KEY].newValue);
    if (settings.bypassKey !== previousBypass && bypassHeld) {
      deleteKeyHeld = false;
      reportBypass(false);
    }
  }
  schedule();
});
