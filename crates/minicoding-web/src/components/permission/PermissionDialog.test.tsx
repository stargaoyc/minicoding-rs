/**
 * PermissionDialog 交互测试。
 *
 * 组件只产出决策回调（`onResolve(choice)`），回传后端由调用方经
 * `resolvePermission` 完成（C-01：前端不短路权限检查）。
 */
import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { PermissionDialog } from "./PermissionDialog";

describe("PermissionDialog", () => {
  it("点击允许 → onResolve('allow')（决策交由后端执行，C-01）", () => {
    const onResolve = vi.fn();
    render(
      <PermissionDialog
        pending={{
        id: "perm-t1",
        sessionId: "sess-test",
        tool: "fs.write",
        summary: "写入 src/main.rs",
        risk: "medium",
      }}
        onResolve={onResolve}
      />,
    );
    const allowBtn = screen.getByRole("button", { name: "允许" });
    allowBtn.click();
    expect(onResolve).toHaveBeenCalledWith("allow");
  });

  it("点击拒绝 → onResolve('deny')", () => {
    const onResolve = vi.fn();
    render(
      <PermissionDialog
        pending={{
        id: "perm-t2",
        sessionId: "sess-test",
        tool: "shell.run",
        summary: "rm -rf /",
        risk: "high",
      }}
        onResolve={onResolve}
      />,
    );
    screen.getByRole("button", { name: "拒绝" }).click();
    expect(onResolve).toHaveBeenCalledWith("deny");
  });

  it("pending 为 null 时不渲染弹窗", () => {
    render(<PermissionDialog pending={null} onResolve={() => {}} />);
    expect(screen.queryByRole("button", { name: "允许" })).toBeNull();
  });

  it("携带 preview 时渲染红绿行级 Diff 预览", () => {
    render(
      <PermissionDialog
        pending={{
          id: "perm-t3",
          sessionId: "sess-test",
          tool: "fs.edit",
          summary: "编辑 src/lib.rs",
          risk: "medium",
          preview: "--- a/src/lib.rs\n+++ b/src/lib.rs\n-let x = 1;\n+let x = 2;",
        }}
        onResolve={() => {}}
      />,
    );
    expect(screen.getByText("Diff 预览")).toBeTruthy();
    expect(screen.getByText("-let x = 1;")).toBeTruthy();
    expect(screen.getByText("+let x = 2;")).toBeTruthy();
  });

  it("支持 Y/N/Esc 键盘快捷键审批，并在缺失 allow_always 时拦截 A 键（C-23）", () => {
    const onResolve = vi.fn();
    render(
      <PermissionDialog
        pending={{
          id: "perm-t4",
          sessionId: "sess-test",
          tool: "fs.edit",
          summary: "编辑 AGENTS.md",
          risk: "high",
          options: ["allow_once", "deny_once"],
        }}
        onResolve={onResolve}
      />,
    );
    fireEvent.keyDown(window, { key: "a" });
    fireEvent.keyDown(window, { key: "d" });
    expect(onResolve).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "y" });
    expect(onResolve).toHaveBeenCalledWith("allow");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onResolve).toHaveBeenCalledWith("deny");
  });

  it("在允许 deny_always 时支持 D 键触发始终拒绝", () => {
    const onResolve = vi.fn();
    render(
      <PermissionDialog
        pending={{
          id: "perm-t5",
          sessionId: "sess-test",
          tool: "shell.run",
          summary: "curl https://example.com",
          risk: "high",
          options: ["allow_once", "allow_always", "deny_once", "deny_always"],
        }}
        onResolve={onResolve}
      />,
    );
    fireEvent.keyDown(window, { key: "d" });
    expect(onResolve).toHaveBeenCalledWith("deny_always");
  });
});
