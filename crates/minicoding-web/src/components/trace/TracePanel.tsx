/**
 * 可观测性时间线面板（干净克制的开发者工具抽屉，零 Emoji 噪声）。
 *
 * 展示 agent loop 的完整运行流程（推理、步骤边界、工具调用及耗时、
 * 权限审批、消息落盘），点击任意条目展开结构化 JSON 载荷。
 */
import { useMemo, useState } from "react";
import { AnimatePresence, motion } from "framer-motion";
import {
  Activity,
  Brain,
  CheckCircle2,
  ChevronRight,
  FileText,
  Layers,
  ListChecks,
  MessageSquare,
  Play,
  ShieldAlert,
  Square,
  Trash2,
  Wrench,
  X,
  XCircle,
} from "lucide-react";
import { useTraceStore, type TraceEntry } from "../../stores/trace";
import { Button } from "../ui/button";
import { cn } from "../../lib/utils";

const FILTER_LABELS: Record<string, string> = {
  all: "全部",
  tool_call_started: "工具调用",
  tool_call_finished: "工具完成",
  step_started: "步骤开始",
  step_ended: "步骤结束",
  turn_streaming_started: "推理开始",
  turn_end: "本轮结束",
  message_appended: "落盘",
  permission_requested: "权限",
  permission_resolved: "决策",
  task_updated: "任务",
  token: "流式",
  reasoning_delta: "思考",
  llm_retrying: "重试退避",
};

function EntryIcon({ entry }: { entry: TraceEntry }) {
  const cls = "h-3.5 w-3.5 shrink-0";
  if (entry.isError) {
    return <XCircle className={cn(cls, "text-[var(--color-risk-high)]")} />;
  }
  switch (entry.type) {
    case "turn_streaming_started":
      return <Play className={cn(cls, "text-[var(--color-accent)]")} />;
    case "turn_end":
      return <Square className={cn(cls, "text-[var(--color-text-muted)]")} />;
    case "tool_call_started":
      return <Wrench className={cn(cls, "text-[var(--color-risk-medium)]")} />;
    case "tool_call_finished":
      return <CheckCircle2 className={cn(cls, "text-[var(--color-risk-low)]")} />;
    case "llm_retrying":
      return <ShieldAlert className={cn(cls, "text-[var(--color-risk-medium)]")} />;
    case "step_started":
    case "step_ended":
      return <Layers className={cn(cls, "text-[var(--color-text-muted)]")} />;
    case "permission_requested":
    case "permission_resolved":
      return <ShieldAlert className={cn(cls, "text-[var(--color-risk-high)]")} />;
    case "task_updated":
      return <ListChecks className={cn(cls, "text-[var(--color-accent)]")} />;
    case "reasoning_delta":
      return <Brain className={cn(cls, "text-[var(--color-text-muted)]")} />;
    case "token":
      return <MessageSquare className={cn(cls, "text-[var(--color-text-muted)]")} />;
    default:
      return <FileText className={cn(cls, "text-[var(--color-text-muted)]")} />;
  }
}

export function TracePanel() {
  const { entries, open, setOpen, clear } = useTraceStore();
  const [expanded, setExpanded] = useState<number | null>(null);
  const [filter, setFilter] = useState<string>("all");

  const types = useMemo(
    () => ["all", ...Array.from(new Set(entries.map((e) => e.type)))],
    [entries],
  );
  const filtered = useMemo(
    () => (filter === "all" ? entries : entries.filter((e) => e.type === filter)),
    [entries, filter],
  );

  return (
    <AnimatePresence>
      {open && (
        <motion.div
          initial={{ x: "100%" }}
          animate={{ x: 0 }}
          exit={{ x: "100%" }}
          transition={{ duration: 0.18, ease: "easeOut" }}
          className="fixed right-0 top-0 z-40 flex h-screen w-[420px] max-w-[92vw] flex-col border-l border-[var(--color-border)] bg-[var(--color-bg)] shadow-2xl"
        >
          {/* Header */}
          <div className="flex items-center gap-2 border-b border-[var(--color-border)] px-4 py-3">
            <Activity className="h-4 w-4 text-[var(--color-accent)]" />
            <span className="text-sm font-semibold text-[var(--color-text)]">运行时间线</span>
            <span className="ml-auto rounded-md bg-[var(--color-surface-2)] px-1.5 py-0.5 font-mono text-[10px] text-[var(--color-text-muted)]">
              {entries.length}
            </span>
            <Button variant="ghost" size="icon" className="h-7 w-7" onClick={clear} title="清空日志">
              <Trash2 className="h-3.5 w-3.5" />
            </Button>
            <Button
              variant="ghost"
              size="icon"
              className="h-7 w-7"
              onClick={() => setOpen(false)}
              title="关闭"
            >
              <X className="h-4 w-4" />
            </Button>
          </div>

          {/* 单行横向滚动过滤条，绝不堆叠换行 */}
          <div className="flex items-center gap-1 overflow-x-auto border-b border-[var(--color-border)] bg-[var(--color-surface)] px-3 py-2">
            {types.slice(0, 12).map((t) => (
              <button
                key={t}
                type="button"
                onClick={() => setFilter(t)}
                className={cn(
                  "shrink-0 rounded-md px-2 py-1 text-[11px] font-medium transition-colors",
                  filter === t
                    ? "bg-[var(--color-accent)] text-white"
                    : "text-[var(--color-text-muted)] hover:bg-[var(--color-surface-2)] hover:text-[var(--color-text)]",
                )}
              >
                {FILTER_LABELS[t] ?? t}
              </button>
            ))}
          </div>

          {/* Timeline */}
          <div className="flex-1 overflow-y-auto px-3 py-2">
            {filtered.length === 0 ? (
              <div className="flex h-full items-center justify-center text-xs text-[var(--color-text-muted)]">
                暂无事件（发送消息后自动记录）
              </div>
            ) : (
              <div className="divide-y divide-[var(--color-border)]/60">
                {filtered.map((e) => {
                  const isExpanded = expanded === e.seq;
                  const hasDetail = Boolean(e.detail);
                  return (
                    <div
                      key={e.seq}
                      className={cn(
                        "py-2 transition-colors",
                        hasDetail && "cursor-pointer hover:bg-[var(--color-surface)]",
                      )}
                      onClick={() => hasDetail && setExpanded(isExpanded ? null : e.seq)}
                    >
                      <div className="flex items-center gap-2 px-1">
                        <EntryIcon entry={e} />
                        <span
                          className={cn(
                            "min-w-0 flex-1 truncate text-xs font-medium",
                            e.isError
                              ? "text-[var(--color-risk-high)]"
                              : "text-[var(--color-text)]",
                          )}
                        >
                          {e.summary}
                        </span>
                        <span className="shrink-0 font-mono text-[10px] text-[var(--color-text-muted)]">
                          {new Date(e.ts).toLocaleTimeString([], {
                            hour: "2-digit",
                            minute: "2-digit",
                            second: "2-digit",
                          })}
                        </span>
                        {hasDetail && (
                          <ChevronRight
                            className={cn(
                              "h-3 w-3 shrink-0 text-[var(--color-text-muted)] transition-transform",
                              isExpanded && "rotate-90",
                            )}
                          />
                        )}
                      </div>
                      <div className="mt-0.5 flex items-center gap-2 pl-6.5 font-mono text-[10px] text-[var(--color-text-muted)]/75">
                        <span>#{e.seq}</span>
                        <span>{e.type}</span>
                      </div>
                      {isExpanded && e.detail && (
                        <pre className="mt-2 ml-6 max-h-56 overflow-auto whitespace-pre-wrap break-all rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] p-2.5 font-mono text-[11px] leading-relaxed text-[var(--color-text-muted)]">
                          {e.detail}
                        </pre>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}
