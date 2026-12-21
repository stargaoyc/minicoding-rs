import { useState } from "react";
import { motion } from "framer-motion";
import { FolderOpen, Loader2, ShieldAlert, ShieldCheck } from "lucide-react";
import { Button } from "../ui/button";
import { isTauri, selectWorkspaceDir } from "../../api/tauri";
import { cn } from "../../lib/utils";

/** 会话安全模式（3 主档 Plan/Auto/Ask + 容器专用 Full Access 开关）。 */
export type SessionModeKey = "plan" | "auto" | "default" | "full_access";

const PRIMARY_MODE_OPTIONS: {
  key: Exclude<SessionModeKey, "full_access">;
  label: string;
  desc: string;
}[] = [
  {
    key: "auto",
    label: "智能自动（推荐）",
    desc: "自动放行工作区编辑与本地构建/测试，高危与删改操作回退人工审批",
  },
  {
    key: "plan",
    label: "规划（只读）",
    desc: "严格只读分析与方案设计，批准计划后再进入执行",
  },
  {
    key: "default",
    label: "严格审批",
    desc: "所有文件编辑与命令执行均需人工确认",
  },
];

/**
 * 新建会话对话框（先选工作目录，再新建对话）。
 *
 * - 目录输入框 +（Tauri 模式）原生目录选择器按钮
 * - 留空 = 使用默认目录（server 启动目录）
 * - 确定后经 `onConfirm(workdir?)` 回调创建会话
 *
 * 视觉风格对齐 `SetupDialog`/`PermissionDialog`（framer-motion overlay + glass panel）。
 */
export function NewSessionDialog({
  open,
  creating,
  error,
  onConfirm,
  onClose,
}: {
  open: boolean;
  /** 创建请求进行中（禁用确定按钮，防重复提交）。 */
  creating: boolean;
  /** 创建失败的错误信息（非 null 时红色显示，对话框保持打开供重试）。 */
  error: string | null;
  onConfirm: (workdir: string | undefined, mode: SessionModeKey, dangerConfirmed?: boolean) => void;
  onClose: () => void;
}) {
  const [workdir, setWorkdir] = useState("");
  const [picking, setPicking] = useState(false);
  const [pickError, setPickError] = useState<string | null>(null);
  const [mode, setMode] = useState<SessionModeKey>("auto");
  const [ackDanger, setAckDanger] = useState(false);

  if (!open) return null;

  const handlePick = async () => {
    setPicking(true);
    setPickError(null);
    try {
      const picked = await selectWorkspaceDir();
      if (picked) setWorkdir(picked);
    } catch (e) {
      setPickError(e instanceof Error ? e.message : String(e));
    } finally {
      setPicking(false);
    }
  };

  const handleConfirm = () => {
    const trimmed = workdir.trim();
    //  full-access 需把红色警告勾选状态（ackDanger）一并回传，
    // 后端 C-22 校验要求 confirm_danger: true 才放行
    onConfirm(trimmed ? trimmed : undefined, mode, dangerMode ? ackDanger : false);
  };

  const dangerMode = mode === "full_access";

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm"
      onClick={(e) => e.target === e.currentTarget && !creating && onClose()}
    >
      <motion.div
        initial={{ scale: 0.95, opacity: 0, y: 10 }}
        animate={{ scale: 1, opacity: 1, y: 0 }}
        className="flex w-[480px] max-w-[90vw] flex-col gap-4 overflow-hidden rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)] p-5 shadow-2xl"
      >
        <div className="flex items-center gap-2">
          <FolderOpen className="h-4 w-4 text-[var(--color-accent)]" />
          <span className="text-sm font-medium">新建会话</span>
        </div>

        <div className="flex flex-col gap-1.5">
          <label className="text-xs text-[var(--color-text-muted)]">
            工作目录（留空使用默认目录）
          </label>
          <div className="flex items-center gap-2">
            <input
              value={workdir}
              onChange={(e) => setWorkdir(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && !creating && handleConfirm()}
              placeholder="如 E:\projects\my-project"
              spellCheck={false}
              className="min-w-0 flex-1 rounded-md border border-[var(--color-border)] bg-[var(--color-surface)] px-2.5 py-1.5 text-xs text-[var(--color-text)] outline-none focus:border-[var(--color-accent)]"
            />
            {isTauri() && (
              <Button
                variant="secondary"
                size="sm"
                className="h-7 shrink-0 px-2 text-[10px]"
                disabled={picking || creating}
                onClick={() => void handlePick()}
                title="打开系统目录选择器"
              >
                {picking ? (
                  <Loader2 className="h-3 w-3 animate-spin" />
                ) : (
                  <FolderOpen className="h-3 w-3" />
                )}
                选择目录…
              </Button>
            )}
          </div>
          <p className="text-[10px] text-[var(--color-text-muted)]">
            {isTauri()
              ? "选择一个项目目录作为会话工作区，后续工具执行与文件浏览均限制在该目录内（C-03）。"
              : "留空时使用服务端启动目录。工作区内的文件操作受权限与沙箱约束（C-01/C-03）。"}
          </p>
          {pickError && <p className="text-[10px] text-[var(--color-risk-high)]">{pickError}</p>}
          {/* 创建失败（如 API key 未配置 / 服务端 5xx）：红色可见，不再静默吞掉 */}
          {error && (
            <p className="rounded-md border border-[var(--color-risk-high)]/40 bg-[var(--color-risk-high)]/10 px-2 py-1.5 text-[11px] leading-snug text-[var(--color-risk-high)]">
              创建失败：{error}
            </p>
          )}
        </div>

        <div className="flex flex-col gap-2">
          <label className="text-xs text-[var(--color-text-muted)]">权限模式</label>
          <div className="grid grid-cols-1 gap-1.5">
            {PRIMARY_MODE_OPTIONS.map((opt) => (
              <button
                key={opt.key}
                type="button"
                onClick={() => {
                  setMode(opt.key);
                  setAckDanger(false);
                }}
                className={cn(
                  "flex flex-col gap-0.5 rounded-md border px-2.5 py-2 text-left transition-all",
                  mode === opt.key
                    ? "border-[var(--color-accent)]/60 bg-[var(--color-accent)]/10"
                    : "border-[var(--color-border)] bg-[var(--color-surface)] hover:bg-[var(--color-surface-2)]",
                )}
              >
                <span className="flex items-center gap-1.5 text-[11px] font-medium text-[var(--color-text)]">
                  <ShieldCheck className="h-3.5 w-3.5 text-[var(--color-accent)]" />
                  {opt.label}
                </span>
                <span className="text-[10px] leading-tight text-[var(--color-text-muted)]">
                  {opt.desc}
                </span>
              </button>
            ))}
          </div>

          <label className="mt-1 flex cursor-pointer items-center justify-between rounded-md border border-[var(--color-border)] bg-[var(--color-surface-2)]/60 px-2.5 py-1.5 text-[11px] text-[var(--color-text-muted)]">
            <span className="flex items-center gap-1.5">
              <ShieldAlert className="h-3.5 w-3.5 text-[var(--color-risk-high)]" />
              容器专用：全自动（绕过沙箱）
            </span>
            <input
              type="checkbox"
              checked={dangerMode}
              onChange={(e) => {
                if (e.target.checked) {
                  setMode("full_access");
                } else {
                  setMode("auto");
                  setAckDanger(false);
                }
              }}
              className="h-3.5 w-3.5 accent-[var(--color-risk-high)]"
            />
          </label>
          {dangerMode && (
            <div className="flex flex-col gap-1.5 rounded-md border border-[var(--color-risk-high)]/40 bg-[var(--color-risk-high)]/5 px-2.5 py-2">
              <p className="text-[11px] font-medium text-[var(--color-risk-high)]">
                ⚠ 沙箱外全自动运行：AI 可直接修改文件、执行命令、访问网络，不弹任何确认。
              </p>
              <p className="text-[10px] text-[var(--color-text-muted)]">
                请仅在受信任的隔离容器（如专用 VM/Docker）内启用（C-22）。常规开发请使用“智能自动”。
              </p>
              <label className="flex items-center gap-1.5 text-[11px] text-[var(--color-text)]">
                <input
                  type="checkbox"
                  checked={ackDanger}
                  onChange={(e) => setAckDanger(e.target.checked)}
                  className="h-3.5 w-3.5 accent-[var(--color-risk-high)]"
                />
                我已了解风险，仍要启用
              </label>
            </div>
          )}
        </div>

        <div className="flex justify-end gap-2">
          <Button variant="ghost" size="sm" disabled={creating} onClick={onClose}>
            取消
          </Button>
          <Button
            size="sm"
            disabled={creating || (dangerMode && !ackDanger)}
            onClick={handleConfirm}
          >
            {creating ? <Loader2 className="h-3 w-3 animate-spin" /> : null}
            {dangerMode ? "启用全自动并创建" : "创建"}
          </Button>
        </div>
      </motion.div>
    </div>
  );
}
