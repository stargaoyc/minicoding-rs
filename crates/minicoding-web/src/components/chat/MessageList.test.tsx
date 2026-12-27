import { describe, expect, it } from "vitest";
import { groupDisplayItems } from "./MessageList";
import { makeMessage } from "../../test/handlers";

describe("groupDisplayItems compaction divider", () => {
  it("inserts compaction_divider right after compactedThroughMessageId and marks prior items archived", () => {
    const msgs = [
      makeMessage({ id: "m1", role: "user", content: [{ type: "text", text: "old question" }] }),
      makeMessage({ id: "m2", role: "assistant", content: [{ type: "text", text: "old answer" }] }),
      makeMessage({ id: "m3", role: "user", content: [{ type: "text", text: "recent question" }] }),
    ];

    const items = groupDisplayItems(msgs, [], false, "m2");
    expect(items.map((i) => i.kind)).toEqual(["message", "message", "compaction_divider", "message"]);
    expect(items[0].kind === "message" && items[0].archived).toBe(true);
    expect(items[1].kind === "message" && items[1].archived).toBe(true);
    expect(items[3].kind === "message" && items[3].archived).toBeUndefined();
  });

  it("inserts compaction_divider after a ToolActivityGroup when boundary lands on a consumed tool result", () => {
    const msgs = [
      makeMessage({ id: "m1", role: "user", content: [{ type: "text", text: "read Cargo.toml" }] }),
      makeMessage({
        id: "m2",
        role: "assistant",
        content: [],
        tool_calls: [{ id: "call-1", name: "fs.read", input: { path: "Cargo.toml" } }],
      }),
      makeMessage({
        id: "m3",
        role: "tool",
        tool_call_id: "call-1",
        content: [
          {
            type: "tool_result",
            call_id: "call-1",
            content: { type: "text", content: "[package]" },
            is_error: false,
            metadata: {
              elapsed: { secs: 0, nanos: 0 },
              bytes: 9,
              truncated: false,
              sandbox_denied: null,
            },
          },
        ],
      }),
      makeMessage({ id: "m4", role: "assistant", content: [{ type: "text", text: "live reply" }] }),
    ];

    const items = groupDisplayItems(msgs, [], false, "m3");
    expect(items.map((i) => i.kind)).toEqual(["message", "tools", "compaction_divider", "message"]);
    expect(items[0].kind === "message" && items[0].archived).toBe(true);
    expect(items[1].kind === "tools" && items[1].archived).toBe(true);
    expect(items[3].kind === "message" && items[3].archived).toBeUndefined();
  });

  it("omits compaction_divider when compactedThroughMessageId is null", () => {
    const msgs = [
      makeMessage({ id: "m1", role: "user", content: [{ type: "text", text: "hi" }] }),
    ];
    const items = groupDisplayItems(msgs, [], false, null);
    expect(items.map((i) => i.kind)).toEqual(["message"]);
  });
});
