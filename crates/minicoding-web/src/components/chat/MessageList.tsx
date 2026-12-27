import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Archive, ArrowDown, Brain, Loader2, Sparkles } from "lucide-react";
import { MessageBubble } from "./MessageBubble";
import { ToolActivityGroup, type ToolStepItem } from "./ToolActivityGroup";
import { ScrollArea } from "../ui/scroll-area";
import type { Message, ToolCall } from "../../api/generated";
import type { ActiveTool } from "../../hooks/useChat";
import {
  extractImages,
  extractText,
  extractThinking,
  extractToolResultSummary,
} from "../../lib/message";

interface MessageListProps {
  /** 当前会话 ID（用于“打开会话直跳到底部”）。 */
  sessionId: string;
  messages: Message[] | undefined;
  /** 最近一次 L2/L3 压缩覆盖到的最后一条原始消息 ID（非空时在该消息后渲染压缩分割线）。 */
  compactedThroughMessageId?: string | null;
  streamingText: string;
  streamingReasoning: string;
  /** 已完成的思考过程存档（按消息 id 关联）。 */
  reasoningByMessageId?: Record<string, string>;
  /** 整个回合是否活跃（含多步工具调用与等待响应）。 */
  isStreaming: boolean;
  isLoading: boolean;
  activeTools: ActiveTool[];
  /** 点击空会话快捷引导提示词时直接发送。 */
  onQuickPrompt?: (prompt: string) => void;
}

const STARTER_PROMPTS = [
  {
    title: "理解仓库架构",
    prompt: "用 repo.map 和目录概览帮我梳理当前项目的模块分层与核心入口。",
  },
  {
    title: "审查当前改动",
    prompt: "运行只读 git diff，审查当前未提交改动中的边界条件与潜在回归。",
  },
  {
    title: "运行测试并排错",
    prompt: "执行项目测试套件，若发现失败用例请定位根因并提出最小修复方案。",
  },
  {
    title: "规划重构步骤",
    prompt: "先读取相关文件，为接下来的重构制定分步计划并列出影响面与验证方式。",
  },
] as const;

export type DisplayItem =
  | { kind: "message"; id: string; message: Message; hideToolCalls?: boolean; archived?: boolean }
  | { kind: "tools"; id: string; steps: ToolStepItem[]; archived?: boolean }
  | { kind: "compaction_divider"; id: string };

function collectToolCalls(message: Message): ToolCall[] {
  const seen = new Set<string>();
  const out: ToolCall[] = [];
  for (const tc of message.tool_calls ?? []) {
    if (!seen.has(tc.id)) {
      seen.add(tc.id);
      out.push(tc);
    }
  }
  for (const b of message.content) {
    if (b.type === "tool_use" && !seen.has(b.id)) {
      seen.add(b.id);
      out.push({ id: b.id, name: b.name, input: b.input });
    }
  }
  return out;
}

function extractSandboxDenied(m: Message) {
  return (
    m.content.find((b): b is Extract<typeof b, { type: "tool_result" }> => b.type === "tool_result")
      ?.metadata?.sandbox_denied ?? null
  );
}

/**
 * 将平铺的持久化消息（assistant tool_calls + tool results）与实时 activeTools
 * 按 `call_id` 精确配对并合并连续步骤组，消除满屏大卡片与双份渲染跳动。
 */
export function groupDisplayItems(
  messages: Message[],
  activeTools: ActiveTool[],
  isTurnActive: boolean,
  compactedThroughMessageId?: string | null,
): DisplayItem[] {
  const toolResultByCallId = new Map<
    string,
    {
      msgId: string;
      text: string;
      isError: boolean;
      sandboxDenied: ReturnType<typeof extractSandboxDenied>;
    }
  >();
  for (const m of messages) {
    if (m.role !== "tool") continue;
    const summary = extractToolResultSummary(m);
    const callId =
      m.tool_call_id ??
      m.content.find((b): b is Extract<typeof b, { type: "tool_result" }> => b.type === "tool_result")
        ?.call_id;
    if (callId) {
      toolResultByCallId.set(callId, {
        msgId: m.id,
        text: summary.text,
        isError: summary.isError,
        sandboxDenied: extractSandboxDenied(m),
      });
    }
  }

  const activeByCallId = new Map<string, ActiveTool>();
  for (const t of activeTools) {
    activeByCallId.set(t.callId, t);
  }

  const items: DisplayItem[] = [];
  const consumedToolMsgIds = new Set<string>();
  const representedCallIds = new Set<string>();
  let dividerInserted = false;

  const markPriorArchivedAndInsertDivider = () => {
    if (dividerInserted) return;
    dividerInserted = true;
    for (const prevItem of items) {
      if (prevItem.kind !== "compaction_divider") {
        prevItem.archived = true;
      }
    }
    items.push({ kind: "compaction_divider", id: "compaction-divider" });
  };

  const pushToolSteps = (idPrefix: string, newSteps: ToolStepItem[]) => {
    if (newSteps.length === 0) return;
    const prev = items[items.length - 1];
    if (prev && prev.kind === "tools") {
      prev.steps.push(...newSteps);
    } else {
      items.push({ kind: "tools", id: `tools-${idPrefix}`, steps: [...newSteps] });
    }
  };

  for (const msg of messages) {
    if (msg.role === "tool") {
      if (consumedToolMsgIds.has(msg.id)) {
        if (compactedThroughMessageId && msg.id === compactedThroughMessageId) {
          markPriorArchivedAndInsertDivider();
        }
        continue;
      }
      const callId =
        msg.tool_call_id ??
        msg.content.find((b): b is Extract<typeof b, { type: "tool_result" }> => b.type === "tool_result")
          ?.call_id;
      if (callId && representedCallIds.has(callId)) {
        if (compactedThroughMessageId && msg.id === compactedThroughMessageId) {
          markPriorArchivedAndInsertDivider();
        }
        continue;
      }
      items.push({ kind: "message", id: msg.id, message: msg });
      if (compactedThroughMessageId && msg.id === compactedThroughMessageId) {
        markPriorArchivedAndInsertDivider();
      }
      continue;
    }

    if (msg.role === "assistant") {
      const calls = collectToolCalls(msg);
      const hasText = extractText(msg).trim().length > 0;
      const hasImages = extractImages(msg).length > 0;
      const hasThinking = extractThinking(msg).trim().length > 0;

      if (calls.length > 0) {
        if (hasText || hasImages || hasThinking) {
          items.push({ kind: "message", id: msg.id, message: msg, hideToolCalls: true });
        }
        let consumedBoundaryHere = false;
        const steps: ToolStepItem[] = calls.map((tc) => {
          representedCallIds.add(tc.id);
          const persisted = toolResultByCallId.get(tc.id);
          const live = activeByCallId.get(tc.id);
          if (persisted) {
            consumedToolMsgIds.add(persisted.msgId);
            if (compactedThroughMessageId && persisted.msgId === compactedThroughMessageId) {
              consumedBoundaryHere = true;
            }
            return {
              callId: tc.id,
              tool: tc.name,
              input: tc.input,
              status: persisted.isError || persisted.sandboxDenied ? "err" : "ok",
              resultText: persisted.text,
              isError: persisted.isError,
              sandboxDenied: persisted.sandboxDenied,
            };
          }
          if (live) {
            return {
              callId: tc.id,
              tool: tc.name,
              input: live.input ?? tc.input,
              status: live.status,
              result: live.result,
              isError: live.result?.is_error,
              sandboxDenied: live.result?.metadata?.sandbox_denied ?? null,
            };
          }
          return isTurnActive
            ? {
                callId: tc.id,
                tool: tc.name,
                input: tc.input,
                status: "running",
              }
            : {
                callId: tc.id,
                tool: tc.name,
                input: tc.input,
                status: "err",
                resultText: "未收到工具返回（可能已中断）",
                isError: true,
              };
        });
        pushToolSteps(msg.id, steps);
        if (
          consumedBoundaryHere ||
          (compactedThroughMessageId && msg.id === compactedThroughMessageId)
        ) {
          markPriorArchivedAndInsertDivider();
        }
        continue;
      }
    }

    items.push({ kind: "message", id: msg.id, message: msg });
    if (compactedThroughMessageId && msg.id === compactedThroughMessageId) {
      markPriorArchivedAndInsertDivider();
    }
  }

  const trailingSteps: ToolStepItem[] = activeTools
    .filter((t) => !representedCallIds.has(t.callId))
    .map((t) => ({
      callId: t.callId,
      tool: t.tool,
      input: t.input,
      status: t.status,
      result: t.result,
      isError: t.result?.is_error,
      sandboxDenied: t.result?.metadata?.sandbox_denied ?? null,
    }));
  if (trailingSteps.length > 0) {
    pushToolSteps("live", trailingSteps);
  }

  return items;
}

export function MessageList({
  sessionId,
  messages,
  compactedThroughMessageId,
  streamingText,
  streamingReasoning,
  reasoningByMessageId,
  isStreaming,
  isLoading,
  activeTools,
  onQuickPrompt,
}: MessageListProps) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const scrolledSessionRef = useRef<string | null>(null);
  const isAtBottomRef = useRef(true);
  const [showScrollBtn, setShowScrollBtn] = useState(false);

  const jumpToBottom = useCallback((force = false) => {
    const el = scrollRef.current;
    if (!el) return;
    if (!force && !isAtBottomRef.current) return;
    requestAnimationFrame(() => {
      const node = scrollRef.current;
      if (!node) return;
      node.scrollTop = node.scrollHeight;
      isAtBottomRef.current = true;
      setShowScrollBtn(false);
    });
  }, []);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    const nearBottom = distance < 96;
    isAtBottomRef.current = nearBottom;
    setShowScrollBtn(!nearBottom);
  }, []);

  const displayItems = useMemo(
    () => groupDisplayItems(messages ?? [], activeTools, isStreaming, compactedThroughMessageId),
    [messages, activeTools, isStreaming, compactedThroughMessageId],
  );

  useEffect(() => {
    if (!messages?.length && activeTools.length === 0) return;
    if (scrolledSessionRef.current !== sessionId) {
      scrolledSessionRef.current = sessionId;
      isAtBottomRef.current = true;
      jumpToBottom(true);
      return;
    }
    const last = messages?.[messages.length - 1];
    const force = last?.role === "user";
    jumpToBottom(force);
  }, [messages, activeTools, sessionId, jumpToBottom]);

  useEffect(() => {
    if (streamingText.length > 0 || streamingReasoning.length > 0) {
      jumpToBottom(false);
    }
  }, [streamingText, streamingReasoning, jumpToBottom]);

  if (isLoading) {
    return (
      <div className="flex flex-1 items-center justify-center gap-2 text-xs text-[var(--color-text-muted)]">
        <Loader2 className="h-4 w-4 animate-spin" />
        <span>加载会话记录…</span>
      </div>
    );
  }

  const hasContent =
    displayItems.length > 0 ||
    streamingText.length > 0 ||
    streamingReasoning.length > 0 ||
    isStreaming;

  if (!hasContent) {
    return (
      <div className="flex flex-1 flex-col items-center justify-center gap-6 px-6 text-center">
        <div className="flex h-12 w-12 items-center justify-center rounded-xl bg-[var(--color-accent)] text-white shadow-sm">
          <Sparkles className="h-6 w-6" />
        </div>
        <div className="space-y-1.5">
          <h2 className="text-lg font-semibold text-[var(--color-text)]">开始新对话</h2>
          <p className="text-xs text-[var(--color-text-muted)]">
            输入开发需求或选择下方模板，按{" "}
            <kbd className="rounded border border-[var(--color-border)] bg-[var(--color-surface)] px-1.5 py-0.5 font-mono text-[10px]">
              Ctrl/⌘ K
            </kbd>{" "}
            打开命令面板
          </p>
        </div>
        {onQuickPrompt && (
          <div className="grid w-full max-w-2xl grid-cols-1 gap-2.5 sm:grid-cols-2">
            {STARTER_PROMPTS.map((item) => (
              <button
                key={item.title}
                type="button"
                onClick={() => onQuickPrompt(item.prompt)}
                className="flex flex-col gap-1 rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)] p-3.5 text-left shadow-[var(--shadow-soft)] transition-colors hover:border-[var(--color-accent)]/50 hover:bg-[var(--color-surface-2)]/60"
              >
                <span className="text-xs font-semibold text-[var(--color-text)]">{item.title}</span>
                <span className="line-clamp-2 text-[11px] leading-relaxed text-[var(--color-text-muted)]">
                  {item.prompt}
                </span>
              </button>
            ))}
          </div>
        )}
      </div>
    );
  }

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <ScrollArea ref={scrollRef} onScroll={handleScroll} className="flex-1 px-4 py-5">
        <div className="mx-auto max-w-3xl space-y-4">
          {displayItems.map((item) => {
            if (item.kind === "compaction_divider") {
              return (
                <div
                  key={item.id}
                  role="separator"
                  aria-label="此处以上已压缩为交接摘要（保留历史可查阅）"
                  className="my-5 flex items-center gap-3 select-none"
                >
                  <div className="h-px flex-1 bg-gradient-to-r from-transparent via-[var(--color-border)] to-[var(--color-border)]" />
                  <span className="inline-flex items-center gap-1.5 rounded-full border border-[var(--color-border)] bg-[var(--color-surface)] px-3 py-1 text-[11px] font-medium text-[var(--color-text-muted)] shadow-2xs">
                    <Archive className="h-3 w-3 text-[var(--color-accent)]" />
                    此处以上已压缩为交接摘要（保留历史可查阅）
                  </span>
                  <div className="h-px flex-1 bg-gradient-to-l from-transparent via-[var(--color-border)] to-[var(--color-border)]" />
                </div>
              );
            }
            if (item.kind === "tools") {
              return (
                <div
                  key={item.id}
                  className={item.archived ? "opacity-75 transition-opacity hover:opacity-100" : undefined}
                >
                  <ToolActivityGroup steps={item.steps} />
                </div>
              );
            }
            return (
              <div
                key={item.id}
                className={
                  item.archived
                    ? "space-y-2.5 opacity-75 transition-opacity hover:opacity-100"
                    : "space-y-2.5"
                }
              >
                {reasoningByMessageId?.[item.message.id] && !extractThinking(item.message) && (
                  <ReasoningBlock
                    text={reasoningByMessageId[item.message.id]}
                    defaultOpen={false}
                  />
                )}
                <MessageBubble message={item.message} hideToolCalls={item.hideToolCalls} />
              </div>
            );
          })}

          {streamingReasoning.length > 0 && <ReasoningBlock text={streamingReasoning} />}

          {streamingText.length > 0 && (
            <MessageBubble
              message={
                {
                  id: "streaming",
                  role: "assistant",
                  content: [{ type: "text", text: streamingText }],
                  tool_calls: [],
                  tool_call_id: null,
                  created_at: new Date().toISOString(),
                  metadata: {
                    tokens: null,
                    pinned: false,
                    summarized: false,
                    source: "llm",
                    compressed_range: null,
                  },
                } as Message
              }
              isStreaming
            />
          )}

          {isStreaming &&
            streamingText.length === 0 &&
            streamingReasoning.length === 0 &&
            !activeTools.some((t) => t.status === "running") && (
              <div className="flex items-center gap-2 px-1 py-1 text-xs text-[var(--color-text-muted)]">
                <Loader2 className="h-3.5 w-3.5 animate-spin text-[var(--color-accent)]" />
                <span>正在推理与规划下一步…</span>
              </div>
            )}
        </div>
      </ScrollArea>

      {showScrollBtn && (
        <button
          type="button"
          onClick={() => jumpToBottom(true)}
          className="absolute right-6 bottom-4 inline-flex items-center gap-1 rounded-full border border-[var(--color-border)] bg-[var(--color-surface)] px-3 py-1.5 text-xs font-medium text-[var(--color-text)] shadow-md transition-colors hover:bg-[var(--color-surface-2)]"
        >
          <ArrowDown className="h-3.5 w-3.5" />
          <span>最新位置</span>
        </button>
      )}
    </div>
  );
}

function ReasoningBlock({ text, defaultOpen = true }: { text: string; defaultOpen?: boolean }) {
  const COLLAPSE_LIMIT = 200;
  const [open, setOpen] = useState(defaultOpen);
  const collapsedText = text.length > COLLAPSE_LIMIT ? `${text.slice(0, COLLAPSE_LIMIT)}…` : text;
  return (
    <details
      open={open}
      onToggle={(e) => setOpen((e.target as HTMLDetailsElement).open)}
      className="rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)]/85 px-3 py-2 shadow-[var(--shadow-soft)]"
    >
      <summary className="flex cursor-pointer select-none items-center gap-1.5 text-xs font-medium text-[var(--color-text-muted)]">
        <Brain className="h-3.5 w-3.5 text-[var(--color-accent)]" />
        <span>思考过程</span>
        {text.length > COLLAPSE_LIMIT && (
          <span className="text-[10px] font-normal text-[var(--color-text-muted)]/75">
            {open ? "（点击收起）" : `（${text.length} 字符，点击展开）`}
          </span>
        )}
      </summary>
      <pre className="mt-2 max-h-60 overflow-y-auto whitespace-pre-wrap break-words font-mono text-[11px] leading-relaxed text-[var(--color-text-muted)]">
        {open ? text : collapsedText}
      </pre>
    </details>
  );
}
