import { describe, expect, it } from "vitest";
import { parseLayeredDenial } from "./denialParser";

describe("parseLayeredDenial", () => {
  it("parses L0 policy denial prefix into human title and suggestion", () => {
    const parsed = parseLayeredDenial("permission denied: [policy:L0] blocked write to .git/hooks");
    expect(parsed).not.toBeNull();
    expect(parsed?.layer).toBe("policy_l0");
    expect(parsed?.badge).toBe("L0 安全底线");
    expect(parsed?.summary).toBe("blocked write to .git/hooks");
    expect(parsed?.suggestion).toContain("安全黑名单");
  });

  it("parses hook and sandbox platform names dynamically", () => {
    const hook = parseLayeredDenial("permission denied: [hook:block-prod] prod deploy forbidden");
    expect(hook?.layer).toBe("hook");
    expect(hook?.badge).toBe("Hook · block-prod");
    expect(hook?.title).toContain("block-prod");

    const sb = parseLayeredDenial("tool error: [sandbox:appcontainer] EACCES outside workdir");
    expect(sb?.layer).toBe("sandbox");
    expect(sb?.badge).toBe("沙箱 · appcontainer");
    expect(sb?.summary).toBe("EACCES outside workdir");
  });

  it("parses project_rules, policy:persist and user_denied", () => {
    expect(parseLayeredDenial("[project_rules] denied by permissions.toml")?.layer).toBe(
      "project_rules",
    );
    expect(parseLayeredDenial("[policy:persist] persisted deny for shell.run")?.layer).toBe(
      "policy_persist",
    );
    expect(parseLayeredDenial("[user_denied] denied by user")?.layer).toBe("user_denied");
  });

  it("returns null for plain non-attributed errors", () => {
    expect(parseLayeredDenial("file not found: src/foo.rs")).toBeNull();
    expect(parseLayeredDenial("")).toBeNull();
  });
});
