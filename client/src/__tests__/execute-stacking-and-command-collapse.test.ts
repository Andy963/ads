import { describe, expect, it } from "vitest";
import { mount } from "@vue/test-utils";

import MainChat from "../components/MainChat.vue";
import MainChatMessageList from "../components/MainChatMessageList.vue";

async function settleUi(wrapper: { vm: { $nextTick: () => Promise<void> } }): Promise<void> {
  await wrapper.vm.$nextTick();
  await Promise.resolve();
  await wrapper.vm.$nextTick();
}

describe("chat execute stacking and command collapse", () => {
  it("pins a running execute block to the bottom of the active turn and keeps completed execute blocks chronological", async () => {
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [
          { id: "u-1", role: "user", kind: "text", content: "run checks" },
          { id: "exec:1", role: "system", kind: "execute", content: "output", command: "npm test", streaming: true },
          { id: "live-step", role: "assistant", kind: "text", content: "[tool] Inspecting", streaming: true },
          { id: "a-1", role: "assistant", kind: "text", content: "waiting for build" },
        ],
        copiedMessageId: null,
        formatMessageTs: () => "",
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
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    // While running, the active execute card stays pinned at the bottom below the newer waiting bubble.
    expect(wrapper.findAll(".msg").map((item) => item.attributes("data-id"))).toEqual([
      "u-1",
      "live-step",
      "a-1",
      "exec:1",
    ]);

    // Once completed, it renders in its chronological position above the subsequent assistant bubble.
    await wrapper.setProps({
      messages: [
        { id: "u-1", role: "user", kind: "text", content: "run checks" },
        { id: "exec:1", role: "system", kind: "execute", content: "output", command: "npm test", streaming: false },
        { id: "live-step", role: "assistant", kind: "text", content: "[tool] Inspecting", streaming: true },
        { id: "a-1", role: "assistant", kind: "text", content: "done" },
      ],
    });
    await settleUi(wrapper);
    expect(wrapper.findAll(".msg").map((item) => item.attributes("data-id"))).toEqual([
      "u-1",
      "live-step",
      "exec:1",
      "a-1",
    ]);

    wrapper.unmount();
  });

  it("renders the distilled command without any copy button, marquee, or output", async () => {
    const rawCommand = `/bin/bash -lc 'cmd-1'`;
    const message = { id: "e-1", role: "system", kind: "execute", content: "out-1", command: rawCommand } as const;
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [message],
        copiedMessageId: null,
        formatMessageTs: () => "",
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
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);
    expect(wrapper.get(".execute-cmd").text()).toBe("cmd-1");
    expect(wrapper.get(".execute-cmd").attributes("title")).toBe("cmd-1");
    expect(message.command).toBe(rawCommand);
    expect(wrapper.find(".execute-cmd-track").exists()).toBe(false);
    expect(wrapper.find(".execute-cmd-copy").exists()).toBe(false);
    expect(wrapper.get(".execute-block").findAll("button")).toHaveLength(0);
    expect(wrapper.find(".execute-output").exists()).toBe(false);
    expect(wrapper.text()).not.toContain("out-1");
    expect(wrapper.emitted("copyMessage")).toBeUndefined();

    const quotedInvocation = `"/bin/bash" "-lc" "cd /workspace && echo \\"ready\\""`;
    await wrapper.setProps({ messages: [{ ...message, command: quotedInvocation }] });
    await settleUi(wrapper);

    expect(wrapper.get(".execute-cmd").attributes("title")).toBe('cd /workspace && echo "ready"');
    expect(wrapper.get(".execute-cmd-verb").text()).toBe("echo");
    expect(wrapper.get(".execute-cmd-target").text()).toBe("ready");

    const command = "/bin/bash ./scripts/check.sh";
    await wrapper.setProps({ messages: [{ ...message, command }] });
    await settleUi(wrapper);
    expect(wrapper.get(".execute-cmd").attributes("title")).toBe(command);
    expect(wrapper.get(".execute-cmd-verb").text()).toBe("bash");
    expect(wrapper.get(".execute-cmd-target").text()).toBe("./scripts/check.sh");

    wrapper.unmount();
  });

  it("renders retry count badge on coalesced transient errors", async () => {
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [
          {
            id: "transient-retry-notice",
            role: "system",
            kind: "error",
            content: "We're currently experiencing high demand, which may cause temporary errors.",
            retryCount: 3,
            transient: true,
          },
        ],
        copiedMessageId: null,
        formatMessageTs: () => "",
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
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    expect(wrapper.find(".retryBadge").text()).toBe("x3");

    wrapper.unmount();
  });

  it("renders semantic CLI line with ring spinner while running and expands command history on completion", async () => {
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [
          {
            id: "exec:latest",
            role: "system",
            kind: "execute",
            content: "",
            command: "cargo test --manifest-path rust-server/Cargo.toml -p ads-http --test runtimes -- --nocapture",
            commands: [
              "git status -sb",
              "npm --prefix client run lint",
              "npm --prefix client run build",
              "cargo test --manifest-path rust-server/Cargo.toml -p ads-http --test runtimes -- --nocapture",
            ],
            commandsTotal: 4,
            streaming: true,
          },
        ],
        copiedMessageId: null,
        formatMessageTs: () => "",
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
        },
      },
      attachTo: document.body,
    });

    try {
      await settleUi(wrapper);
      expect(wrapper.get(".execute-block").classes()).toContain("execute-block--running");
      expect(wrapper.find('[data-testid="execute-spinner"] .execute-spinner-ring').exists()).toBe(true);
      expect(wrapper.get(".execute-cmd-verb").text()).toBe("cargo test");
      expect(wrapper.get(".execute-cmd-target").text()).toBe("ads-http · runtimes");
      expect(wrapper.get('[data-testid="execute-step-index"]').text()).toBe("#4");
      expect(wrapper.find(".execute-cmd--overflowing").exists()).toBe(false);
      expect(wrapper.find(".execute-cmd-track").exists()).toBe(false);

      await wrapper.setProps({
        messages: [
          {
            id: "exec:latest",
            role: "system",
            kind: "execute",
            content: "ok",
            command: "cargo test --manifest-path rust-server/Cargo.toml -p ads-http --test runtimes -- --nocapture",
            commands: [
              "git status -sb",
              "npm --prefix client run lint",
              "npm --prefix client run build",
              "cargo test --manifest-path rust-server/Cargo.toml -p ads-http --test runtimes -- --nocapture",
            ],
            commandsTotal: 4,
            streaming: false,
          },
        ],
      });
      await settleUi(wrapper);

      expect(wrapper.get(".execute-block").classes()).toContain("execute-block--done");
      expect(wrapper.find('[data-testid="execute-spinner"]').exists()).toBe(false);
      expect(wrapper.get(".execute-status-icon--done").text()).toBe("✓");
      expect(wrapper.get(".execute-cmd").text()).toBe("Ran 4 commands");
      expect(wrapper.find('[data-testid="execute-step-index"]').exists()).toBe(false);
      expect(wrapper.find('[data-testid="execute-history-list"]').exists()).toBe(false);

      // Clicking the completed multi-command summary expands the command history list.
      await wrapper.get('[data-testid="execute-expand-toggle"]').trigger("click");
      await settleUi(wrapper);
      const rows = wrapper.findAll('[data-testid="execute-history-list"] .execute-history-row');
      expect(rows).toHaveLength(4);
      expect(rows[0]!.text()).toContain("git status");
      expect(rows[1]!.text()).toContain("npm lint");
      expect(rows[2]!.text()).toContain("npm build");
      expect(rows[3]!.text()).toContain("cargo test");

      // Clicking again collapses it cleanly.
      await wrapper.get('[data-testid="execute-expand-toggle"]').trigger("click");
      await settleUi(wrapper);
      expect(wrapper.find('[data-testid="execute-history-list"]').exists()).toBe(false);
    } finally {
      wrapper.unmount();
    }
  });

  it("shows failed status and exit badge when a completed command ends with a non-zero exit code", async () => {
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [
          {
            id: "exec:fail",
            role: "system",
            kind: "execute",
            content: "error\n[exit code 101]",
            command: "cargo test --manifest-path rust-server/Cargo.toml -p ads-http",
            commandsTotal: 3,
            streaming: false,
          },
        ],
        copiedMessageId: null,
        formatMessageTs: () => "",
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
        },
      },
      attachTo: document.body,
    });

    try {
      await settleUi(wrapper);
      expect(wrapper.get(".execute-block").classes()).toContain("execute-block--failed");
      expect(wrapper.get(".execute-status-icon--failed").text()).toBe("×");
      expect(wrapper.get(".execute-cmd-verb").text()).toBe("cargo test");
      expect(wrapper.get(".execute-cmd-target").text()).toBe("ads-http");
      expect(wrapper.get('[data-testid="execute-exit-badge"]').text()).toBe("exit 101");
    } finally {
      wrapper.unmount();
    }
  });

  it("replaces the keyed CLI line element when the command changes without any ResizeObserver", async () => {
    const message = { id: "exec:latest", role: "system" as const, kind: "execute" as const, content: "", command: "npm --prefix client run lint", streaming: true };
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [message],
        copiedMessageId: null,
        formatMessageTs: () => "",
        liveStepExpanded: false,
        liveStepHasOverflow: false,
        liveStepCanToggleExpanded: false,
        liveStepOutlineItems: [],
        liveStepOutlineHiddenCount: 0,
        liveStepCollapsedTrivialOutline: false,
      },
      attachTo: document.body,
    });
    try {
      await settleUi(wrapper);
      const firstLineEl = wrapper.get(".execute-cmd-line").element;
      expect(wrapper.get(".execute-cmd-verb").text()).toBe("npm lint");

      await wrapper.setProps({ messages: [{ ...message, command: "npm --prefix client run build" }] });
      await settleUi(wrapper);
      expect(wrapper.get(".execute-cmd-line").element).not.toBe(firstLineEl);
      expect(wrapper.get(".execute-cmd-verb").text()).toBe("npm build");
      expect(wrapper.get(".execute-cmd").attributes("title")).toBe("npm --prefix client run build");
    } finally {
      wrapper.unmount();
    }
  });

  it("keeps output hidden through running and completed command updates", async () => {
    const longOutput = Array.from({ length: 1500 }, (_, i) => `line ${i + 1}`).join("\n");
    const wrapper = mount(MainChatMessageList, {
      props: {
        messages: [
          {
            id: "e-long",
            role: "system",
            kind: "execute",
            content: longOutput,
            command: "git log",
            streaming: true,
          },
        ],
        copiedMessageId: null,
        formatMessageTs: () => "",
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
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    expect(wrapper.get(".execute-cmd").text()).toBe("git log");
    expect(wrapper.find('[data-testid="execute-spinner"]').exists()).toBe(true);
    expect(wrapper.find(".execute-output").exists()).toBe(false);
    expect(wrapper.find(".execute-more").exists()).toBe(false);
    expect(wrapper.text()).not.toContain("line 1");

    await wrapper.setProps({ messages: [{ id: "e-long", role: "system", kind: "execute", content: `${longOutput}\nlast line`, command: "git log", streaming: false }] });
    await settleUi(wrapper);
    expect(wrapper.get(".execute-cmd").text()).toBe("git log");
    expect(wrapper.find('[data-testid="execute-spinner"]').exists()).toBe(false);
    expect(wrapper.get(".execute-status-icon--done").text()).toBe("✓");
    expect(wrapper.find(".execute-output").exists()).toBe(false);
    expect(wrapper.find(".execute-more").exists()).toBe(false);
    expect(wrapper.text()).not.toContain("last line");

    wrapper.unmount();
  });

  it("keeps only the latest finalized command visible", async () => {
    const wrapper = mount(MainChat, {
      props: {
        messages: [
          { id: "u-1", role: "user", kind: "text", content: "hi" },
          { id: "e-1", role: "system", kind: "execute", content: "out-1", command: "cmd-1" },
          { id: "e-2", role: "system", kind: "execute", content: "out-2", command: "cmd-2" },
          { id: "e-3", role: "system", kind: "execute", content: "out-3", command: "cmd-3" },
          { id: "a-1", role: "assistant", kind: "text", content: "done" },
        ],
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
      },
      global: {
        stubs: {
          MarkdownContent: true,
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    const blocks = wrapper.findAll(".execute-block");
    expect(blocks).toHaveLength(1);
    expect(blocks[0].find(".execute-cmd").text()).toBe("cmd-3");
    expect(wrapper.findAll(".execute-output")).toHaveLength(0);
    expect(blocks.every((block) => !block.text().includes("out-"))).toBe(true);

    wrapper.unmount();
  });

  it("keeps only the latest streaming command when previews are consecutive", async () => {
    const wrapper = mount(MainChat, {
      props: {
        messages: [
          { id: "u-1", role: "user", kind: "text", content: "hi" },
          { id: "exec:1", role: "system", kind: "execute", content: "out-1", command: "cmd-1", streaming: true },
          { id: "exec:2", role: "system", kind: "execute", content: "out-2", command: "cmd-2", streaming: true },
          { id: "exec:3", role: "system", kind: "execute", content: "out-3", command: "cmd-3", streaming: true },
          { id: "a-1", role: "assistant", kind: "text", content: "done" },
        ],
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
      },
      global: {
        stubs: {
          MarkdownContent: true,
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    const blocks = wrapper.findAll(".execute-block");
    expect(blocks).toHaveLength(1);

    const left = wrapper.find(".execute-left");
    expect(left.exists()).toBe(true);
    expect(left.find('[data-testid="execute-spinner"]').exists()).toBe(true);
    expect(left.find(".execute-cmd").exists()).toBe(true);
    expect(left.find(".execute-cmd").text()).toContain("cmd-3");

    expect(wrapper.findAll(".execute-underlay")).toHaveLength(0);
    expect(wrapper.find(".execute-stack-count").exists()).toBe(false);

    expect(wrapper.findAll(".execute-output")).toHaveLength(0);
    expect(wrapper.findAll(".execute-cmd").map((node) => node.text())).toEqual(["cmd-3"]);
    expect(wrapper.text()).not.toContain("out-1");

    wrapper.unmount();
  });

  it("keeps only the latest streaming command when many previews are consecutive", async () => {
    const wrapper = mount(MainChat, {
      props: {
        messages: [
          { id: "u-1", role: "user", kind: "text", content: "hi" },
          { id: "exec:1", role: "system", kind: "execute", content: "out-1", command: "cmd-1", streaming: true },
          { id: "exec:2", role: "system", kind: "execute", content: "out-2", command: "cmd-2", streaming: true },
          { id: "exec:3", role: "system", kind: "execute", content: "out-3", command: "cmd-3", streaming: true },
          { id: "exec:4", role: "system", kind: "execute", content: "out-4", command: "cmd-4", streaming: true },
          { id: "a-1", role: "assistant", kind: "text", content: "done" },
        ],
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
      },
      global: {
        stubs: {
          MarkdownContent: true,
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    expect(wrapper.findAll(".execute-block")).toHaveLength(1);

    const commands = wrapper.findAll(".execute-cmd");
    expect(commands).toHaveLength(1);
    expect(commands.map((node) => node.text())).toEqual(["cmd-4"]);

    expect(wrapper.findAll(".execute-underlay")).toHaveLength(0);

    wrapper.unmount();
  });

  it("renders a single block without underlays even for large stacks", async () => {
    const execs = Array.from({ length: 20 }, (_, i) => {
      const n = i + 1;
      return {
        id: `exec:${n}`,
        role: "system",
        kind: "execute",
        content: `out-${n}`,
        command: `cmd-${n}`,
        streaming: true,
      } as const;
    });

    const wrapper = mount(MainChat, {
      props: {
        messages: [{ id: "u-1", role: "user", kind: "text", content: "hi" }, ...execs, { id: "a-1", role: "assistant", kind: "text", content: "done" }],
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
      },
      global: {
        stubs: {
          MarkdownContent: true,
        },
      },
      attachTo: document.body,
    });

    await settleUi(wrapper);

    expect(wrapper.findAll(".execute-block")).toHaveLength(1);
    expect(wrapper.findAll(".execute-underlay")).toHaveLength(0);
    expect(wrapper.find(".execute-stack-count").exists()).toBe(false);

    const commands = wrapper.findAll(".execute-cmd");
    expect(commands).toHaveLength(1);
    expect(commands[0]?.text()).toContain("cmd-20");

    expect(wrapper.findAll(".execute-output")).toHaveLength(0);
    expect(wrapper.text()).not.toContain("out-1");
    expect(wrapper.text()).not.toContain("out-20");

    wrapper.unmount();
  });
});
