import { memo, useState } from "react";
import { motion } from "framer-motion";
import { Check, ChevronDown, ChevronUp, Copy, ShieldAlert, User, Bot, Wrench } from "lucide-react";
import ReactMarkdown from "react-markdown";
import type { Message, ToolCall } from "../../api/generated";
import { cn, formatTime } from "../../lib/utils";
import { notifyToast } from "../../stores/toast";
import {
  extractImages,
  extractText,
  extractThinking,
  extractToolResultSummary,
  formatToolResultSummary,
  sandboxDenyLabel,
} from "../../lib/message";

/** 工具结果超过该长度默认折叠（用户反馈"工具调用结果太长占屏"，可展开查看全文）。 */
const TOOL_RESULT_COLLAPSE_THRESHOLD = 300;

/**
 * 可折叠长文本：超阈值默认折叠（显示前段 + 展开按钮），点击展开/收起。
 *
 * 语义：折叠态展示开头截断 + "展开 N 字符"按钮；展开态全文 + "收起"按钮。
 * 用于工具结果（cat/glob/diff 等大输出）与错误详情。
 */
function CollapsibleText({ text, error }: { text: string; error?: boolean }) {
  const [expanded, setExpanded] = useState(false);
  const needsCollapse = text.length > TOOL_RESULT_COLLAPSE_THRESHOLD;
  const shown = needsCollapse && !expanded ? `${text.slice(0, TOOL_RESULT_COLLAPSE_THRESHOLD)}…` : text;
  const ExpandIcon = expanded ? ChevronUp : ChevronDown;

  return (
    <div className="min-w-0">
      <span
        className={cn("whitespace-pre-wrap break-all", expanded && "block")}
        onClick={needsCollapse ? () => setExpanded((v) => !v) : undefined}
        role={needsCollapse ? "button" : undefined}
        tabIndex={needsCollapse ? 0 : undefined}
        onKeyDown={
          needsCollapse
            ? (e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  setExpanded((v) => !v);
                }
              }
            : undefined
        }
      >
        {shown}
      </span>
      {needsCollapse && (
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          className={cn(
            "mt-1 inline-flex items-center gap-1 text-[11px] font-medium",
            error ? "text-[var(--color-risk-high)]" : "text-[var(--color-accent)]",
            "hover:underline",
          )}
        >
          <ExpandIcon className="h-3 w-3" />
          {expanded ? "收起" : `展开全文（${text.length} 字符）`}
        </button>
      )}
    </div>
  );
}

const ROLE_CONFIG = {
  user: {
    icon: User,
    label: "你",
    bg: "bg-[var(--color-accent)]/10",
    iconBg: "gradient-accent",
  },
  assistant: {
    icon: Bot,
    label: "AI",
    bg: "bubble-ai",
    iconBg: "gradient-accent",
  },
  system: {
    icon: Wrench,
    label: "系统",
    bg: "bg-amber-500/5",
    iconBg: "bg-amber-500/20",
  },
  tool: {
    icon: Wrench,
    label: "工具",
    bg: "bg-[var(--color-surface-2)]/50",
    iconBg: "bg-[var(--color-surface)]",
  },
} as const;

/** 工具输入参数摘要：优先取关键字段（path/command/target 等），否则 JSON 截断。 */
function summarizeInput(input: unknown): string {
  if (typeof input !== "object" || input === null || Array.isArray(input)) {
    const json = JSON.stringify(input);
    return json.length > 60 ? `${json.slice(0, 60)}…` : json;
  }
  const record = input as Record<string, unknown>;
  for (const key of ["path", "command", "target", "query", "pattern"] as const) {
    const v = record[key];
    if (typeof v === "string" && v.trim()) {
      return v.length > 48 ? `${key}=${v.slice(0, 48)}…` : `${key}=${v}`;
    }
  }
  const json = JSON.stringify(input);
  return json.length > 80 ? `${json.slice(0, 80)}…` : json;
}

/** 带语言标签与一键复制按钮的 Markdown 代码块（对标主流 AI 编程客户端）。 */
function CodeBlock({ language, code }: { language: string; code: string }) {
  const [copied, setCopied] = useState(false);
  const handleCopy = () => {
    void navigator.clipboard
      ?.writeText(code)
      .then(() => {
        setCopied(true);
        notifyToast("代码已复制到剪贴板", "success", 1_800);
        window.setTimeout(() => setCopied(false), 1_500);
      })
      .catch(() => {
        notifyToast("复制失败：当前环境不支持剪贴板写入", "warning");
      });
  };
  return (
    <div className="my-2 overflow-hidden rounded-lg border border-[var(--color-border)] bg-[var(--color-bg)]">
      <div className="flex items-center justify-between border-b border-[var(--color-border)] bg-[var(--color-surface)]/70 px-3 py-1 text-[10px] text-[var(--color-text-muted)]">
        <span className="font-mono uppercase">{language || "text"}</span>
        <button
          type="button"
          onClick={handleCopy}
          className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 transition-colors hover:bg-[var(--color-surface-2)] hover:text-[var(--color-text)]"
          title="复制代码"
        >
          {copied ? <Check className="h-3 w-3 text-emerald-400" /> : <Copy className="h-3 w-3" />}
          <span>{copied ? "已复制" : "复制"}</span>
        </button>
      </div>
      <code className="block overflow-x-auto p-3 font-mono text-xs leading-relaxed">{code}</code>
    </div>
  );
}

/** 工具调用列表（`Message.tool_calls`，LLM 发出的工具请求，见 api.md §2.4）。 */
function ToolCallList({ calls }: { calls: ToolCall[] }) {
  return (
    <div className="space-y-1.5">
      {calls.map((tc) => (
        <div
          key={tc.id}
          className="flex items-start gap-2 rounded-md border border-[var(--color-border)] bg-[var(--color-bg)] px-2.5 py-2"
        >
          <Wrench className="mt-0.5 h-3.5 w-3.5 shrink-0 text-[var(--color-accent)]" />
          <div className="min-w-0">
            <span className="text-xs font-medium text-[var(--color-text)]">{tc.name}</span>
            <span className="ml-2 text-[11px] text-[var(--color-text-muted)]">
              {summarizeInput(tc.input)}
            </span>
          </div>
        </div>
      ))}
    </div>
  );
}

function MessageBubbleInner({
  message,
  isStreaming,
}: {
  message: Message;
  isStreaming?: boolean;
}) {
  const config = ROLE_CONFIG[message.role] ?? ROLE_CONFIG.assistant;
  const Icon = config.icon;
  const text = extractText(message);
  const images = extractImages(message);
  const persistedThinking = message.role === "assistant" ? extractThinking(message) : "";
  // 合并 `message.tool_calls` 顶层字段 + `content` 中的 `tool_use` 块并按 id 去重，
  // 既修复纯 content `tool_use` 空白问题，又避免双写场景下重复渲染与 React key 冲突。
  const seenToolIds = new Set<string>();
  const toolCalls: ToolCall[] = [];
  for (const tc of message.tool_calls ?? []) {
    if (!seenToolIds.has(tc.id)) {
      seenToolIds.add(tc.id);
      toolCalls.push(tc);
    }
  }
  for (const b of message.content) {
    if (b.type === "tool_use" && !seenToolIds.has(b.id)) {
      seenToolIds.add(b.id);
      toolCalls.push({ id: b.id, name: b.name, input: b.input });
    }
  }

  // 工具结果消息（role=tool）：无任何可显示内容（如纯 JSON `{}`）时不渲染
  // 空白气泡（用户反馈"工具调用输出是空的，不如不显示"）
  const toolResult = message.role === "tool" ? extractToolResultSummary(message) : null;
  //  沙箱拒绝结构化信息（持久化在 tool_result 块 metadata 中）
  const sandboxDenied =
    message.role === "tool"
      ? (message.content.find(
          (b): b is Extract<typeof b, { type: "tool_result" }> => b.type === "tool_result",
        )?.metadata?.sandbox_denied ?? null)
      : null;
  if (message.role === "tool" && !toolResult?.text && !sandboxDenied) {
    return null;
  }

  return (
    <motion.div
      initial={{ opacity: 0, y: 8 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ duration: 0.15 }}
      className={cn("flex gap-3 rounded-xl px-4 py-3", config.bg)}
    >
      {/* Avatar */}
      <div
        className={cn(
          "flex h-8 w-8 shrink-0 items-center justify-center rounded-lg",
          config.iconBg,
        )}
      >
        <Icon className="h-4 w-4 text-[var(--color-text)] dark:text-[#141418]" />
      </div>

      {/* Content */}
      <div className="flex-1 space-y-1 overflow-hidden">
        <div className="flex items-center gap-2">
          <span className="text-xs font-medium text-[var(--color-text-muted)]">{config.label}</span>
          <span className="text-[10px] text-[var(--color-text-muted)]/60">
            {formatTime(message.created_at)}
          </span>
        </div>
        <div className="prose prose-invert max-w-none text-sm leading-relaxed">
          {persistedThinking && (
            <details className="mb-2 rounded-md border border-[var(--color-border)] bg-[var(--color-bg)]/60 px-2.5 py-1.5 text-xs text-[var(--color-text-muted)]">
              <summary className="cursor-pointer select-none font-medium">
                思考过程（{persistedThinking.length} 字符）
              </summary>
              <pre className="mt-1.5 whitespace-pre-wrap break-words font-sans text-xs leading-relaxed">
                {persistedThinking}
              </pre>
            </details>
          )}
          {images.length > 0 && (
            <div className="mb-2 flex flex-wrap gap-2">
              {images.map((img, idx) => (
                <img
                  key={`${message.id}-img-${idx}`}
                  src={`data:${img.mime};base64,${img.data}`}
                  alt={`附件图片 ${idx + 1}`}
                  className="max-h-48 max-w-xs rounded-lg border border-[var(--color-border)] object-contain"
                />
              ))}
            </div>
          )}
          {sandboxDenied ? (
            <div className="rounded-md border border-[var(--color-risk-high)]/40 bg-[var(--color-risk-high)]/5 px-2.5 py-2 text-xs">
              <span className="mr-1.5 inline-flex items-center gap-1 font-medium text-[var(--color-risk-high)]">
                <ShieldAlert className="h-3.5 w-3.5" />
                沙箱拒绝 · {sandboxDenyLabel(sandboxDenied.kind)}
              </span>
              <span
                className="whitespace-pre-wrap break-all text-[var(--color-risk-high)]/90"
                title={sandboxDenied.detail}
              >
                {sandboxDenied.detail}
              </span>
            </div>
          ) : text ? (
            <>
              {isStreaming ? (
                <pre className="whitespace-pre-wrap font-sans text-sm leading-relaxed text-[var(--color-text)]">
                  {text}
                </pre>
              ) : (
                <ReactMarkdown
                  components={{
                    code: ({ children, className }) => {
                      const raw = String(children).replace(/\n$/, "");
                      const langMatch = /language-([^\s]+)/.exec(className ?? "");
                      if (langMatch || raw.includes("\n")) {
                        return <CodeBlock language={langMatch?.[1] ?? ""} code={raw} />;
                      }
                      return (
                        <code className="rounded bg-[var(--color-surface)] px-1.5 py-0.5 font-mono text-xs">
                          {children}
                        </code>
                      );
                    },
                  }}
                >
                  {text}
                </ReactMarkdown>
              )}
              {/* ：assistant 消息既有文本又有工具调用时，工具调用一并展示
                   （此前 `text ? : toolCalls` 二选一，工具调用被吞掉） */}
              {toolCalls.length > 0 && (
                <div className="mt-2">
                  <ToolCallList calls={toolCalls} />
                </div>
              )}
            </>
          ) : message.role === "tool" && toolResult ? (
            <div
              className={cn(
                "rounded-md border px-2.5 py-2 text-xs",
                toolResult.isError
                  ? "border-[var(--color-risk-high)]/40 bg-[var(--color-risk-high)]/5 text-[var(--color-risk-high)]"
                  : "border-[var(--color-border)] bg-[var(--color-bg)] text-[var(--color-text-muted)]",
              )}
            >
              <span className="mr-1.5 text-[var(--color-text-muted)]">
                {toolResult.isError ? "✗" : "✓"}
              </span>
              {/* ：工具结果可读化摘要（fs.write→"已写入 path（N 字节）"等） */}
              <CollapsibleText text={formatToolResultSummary(toolResult.text, toolResult.isError)} error={toolResult.isError} />
            </div>
          ) : toolCalls.length > 0 ? (
            <ToolCallList calls={toolCalls} />
          ) : images.length > 0 ? null : (
            <span className="text-[var(--color-text-muted)] italic">
              {message.role === "assistant"
                ? "（无文本内容：工具请求被拒或模型未输出）"
                : "（无文本内容）"}
            </span>
          )}
          {isStreaming && <span className="streaming-cursor" />}
        </div>
      </div>
    </motion.div>
  );
}

/**  性能：memo 包裹——历史消息（`isStreaming` 恒为 undefined）不随
 * 流式 token 的 `streamingText` 变化重渲染（此前整棵 MessageList 都重渲染）。 */
export const MessageBubble = memo(MessageBubbleInner);
