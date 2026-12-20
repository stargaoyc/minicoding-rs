import { AnimatePresence, motion } from "framer-motion";
import { AlertCircle, CheckCircle2, Info, TriangleAlert, X } from "lucide-react";
import { useToastStore, type ToastVariant } from "../../stores/toast";
import { cn } from "../../lib/utils";

const VARIANT_STYLE: Record<ToastVariant, { icon: typeof Info; cls: string }> = {
  info: {
    icon: Info,
    cls: "border-[var(--color-border)] bg-[var(--color-surface)] text-[var(--color-text)]",
  },
  success: {
    icon: CheckCircle2,
    cls: "border-emerald-500/40 bg-[var(--color-surface)] text-emerald-400",
  },
  warning: {
    icon: TriangleAlert,
    cls: "border-amber-500/40 bg-[var(--color-surface)] text-amber-400",
  },
  error: {
    icon: AlertCircle,
    cls: "border-[var(--color-risk-high)]/50 bg-[var(--color-surface)] text-[var(--color-risk-high)]",
  },
};

/** 非阻塞全局 Toast 通知栈（右上悬浮，支持手动关闭与自动消退）。 */
export function Toaster() {
  const toasts = useToastStore((s) => s.toasts);
  const dismiss = useToastStore((s) => s.dismiss);

  return (
    <div
      aria-live="polite"
      className="pointer-events-none fixed right-4 bottom-4 z-[60] flex max-w-sm flex-col gap-2"
    >
      <AnimatePresence initial={false}>
        {toasts.map((t) => {
          const style = VARIANT_STYLE[t.variant];
          const Icon = style.icon;
          return (
            <motion.div
              key={t.id}
              initial={{ opacity: 0, y: 12, scale: 0.96 }}
              animate={{ opacity: 1, y: 0, scale: 1 }}
              exit={{ opacity: 0, y: 8, scale: 0.96 }}
              transition={{ duration: 0.16 }}
              className={cn(
                "pointer-events-auto flex items-start gap-2.5 rounded-xl border px-3.5 py-2.5 text-xs shadow-xl backdrop-blur-md",
                style.cls,
              )}
            >
              <Icon className="mt-0.5 h-4 w-4 shrink-0" />
              <span className="flex-1 leading-relaxed text-[var(--color-text)]">{t.message}</span>
              <button
                type="button"
                onClick={() => dismiss(t.id)}
                className="text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                aria-label="关闭通知"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </motion.div>
          );
        })}
      </AnimatePresence>
    </div>
  );
}
