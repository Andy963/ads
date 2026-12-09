import { describe, expect, it } from "vitest";

import {
  distillExecuteCommand,
  extractExecuteExitCode,
  unwrapExecuteCommand,
} from "./executeCommandDisplay";

describe("executeCommandDisplay", () => {
  it("unwraps bash/sh/zsh -lc and -c invocations without mutating direct scripts", () => {
    expect(unwrapExecuteCommand("/bin/bash -lc 'cmd-1'")).toBe("cmd-1");
    expect(unwrapExecuteCommand('"/bin/bash" "-lc" "cd /workspace && echo \\"ready\\""')).toBe(
      'cd /workspace && echo "ready"',
    );
    expect(unwrapExecuteCommand("/bin/bash ./scripts/check.sh")).toBe("/bin/bash ./scripts/check.sh");
  });

  it("distills cargo, npm, git, gh, grep, and pipeline commands into concise verb + target pairs", () => {
    expect(
      distillExecuteCommand(
        "cargo test --manifest-path rust-server/Cargo.toml -p ads-http --test runtimes -- --nocapture",
      ),
    ).toMatchObject({
      verb: "cargo test",
      target: "ads-http · runtimes",
    });

    expect(
      distillExecuteCommand("cargo build --manifest-path rust-server/Cargo.toml --release -p ads-server"),
    ).toMatchObject({
      verb: "cargo build",
      target: "release · ads-server",
    });

    expect(distillExecuteCommand("npm --prefix client run build")).toMatchObject({
      verb: "npm build",
      target: "client",
    });

    expect(
      distillExecuteCommand("npm --prefix client test -- src/app/projectsWs/wsMessage.modelPreference.test.ts"),
    ).toMatchObject({
      verb: "npm test",
      target: "client · wsMessage.modelPreference.test.ts",
    });

    expect(distillExecuteCommand("git checkout -b feat/834-cli-execute-status-line dev")).toMatchObject({
      verb: "git checkout",
      target: "feat/834-cli-execute-status… · dev",
    });

    expect(
      distillExecuteCommand(
        'gh pr create --base dev --head feat/834 --title "feat: cli line" --body "long body"',
      ),
    ).toMatchObject({
      verb: "gh pr create",
      target: "dev",
    });

    expect(
      distillExecuteCommand(
        'grep -rn --exclude-dir=.git --exclude-dir=node_modules -E "marquee" /home/andy/repos/ads/client/src',
      ),
    ).toMatchObject({
      verb: "grep",
      target: "marquee · client/src",
    });

    expect(
      distillExecuteCommand("cat /var/log/example.log | tail -n 200 | sed -n '1,120p'"),
    ).toMatchObject({
      verb: "cat",
      target: "log/example.log",
    });
  });

  it("skips shell preambles and leading env assignments to reach the primary command", () => {
    expect(
      distillExecuteCommand("set -euo pipefail\ncd /home/andy/repos/ads\nRUST_LOG=debug cargo check -p ads-http"),
    ).toMatchObject({
      verb: "cargo check",
      target: "ads-http",
    });

    expect(
      distillExecuteCommand('"/bin/bash" "-lc" "cd /workspace && echo \\"ready\\""'),
    ).toMatchObject({
      verb: "echo",
      target: "ready",
      raw: 'cd /workspace && echo "ready"',
    });
  });

  it("extracts the last non-zero exit code marker from command output", () => {
    expect(extractExecuteExitCode("ok output")).toBeNull();
    expect(extractExecuteExitCode("[exit code 0]")).toBeNull();
    expect(extractExecuteExitCode("failed\n[exit code 1]\n")).toBe(1);
    expect(extractExecuteExitCode("first [exit code 2]\nsecond [exit code 127]")).toBe(127);
  });

  it("surfaces chained compound command stages concisely", () => {
    expect(
      distillExecuteCommand(
        "npm --prefix client run build && cargo build --manifest-path rust-server/Cargo.toml --release --bin ads-server",
      ),
    ).toMatchObject({
      verb: "npm build",
      target: "client · cargo build",
    });

    expect(
      distillExecuteCommand('git add -A && git commit -m "feat: ok" && git push -u origin feat/x && gh pr create --base dev'),
    ).toMatchObject({
      verb: "git add",
      target: "git commit · git push · +1",
    });
  });
});
