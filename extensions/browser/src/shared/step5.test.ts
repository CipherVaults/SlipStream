// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { browserHandoff, DownloadTraces, encodeForm, scopedCookie } from "./handoff";
import { defaults, interceptionReason, readSettings, toggleExcludedSite } from "./downloads";
import { isInlineOpen, isJsPdfViewer, largestImage, selectedLinks } from "./pageTools";
import { emptyState, toolbarBadge } from "./state";
import type { TelemetryBatch } from "@slipstream/ipc-types";

const page = new URL("https://publisher.example.org/page");
const initial = new URL("https://publisher.example.org/get");
const hop = new URL("https://redirect.files.example.net/ticket");
const final = new URL("https://cdn.example.org/asset.zip");
const cookie = (name: string, sameSite = "no_restriction", storeId = "regular") => ({
  name, value: "fixture", secure: true, sameSite, storeId,
});

function trace() {
  const requests = new DownloadTraces();
  requests.start({
    requestId: "download", tabId: 4, type: "main_frame", method: "POST",
    url: initial.href, initiator: page.href, incognito: false, cookieStoreId: "regular",
  }, { formData: { ticket: ["one", "ü + two"] } }, 1);
  requests.sent("download", initial.href, [
    { name: "Content-Type", value: "application/x-www-form-urlencoded; charset=UTF-8" },
  ]);
  requests.redirect("download", hop.href);
  requests.redirect("download", final.href);
  return requests;
}

describe("browser replay", () => {
  it("carries the original POST and scopes cookies over the observed redirect chain", async () => {
    const requests = trace();
    const captured = requests.take({
      url: initial.href, finalUrl: final.href, referrer: page.href, cookieStoreId: "regular",
    }, 4, 2);
    const getAll = vi.fn(async ({ url, partitionKey }: { url: string; partitionKey?: { topLevelSite?: string } }) => {
      if (partitionKey) {
        return [
          { ...cookie("chips"), partitionKey },
          { ...cookie("other"), partitionKey: { topLevelSite: "https://elsewhere.org" } },
        ];
      }
      return [
        cookie(new URL(url).hostname.split(".")[0]),
        cookie("strict", "strict"),
        cookie("lax", "lax"),
        cookie("wrong_store", "no_restriction", "private"),
      ];
    });
    const result = await browserHandoff(initial, final, captured, page, { topSite: page, storeId: "regular" }, getAll);
    expect(result).toEqual({
      finalUrl: final.href, form_body: "ticket=one&ticket=%C3%BC+%2B+two", private_window: undefined,
      cookies: [
        { url: initial.href, value: "publisher=fixture; chips=fixture" },
        { url: hop.href, value: "redirect=fixture; chips=fixture" },
        { url: final.href, value: "cdn=fixture; chips=fixture" },
      ],
    });
    expect(getAll.mock.calls.some(([query]) => query.partitionKey?.topLevelSite === "https://example.org")).toBe(true);
    expect(requests.take({ url: initial.href, finalUrl: final.href }, 4, 3)).toBeUndefined();
  });

  it("omits cookies for HTTP after any HTTPS hop, even cookies without Secure", async () => {
    const insecure = new URL("http://publisher.example.org/asset.zip");
    const getAll = vi.fn(async () => [{ ...cookie("plain"), secure: false }]);
    const result = await browserHandoff(initial, insecure, undefined, page, {}, getAll);
    expect(result.cookies).toEqual([{ url: initial.href, value: "plain=fixture" }]);
    expect(getAll).toHaveBeenCalledOnce();
    expect(getAll).toHaveBeenCalledWith({ url: initial.href });
  });

  it("uses Strict only for a verified same-site request and falls back when partition APIs are unavailable", async () => {
    const getAll = vi.fn(async (query: { partitionKey?: object }) => {
      if (query.partitionKey) throw new Error("unsupported");
      return [cookie("strict", "strict")];
    });
    expect(await scopedCookie(getAll, initial, { site: page, topSite: page, strict: true })).toBe("strict=fixture");
    expect(await scopedCookie(getAll, hop, { site: page, topSite: page, strict: true })).toBeUndefined();
    expect(await scopedCookie(getAll, initial, { strict: true })).toBeUndefined();
  });

  it("requires an explicit private store and carries its isolation flag", async () => {
    const getAll = vi.fn(async () => [cookie("ordinary"), cookie("private", "no_restriction", "private")]);
    let result = await browserHandoff(initial, initial, undefined, page, { privateWindow: true }, getAll);
    expect(result).toMatchObject({ private_window: true, cookies: [] });
    expect(getAll).not.toHaveBeenCalled();
    result = await browserHandoff(initial, initial, undefined, page, { privateWindow: true, storeId: "private" }, getAll);
    expect(result.cookies).toEqual([{ url: initial.href, value: "private=fixture" }]);
    expect(getAll).toHaveBeenCalledWith({ url: initial.href, storeId: "private" });
  });

  it("preserves encoded bytes, skips file requests, and withholds an unattributed POST body", () => {
    const bytes = new TextEncoder().encode("first=a%2Bb&first=second");
    expect(encodeForm({ raw: [{ bytes: bytes.buffer as ArrayBuffer }] })).toBe("first=a%2Bb&first=second");
    expect(encodeForm({ raw: [{ file: "fixture" }], formData: { file: ["x"] } })).toBeUndefined();
    expect(encodeForm({ formData: { file: [new ArrayBuffer(2)] } })).toBeUndefined();
    expect(encodeForm({ formData: { over: ["a".repeat(65536)] } })).toBeUndefined();
    const requests = trace();
    const captured = requests.take({
      url: initial.href, finalUrl: final.href, referrer: page.href, cookieStoreId: "regular",
    }, 99, 2);
    expect(captured).toMatchObject({ post: true });
    expect(captured?.body).toBeUndefined();

    requests.start({
      requestId: "upload", tabId: 4, type: "main_frame", method: "POST", url: initial.href,
    }, { formData: { name: ["fixture"] } }, 3);
    requests.sent("upload", initial.href, [{ name: "Content-Type", value: "multipart/form-data; boundary=example" }]);
    expect(requests.take({ url: initial.href }, 4, 4)).toMatchObject({ post: true });
  });
});

describe("page tools", () => {
  it("opts in only for directly opened PDF, audio and video, skipping JS PDF viewers", () => {
    const response = {
      type: "sub_frame", statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "application/pdf; charset=utf-8" }],
    };
    const doc = document.implementation.createHTMLDocument();
    doc.body.innerHTML = '<div id="viewerContainer"><div id="viewer"></div></div>';
    expect(defaults.interceptInlineOpen).toBe(false);
    expect(readSettings({ interceptInlineOpen: true }).interceptInlineOpen).toBe(true);
    expect(isInlineOpen(response)).toBe(true);
    expect(isInlineOpen(response, isJsPdfViewer(doc))).toBe(false);
    expect(isInlineOpen({ ...response, type: "xmlhttprequest" })).toBe(false);
    expect(isInlineOpen({ ...response, responseHeaders: [...response.responseHeaders, { name: "Content-Disposition", value: "attachment" }] })).toBe(false);
    expect(isInlineOpen({ ...response, type: "main_frame", responseHeaders: [{ name: "Content-Type", value: "audio/mpeg" }] })).toBe(true);
  });

  it("uses the largest supported srcset, respects dimensions, and keeps commas in image URLs", () => {
    const img = { src: "/small.png", currentSrc: "/medium.png", width: 320, height: 240, displayWidth: 150,
      sets: [
        { srcset: "/very-large.html 4000w, /a,transform.webp 1200w" },
        { srcset: "/bad 5000w", type: "application/pdf" },
        { srcset: "/density.png 2x" },
      ],
    };
    expect(largestImage(img, page.href)).toBe("https://publisher.example.org/a,transform.webp");
    expect(largestImage({ ...img, width: 320, height: 1 }, page.href)).toBeUndefined();
    expect(largestImage({ ...img, sets: [{ srcset: "/img?id=1 1200w", type: "image/webp" }] }, page.href))
      .toBe("https://publisher.example.org/img?id=1");
  });

  it("takes only anchors intersecting the document selection", () => {
    document.body.innerHTML = '<a id="chosen" href="https://example.org/a.zip">Choose</a><a href="https://example.org/b.zip">Do not choose</a>';
    const range = document.createRange();
    range.selectNodeContents(document.getElementById("chosen")!);
    document.getSelection()?.removeAllRanges();
    document.getSelection()?.addRange(range);
    expect(selectedLinks(document)).toEqual(["https://example.org/a.zip"]);
    document.getSelection()?.removeAllRanges();
    document.body.replaceChildren();
  });

  it("toggles the current host and returns a concise keep reason", () => {
    const excluded = toggleExcludedSite(defaults, page);
    const item = { url: initial.href, finalUrl: final.href, filename: "a.zip", fileSize: 10 };
    expect(excluded.excludedSites).toEqual(["publisher.example.org"]);
    expect(interceptionReason(item, excluded, { connected: true, altHeld: false })).toBe("Site excluded");
    expect(toggleExcludedSite(excluded, page).excludedSites).toEqual([]);
    expect(interceptionReason(item, defaults, { connected: false, altHeld: false })).toBe("Desktop disconnected");
  });

  it("uses red disconnected, blue active count and a paused badge", () => {
    const batch = { active_count: 5, transfers: [] } as unknown as TelemetryBatch;
    const connected = { ...emptyState, connected: true, batch };
    expect(toolbarBadge(emptyState, false)).toEqual({ text: "!", color: "#c9363e" });
    expect(toolbarBadge(connected, true)).toEqual({ text: "5", color: "#2563eb" });
    expect(toolbarBadge(connected, false).text).toBe("II");
    expect(toolbarBadge({ ...connected, batch: { ...batch, active_count: 0 } }, true).text).toBe("");
  });
});

