import { downloadLinks, httpUrl, srcsetCandidates } from "./downloads";

export const imageType = /\.(?:avif|bmp|gif|ico|jpe?g|jxl|png|svg|tiff?|webp)(?:$|[?#])/i;
const imageMime = /^image\/(?:avif|bmp|gif|jpeg|jxl|png|svg\+xml|tiff|webp|x-icon)$/i;

type ImageInput = {
  src: string;
  currentSrc: string;
  width: number;
  height: number;
  displayWidth: number;
  sets: { srcset: string; type?: string }[];
};

export function largestImage(image: ImageInput, base: string, minPixels = 128): string | undefined {
  const { width, height, displayWidth } = image;
  if (!width || !height) return;
  const candidates = [
    ...image.sets.flatMap(({ srcset, type }) => !type || imageMime.test(type)
      ? srcsetCandidates(srcset).map(({ url, width, density }) => ({
        raw: url, width: width ?? (displayWidth || image.width) * (density ?? 1), declaredImage: !!type,
      }))
      : []),
    { raw: image.currentSrc, width, declaredImage: true },
    { raw: image.src, width: displayWidth || width, declaredImage: false },
  ];
  let best: { url: string; width: number } | undefined;
  for (const candidate of candidates) {
    if (!candidate.raw || candidate.width < minPixels || candidate.width * (height / width) < minPixels) continue;
    let resolved: string;
    try { resolved = new URL(candidate.raw, base).href; } catch { continue; }
    if (!httpUrl(resolved) || !candidate.declaredImage && !imageType.test(resolved)) continue;
    if (!best || candidate.width > best.width) best = { url: resolved, width: candidate.width };
  }
  return best?.url;
}

export function pageImages(page: Document): string[] {
  return downloadLinks(Array.from(page.images, (img) => {
    const picture = img.parentElement?.tagName === "PICTURE" ? img.parentElement : undefined;
    const sources = [...Array.from(picture?.querySelectorAll("source[srcset]") ?? []), img];
    return largestImage({
      src: img.getAttribute("src") ?? "", currentSrc: img.currentSrc,
      width: img.naturalWidth, height: img.naturalHeight, displayWidth: img.width,
      sets: sources.flatMap((source) => ["srcset", "data-srcset"].map((attr) => ({
        srcset: source.getAttribute(attr) ?? "", type: source.getAttribute("type") ?? undefined,
      }))),
    }, page.baseURI);
  }));
}

const XLINK_NS = "http://www.w3.org/1999/xlink";

export function anchorHref(anchor: Element, baseURI: string): string {
  const raw = anchor.getAttribute("href")
    ?? anchor.getAttributeNS?.(XLINK_NS, "href")
    ?? anchor.getAttribute("xlink:href")
    ?? (typeof (anchor as HTMLAnchorElement).href === "string" ? (anchor as HTMLAnchorElement).href : "");
  const trimmed = raw?.trim();
  if (!trimmed) return "";
  try {
    return new URL(trimmed, anchor.baseURI || baseURI).href;
  } catch {
    return "";
  }
}

export function extractPlainTextUrls(text: string): string[] {
  const matches = text.match(/https?:\/\/[^\s<>"'`]+/gi) ?? [];
  const results: string[] = [];
  for (let candidate of matches) {
    while (candidate.length > 0) {
      if (/[.,;:!?]$/.test(candidate)) {
        candidate = candidate.slice(0, -1);
        continue;
      }
      const last = candidate.at(-1);
      if (last === ")" || last === "]" || last === "}") {
        const open = last === ")" ? "(" : last === "]" ? "[" : "{";
        const opens = candidate.split(open).length - 1;
        const closes = candidate.split(last).length - 1;
        if (closes > opens) {
          candidate = candidate.slice(0, -1);
          continue;
        }
      }
      break;
    }
    if (candidate) results.push(candidate);
  }
  return results;
}

export function findAnchorInEvent(event: Event): Element | null {
  const path = typeof event.composedPath === "function" ? event.composedPath() : [];
  for (const node of path) {
    if (node && typeof (node as Element).matches === "function") {
      const el = node as Element;
      if (el.matches("a[href]") || (el.localName === "a" && (el.hasAttribute("xlink:href") || el.hasAttributeNS?.(XLINK_NS, "href")))) {
        return el;
      }
    }
  }
  const target = event.target as Element | null;
  return target?.closest?.("a[href]") ?? null;
}

export function selectedLinks(page: Document): string[] {
  const selection = page.getSelection();
  if (!selection || selection.isCollapsed) return [];
  const ranges = Array.from({ length: selection.rangeCount }, (_, index) => selection.getRangeAt(index));
  const anchors = Array.from(page.querySelectorAll("a"))
    .filter((anchor) => ranges.some((range) => range.intersectsNode(anchor)))
    .map((anchor) => anchorHref(anchor, page.baseURI))
    .filter(Boolean);
  return downloadLinks([
    ...anchors,
    ...extractPlainTextUrls(selection.toString()),
  ]);
}

export function isJsPdfViewer(page: Pick<Document, "querySelector">): boolean {
  return !!page.querySelector(
    "#viewerContainer #viewer, #viewer.pdfViewer, .pdfViewer .page[data-page-number], "
    + "script[src*='pdfjs'], script[src*='pdf.worker'], script[src*='/pdf.mjs'], iframe[src*='viewer.html?file=']",
  );
}

export function isInlineOpen({ type, statusCode, responseHeaders }: {
  type: string; statusCode: number; responseHeaders?: { name: string; value?: string }[];
}, viewer = false): boolean {
  if (viewer || (type !== "main_frame" && type !== "sub_frame") || statusCode !== 200) return false;
  const header = (key: string) => responseHeaders?.find(({ name }) => name.toLowerCase() === key)?.value ?? "";
  const mime = header("content-type").split(";", 1)[0].trim().toLowerCase();
  return !/^\s*attachment\b/i.test(header("content-disposition"))
    && (mime === "application/pdf" || mime === "application/ogg" || /^(?:audio|video)\/[\w.+-]+$/.test(mime));
}

