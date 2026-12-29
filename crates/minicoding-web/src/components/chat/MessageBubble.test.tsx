/**
 * MessageBubble 沙箱拒绝卡片测试（覆盖结构化透传的前端渲染）。
 */
import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { MessageBubble } from "./MessageBubble";
import { makeMessage } from "../../test/handlers";

const deniedMeta = {
  elapsed: { secs: 0, nanos: 0 },
  bytes: 10,
  truncated: false,
  sandbox_denied: {
    kind: { kind: "syscall_blocked" as const, syscall: "Bad system call" },
    detail: "sandbox denied (EPERM): Operation not permitted",
  },
};

describe("MessageBubble sandbox denial card", () => {
  it("tool_result 带 sandbox_denied → 渲染拒绝卡片（kind 标签 + detail）", () => {
    const msg = makeMessage({
      id: "m1",
      role: "tool",
      tool_call_id: "call-1",
      content: [
        {
          type: "tool_result",
          call_id: "call-1",
          content: { type: "text", content: "sandbox denied (EPERM): Operation not permitted" },
          is_error: true,
          metadata: deniedMeta,
        },
      ],
    });
    render(<MessageBubble message={msg} />);
    expect(screen.getByText(/沙箱拒绝 · 系统调用被拒/)).toBeTruthy();
    expect(screen.getByText(/Operation not permitted/)).toBeTruthy();
  });

  it("无 sandbox_denied 的错误结果不渲染拒绝卡片", () => {
    const msg = makeMessage({
      id: "m2",
      role: "tool",
      tool_call_id: "call-2",
      content: [
        {
          type: "tool_result",
          call_id: "call-2",
          content: { type: "text", content: "file not found" },
          is_error: true,
          metadata: {
            elapsed: { secs: 0, nanos: 0 },
            bytes: 3,
            truncated: false,
            sandbox_denied: null,
          },
        },
      ],
    });
    render(<MessageBubble message={msg} />);
    expect(screen.queryByText(/沙箱拒绝/)).toBeNull();
    expect(screen.getByText(/file not found/)).toBeTruthy();
  });

  it("图片附件仅放行安全位图 MIME，拦截 image/svg+xml", () => {
    const msg = makeMessage({
      id: "m3",
      role: "user",
      content: [
        { type: "image", mime: "image/png", data: "iVBORw==" },
        { type: "image", mime: "image/svg+xml", data: "PHN2Zz48L3N2Zz4=" },
      ],
    });
    render(<MessageBubble message={msg} />);
    expect(screen.getAllByRole("img")).toHaveLength(1);
    expect(screen.getByText(/已拦截非位图附件：image\/svg\+xml/)).toBeTruthy();
  });

  it("Markdown 外链附带 noopener noreferrer 且拦截危险协议链接（大小写不敏感放行合法协议）", () => {
    const msg = makeMessage({
      id: "m4",
      role: "assistant",
      content: [
        {
          type: "text",
          text: "参考 [官方文档](https://example.com/docs)、[大写协议](HTTPS://example.com/upper)、[恶意链接](javascript:alert(1)) 与 [数据链接](data:text/html,<script>alert(1)</script>)",
        },
      ],
    });
    render(<MessageBubble message={msg} />);
    const links = screen.getAllByRole("link");
    expect(links).toHaveLength(2);
    expect(links[0].getAttribute("href")).toBe("https://example.com/docs");
    expect(links[0].getAttribute("target")).toBe("_blank");
    expect(links[0].getAttribute("rel")).toBe("noopener noreferrer");
    expect(links[1].getAttribute("href")).toBe("HTTPS://example.com/upper");
    expect(screen.getByText("恶意链接").tagName).not.toBe("A");
    expect(screen.getByText("数据链接").tagName).not.toBe("A");
  });
});
