import { memo, useState } from "react";
import { AlertTriangle, Check, ChevronDown, ChevronUp, Copy, ShieldAlert, Sparkles, User, Wrench, XCircle } from "lucide-react";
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
import { parseLayeredDenial } from "../../lib/denialParser";
import { describeToolAction } from "./ToolActivityGroup";

/** 允许内联渲染的安全位图 MIME 白名单（排除 `image/svg+xml` 与异常注入值）。 */
const SAFE_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/jpg",
  "image/gif",
  "image/webp",
  "image/bmp",
  "image/avif",
]);

function safeImageDataUrl(mime: string, data: string): string | null {
  const normalized = mime.trim().toLowerCase();
  if (!SAFE_IMAGE_MIMES.has(normalized)) return null;
  return `data:${normalized};base64,${data}`;
}

/** 仅放行安全外部链接协议，阻断 `javascript:` / `data:` / `file:` 等危险 scheme。 */
function safeLinkHref(href?: string): string | null {
  if (!href) return null;
  const trimmed = href.trim();
  const lower = trimmed.toLowerCase();
  if (
    !lower.startsWith("http://") &&
    !lower.startsWith("https://") &&
    !lower.startsWith("mailto:")
  ) {
    return null;
  }
  try {
    const parsed = new URL(trimmed);
    if (
      parsed.protocol === "https:" ||
      parsed.protocol === "http:" ||
      parsed.protocol === "mailto:"
    ) {
      return trimmed;
    }
    return null;
  } catch {
    return null;
  }
}

function AttachmentImages({
  messageId,
  images,
}: {
  messageId: string;
  images: Array<{ mime: string; data: string }>;
}) {
  if (images.length === 0) return null;
  return (
    <div className="mb-2 flex flex-wrap gap-2">
      {images.map((img, idx) => {
        const src = safeImageDataUrl(img.mime, img.data);
        return src ? (
          <img
            key={`${messageId}-img-${idx}`}
            src={src}
            alt={`附件图片 ${idx + 1}`}
            className="max-h-48 max-w-xs rounded-lg border border-[var(--color-border)] object-contain"
          />
        ) : (
          <span
            key={`${messageId}-img-${idx}`}
            className="rounded border border-[var(--color-border)] px-2 py-1 text-[11px] text-[var(--color-text-muted)]"
          >
            [已拦截非位图附件：{img.mime}]
          </span>
        );
      })}
    </div>
  );
}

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

/** 带语言标签与一键复制按钮的深色高对比 Markdown 代码块。 */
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
    <div className="my-2.5 overflow-hidden rounded-lg border border-[var(--color-border)] bg-[var(--color-code-bg)] text-[var(--color-code-text)]">
      <div className="flex items-center justify-between border-b border-white/10 bg-[var(--color-code-header)] px-3 py-1.5 text-[11px] text-slate-300">
        <span className="font-mono text-[10px] tracking-wider uppercase">{language || "code"}</span>
        <button
          type="button"
          onClick={handleCopy}
          className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-slate-300 transition-colors hover:bg-white/10 hover:text-white"
          title="复制代码"
        >
          {copied ? <Check className="h-3 w-3 text-emerald-400" /> : <Copy className="h-3 w-3" />}
          <span>{copied ? "已复制" : "复制"}</span>
        </button>
      </div>
      <code className="block overflow-x-auto p-3.5 font-mono text-xs leading-relaxed">{code}</code>
    </div>
  );
}

/** 紧凑内联工具调用列表（当 assistant 消息自带正文且未被外层合并时使用）。 */
function ToolCallList({ calls }: { calls: ToolCall[] }) {
  return (
    <div className="mt-2 space-y-1">
      {calls.map((tc) => {
        const meta = describeToolAction(tc.name, tc.input);
        const ActionIcon = meta.icon;
        return (
          <div
            key={tc.id}
            className="flex items-center gap-2 rounded-lg border border-[var(--color-border)] bg-[var(--color-surface-2)]/70 px-2.5 py-1.5 text-xs"
          >
            <ActionIcon className="h-3.5 w-3.5 shrink-0 text-[var(--color-text-muted)]" />
            <span className="font-medium text-[var(--color-text)]">{meta.verb}</span>
            {meta.target && (
              <span className="min-w-0 flex-1 truncate font-mono text-[11px] text-[var(--color-text-muted)]">
                {meta.target}
              </span>
            )}
          </div>
        );
      })}
    </div>
  );
}

function MessageBubbleInner({
  message,
  isStreaming,
  hideToolCalls = false,
}: {
  message: Message;
  isStreaming?: boolean;
  /** 外层 MessageList 已将工具调用聚合为 ToolActivityGroup 时置 true，防重复渲染。 */
  hideToolCalls?: boolean;
}) {
  const text = extractText(message);
  const images = extractImages(message);
  const persistedThinking = message.role === "assistant" ? extractThinking(message) : "";
  const seenToolIds = new Set<string>();
  const toolCalls: ToolCall[] = [];
  if (!hideToolCalls) {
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
  }

  const toolResult = message.role === "tool" ? extractToolResultSummary(message) : null;
  const sandboxDenied =
    message.role === "tool"
      ? (message.content.find(
          (b): b is Extract<typeof b, { type: "tool_result" }> => b.type === "tool_result",
        )?.metadata?.sandbox_denied ?? null)
      : null;
  if (message.role === "tool" && !toolResult?.text && !sandboxDenied) {
    return null;
  }

  // 用户消息：右对齐柔和灰阶圆角卡片，信息边界清晰、绝不刺眼
  if (message.role === "user") {
    return (
      <div className="flex justify-end">
        <div className="max-w-[85%] rounded-2xl border border-[var(--color-border)] bg-[var(--color-surface-2)] px-4 py-2.5 text-sm leading-relaxed text-[var(--color-text)] shadow-[var(--shadow-soft)]">
          <div className="mb-1 flex items-center justify-end gap-1.5 text-[11px] text-[var(--color-text-muted)]">
            <span>{formatTime(message.created_at)}</span>
            <span className="inline-flex items-center gap-1 font-medium text-[var(--color-text)]/80">
              <User className="h-3 w-3" />你
            </span>
          </div>
          <AttachmentImages messageId={message.id} images={images} />
          {text && <div className="whitespace-pre-wrap break-words">{text}</div>}
        </div>
      </div>
    );
  }

  // 独立工具结果消息（孤立回退 / 单测直渲染）
  if (message.role === "tool") {
    return (
      <div className="rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)] px-3.5 py-2.5 text-xs">
        <div className="mb-1 flex items-center gap-1.5 text-[11px] text-[var(--color-text-muted)]">
          <Wrench className="h-3.5 w-3.5" />
          <span className="font-medium">工具输出</span>
          <span>· {formatTime(message.created_at)}</span>
        </div>
        {sandboxDenied ? (
          <div className="rounded-md border border-[var(--color-risk-high)]/35 bg-[var(--color-risk-high)]/5 px-2.5 py-2 text-xs">
            <span className="mr-1.5 inline-flex items-center gap-1 font-medium text-[var(--color-risk-high)]">
              <ShieldAlert className="h-3.5 w-3.5" />
              沙箱拒绝 · {sandboxDenyLabel(sandboxDenied.kind)}
            </span>
            <span
              className="whitespace-pre-wrap break-all font-mono text-[var(--color-risk-high)]/90"
              title={sandboxDenied.detail}
            >
              {sandboxDenied.detail}
            </span>
          </div>
        ) : toolResult ? (
          (() => {
            const parsedDenial = toolResult.isError
              ? parseLayeredDenial(toolResult.text)
              : null;
            if (parsedDenial) {
              return (
                <div className="space-y-1.5 rounded-md border border-[var(--color-risk-high)]/35 bg-[var(--color-risk-high)]/5 px-2.5 py-2 text-xs">
                  <div className="flex items-center gap-2">
                    <span className="rounded bg-[var(--color-risk-high)]/15 px-1.5 py-0.5 text-[10px] font-semibold text-[var(--color-risk-high)]">
                      {parsedDenial.badge}
                    </span>
                    <span className="font-medium text-[var(--color-risk-high)]">
                      {parsedDenial.title}
                    </span>
                  </div>
                  <p className="text-xs text-[var(--color-text)]">{parsedDenial.summary}</p>
                  <p className="text-[11px] text-[var(--color-text-muted)]">
                    建议：{parsedDenial.suggestion}
                  </p>
                  <details className="pt-0.5">
                    <summary className="cursor-pointer text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]">
                      查看技术详情
                    </summary>
                    <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-all rounded bg-[var(--color-surface-2)] p-2 font-mono text-[10px] text-[var(--color-text-muted)]">
                      {parsedDenial.rawDetail}
                    </pre>
                  </details>
                </div>
              );
            }
            return (
              <div
                className={cn(
                  "rounded-md border px-2.5 py-2 font-mono text-xs",
                  toolResult.isError
                    ? "border-[var(--color-risk-high)]/35 bg-[var(--color-risk-high)]/5 text-[var(--color-risk-high)]"
                    : "border-[var(--color-border)] bg-[var(--color-surface-2)] text-[var(--color-text-muted)]",
                )}
              >
                <CollapsibleText
                  text={formatToolResultSummary(toolResult.text, toolResult.isError)}
                  error={toolResult.isError}
                />
              </div>
            );
          })()
        ) : null}
      </div>
    );
  }

  // 识别运行时终态状态提示（限流/失败/超时/取消/预算护栏/熔断），以语义化告警条直观呈现
  if (message.role === "assistant" && !isStreaming && toolCalls.length === 0 && images.length === 0) {
    const trimmed = text.trim();
    const isErrorNotice =
      trimmed.startsWith("[执行失败：") ||
      trimmed.startsWith("[执行中断：") ||
      trimmed.startsWith("[执行超时：") ||
      trimmed.startsWith("[沙箱拒绝硬熔断");
    const isWarnNotice =
      trimmed === "[已取消]" ||
      trimmed === "[turn 超时终止]" ||
      trimmed.startsWith("[预算护栏触发") ||
      trimmed.startsWith("[达到最大工具调用轮次上限]") ||
      trimmed.startsWith("[检测到重复工具调用");
    if (isErrorNotice || isWarnNotice) {
      const cleanText = trimmed.replace(/^\[/, "").replace(/\]$/, "");
      return (
        <div
          className={cn(
            "flex items-start gap-2.5 rounded-xl border px-3.5 py-2.5 text-xs leading-relaxed",
            isErrorNotice
              ? "border-[var(--color-risk-high)]/35 bg-[var(--color-risk-high)]/8 text-[var(--color-risk-high)]"
              : "border-[var(--color-risk-medium)]/35 bg-[var(--color-risk-medium)]/8 text-[var(--color-risk-medium)]",
          )}
        >
          {isErrorNotice ? (
            <XCircle className="mt-0.5 h-4 w-4 shrink-0" />
          ) : (
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          )}
          <div className="min-w-0 flex-1">
            <span className="font-medium break-words">{cleanText}</span>
            <span className="ml-2 text-[10px] opacity-75">{formatTime(message.created_at)}</span>
          </div>
        </div>
      );
    }
  }

  // AI / 系统消息：无多余外框，专注代码与工程正文阅读（零入场位移跳动）
  return (
    <div className="flex gap-3 px-1 py-1">
      <div className="mt-0.5 flex h-6 w-6 shrink-0 items-center justify-center rounded-md border border-[var(--color-border)] bg-[var(--color-surface)] text-[var(--color-accent)] shadow-2xs">
        <Sparkles className="h-3.5 w-3.5" />
      </div>
      <div className="min-w-0 flex-1 space-y-1.5">
        <div className="flex items-center gap-2">
          <span className="text-xs font-semibold text-[var(--color-text)]">
            {message.role === "system" ? "系统" : "minicoding"}
          </span>
          <span className="text-[11px] text-[var(--color-text-muted)]">
            {formatTime(message.created_at)}
          </span>
        </div>
        <div className="markdown-body text-sm text-[var(--color-text)]">
          {persistedThinking && (
            <details className="mb-2.5 rounded-lg border border-[var(--color-border)] bg-[var(--color-surface-2)]/60 px-3 py-2 text-xs text-[var(--color-text-muted)]">
              <summary className="cursor-pointer select-none font-medium text-[var(--color-text)]/80">
                推理过程（{persistedThinking.length} 字符）
              </summary>
              <pre className="mt-2 max-h-60 overflow-y-auto whitespace-pre-wrap break-words font-sans text-xs leading-relaxed">
                {persistedThinking}
              </pre>
            </details>
          )}
          <AttachmentImages messageId={message.id} images={images} />
          {text ? (
            <>
              {isStreaming ? (
                <pre className="whitespace-pre-wrap font-sans text-sm leading-[1.7] text-[var(--color-text)]">
                  {text}
                </pre>
              ) : (
                <ReactMarkdown
                  components={{
                    a: ({ href, children }) => {
                      const safeHref = safeLinkHref(href);
                      if (!safeHref) {
                        return <span className="text-[var(--color-text-muted)]">{children}</span>;
                      }
                      return (
                        <a
                          href={safeHref}
                          target="_blank"
                          rel="noopener noreferrer"
                          className="text-[var(--color-accent)] underline underline-offset-2 hover:opacity-80"
                        >
                          {children}
                        </a>
                      );
                    },
                    code: ({ children, className }) => {
                      const raw = String(children).replace(/\n$/, "");
                      const langMatch = /language-([^\s]+)/.exec(className ?? "");
                      if (langMatch || raw.includes("\n")) {
                        return <CodeBlock language={langMatch?.[1] ?? ""} code={raw} />;
                      }
                      return (
                        <code className="rounded bg-[var(--color-surface-2)] px-1.5 py-0.5 font-mono text-[12px] text-[var(--color-text)]">
                          {children}
                        </code>
                      );
                    },
                  }}
                >
                  {text}
                </ReactMarkdown>
              )}
              {toolCalls.length > 0 && <ToolCallList calls={toolCalls} />}
            </>
          ) : toolCalls.length > 0 ? (
            <ToolCallList calls={toolCalls} />
          ) : images.length > 0 ? null : (
            <span className="text-xs italic text-[var(--color-text-muted)]">
              （工具请求被拒或无文本输出）
            </span>
          )}
          {isStreaming && <span className="streaming-cursor" />}
        </div>
      </div>
    </div>
  );
}

/** 通过 memo 避免历史消息在流式 token 增量到达时重复渲染。 */
export const MessageBubble = memo(MessageBubbleInner);
