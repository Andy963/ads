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

    // External URLs with unrelated fragments are untouched.
    const externalUrl = "https://example.com/pic.png#w=800&h=600";
    expect(parseAttachmentDimensionsFromUrl(externalUrl)).toEqual({
      cleanUrl: externalUrl,
      dimensions: null,
    });

    // Cached upload dimensions resolve for bare attachment URLs too.
    registerAttachmentDimensions("/api/attachments/att-cached/raw", { width: 640, height: 480 });
    expect(resolveImageDimensions("/api/attachments/att-cached/raw")).toEqual({
      cleanUrl: "/api/attachments/att-cached/raw",
      dimensions: { width: 640, height: 480 },
    });
  });

  it("renders markdown attachment images with width, height, and aspect-ratio while preserving fallback", () => {
    const htmlWithDims = renderMarkdownToHtml(
      "![attachment 1](/api/attachments/att-md-1/raw?workspace=%2Ftmp%2Fads#w=1200&h=800)",
    );
    expect(htmlWithDims).toContain('src="/api/attachments/att-md-1/raw?workspace=%2Ftmp%2Fads"');
    expect(htmlWithDims).not.toContain("#w=1200");
    expect(htmlWithDims).toContain('width="1200"');
    expect(htmlWithDims).toContain('height="800"');
    expect(htmlWithDims).toContain('style="aspect-ratio: 1200 / 800"');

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

  it("propagates image dimensions to user attachment thumbnails and lightbox viewer", async () => {
    const content =
      "Check layout:\n\n![attachment 1](/api/attachments/att-ui-1/raw#w=1600&h=900)\n![attachment 2](/api/attachments/att-ui-2/raw)";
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

    const thumbs = wrapper.findAll(".msgAttachmentThumb");
    expect(thumbs).toHaveLength(2);

    const firstImg = thumbs[0]!.find("img");
    expect(firstImg.attributes("src")).toBe("/api/attachments/att-ui-1/raw");
    expect(firstImg.attributes("width")).toBe("1600");
    expect(firstImg.attributes("height")).toBe("900");
    expect(firstImg.attributes("style")).toContain("aspect-ratio: 1600 / 900");

    const secondImg = thumbs[1]!.find("img");
    expect(secondImg.attributes("src")).toBe("/api/attachments/att-ui-2/raw");
    expect(secondImg.attributes("width")).toBeUndefined();
    expect(secondImg.attributes("height")).toBeUndefined();

    // Opening lightbox passes reserved dimensions to MainChatPendingImageViewer.
    await thumbs[0]!.trigger("click");
    const viewer = wrapper.findComponent(MainChatPendingImageViewer);
    expect(viewer.exists()).toBe(true);
    const viewerImgs = viewer.findAll("img.attachmentsViewerImg");
    expect(viewerImgs).toHaveLength(2);
    expect(viewerImgs[0]!.attributes("src")).toBe("/api/attachments/att-ui-1/raw");
    expect(viewerImgs[0]!.attributes("width")).toBe("1600");
    expect(viewerImgs[0]!.attributes("height")).toBe("900");
    expect(viewerImgs[0]!.attributes("style")).toContain("aspect-ratio: 1600 / 900");
    expect(viewerImgs[1]!.attributes("width")).toBeUndefined();

    wrapper.unmount();
  });
});
