import { useEffect } from "react";
import { motion, AnimatePresence } from "framer-motion";
import { ShieldAlert, ShieldCheck, ShieldX } from "lucide-react";
import { Button } from "../ui/button";
import { Badge } from "../ui/badge";
import type { PendingPermission, PermissionChoice } from "../../hooks/usePermissions";
import type { PermissionMode, Risk } from "../../api/generated";
import { cn } from "../../lib/utils";

const RISK_CONFIG: Record<
  Risk,
  {
    icon: typeof ShieldCheck;
    variant: "success" | "warning" | "danger";
    label: string;
    color: string;
  }
> = {
  low: {
    icon: ShieldCheck,
    variant: "success",
    label: "低风险",
    color: "text-[var(--color-risk-low)]",
  },
  medium: {
    icon: ShieldAlert,
    variant: "warning",
    label: "中风险",
    color: "text-[var(--color-risk-medium)]",
  },
  high: {
    icon: ShieldX,
    variant: "danger",
    label: "高风险",
    color: "text-[var(--color-risk-high)]",
  },
};

// 四按钮：Always 决策由服务端持久化到
// ~/.minicoding/policy.toml 后折叠为一次性语义执行。
// 按 `pending.options` 过滤渲染——C-23 受保护文件的 prompt 不含
// Always 选项，此前注释声称"按 options 渲染"但代码恒渲染四按钮（服务端
// pending 快照也恒返回空 options），UI 与真实选项集不符。后端 `GET
// /permissions/pending` 现返回真实 options；SSE 实时事件暂不携带（协议 DTO
// 未含字段，roadmap 登记），缺失时回退全按钮 + core  折叠兜底。
const ALL_CHOICES: {
  value: PermissionChoice;
  label: string;
  shortcut: string;
  variant: "default" | "secondary" | "danger";
  requires: string;
}[] = [
  { value: "allow", label: "允许", shortcut: "Y", variant: "default", requires: "allow_once" },
  { value: "allow_always", label: "始终允许", shortcut: "A", variant: "secondary", requires: "allow_always" },
  { value: "deny", label: "拒绝", shortcut: "N", variant: "danger", requires: "deny_once" },
  { value: "deny_always", label: "始终拒绝", shortcut: "D", variant: "danger", requires: "deny_always" },
];

interface PermissionDialogProps {
  pending: PendingPermission | null;
  onResolve: (choice: PermissionChoice) => void;
  /** 当前会话权限模式（用于在 `default` 模式下提供一键切换「智能自动」减少审批疲劳）。 */
  currentMode?: PermissionMode;
  /** 一键切换至 `auto` 模式并允许本次调用的回调。 */
  onSwitchToAuto?: () => void;
}

export function PermissionDialog({
  pending,
  onResolve,
  currentMode,
  onSwitchToAuto,
}: PermissionDialogProps) {
  return (
    <AnimatePresence>
      {pending && (
        <motion.div
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm"
          onClick={(e) => e.target === e.currentTarget && onResolve("deny")}
        >
          <motion.div
            initial={{ scale: 0.95, opacity: 0, y: 10 }}
            animate={{ scale: 1, opacity: 1, y: 0 }}
            exit={{ scale: 0.95, opacity: 0, y: 10 }}
            transition={{ type: "spring", damping: 20, stiffness: 300 }}
            className="glass w-full max-w-lg rounded-2xl p-6 shadow-2xl"
          >
            <PermissionContent
              pending={pending}
              onResolve={onResolve}
              currentMode={currentMode}
              onSwitchToAuto={onSwitchToAuto}
            />
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}

function PermissionContent({
  pending,
  onResolve,
  currentMode,
  onSwitchToAuto,
}: {
  pending: PendingPermission;
  onResolve: (c: PermissionChoice) => void;
  currentMode?: PermissionMode;
  onSwitchToAuto?: () => void;
}) {
  const riskConfig = RISK_CONFIG[pending.risk] ?? RISK_CONFIG.medium;
  const RiskIcon = riskConfig.icon;
  // 按后端 options 过滤按钮。option 名称对齐 `PromptOption`
  // 的 snake_case 序列化（allow_once/deny_once/allow_always/deny_always）。
  const choices = ALL_CHOICES.filter(
    (c) => !pending.options?.length || pending.options.includes(c.requires),
  );

  // 键盘流审批：Y 允许（低/中风险且焦点不在输入框时 Enter 也可允许；高风险与 IME 组合态禁止 Enter 误放行）、
  // A 始终允许、D 始终拒绝（仅在 options 开放时生效，严格遵守 C-23）、N/Esc 拒绝
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing || e.repeat) return;
      const activeTag = document.activeElement?.tagName;
      const typingInField = activeTag === "INPUT" || activeTag === "TEXTAREA";
      const key = e.key.toLowerCase();
      if (key === "escape" || (!typingInField && key === "n")) {
        e.preventDefault();
        onResolve("deny");
      } else if (
        !typingInField &&
        (key === "y" || (key === "enter" && pending.risk !== "high")) &&
        choices.some((c) => c.value === "allow")
      ) {
        e.preventDefault();
        onResolve("allow");
      } else if (!typingInField && key === "a" && choices.some((c) => c.value === "allow_always")) {
        e.preventDefault();
        onResolve("allow_always");
      } else if (!typingInField && key === "d" && choices.some((c) => c.value === "deny_always")) {
        e.preventDefault();
        onResolve("deny_always");
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [choices, onResolve, pending.risk]);

  return (
    <>
      {/* Header */}
      <div className="mb-4 flex items-center gap-3">
        <div
          className={cn(
            "flex h-10 w-10 items-center justify-center rounded-xl bg-[var(--color-surface-2)]",
          )}
        >
          <RiskIcon className={cn("h-5 w-5", riskConfig.color)} />
        </div>
        <div>
          <h3 className="text-base font-semibold">权限请求</h3>
          <Badge variant={riskConfig.variant}>{riskConfig.label}</Badge>
        </div>
      </div>

      {/* Tool & summary */}
      <div className="mb-4 space-y-2">
        <div className="flex items-center gap-2 text-sm">
          <span className="text-[var(--color-text-muted)]">工具：</span>
          <code className="rounded bg-[var(--color-surface-2)] px-1.5 py-0.5 text-xs text-[var(--color-accent-hover)]">
            {pending.tool}
          </code>
        </div>
        <div className="rounded-lg bg-[var(--color-surface)] p-3 text-sm leading-relaxed">
          {pending.summary}
        </div>
        {pending.preview && (
          <div className="max-h-56 overflow-auto rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] p-2.5 font-mono text-xs leading-5">
            <div className="mb-1 text-[10px] uppercase tracking-wider text-[var(--color-text-muted)]">
              Diff 预览
            </div>
            {pending.preview.split("\n").map((line, idx) => {
              const cls =
                line.startsWith("+") && !line.startsWith("+++")
                  ? "text-emerald-400"
                  : line.startsWith("-") && !line.startsWith("---")
                    ? "text-rose-400"
                    : line.startsWith("@@")
                      ? "text-cyan-400"
                      : "text-[var(--color-text-muted)]";
              return (
                <div key={idx} className={cn("whitespace-pre-wrap break-all", cls)}>
                  {line}
                </div>
              );
            })}
          </div>
        )}
      </div>

      {/* Actions */}
      <div className="grid grid-cols-2 gap-2">
        {choices.map((c) => (
          <Button
            key={c.value}
            variant={c.variant}
            size="sm"
            onClick={() => onResolve(c.value)}
            className={cn(c.value === "allow" && "col-span-2", "justify-between")}
          >
            <span>{c.label}</span>
            <kbd
              aria-hidden="true"
              className="rounded bg-black/20 px-1.5 py-0.5 font-mono text-[10px] opacity-80"
            >
              {c.shortcut}
            </kbd>
          </Button>
        ))}
      </div>

      {/* Default 模式下非受限编辑/命令提供一键切 Auto 快捷入口，缓解连续审批疲劳（仍受 L0 + C-23 + 沙箱保护） */}
      {currentMode === "default" &&
        onSwitchToAuto &&
        choices.some((c) => c.value === "allow_always") && (
          <div className="mt-3 border-t border-[var(--color-border)] pt-2.5 text-center">
            <button
              type="button"
              onClick={onSwitchToAuto}
              className="text-xs text-[var(--color-text-muted)] underline-offset-4 transition-colors hover:text-[var(--color-accent-hover)] hover:underline"
            >
              工作区内编辑与安全测试自动放行（本会话切换至 Auto 模式）
            </button>
          </div>
        )}
    </>
  );
}
