import type { MediaProbeResult } from "@slipstream/ipc-types";
import { extractFileExtension, httpUrl, isPublicHttpUrl, matchesSite } from "./downloads";
import { formatBytes, truncateTitle, type PillFormat } from "./state";

export interface Header { name: string; value?: string }
export interface HlsVariant { url: string; height?: number; bandwidth?: number; label: string }

const hlsTypes = new Set([
  "application/vnd.apple.mpegurl", "application/x-mpegurl", "application/mpegurl",
  "audio/mpegurl", "audio/x-mpegurl",
]);
const forwardedNames = new Map([
  ["cookie", "Cookie"], ["referer", "Referer"], ["origin", "Origin"],
  ["user-agent", "User-Agent"], ["accept-language", "Accept-Language"],
]);

function header(headers: Header[], name: string): string | undefined {
  return headers.find((entry) => entry.name.toLowerCase() === name)?.value;
}

export function mediaMime(headers: Header[]): string {
  return header(headers, "content-type")?.split(";")[0].trim().toLowerCase() ?? "";
}

export function mediaLength(headers: Header[]): number | undefined {
  const value = header(headers, "content-length")?.trim();
  const bytes = value && /^\d+$/.test(value) ? Number(value) : undefined;
  return Number.isSafeInteger(bytes) ? bytes : undefined;
}

export function parseContentRangeTotal(headers: Header[]): number | undefined {
  const value = header(headers, "content-range")?.trim();
  if (!value) return undefined;
  const match = /^bytes\s+\d+-\d+\/(\d+)$/i.exec(value);
  if (!match) return undefined;
  const total = Number(match[1]);
  return Number.isSafeInteger(total) && total > 0 ? total : undefined;
}

export function isHls(url: URL, mime: string): boolean {
  return /\.m3u8$/i.test(url.pathname) || hlsTypes.has(mime);
}

export function isManifest(url: URL, mime: string): boolean {
  return isHls(url, mime) || /\.mpd$/i.test(url.pathname) || mime === "application/dash+xml";
}

export function streamKind(url: URL, mime: string): "hls" | "dash" | "direct" {
  if (isHls(url, mime)) return "hls";
  if (/\.mpd$/i.test(url.pathname) || mime === "application/dash+xml") return "dash";
  return "direct";
}

const DIRECT_MEDIA_EXTENSIONS = new Set([
  "mp4", "webm", "mkv", "mov", "m4v", "avi", "ogv",
  "mp3", "m4a", "aac", "wav", "ogg", "flac", "opus",
]);
const SEGMENT_EXTENSIONS = new Set(["ts", "m4s", "m4f"]);

export function isMediaStream(value: string, mime = "", contentLengthBytes?: number): boolean {
  const url = httpUrl(value);
  if (!url) return false;
  const type = mime.split(";")[0].trim().toLowerCase();
  const ext = extractFileExtension(url.pathname);
  if (type === "video/mp2t" || (ext !== undefined && SEGMENT_EXTENSIONS.has(ext)) || /\/seg-/i.test(url.pathname)
    || [...url.searchParams.keys()].some((param) => /^(range|bytestart|byteend)$/i.test(param))) return false;
  if (isManifest(url, type)) return true;
  if (contentLengthBytes !== undefined && contentLengthBytes < 64 * 1024) return false;
  return (ext !== undefined && DIRECT_MEDIA_EXTENSIONS.has(ext))
    || type === "application/ogg"
    || /^(video|audio)\/[\w.+-]+$/.test(type);
}

export function isDirectMediaUrl(value: string, mime = ""): boolean {
  const url = httpUrl(value);
  if (!url) return false;
  const type = mime.split(";")[0].trim().toLowerCase();
  if (isManifest(url, type)) return false;
  return isMediaStream(value, mime);
}

export function parseHlsMaster(manifestText: string, baseUrl: string): HlsVariant[] {
  if (!httpUrl(baseUrl) || !/^\s*#EXTM3U(?:\s|$)/.test(manifestText)) return [];
  const variants: HlsVariant[] = [];
  let attributes: string | undefined;
  for (const raw of manifestText.split(/\r?\n/)) {
    const line = raw.trim();
    if (line.startsWith("#EXT-X-STREAM-INF:")) {
      attributes = line.slice("#EXT-X-STREAM-INF:".length);
      continue;
    }
    if (!attributes || !line || line.startsWith("#")) continue;
    const values = new Map([...attributes.matchAll(/(?:^|,)\s*([\w-]+)\s*=\s*("[^"]*"|[^,]*)/g)]
      .map(([, key, value]) => [key, value.trim()]));
    attributes = undefined;
    if (/[\u0000-\u0020\u007f\\]/.test(line)) continue;
    try {
      const url = httpUrl(new URL(line, baseUrl).href);
      if (!url || url.href.length > 8192 || !isPublicHttpUrl(url.href)) continue;
      const height = Number(/^\d+x(\d+)$/i.exec(values.get("RESOLUTION") ?? "")?.[1]);
      const bandwidth = Number(/^\d+$/.exec(values.get("BANDWIDTH") ?? "")?.[0]);
      if (!Number.isSafeInteger(bandwidth) || bandwidth <= 0) continue;
      const quality = Number.isSafeInteger(height) && height > 0 ? height : undefined;
      const label = quality ? quality + "p · HLS" : Math.round(bandwidth / 1000) + " kbps · HLS";
      variants.push({ url: url.href, height: quality, bandwidth, label });
    } catch {
      // Skip an invalid variant URI without losing the rest of the master.
    }
  }
  variants.sort((a, b) => (b.height ?? 0) - (a.height ?? 0) || (b.bandwidth ?? 0) - (a.bandwidth ?? 0));
  const labels = new Set<string>();
  return variants.filter(({ label }) => !labels.has(label) && Boolean(labels.add(label)));
}

export function scopedHeaders(
  requestUrl: string,
  tabUrl: string | undefined,
  initiator: string | undefined,
  headers: Header[],
  media = false,
): Record<string, string> {
  const target = httpUrl(requestUrl);
  const origin = httpUrl(tabUrl)?.origin;
  if (!target || !origin || httpUrl(initiator)?.origin !== origin) return {};
  const downgrade = origin.startsWith("https://") && target.protocol === "http:";
  const result: Record<string, string> = {};
  for (const { name, value } of headers) {
    const canonical = forwardedNames.get(name.toLowerCase());
    if (!canonical || !value || /[\u0000-\u001f\u007f]/.test(value)) continue;
    if (canonical === "Cookie" && (media || target.origin !== origin)) continue;
    if (canonical === "Accept-Language" && !media) continue;
    if (canonical === "Referer") {
      const referrer = httpUrl(value);
      if (!referrer || (referrer.origin !== origin && referrer.origin !== target.origin)
        || (referrer.protocol === "https:" && target.protocol === "http:")) continue;
      referrer.hash = "";
      result.Referer = referrer.href;
      continue;
    }
    if (canonical === "Origin" && (value !== origin || downgrade)) continue;
    result[canonical] = value;
  }
  return result;
}

const providers: ReadonlyArray<{ sites: string[]; path: RegExp; query?: (url: URL) => boolean }> = [
  { sites: ["youtube.com"], path: /^\/(shorts|live|embed)\/[^/]+|^\/watch\/?$/, query: (url) => !/^\/watch\/?$/.test(url.pathname) || !!url.searchParams.get("v") },
  { sites: ["youtu.be"], path: /^\/[\w-]+\/?$/ },
  { sites: ["tiktok.com"], path: /^\/(?:@[^/]+\/(?:video|photo)\/\d+|(?:t|v)\/[^/]+)\/?$/ },
  { sites: ["vm.tiktok.com", "vt.tiktok.com"], path: /^\/[\w-]+\/?$/ },
  { sites: ["instagram.com"], path: /^\/(reels?|p|tv)\/[^/]+/ },
  { sites: ["facebook.com"], path: /(?:^|\/)(reels?|videos|posts|permalink)\/[^/]+|^\/(watch\/?|permalink\.php|story\.php)$/, query: (url) => {
    if (/^\/watch\/?$/.test(url.pathname)) return !!url.searchParams.get("v");
    if (/\.php$/.test(url.pathname)) return !!url.searchParams.get("story_fbid");
    return true;
  } },
  { sites: ["fb.watch"], path: /^\/[\w-]+\/?$/ },
  { sites: ["x.com", "twitter.com"], path: /\/status\/\d+(?:\/|$)/ },
  { sites: ["vimeo.com"], path: /\/\d+(?:\/|$)/ },
  { sites: ["dailymotion.com"], path: /\/(video|shorts)\/[^/]+/ },
  { sites: ["dai.ly"], path: /^\/[\w-]+\/?$/ },
  { sites: ["reddit.com"], path: /\/comments\/[^/]+/ },
  { sites: ["twitch.tv"], path: /^\/(videos|clip)\/[^/]+|\/clip\/[^/]+/ },
  { sites: ["clips.twitch.tv"], path: /^\/[\w-]+\/?$/ },
];

export function isKnownVideoPage(value: string): boolean {
  const url = httpUrl(value);
  return Boolean(url && providers.some(({ sites, path, query }) =>
    matchesSite(url, sites) && path.test(url.pathname) && (!query || query(url))));
}

export function isPlaylistPage(value: string): boolean {
  return Boolean(youtubePlaylistUrl(value));
}

export function youtubePlaylistUrl(value: string): string | undefined {
  const url = httpUrl(value);
  if (!url || !matchesSite(url, ["youtube.com", "youtu.be"])) return;
  const list = url.searchParams.get("list");
  if (!list) return;
  const playlist = new URL("https://www.youtube.com/playlist");
  playlist.searchParams.set("list", list);
  return playlist.href;
}

function cleanPostUrl(url: URL): string {
  for (const key of [...url.searchParams.keys()]) {
    if (/^(utm_.*|fbclid|igsh|igshid|si|__cft__.*|__tn__.*|mibextid|ref_src)$/i.test(key)) url.searchParams.delete(key);
  }
  url.hash = "";
  return url.href;
}

function enclosingElement(element: Element): Element | null {
  const parent = element.parentNode;
  return element.parentElement ?? (parent instanceof ShadowRoot ? parent.host : null);
}

const article = 'article, [role="article"]';

export function resolveVideoPostUrl(video: HTMLVideoElement): string | undefined {
  let element: Element | null = video;
  let previous: Element | null = null;
  for (let depth = 0; element && depth <= 25; depth++) {
    if (element.matches("body, html")) break;
    for (const link of element.matches("a[href]") ? [element] : element.querySelectorAll("a[href]")) {
      if (link !== element && previous?.contains(link)) continue;
      const enclosingArticle: Element | null = link.closest(article);
      if (enclosingArticle && !enclosingArticle.contains(element)) continue;
      const href = link.getAttribute("href");
      if (!href) continue;
      let url: URL;
      try { url = new URL(href, link.baseURI); } catch { continue; }
      if (isKnownVideoPage(url.href)) return cleanPostUrl(url);
    }
    if (element.matches(article)) break;
    previous = element;
    element = enclosingElement(element);
  }
}

export function validFormatId(id: string): boolean {
  return id.length <= 256 && /^[\w][\w.-]*(?:[+/][\w][\w.-]*)*$/.test(id);
}

function hasSeparateAudio(probe: MediaProbeResult): boolean {
  return probe.formats.some((format) => format.is_audio_only || (!format.has_video && format.has_audio));
}

function cleanFormatLabel(label: string, filesizeBytes: number | null): string {
  const cleaned = filesizeBytes && filesizeBytes > 0 ? label.replace(/ · ~?[\d.,]+ (?:[KMGTPE]i?B|B)$/u, "") : label;
  return truncateTitle(cleaned, 72);
}

export function formatQualityLabel(height: number): string {
  if (height >= 4320) return "8K";
  if (height >= 2160) return "4K";
  return `${height}p`;
}

export function extractFormatHeight(format: Pick<PillFormat, "label">): number | undefined {
  const heightMatch = /\b(\d{3,4})p(?:\d+)?\b/i.exec(format.label);
  if (heightMatch) {
    const parsed = Number(heightMatch[1]);
    if (Number.isSafeInteger(parsed) && parsed > 0) return parsed;
  }
  const kMatch = /\b(8K|4K)\b/i.exec(format.label);
  if (kMatch) return kMatch[1].toUpperCase() === "8K" ? 4320 : 2160;
  return undefined;
}

export function bestVideoQualityLabel(formats: readonly PillFormat[]): string | undefined {
  const pickMax = (list: readonly PillFormat[]) => {
    let best = 0;
    for (const item of list) {
      const height = extractFormatHeight(item);
      if (height && height > best) best = height;
    }
    return best;
  };
  const primaryBest = pickMax(formats.filter((item) => item.group !== "video-only"));
  const best = primaryBest || pickMax(formats);
  return best > 0 ? formatQualityLabel(best) : undefined;
}

export function probeFormats(probe: MediaProbeResult): PillFormat[] {
  const separateAudio = hasSeparateAudio(probe);
  const videoFormats = probe.formats
    .filter((format) => format.has_video && validFormatId(format.format_id))
    .sort((a, b) => Number(b.label.startsWith("Most compatible (")) - Number(a.label.startsWith("Most compatible ("))
      || (b.height ?? 0) - (a.height ?? 0) || (b.fps ?? 0) - (a.fps ?? 0));

  const primary: PillFormat[] = videoFormats
    .slice(0, 20)
    .map(({ format_id, label, has_audio, filesize_bytes }) => ({
      id: "format:" + (separateAudio && !has_audio && validFormatId(format_id + "+bestaudio") ? format_id + "+bestaudio" : format_id) as PillFormat["id"],
      label: cleanFormatLabel(label, filesize_bytes),
      sub: filesize_bytes && filesize_bytes > 0 ? formatBytes(filesize_bytes) : undefined,
    }));

  if (!separateAudio) return primary;

  const seenVideoOnly = new Set<string>();
  const videoOnly: PillFormat[] = [];
  for (const { format_id, label, has_audio, filesize_bytes } of videoFormats) {
    if (has_audio || seenVideoOnly.has(format_id)) continue;
    seenVideoOnly.add(format_id);
    videoOnly.push({
      id: ("format:" + format_id) as PillFormat["id"],
      label: cleanFormatLabel(label, filesize_bytes),
      sub: filesize_bytes && filesize_bytes > 0 ? formatBytes(filesize_bytes) : undefined,
      group: "video-only",
    });
    if (videoOnly.length >= 8) break;
  }

  return [...primary, ...videoOnly];
}

const MAX_FORMAT_ID_LEN = 256;
const BEST_AUDIO_SUFFIX = "+bestaudio";

export function selectPillFormatId(probe: MediaProbeResult, expectedHeight: number): string | undefined {
  const videoFormats = probe.formats.filter(
    (format) => format.has_video && validFormatId(format.format_id),
  );
  if (!videoFormats.length) return undefined;

  const exact = videoFormats.filter((format) => format.height === expectedHeight);
  let candidates: typeof videoFormats;
  if (exact.length) {
    candidates = exact;
  } else {
    const withinCap = videoFormats
      .filter((format) => format.height !== null && format.height <= expectedHeight)
      .sort((a, b) => (b.height ?? 0) - (a.height ?? 0) || (b.fps ?? 0) - (a.fps ?? 0));
    if (withinCap.length) {
      const bestHeight = withinCap[0].height;
      candidates = withinCap.filter((format) => format.height === bestHeight);
    } else {
      const aboveCap = videoFormats
        .filter((format) => format.height !== null && format.height > expectedHeight)
        .sort((a, b) => (a.height ?? 0) - (b.height ?? 0) || (b.fps ?? 0) - (a.fps ?? 0));
      if (aboveCap.length) {
        const lowestAbove = aboveCap[0].height;
        candidates = aboveCap.filter((format) => format.height === lowestAbove);
      } else {
        const withoutHeight = videoFormats.filter((format) => format.height === null);
        if (!withoutHeight.length) return undefined;
        candidates = withoutHeight;
      }
    }
  }

  const muxed = candidates.find((format) => format.has_audio);
  if (muxed) return muxed.format_id;
  if (hasSeparateAudio(probe)) {
    const combinable = candidates.find((format) => (format.format_id + BEST_AUDIO_SUFFIX).length <= MAX_FORMAT_ID_LEN);
    if (combinable) return combinable.format_id + BEST_AUDIO_SUFFIX;
  }
  return candidates[0]?.format_id;
}

export class StreamNavigationState {
  streamUrl: string | undefined;
  epoch = 0;
  private lastHref: string;
  private playerStreams = new WeakMap<object, string>();

  constructor(initialHref: string) {
    this.lastHref = withoutFragment(initialHref);
  }

  sync(currentHref: string): boolean {
    const href = withoutFragment(currentHref);
    if (href === this.lastHref) return false;
    this.lastHref = href;
    this.streamUrl = undefined;
    this.playerStreams = new WeakMap();
    this.epoch += 1;
    return true;
  }

  update(epochAtRequest: number, hrefAtRequest: string, currentHref: string, observedUrl: string | undefined): void {
    if (epochAtRequest === this.epoch && withoutFragment(hrefAtRequest) === withoutFragment(currentHref)) {
      this.streamUrl = observedUrl;
    }
  }

  pinPlayerStream(player: object, url: string | undefined): void {
    if (url && httpUrl(url)) this.playerStreams.set(player, url);
    else this.playerStreams.delete(player);
  }

  pinnedPlayerStream(player: object): string | undefined {
    return this.playerStreams.get(player);
  }

  resolvePlayerTarget(player: object, videoSrc: string, currentHref: string, multiPlayer = false): string {
    this.sync(currentHref);
    const direct = httpUrl(videoSrc)?.href;
    if (direct) return direct;
    const pinned = this.playerStreams.get(player);
    if (pinned) return pinned;
    if (multiPlayer) return currentHref;
    return this.streamUrl ?? currentHref;
  }

  resolveTarget(videoSrc: string, currentHref: string): string {
    this.sync(currentHref);
    return httpUrl(videoSrc)?.href ?? this.streamUrl ?? currentHref;
  }
}

export function withoutFragment(href: string): string {
  return href.split("#", 1)[0];
}
