import { getDomain } from "tldts";
import { PAUSED_SITES_KEY } from "./state";

export type BypassKey = "alt" | "shift" | "ctrl" | "delete";

export const BYPASS_KEYS: readonly BypassKey[] = ["alt", "shift", "ctrl", "delete"];

export function readBypassKey(value: unknown): BypassKey {
  return typeof value === "string" && (BYPASS_KEYS as readonly string[]).includes(value)
    ? (value as BypassKey)
    : "alt";
}

export function bypassKeyLabel(key: BypassKey): string {
  switch (key) {
    case "shift": return "Shift";
    case "ctrl": return "Ctrl";
    case "delete": return "Delete";
    default: return "Alt";
  }
}

export function isBypassKeyEvent(
  event: Pick<KeyboardEvent, "altKey" | "shiftKey" | "ctrlKey"> & { type?: string; key?: string; code?: string },
  bypassKey: BypassKey,
  deleteHeld = false,
): boolean {
  switch (bypassKey) {
    case "alt": return Boolean(event.altKey);
    case "shift": return Boolean(event.shiftKey);
    case "ctrl": return Boolean(event.ctrlKey);
    case "delete":
      if (event.key === "Delete" || event.code === "Delete") {
        if (event.type === "keydown") return true;
        if (event.type === "keyup") return false;
      }
      return deleteHeld;
  }
}

export interface InterceptionSettings {
  enabled: boolean;
  interceptMagnets: boolean;
  interceptInlineOpen?: boolean;
  shareCookies?: boolean;
  showInFullscreen: boolean;
  bypassKey: BypassKey;
  extensions: string[];
  minBytes: number;
  excludedSites: string[];
  mutedSites: string[];
}

export const defaults: InterceptionSettings = {
  enabled: true,
  interceptMagnets: true,
  interceptInlineOpen: false,
  shareCookies: false,
  showInFullscreen: false,
  bypassKey: "alt",
  extensions: [
    "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "img", "bin", "cab",
    "exe", "msi", "msix", "appx", "dmg", "pkg", "deb", "rpm", "apk",
    "mp4", "webm", "mkv", "avi", "mov", "m4v",
    "mp3", "flac", "wav", "m4a", "ogg", "opus",
    "pdf", "torrent",
    "epub", "mobi", "djvu",
    "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv",
    "jar", "war", "whl", "nupkg", "vsix", "crx", "xpi",
    "rom", "nsp", "xci", "chd", "cia", "wbfs", "pak", "vpk",
    "gguf", "safetensors", "onnx",
    "m3u8", "mpd", "srt", "vtt", "meta4", "metalink",
  ],
  minBytes: 0,
  excludedSites: [],
  mutedSites: [],
};

export function readSettings(value: unknown): InterceptionSettings {
  const saved = value as Partial<InterceptionSettings> | undefined;
  const strings = (list: unknown, fallback: string[]) => Array.isArray(list)
    ? list.filter((item): item is string => typeof item === "string") : fallback;
  const minBytes = saved?.minBytes;
  return {
    enabled: typeof saved?.enabled === "boolean" ? saved.enabled : defaults.enabled,
    interceptMagnets: typeof saved?.interceptMagnets === "boolean" ? saved.interceptMagnets : defaults.interceptMagnets,
    showInFullscreen: saved?.showInFullscreen === true,
    interceptInlineOpen: saved?.interceptInlineOpen === true,
    shareCookies: saved?.shareCookies === true,
    bypassKey: readBypassKey(saved?.bypassKey),
    extensions: strings(saved?.extensions, defaults.extensions),
    minBytes: typeof minBytes === "number" && Number.isSafeInteger(minBytes) && minBytes >= 0 ? minBytes : defaults.minBytes,
    excludedSites: strings(saved?.excludedSites, defaults.excludedSites),
    mutedSites: strings(saved?.mutedSites, defaults.mutedSites),
  };
}

export function httpUrl(value?: string): URL | undefined {
  if (!value || !/^https?:\/\//i.test(value) || /[\u0000-\u0020\u007f\\]/.test(value)) return;
  try {
    const url = new URL(value);
    if (url.hostname && !url.username && !url.password) return url;
  } catch {
    return;
  }
}

export function matchesSite(url: URL | undefined, sites: readonly string[]): boolean {
  if (!url) return false;
  const host = url.hostname.replace(/\.$/, "");
  return sites.some((entry) => {
    const site = entry.trim().toLowerCase().replace(/\.$/, "");
    return site !== "" && (host === site || host.endsWith("." + site));
  });
}

export function readPausedSites(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const seen = new Set<string>();
  const result: string[] = [];
  for (const item of value) {
    if (typeof item !== "string") continue;
    const normalized = item.trim().toLowerCase().replace(/\.$/, "");
    if (normalized && !seen.has(normalized)) {
      seen.add(normalized);
      result.push(normalized);
    }
  }
  return result;
}

export function blockedSite(
  url: URL | undefined,
  settings: InterceptionSettings,
  pausedSites: readonly string[] = [],
): boolean {
  return matchesSite(url, settings.excludedSites)
    || matchesSite(url, settings.mutedSites)
    || matchesSite(url, pausedSites);
}

export function shouldMonitorOrigin(
  url: URL | string | undefined,
  settings: InterceptionSettings,
  pausedSites: readonly string[] = [],
): boolean {
  const parsed = typeof url === "string" ? httpUrl(url) : url;
  if (!parsed) return false;
  return !blockedSite(parsed, settings, pausedSites);
}

export function extractFileExtension(raw: string): string | undefined {
  const segment = raw.split(/[\\/]/).pop();
  if (!segment) return undefined;
  let decoded = segment;
  try {
    decoded = decodeURIComponent(segment);
  } catch {
    decoded = segment.replace(/%([0-9a-f]{2})/gi, (_, hex) => String.fromCharCode(parseInt(hex, 16)));
  }
  const name = decoded.split(/[\\/]/).pop() ?? decoded;
  const match = /\.([^.\\/\s]+)$/.exec(name);
  return match?.[1].toLowerCase();
}

export function canAttributeTab(
  item: { referrer?: string; incognito?: boolean; cookieStoreId?: string },
  tab: { url?: string; incognito?: boolean; cookieStoreId?: string } | undefined,
): boolean {
  if (!tab) return false;
  if ((item.incognito !== undefined || tab.incognito !== undefined) && item.incognito !== tab.incognito) {
    return false;
  }
  if ((item.cookieStoreId !== undefined || tab.cookieStoreId !== undefined) && item.cookieStoreId !== tab.cookieStoreId) {
    return false;
  }
  const referrer = httpUrl(item.referrer);
  const activeOrigin = httpUrl(tab.url)?.origin;
  return !referrer || activeOrigin === referrer.origin;
}

export function sameDownloadOrigin(item: { url: string; finalUrl?: string }): boolean {
  const initial = httpUrl(item.url);
  const resolved = httpUrl(item.finalUrl || item.url);
  return Boolean(initial && resolved && initial.origin === resolved.origin);
}

const DOWNLOADABLE_MIMES = new Set([
  "application/octet-stream",
  "application/binary",
  "application/force-download",
  "application/x-download",
  "application/x-msdownload",
  "application/x-msi",
  "application/x-ms-installer",
  "application/zip",
  "application/x-7z-compressed",
  "application/x-rar-compressed",
  "application/x-rar",
  "application/gzip",
  "application/x-gzip",
  "application/x-tar",
  "application/x-bzip2",
  "application/x-xz",
  "application/x-iso9660-image",
  "application/vnd.android.package-archive",
  "application/pdf",
  "application/x-bittorrent",
  "application/epub+zip",
  "application/java-archive",
  "application/msword",
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
  "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  "application/metalink4+xml",
]);

const MIME_TO_EXTENSIONS: Record<string, readonly string[]> = {
  "application/zip": ["zip"],
  "application/x-zip-compressed": ["zip"],
  "application/x-7z-compressed": ["7z"],
  "application/x-rar-compressed": ["rar"],
  "application/x-rar": ["rar"],
  "application/vnd.rar": ["rar"],
  "application/x-tar": ["tar"],
  "application/gzip": ["gz", "tgz"],
  "application/x-gzip": ["gz", "tgz"],
  "application/x-bzip2": ["bz2"],
  "application/x-xz": ["xz"],
  "application/zstd": ["zst"],
  "application/x-iso9660-image": ["iso"],
  "application/x-msdownload": ["exe", "msi"],
  "application/x-dosexec": ["exe"],
  "application/x-msi": ["msi"],
  "application/x-ms-installer": ["msi"],
  "application/vnd.apple.installer+xml": ["pkg"],
  "application/x-apple-diskimage": ["dmg"],
  "application/vnd.debian.binary-package": ["deb"],
  "application/x-rpm": ["rpm"],
  "application/vnd.android.package-archive": ["apk"],
  "application/pdf": ["pdf"],
  "application/x-bittorrent": ["torrent"],
  "application/epub+zip": ["epub"],
  "application/java-archive": ["jar", "war"],
  "application/msword": ["doc"],
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document": ["docx"],
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": ["xlsx"],
  "application/vnd.openxmlformats-officedocument.presentationml.presentation": ["pptx"],
  "application/metalink4+xml": ["meta4", "metalink"],
  "video/mp4": ["mp4", "m4v"],
  "video/webm": ["webm"],
  "audio/webm": ["webm"],
  "video/x-matroska": ["mkv"],
  "video/x-msvideo": ["avi"],
  "video/quicktime": ["mov"],
  "audio/mpeg": ["mp3"],
  "audio/flac": ["flac"],
  "audio/x-flac": ["flac"],
  "audio/wav": ["wav"],
  "audio/x-wav": ["wav"],
  "audio/mp4": ["m4a"],
  "audio/ogg": ["ogg", "opus"],
  "audio/opus": ["opus"],
  "application/ogg": ["ogg", "opus"],
};

const GENERIC_BINARY_EXTENSIONS = new Set([
  "exe", "msi", "msix", "appx", "dmg", "pkg", "deb", "rpm", "apk",
  "bin", "iso", "img", "zip", "7z", "rar", "tar", "gz", "tgz", "xz", "bz2", "zst", "cab",
]);

const SCRIPT_ENDPOINT_EXTENSIONS = new Set(["php", "aspx", "jsp", "do", "cgi"]);

function matchesAllowedMime(rawMime: string | undefined, allowed: ReadonlySet<string>): boolean {
  const mime = rawMime?.split(";")[0].trim().toLowerCase() ?? "";
  if (!mime || !DOWNLOADABLE_MIMES.has(mime) && !mime.startsWith("video/") && !mime.startsWith("audio/") && mime !== "application/ogg") {
    return false;
  }
  const inferred = MIME_TO_EXTENSIONS[mime];
  if (inferred) {
    return inferred.some((ext) => allowed.has(ext));
  }
  if (mime === "application/octet-stream" || mime === "application/binary"
    || mime === "application/force-download" || mime === "application/x-download") {
    return [...GENERIC_BINARY_EXTENSIONS].some((ext) => allowed.has(ext));
  }
  if (mime.startsWith("video/") || mime.startsWith("audio/")) {
    const sub = mime.split("/")[1]?.replace(/^x-/, "");
    return Boolean(sub && allowed.has(sub));
  }
  return false;
}

export function toggleExcludedSite(settings: InterceptionSettings, url: URL): InterceptionSettings {
  const host = url.hostname.toLowerCase().replace(/\.$/, "");
  const belongs = (entry: string) => entry.trim().toLowerCase().replace(/\.$/, "") === host;
  return {
    ...settings,
    excludedSites: settings.excludedSites.some(belongs)
      ? settings.excludedSites.filter((entry) => !belongs(entry))
      : [...settings.excludedSites, host],
  };
}

export function togglePausedSite(pausedSites: readonly string[], url: URL): string[] {
  const host = url.hostname.toLowerCase().replace(/\.$/, "");
  const current = readPausedSites(pausedSites);
  if (matchesSite(url, current)) {
    return current.filter((entry) => host !== entry && !host.endsWith("." + entry));
  }
  return host ? [...current, host] : current;
}

export interface SessionSitePauseStore {
  readonly ready: Promise<string[]>;
  readonly hydrated: boolean;
  readonly current: readonly string[];
  sync(value: unknown): string[];
  update(updater: (current: readonly string[]) => readonly string[]): Promise<string[]>;
}

export function createSessionSitePauseStore(
  sessionStorage?: Partial<Pick<chrome.storage.StorageArea, "get" | "set">>,
): SessionSitePauseStore {
  let memory: string[] = [];
  let hydrated = false;
  let writes: Promise<unknown> = Promise.resolve();

  const ready = (async (): Promise<string[]> => {
    if (typeof sessionStorage?.get === "function") {
      try {
        const values = await sessionStorage.get(PAUSED_SITES_KEY);
        if (!hydrated) {
          memory = readPausedSites(values?.[PAUSED_SITES_KEY]);
        }
      } catch {
        // Fall back to in-memory storage when storage.session is unavailable.
      }
    }
    hydrated = true;
    return memory;
  })();

  return {
    ready,
    get hydrated(): boolean {
      return hydrated;
    },
    get current(): readonly string[] {
      return memory;
    },
    sync(value: unknown): string[] {
      memory = readPausedSites(value);
      hydrated = true;
      return memory;
    },
    update(updater: (current: readonly string[]) => readonly string[]): Promise<string[]> {
      const nextPromise = writes.then(async () => {
        if (!hydrated) await ready;
        const next = readPausedSites(updater(memory));
        memory = next;
        if (typeof sessionStorage?.set === "function") {
          try {
            await sessionStorage.set({ [PAUSED_SITES_KEY]: next });
          } catch {
            // Keep in-memory state when storage.session is unavailable.
          }
        }
        return next;
      });
      writes = nextPromise.catch(() => {});
      return nextPromise;
    },
  };
}

export function interceptionReason(
  item: { url: string; finalUrl?: string; filename: string; fileSize: number; referrer?: string; mime?: string },
  settings: InterceptionSettings,
  context: { connected: boolean; altHeld?: boolean; bypassHeld?: boolean; tabUrl?: string; pausedSites?: readonly string[] },
): string | undefined {
  if (!context.connected) return "Desktop disconnected";
  if (context.bypassHeld ?? context.altHeld) return `${bypassKeyLabel(settings.bypassKey)} held`;
  if (!settings.enabled) return "Interception paused";
  const urls = [item.url, item.finalUrl || item.url];
  if (urls.some((url) => !isPublicHttpUrl(url))) return "Unsupported URL";
  if (settings.minBytes > 0 && !(item.fileSize >= settings.minBytes)) return "Below the minimum size";
  const checkedUrls = [...urls, item.referrer, context.tabUrl];
  if (checkedUrls.some((url) => blockedSite(httpUrl(url), settings))) return "Site excluded";
  if (context.pausedSites?.length && checkedUrls.some((url) => matchesSite(httpUrl(url), context.pausedSites!))) {
    return "Site paused for this session";
  }
  if (!shouldIntercept(item, settings, context)) return "File type excluded";
}

export function shouldIntercept(
  item: { url: string; finalUrl?: string; filename: string; fileSize: number; referrer?: string; mime?: string },
  settings: InterceptionSettings,
  context: { connected: boolean; altHeld?: boolean; bypassHeld?: boolean; tabUrl?: string; pausedSites?: readonly string[] },
): boolean {
  const source = httpUrl(item.url);
  const target = httpUrl(item.finalUrl || item.url);
  const bypassHeld = Boolean(context.bypassHeld ?? context.altHeld);
  if (!context.connected || bypassHeld || !settings.enabled || !source || !target
    || !isPublicHttpUrl(source.href) || !isPublicHttpUrl(target.href)) return false;
  if (settings.minBytes > 0 && !(item.fileSize >= settings.minBytes)) return false;
  if ([source, target, httpUrl(item.referrer), httpUrl(context.tabUrl)].some((url) => blockedSite(url, settings, context.pausedSites))) {
    return false;
  }
  if (!settings.extensions.length) return true;
  const allowed = new Set(settings.extensions.map((value) => value.trim().toLowerCase().replace(/^\./, "")).filter(Boolean));
  const fileExt = item.filename ? extractFileExtension(item.filename) : undefined;
  const urlExt = extractFileExtension(target.pathname);
  if ((fileExt && allowed.has(fileExt)) || (urlExt && allowed.has(urlExt))) return true;
  // Never override an explicit non-matching filename extension via MIME heuristics,
  // unless the filename is empty or only a dynamic script endpoint.
  if (fileExt && !SCRIPT_ENDPOINT_EXTENSIONS.has(fileExt)) return false;
  if (!fileExt && urlExt && SCRIPT_ENDPOINT_EXTENSIONS.has(urlExt)) {
    return matchesAllowedMime(item.mime, allowed);
  }
  return matchesAllowedMime(item.mime, allowed);
}

export function safeFilename(path: string): string | undefined {
  const filename = path.split(/[\\/]/).pop();
  if (!filename || /[<>:"|?*\u0000-\u001f\u007f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/i.test(filename)) return;
  if (/^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])$/i.test(filename.split(".", 1)[0].trim())) return;
  if (/^\s|[.\s]$/.test(filename) || new TextEncoder().encode(filename).length > 200) return;
  return filename;
}

export function magnetUri(value?: string): string | undefined {
  if (!value || /[\u0000-\u001f\u007f]/.test(value)) return;
  const trimmed = value.trim();
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "magnet:") return;
    for (const xt of parsed.searchParams.getAll("xt")) {
      if (xt.startsWith("urn:btih:")) {
        const hash = xt.slice("urn:btih:".length);
        if (/^[a-fA-F0-9]{40}$/.test(hash) || /^[A-Za-z2-7]{32}$/.test(hash)) return trimmed;
      } else if (xt.startsWith("urn:btmh:1220")) {
        const hash = xt.slice("urn:btmh:1220".length);
        if (/^[a-fA-F0-9]{64}$/.test(hash)) return trimmed;
      }
    }
  } catch {
    return;
  }
}

export const MAX_DOWNLOAD_LINKS = 512;

export function isPublicHttpUrl(raw: string): boolean {
  const url = httpUrl(raw);
  if (!url) return false;
  const host = url.hostname.replace(/\.$/, "");
  if (host.startsWith("[")) {
    const ip = host.slice(1, -1);
    // Global unicast excludes mapped IPv4, loopback, ULA, link-local, documentation, 6to4 and Teredo.
    return /^[23][0-9a-f]{3}:/.test(ip)
      && !ip.startsWith("2001:db8:")
      && !ip.startsWith("2002:")
      && !/^2001:(?:0{0,4}:|$)/.test(ip);
  }
  if (/^\d+(?:\.\d+){3}$/.test(host)) {
    const [a, b, c] = host.split(".").map(Number);
    return !(a === 0 || a === 10 || a === 127 || a >= 224 || (a === 100 && b >= 64 && b <= 127)
      || (a === 169 && b === 254) || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168)
      || (a === 192 && b === 0 && (c === 0 || c === 2)) || (a === 198 && (b === 18 || b === 19 || (b === 51 && c === 100)))
      || (a === 203 && b === 0 && c === 113));
  }
  const labels = host.split(".");
  return labels.length > 1 && labels.every(label => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(label))
    && !["localhost", "local", "internal"].includes(labels.at(-1)!) && !host.endsWith(".home.arpa");
}

export function downloadLinks(values: unknown[], limit = MAX_DOWNLOAD_LINKS): string[] {
  const links = new Set<string>();
  for (const value of values) {
    if (links.size >= limit) break;
    if (typeof value !== "string" || value.length > 8192) continue;
    const url = httpUrl(value);
    if (!url) continue;
    url.hash = "";
    if (url.href.length <= 8192) links.add(url.href);
  }
  return [...links];
}
export function isSameSiteHostname(siteHost: string, targetHost: string): boolean {
  const a = siteHost.toLowerCase().replace(/\.$/, "");
  const b = targetHost.toLowerCase().replace(/\.$/, "");
  if (!a || !b) return false;
  if (a === b) return true;
  const options = { allowPrivateDomains: true };
  const domain = getDomain(a, options);
  return domain !== null && domain === getDomain(b, options);
}

export function isYouTubeHostname(hostname: string): boolean {
  return /(?:^|\.)(?:youtube\.com|youtu\.be|youtube-nocookie\.com)\.?$/i.test(hostname);
}

// The srcset URL token ends at ASCII whitespace. A trailing comma ends the
// candidate, while commas inside the URL are part of that URL.
export function srcsetUrls(raw: string): string[] {
  return srcsetCandidates(raw).map(({ url }) => url);
}

export function srcsetCandidates(raw: string): { url: string; width?: number; density?: number }[] {
  const space = /[\t\n\f\r ]/;
  const urls: { url: string; width?: number; density?: number }[] = [];
  let pos = 0;
  while (pos < raw.length) {
    while (pos < raw.length && (space.test(raw[pos]) || raw[pos] === ",")) pos++;
    const start = pos;
    while (pos < raw.length && !space.test(raw[pos])) pos++;
    const token = raw.slice(start, pos);
    if (!token) break;
    if (token.endsWith(",")) {
      urls.push({ url: token.replace(/,+$/, "") });
      continue;
    }

    const descriptors: string[] = [];
    let inParens = false;
    let descriptor = "";
    for (; pos < raw.length; pos++) {
      const ch = raw[pos];
      if (!inParens && (ch === "," || space.test(ch))) {
        if (descriptor) descriptors.push(descriptor);
        descriptor = "";
        if (ch === ",") break;
      } else {
        descriptor += ch;
        if (ch === "(") inParens = true;
        if (ch === ")") inParens = false;
      }
    }
    if (descriptor) descriptors.push(descriptor);
    if (validSrcsetDescriptors(descriptors)) {
      const score = (suffix: string) => descriptors.find((value) => value.endsWith(suffix))?.slice(0, -1);
      const width = score("w");
      const density = score("x");
      urls.push({ url: token, width: width === undefined ? undefined : Number(width), density: density === undefined ? undefined : Number(density) });
    }
  }
  return urls;
}

function validSrcsetDescriptors(descriptors: string[]): boolean {
  let width = false;
  let height = false;
  let density = false;
  for (const value of descriptors) {
    if (/^\d*[1-9]\d*w$/.test(value) && !width && !density) {
      width = true;
    } else if (/^\d*[1-9]\d*h$/.test(value) && !height && !density) {
      height = true;
    } else if (/^-?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?x$/.test(value) && !width && !height && !density) {
      const number = Number(value.slice(0, -1));
      if (!Number.isFinite(number) || number < 0) return false;
      density = true;
    } else {
      return false;
    }
  }
  return !height || width;
}
