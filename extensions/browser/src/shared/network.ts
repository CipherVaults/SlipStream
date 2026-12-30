import { httpUrl, isPublicHttpUrl } from "./downloads";
import {
  isHls, isManifest, isMediaStream, mediaLength, mediaMime, parseContentRangeTotal,
  scopedHeaders, streamKind, type Header, type HlsVariant,
} from "./streams";

export { isPublicHttpUrl };

type Request = {
  tabId: number;
  frameId?: number;
  requestId: string;
  url: string;
  initiator?: string;
  documentUrl?: string;
  originUrl?: string;
  incognito?: boolean;
};
type Scope = { tabId: number; frameId: number; origin: string; topOrigin: string; time: number };
type RequestHeaders = Scope & { target: string; http: Record<string, string>; media: Record<string, string> };
export type StreamKind = "direct" | "hls" | "dash";
type Detection = Scope & {
  url: string;
  kind: StreamKind;
  mime: string;
  sizeBytes?: number;
  headers?: Record<string, string>;
  variants?: HlsVariant[];
  separateAudio?: boolean;
};
const TTL = 120_000;
const frameKey = (tabId: number, frameId: number) => tabId + ":" + frameId;
const streamUrlKey = (tabId: number, frameId: number, url: string) => tabId + ":" + frameId + ":" + url;
const requestPage = (details: Request) => httpUrl(details.documentUrl ?? details.initiator ?? details.originUrl);

export class ObservedNetwork {
  private requests = new Map<string, RequestHeaders>();
  private streams = new Map<string, Detection>();
  private streamsByUrl = new Map<string, Detection>();

  get cacheSize(): { requests: number; streams: number } {
    return { requests: this.requests.size, streams: this.streams.size };
  }

  prune(now = Date.now()): void {
    for (const [id, entry] of this.requests) {
      if (now - entry.time >= TTL) this.requests.delete(id);
    }
    for (const [key, entry] of this.streams) {
      if (now - entry.time >= TTL) this.streams.delete(key);
    }
    for (const [key, entry] of this.streamsByUrl) {
      if (now - entry.time >= TTL) this.streamsByUrl.delete(key);
    }
  }

  private scope(details: Request, tabUrl: string | undefined, now: number): Scope | undefined {
    const topOrigin = httpUrl(tabUrl)?.origin;
    const page = requestPage(details);
    const initiator = httpUrl(details.initiator ?? details.originUrl ?? details.documentUrl);
    const frameId = Math.max(0, details.frameId ?? 0);
    if (!topOrigin || !page || initiator?.origin !== page.origin || details.incognito || details.tabId < 0
      || (frameId === 0 && page.origin !== topOrigin)) return;
    return { tabId: details.tabId, frameId, origin: page.origin, topOrigin, time: now };
  }

  recordHeaders(details: Request, headers: Header[], tabUrl = requestPage(details)?.href): void {
    const now = Date.now();
    this.prune(now);
    this.requests.delete(details.requestId);
    const scope = this.scope(details, tabUrl, now);
    const target = httpUrl(details.url);
    if (!target || !scope) return;
    const http = scopedHeaders(target.href, scope.origin, scope.origin, headers);
    const media = scopedHeaders(target.href, scope.origin, scope.origin, headers, true);
    if (Object.keys(http).length || Object.keys(media).length) {
      this.keep(this.requests, details.requestId, { ...scope, target: target.href, http, media }, 250);
    }
  }

  recordStream(details: Request, tabUrl: string | undefined, headers: Header[]): boolean {
    const now = Date.now();
    this.prune(now);
    const scope = this.scope(details, tabUrl, now);
    const target = httpUrl(details.url);
    const mime = mediaMime(headers);
    const hasRange = headers.some(({ name }) => name.toLowerCase() === "content-range");
    const sizeBytes = parseContentRangeTotal(headers) ?? (hasRange ? undefined : mediaLength(headers));
    const detectBytes = hasRange ? sizeBytes : (sizeBytes ?? mediaLength(headers));
    if (!scope || !target || !isMediaStream(target.href, mime, detectBytes)) return false;
    const key = frameKey(details.tabId, scope.frameId);
    const urlKey = streamUrlKey(details.tabId, scope.frameId, target.href);
    const current = this.streams.get(key);
    const existingByUrl = this.streamsByUrl.get(urlKey);
    const matchesScope = current?.origin === scope.origin && current.topOrigin === scope.topOrigin;
    const sameStream = matchesScope && current?.url === target.href;
    const prevForUrl = existingByUrl && existingByUrl.origin === scope.origin && existingByUrl.topOrigin === scope.topOrigin
      ? existingByUrl : (sameStream ? current : undefined);
    const kind = streamKind(target, mime);
    const reqHeaders = this.requestHeaders(details.tabId, target.href, tabUrl, scope.frameId, scope.origin)?.media;
    const entry: Detection = {
      ...prevForUrl,
      ...scope,
      url: target.href,
      kind,
      mime,
      sizeBytes: sizeBytes ?? prevForUrl?.sizeBytes,
      headers: reqHeaders ?? prevForUrl?.headers,
    };
    this.keep(this.streamsByUrl, urlKey, entry, 250);
    if (current && matchesScope && isManifest(new URL(current.url), current.mime) && !isManifest(target, mime)) return false;
    if (current && matchesScope && current.variants?.some(({ url }) => url === target.href)) return false;
    this.keep(this.streams, key, entry, 150);
    return !sameStream;
  }

  stream(
    tabId: number,
    tabUrl: string | undefined,
    frameId?: number,
    frameUrl = tabUrl,
    preferredUrl?: string,
  ): Detection | undefined {
    this.prune();
    const origin = httpUrl(frameUrl)?.origin;
    const topOrigin = httpUrl(tabUrl)?.origin;
    const matches = (entry: Detection) => entry.tabId === tabId && entry.origin === origin && entry.topOrigin === topOrigin;
    if (preferredUrl && frameId !== undefined) {
      const byUrl = this.streamsByUrl.get(streamUrlKey(tabId, frameId, preferredUrl));
      if (byUrl && matches(byUrl)) return byUrl;
    }
    const exact = frameId === undefined ? undefined : this.streams.get(frameKey(tabId, frameId));
    if (exact && matches(exact)) return exact;
    if ((frameId !== undefined && frameId > 0) || origin !== topOrigin) return;
    return [...this.streams.values()].reverse().find(matches);
  }

  setHlsVariants(expected: Detection, variants: HlsVariant[], separateAudio: boolean): boolean {
    this.prune();
    const key = frameKey(expected.tabId, expected.frameId);
    const stream = this.streams.get(key);
    const urlKey = streamUrlKey(expected.tabId, expected.frameId, expected.url);
    const byUrl = this.streamsByUrl.get(urlKey);
    const target = stream && stream.origin === expected.origin && stream.topOrigin === expected.topOrigin
      && (stream.url === expected.url || variants.some(({ url }) => url === stream.url))
      ? stream
      : byUrl && byUrl.origin === expected.origin && byUrl.topOrigin === expected.topOrigin
        ? byUrl
        : undefined;
    if (!target || !isHls(new URL(expected.url), expected.mime)) return false;
    const updated: Detection = { ...expected, time: target.time, variants, separateAudio };
    this.keep(this.streamsByUrl, urlKey, updated, 250);
    if (stream === target) this.keep(this.streams, key, updated, 150);
    return true;
  }

  headers(tabId: number | undefined, target: string, tabUrl: string | undefined): Record<string, string> {
    return this.requestHeaders(tabId, target, tabUrl, 0, tabUrl)?.http ?? {};
  }

  mediaHeaders(tabId: number | undefined, target: string, tabUrl: string | undefined, frameId = 0, frameUrl = tabUrl): Record<string, string> {
    const live = this.requestHeaders(tabId, target, tabUrl, frameId, frameUrl)?.media;
    if (live) return live;
    const url = httpUrl(target);
    const origin = httpUrl(frameUrl)?.origin;
    const topOrigin = httpUrl(tabUrl)?.origin;
    if (tabId === undefined || !url || !origin || !topOrigin) return {};
    const cached = this.streamsByUrl.get(streamUrlKey(tabId, frameId, url.href));
    if (cached && cached.origin === origin && cached.topOrigin === topOrigin && cached.headers) {
      return cached.headers;
    }
    return {};
  }

  private requestHeaders(tabId: number | undefined, target: string, tabUrl: string | undefined, frameId: number, frameUrl: string | undefined) {
    this.prune();
    const origin = httpUrl(frameUrl)?.origin;
    const topOrigin = httpUrl(tabUrl)?.origin;
    const url = httpUrl(target);
    if (tabId === undefined || !topOrigin || !origin || !url) return;
    return [...this.requests.values()].reverse().find((entry) =>
      entry.tabId === tabId && entry.frameId === frameId && entry.target === url.href
      && entry.origin === origin && entry.topOrigin === topOrigin);
  }

  clear(tabId: number, frameId?: number): void {
    for (const [key, entry] of this.streams) {
      if (entry.tabId === tabId && (frameId === undefined || entry.frameId === frameId)) this.streams.delete(key);
    }
    for (const [key, entry] of this.streamsByUrl) {
      if (entry.tabId === tabId && (frameId === undefined || entry.frameId === frameId)) this.streamsByUrl.delete(key);
    }
    for (const [id, entry] of this.requests) {
      if (entry.tabId === tabId && (frameId === undefined || entry.frameId === frameId)) this.requests.delete(id);
    }
  }

  private keep<K, V>(map: Map<K, V>, key: K, value: V, limit: number): void {
    map.delete(key);
    map.set(key, value);
    if (map.size > limit) {
      const oldest = map.keys().next();
      if (!oldest.done) map.delete(oldest.value);
    }
  }
}
