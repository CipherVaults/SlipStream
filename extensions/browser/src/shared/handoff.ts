import type { BrowserHandoff } from "@slipstream/ipc-types";
import { getDomain } from "tldts";
import { httpUrl, isPublicHttpUrl, isSameSiteHostname } from "./downloads";

type RequestPage = { initiator?: string; documentUrl?: string; originUrl?: string; incognito?: boolean; cookieStoreId?: string };
type Details = RequestPage & { requestId: string; url: string; tabId: number; type: string; method: string };
type Body = { formData?: Record<string, unknown[]>; raw?: { bytes?: ArrayBuffer; file?: string }[]; error?: string };
type Trace = {
  hops: string[];
  tabId: number;
  page?: URL;
  incognito?: boolean;
  storeId?: string;
  post: boolean;
  body?: string;
  time: number;
};
type Download = { url: string; finalUrl?: string; referrer?: string; incognito?: boolean; cookieStoreId?: string };
type Header = { name: string; value?: string };
const MAX_BODY = 64 * 1024;
const MAX_HOPS = 12;
const TTL = 30_000;

export const navigation = (type: string): boolean => type === "main_frame" || type === "sub_frame";
export function cleanUrl(raw?: string): URL | undefined {
  const url = httpUrl(raw);
  if (!url || url.href.length > 8192 || !isPublicHttpUrl(url.href)) return;
  url.hash = "";
  return url;
}
export const sameSite = (first: URL, second: URL): boolean =>
  first.protocol === second.protocol && isSameSiteHostname(first.hostname, second.hostname);

export function encodeForm(body?: Body): string | undefined {
  if (!body || body.error || body.raw?.some((part) => part.file !== undefined)) return;
  if (body.raw?.length) {
    const size = body.raw.reduce((total, part) => total + (part.bytes?.byteLength ?? 0), 0);
    if (size > MAX_BODY || body.raw.some((part) => !part.bytes)) return;
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const part of body.raw) {
      const buffer = new Uint8Array(part.bytes!);
      bytes.set(buffer, offset);
      offset += buffer.length;
    }
    const raw = new TextDecoder().decode(bytes);
    if (/^(?:[A-Za-z0-9.*_+=&-]|%[a-f0-9]{2})*$/i.test(raw)) return raw;
    return;
  }
  if (!body.formData) return;
  const fields = new URLSearchParams();
  let size = 0;
  for (const [name, values] of Object.entries(body.formData)) {
    for (const value of values) {
      if (typeof value !== "string" || (size += name.length + value.length + 2) > MAX_BODY) return;
      fields.append(name, value);
    }
  }
  const value = fields.toString();
  if (value.length <= MAX_BODY) return value;
}

export class DownloadTraces {
  private readonly requests = new Map<string, Trace>();
  private readonly pendingForms = new Map<string, string>();

  clear(tabId: number): void {
    for (const [requestId, entry] of this.requests) {
      if (entry.tabId === tabId) this.remove(requestId);
    }
  }

  private remove(requestId: string): void {
    this.requests.delete(requestId);
    this.pendingForms.delete(requestId);
  }

  private prune(now: number): void {
    for (const [requestId, entry] of this.requests) {
      if (now - entry.time >= TTL) this.remove(requestId);
    }
  }

  start(details: Details, body?: Body, now = Date.now()): void {
    this.prune(now);
    if (details.tabId < 0 || !navigation(details.type)) return;
    const url = cleanUrl(details.url);
    if (!url) return;
    const existing = this.requests.get(details.requestId);
    if (existing) {
      this.append(existing, url);
      existing.time = now;
      return;
    }
    if (this.requests.size >= 250) this.remove(this.requests.keys().next().value!);
    const post = details.method === "POST";
    const entry: Trace = {
      hops: [url.href], tabId: details.tabId, time: now, post,
      page: cleanUrl(details.documentUrl ?? details.initiator ?? details.originUrl),
      incognito: details.incognito, storeId: details.cookieStoreId,
    };
    this.requests.set(details.requestId, entry);
    if (post) {
      const data = encodeForm(body);
      if (data !== undefined) this.pendingForms.set(details.requestId, data);
    }
  }

  sent(requestId: string, url: string, headers: Header[]): void {
    const entry = this.requests.get(requestId);
    if (!entry || !this.pendingForms.has(requestId) || cleanUrl(url)?.href !== entry.hops[0]) return;
    const raw = this.pendingForms.get(requestId);
    this.pendingForms.delete(requestId);
    const types = headers.filter(({ name }) => name.toLowerCase() === "content-type");
    if (types.length === 1 && types[0].value?.split(";", 1)[0].trim().toLowerCase() === "application/x-www-form-urlencoded") {
      entry.body = raw;
    }
  }

  redirect(requestId: string, target: string): void {
    const entry = this.requests.get(requestId);
    if (!entry) return;
    const url = cleanUrl(target);
    if (!url) {
      this.remove(requestId);
      return;
    }
    this.append(entry, url);
  }

  private append(entry: Trace, url: URL): void {
    if (entry.hops.at(-1) === url.href) return;
    if (entry.hops.length >= MAX_HOPS) {
      entry.hops.length = 0;
      entry.body = undefined;
      return;
    }
    if (entry.hops.length) entry.hops.push(url.href);
  }

  byRequest(requestId: string): Trace | undefined {
    this.prune(Date.now());
    return this.requests.get(requestId);
  }

  take(download: Download, tabId?: number, now = Date.now()): Trace | undefined {
    this.prune(now);
    const initial = cleanUrl(download.url);
    const final = cleanUrl(download.finalUrl || download.url);
    const referrer = cleanUrl(download.referrer);
    if (!initial || !final) return;
    const matches = [...this.requests].filter(([, entry]) =>
      entry.hops[0] === initial.href && entry.hops.at(-1) === final.href
      && (entry.incognito === undefined || Boolean(entry.incognito) === Boolean(download.incognito))
      && (entry.storeId === undefined || entry.storeId === download.cookieStoreId)
      && (tabId !== undefined && entry.tabId === tabId || Boolean(referrer && entry.page?.origin === referrer.origin)));
    // An ambiguous trace must never supply a body from a different browsing context.
    if (matches.length !== 1) {
      const match = matches.find(([, entry]) => entry.post)?.[1];
      return match && { ...match, body: undefined };
    }
    const [id, entry] = matches[0];
    this.remove(id);
    if (entry.post && entry.tabId !== tabId) entry.body = undefined;
    return entry;
  }
}

type PartitionKey = { topLevelSite?: string; hasCrossSiteAncestor?: boolean };
type Cookie = { name: string; value: string; secure: boolean; sameSite: string; storeId?: string; partitionKey?: PartitionKey };
type CookieQuery = { url: string; storeId?: string; partitionKey?: PartitionKey; firstPartyDomain?: string };
type GetCookies = (query: CookieQuery) => Promise<Cookie[]>;
type CookieContext = {
  site?: URL;
  topSite?: URL;
  storeId?: string;
  privateWindow?: boolean;
  isSubresource?: boolean;
  post?: boolean;
  strict?: boolean;
  downgrade?: boolean;
  crossSiteChain?: boolean;
  firefox?: boolean;
};

function partitionSite(url: URL): string {
  return url.protocol + "//" + (getDomain(url.hostname, { allowPrivateDomains: true }) ?? url.hostname);
}

export async function scopedCookie(getAll: GetCookies, url: URL, options: CookieContext): Promise<string | undefined> {
  if (options.privateWindow && !options.storeId || options.downgrade) return;
  const query: CookieQuery = {
    url: url.href,
    ...(options.storeId && { storeId: options.storeId }),
    ...(options.firefox && { firstPartyDomain: "" }),
  };
  const topLevelSite = options.topSite && partitionSite(options.topSite);
  const partitionKey = topLevelSite ? {
    topLevelSite,
    ...(options.firefox ? {} : {
      hasCrossSiteAncestor: !!options.isSubresource && (!options.site || !sameSite(options.topSite!, options.site) || !sameSite(options.topSite!, url)),
    }),
  } : undefined;
  const unpartitioned = await getAll(query).catch(() => []);
  const partitioned = partitionKey ? await getAll({ ...query, partitionKey }).catch(() => []) : [];
  const crossSite = options.crossSiteChain || !options.site || !sameSite(options.site, url);
  const cookies: string[] = [];
  let size = 0;
  for (const cookie of [
    ...unpartitioned.filter((cookie) => !cookie.partitionKey),
    ...partitioned.filter((cookie) => {
      const site = cleanUrl(cookie.partitionKey?.topLevelSite);
      return !!site && partitionSite(site) === topLevelSite
        && Boolean(cookie.partitionKey?.hasCrossSiteAncestor) === Boolean(partitionKey?.hasCrossSiteAncestor);
    }),
  ]) {
    if (options.storeId && cookie.storeId !== options.storeId || cookie.secure && url.protocol !== "https:") continue;
    if (cookie.sameSite === "strict" && (crossSite || !options.strict)) continue;
    if (crossSite && (options.isSubresource || options.post) && cookie.sameSite !== "no_restriction") continue;
    if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(cookie.name) || !/^[\x21\x23-\x2b\x2d-\x3a\x3c-\x5b\x5d-\x7e]*$/.test(cookie.value)) continue;
    const pair = cookie.name + "=" + cookie.value;
    if ((size += pair.length + 2) > 8192) break;
    cookies.push(pair);
  }
  return cookies.length ? cookies.join("; ") : undefined;
}

export async function browserHandoff(
  initial: URL,
  final: URL,
  trace: Trace | undefined,
  site: URL | undefined,
  context: Omit<CookieContext, "site">,
  getAll: GetCookies,
): Promise<BrowserHandoff> {
  const chain = trace?.hops.length ? trace.hops : [initial.href, final.href];
  const crossSiteChain = !site || chain.some((raw) => !sameSite(site, new URL(raw)));
  let seenHttps = site?.protocol === "https:" || context.topSite?.protocol === "https:";
  const cookies: NonNullable<BrowserHandoff["cookies"]> = [];
  for (const raw of new Set(chain)) {
    const url = new URL(raw);
    const downgrade = url.protocol === "http:" && seenHttps;
    seenHttps ||= url.protocol === "https:";
    const value = await scopedCookie(getAll, url, {
      ...context, site, downgrade, post: trace?.post, crossSiteChain,
      strict: raw === initial.href && !crossSiteChain && (Boolean(trace) || initial.href === final.href),
    });
    if (value) cookies.push({ url: raw, value });
  }
  return {
    finalUrl: final.href,
    cookies,
    form_body: trace?.body,
    private_window: context.privateWindow || undefined,
  };
}

