import { mount } from "@vue/test-utils";
import { beforeEach, describe, expect, it } from "vitest";

import {
  appendAttachmentDimensionsFragment,
  clearAttachmentDimensionCache,
  parseAttachmentDimensionsFromUrl,
  registerAttachmentDimensions,
  resolveImageDimensions,
} from "../lib/attachmentDimensions";
import { renderMarkdownToHtml } from "../lib/markdown";
import { resolveComposerImagePreview } from "../components/mainChat/attachmentPreview";
import MainChatMessageList from "../components/MainChatMessageList.vue";
import MainChatPendingImageViewer from "../components/MainChatPendingImageViewer.vue";

describe("uploaded image attachment dimensions (Issue #918)", () => {
  beforeEach(() => {
    clearAttachmentDimensionCache();
  });

  it("appends, parses, caches, and validates attachment dimensions safely", () => {
    const baseUrl = "/api/attachments/att-918/raw?workspace=%2Ftmp%2Fads";
    const withDims = appendAttachmentDimensionsFragment(baseUrl, { width: 1280, height: 720 });
    expect(withDims).toBe(`${baseUrl}#w=1280&h=720`);

    const parsed = parseAttachmentDimensionsFromUrl(withDims);
    expect(parsed).toEqual({
      cleanUrl: baseUrl,
      dimensions: { width: 1280, height: 720 },
    });

    // Rejects invalid, non-integer, out-of-range, or injection dimension fragments.
    expect(appendAttachmentDimensionsFragment(baseUrl, { width: 0, height: 100 })).toBe(baseUrl);
    expect(appendAttachmentDimensionsFragment(baseUrl, { width: 20_001, height: 100 })).toBe(baseUrl);
    expect(parseAttachmentDimensionsFromUrl(`${baseUrl}#w=100;color:red&h=200`)).toEqual({
      cleanUrl: `${baseUrl}#w=100;color:red&h=200`,
      dimensions: null,
    });

    // External, protocol-relative, WHATWG origin-escape (`/\...`, `/\t/...`), and
    // non-root-relative URLs (even with `/api/attachments/.../raw` paths) are never mutated
    // and cannot poison the local attachment dimension cache.
    const externalMatchingPath = "https://external.example/api/attachments/att-ext/raw#w=9999&h=1";
    const protocolRelative = "//external.example/api/attachments/att-ext/raw#w=9999&h=1";
    const backslashOriginEscape = "/\\evil.com/api/attachments/att-ext/raw#w=9999&h=1";
    const tabOriginEscape = "/\t/evil.com/api/attachments/att-ext/raw#w=9999&h=1";
    const localhostBackslashEscape = "/\\localhost/api/attachments/att-ext/raw#w=9999&h=1";
    const relativeNoLeadingSlash = "api/attachments/att-ext/raw#w=100&h=100";
    for (const untrusted of [
      externalMatchingPath,
      protocolRelative,
      backslashOriginEscape,
      tabOriginEscape,
      localhostBackslashEscape,
      relativeNoLeadingSlash,
    ]) {
      expect(parseAttachmentDimensionsFromUrl(untrusted)).toEqual({
        cleanUrl: untrusted,
        dimensions: null,
      });
      expect(resolveImageDimensions(untrusted)).toEqual({
        cleanUrl: untrusted,
        dimensions: null,
      });
      expect(appendAttachmentDimensionsFragment(untrusted, { width: 800, height: 600 })).toBe(untrusted);
    }
    expect(resolveImageDimensions("/api/attachments/att-ext/raw")).toEqual({
      cleanUrl: "/api/attachments/att-ext/raw",
      dimensions: null,
    });

    // Cached upload dimensions resolve for exact same-origin attachment keys.
    registerAttachmentDimensions("/api/attachments/att-cached/raw", { width: 640, height: 480 });
    expect(resolveImageDimensions("/api/attachments/att-cached/raw")).toEqual({
      cleanUrl: "/api/attachments/att-cached/raw",
      dimensions: { width: 640, height: 480 },
    });
  });

  it("renders markdown attachment images with auto aspect-ratio and height-aware max-width while preserving fallback", () => {
    const htmlWithDims = renderMarkdownToHtml(
      "![attachment 1](/api/attachments/att-md-1/raw?workspace=%2Ftmp%2Fads#w=1200&h=800)",
    );
    expect(htmlWithDims).toContain('src="/api/attachments/att-md-1/raw?workspace=%2Ftmp%2Fads"');
    expect(htmlWithDims).not.toContain("#w=1200");
    expect(htmlWithDims).toContain('width="1200"');
    expect(htmlWithDims).toContain('height="800"');
    expect(htmlWithDims).toContain("aspect-ratio: auto 1200 / 800");
    expect(htmlWithDims).toContain("max-width: min(var(--md-img-max-w, 25%), calc(var(--md-img-max-h, 20vh) * 1200 / 800))");

    // External URLs with `/api/attachments/.../raw#w=...` stay untouched.
    const htmlExternal = renderMarkdownToHtml(
      "![ext](https://external.example/api/attachments/att-ext/raw#w=9999&h=1)",
    );
    expect(htmlExternal).toContain('src="https://external.example/api/attachments/att-ext/raw#w=9999&amp;h=1"');
    expect(htmlExternal).not.toContain('width="9999"');

    // Legacy attachment without dimensions renders cleanly without width/height attributes.
    const htmlLegacy = renderMarkdownToHtml("![attachment 1](/api/attachments/att-legacy/raw)");
    expect(htmlLegacy).toContain('src="/api/attachments/att-legacy/raw"');
    expect(htmlLegacy).not.toContain("width=");
    expect(htmlLegacy).not.toContain("height=");
    expect(htmlLegacy).not.toContain("aspect-ratio");

    // Composer preview preserves token query and exposes parsed dimensions.
    const preview = resolveComposerImagePreview(
      "![attachment 1](/api/attachments/att-comp/raw?workspace=%2Ftmp%2Fads#w=800&h=600)",
      { apiToken: "tok" },
    );
    expect(preview).toEqual({
      src: "/api/attachments/att-comp/raw?workspace=%2Ftmp%2Fads&token=tok",
      href: "/api/attachments/att-comp/raw?workspace=%2Ftmp%2Fads&token=tok",
      width: 800,
      height: 600,
    });
  });

  it("propagates image dimensions to user attachment thumbnails and lightbox viewer including parenthesized workspace paths", async () => {
    const content =
      "Check layout:\n\n![attachment 1](/api/attachments/att-ui-1/raw?workspace=%2Ftmp%2Fproject(v2)#w=1170&h=2532)\n![attachment 2](/api/attachments/att-ui-2/raw)";
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [{ id: "u-dims-1", role: "user", kind: "text", content, ts: 1000 }],
        copiedMessageId: null,
        formatMessageTs: () => "10:00",
        liveStepExpanded: false,
        liveStepHasOverflow: false,
        liveStepCanToggleExpanded: false,
        liveStepOutlineItems: [],
        liveStepOutlineHiddenCount: 0,
        liveStepCollapsedTrivialOutline: false,
      },
      global: {
        stubs: {
          MarkdownContent: true,
          ChatFilePreviewModal: true,
          Teleport: true,
        },
      },
      attachTo: document.body,
    });

    // Parenthesized workspace path must not leak `#w=...&h=...` into visible user message text.
    const mdStub = wrapper.find("markdown-content-stub");
    expect(mdStub.attributes("content")).toBe("Check layout:");

    const thumbs = wrapper.findAll(".msgAttachmentThumb");
    expect(thumbs).toHaveLength(2);

    const firstImg = thumbs[0]!.find("img");
    expect(firstImg.attributes("src")).toBe("/api/attachments/att-ui-1/raw?workspace=%2Ftmp%2Fproject(v2)");
    expect(firstImg.attributes("width")).toBe("1170");
    expect(firstImg.attributes("height")).toBe("2532");
    expect(firstImg.attributes("style")).toContain("aspect-ratio: auto 1170 / 2532");

    const secondImg = thumbs[1]!.find("img");
    expect(secondImg.attributes("src")).toBe("/api/attachments/att-ui-2/raw");
    expect(secondImg.attributes("width")).toBeUndefined();
    expect(secondImg.attributes("height")).toBeUndefined();

    // Opening lightbox passes reserved proportional width + auto aspect-ratio to MainChatPendingImageViewer.
    await thumbs[0]!.trigger("click");
    const viewer = wrapper.findComponent(MainChatPendingImageViewer);
    expect(viewer.exists()).toBe(true);
    const viewerImgs = viewer.findAll("img.attachmentsViewerImg");
    expect(viewerImgs).toHaveLength(2);
    expect(viewerImgs[0]!.attributes("src")).toBe("/api/attachments/att-ui-1/raw?workspace=%2Ftmp%2Fproject(v2)");
    expect(viewerImgs[0]!.attributes("width")).toBe("1170");
    expect(viewerImgs[0]!.attributes("height")).toBe("2532");
    expect(viewerImgs[0]!.attributes("style")).toContain("aspect-ratio: auto 1170 / 2532");
    expect(viewerImgs[0]!.attributes("style")).toContain(
      "width: min(1170px, var(--viewer-max-w), calc(var(--viewer-max-h) * 1170 / 2532))",
    );
    expect(viewerImgs[1]!.attributes("width")).toBeUndefined();
    expect(viewerImgs[1]!.attributes("style")).toBeUndefined();

    // Once the image finishes decoding (`@load`), release the pre-decode inline style so
    // EXIF-rotated JPEGs adopt their true decoded natural dimensions without pillarboxing.
    await viewerImgs[0]!.trigger("load");
    expect(viewerImgs[0]!.attributes("style")).toBeUndefined();

    wrapper.unmount();
  });
});
