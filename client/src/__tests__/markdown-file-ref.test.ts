import { describe, expect, it } from "vitest";

import { renderMarkdownToHtml } from "../lib/markdown";

describe("markdown file:// compact chips", () => {
  it("renders markdown file:// links as non-clickable file chips with basename, line ref, and icon", () => {
    const html = renderMarkdownToHtml(
      "Updated [runtimes.rs](file:///home/andy/repos/ads/rust-server/crates/ads-http/src/runtimes.rs#L1050) and [ws.rs](file:///home/andy/repos/ads/rust-server/crates/ads-http/src/ws.rs#L4615-L4755).",
    );

    expect(html).not.toContain("<a ");
    expect(html).not.toContain("file:///");
    expect(html).not.toContain("/home/andy/repos/ads");
    expect(html).toContain('class="md-file-ref" data-ext="rs"');
    expect(html).toContain('<span class="md-file-ref-name">runtimes.rs</span>');
    expect(html).toContain('<span class="md-file-ref-line"> · L1050</span>');
    expect(html).toContain('<span class="md-file-ref-name">ws.rs</span>');
    expect(html).toContain('<span class="md-file-ref-line"> · L4615-L4755</span>');
    expect(html).toContain("<svg ");
  });

  it("shortens full-path labels, strips duplicate line suffixes, and preserves symbol labels with target file icon", () => {
    const html = renderMarkdownToHtml(
      [
        "[/home/andy/repos/ads/client/src/App.vue](file:///home/andy/repos/ads/client/src/App.vue)",
        "[ws.rs:42](file:///home/andy/repos/ads/rust-server/crates/ads-http/src/ws.rs#L42)",
        "[logout_agy_account](file:///home/andy/repos/ads/rust-server/crates/ads-http/src/runtimes.rs#L1093)",
        "[`fileRef.ts`](file:///home/andy/repos/ads/client/src/lib/markdown/fileRef.ts)",
      ].join(" "),
    );

    expect(html).not.toContain("/home/andy/repos/ads");
    expect(html).toContain('data-ext="vue"');
    expect(html).toContain('<span class="md-file-ref-name">App.vue</span>');
    expect(html).toContain('<span class="md-file-ref-name">ws.rs</span><span class="md-file-ref-line"> · L42</span>');
    expect(html).not.toContain("ws.rs:42");
    expect(html).toContain('<span class="md-file-ref-name">logout_agy_account</span><span class="md-file-ref-line"> · L1093</span>');
    expect(html).toContain('data-ext="ts"');
    expect(html).toContain('<span class="md-file-ref-name">fileRef.ts</span>');
  });

  it("compacts bare file:// URLs in prose while leaving inline code and fenced code blocks untouched", () => {
    const html = renderMarkdownToHtml(
      [
        "See file:///home/andy/repos/ads/rust-server/crates/ads-http/src/ws.rs#L99。",
        "Literal `file:///home/andy/repos/ads/keep.rs` and `[keep.rs](file:///home/andy/repos/ads/keep.rs)`.",
        "",
        "```text",
        "[code.rs](file:///home/andy/repos/ads/code.rs)",
        "```",
      ].join("\n"),
    );

    expect(html).toContain('<span class="md-file-ref-name">ws.rs</span><span class="md-file-ref-line"> · L99</span>');
    expect(html).toContain("。");
    expect(html).toContain("<code>file:///home/andy/repos/ads/keep.rs</code>");
    expect(html).toContain("<code>[keep.rs](file:///home/andy/repos/ads/keep.rs)</code>");

    const container = document.createElement("div");
    container.innerHTML = html;
    const preCode = container.querySelector("pre code");
    expect(preCode?.textContent?.trim()).toBe("[code.rs](file:///home/andy/repos/ads/code.rs)");
    expect(preCode?.querySelector(".md-file-ref")).toBeNull();
  });

  it("escapes HTML in labels and filenames to prevent injection", () => {
    const html = renderMarkdownToHtml(
      "[<img src=x onerror=alert(1)>](file:///tmp/evil%3Cscript%3E.rs#L1)",
    );

    expect(html).not.toContain("<img");
    expect(html).not.toContain("<script>");
    expect(html).not.toContain("<a ");
    expect(html).toContain("&lt;img src=x onerror=alert(1)&gt;");
  });
});
