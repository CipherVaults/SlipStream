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

export function selectedLinks(page: Document): string[] {
  const selection = page.getSelection();
  if (!selection || selection.isCollapsed) return [];
  const ranges = Array.from({ length: selection.rangeCount }, (_, index) => selection.getRangeAt(index));
  return downloadLinks([
    ...Array.from(page.querySelectorAll<HTMLAnchorElement>("a[href]"))
      .filter((anchor) => ranges.some((range) => range.intersectsNode(anchor))).map((anchor) => anchor.href),
    ...(selection.toString().match(/https?:\/\/[^\s<>"']+/gi) ?? []),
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
    && (mime === "application/pdf" || /^(?:audio|video)\/[\w.+-]+$/.test(mime));
}

