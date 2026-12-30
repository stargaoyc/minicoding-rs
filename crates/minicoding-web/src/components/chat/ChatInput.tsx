import {
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type KeyboardEvent,
} from "react";
import { CornerDownLeft, Loader2, Paperclip, Send, Square, TriangleAlert, X } from "lucide-react";
import { Button } from "../ui/button";
import { cn } from "../../lib/utils";
import { bytesToBase64 } from "../../lib/message";
import type { Attachment } from "../../api/generated";

const MAX_IMAGE_BYTES = 4 * 1024 * 1024;
const ALLOWED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

interface PendingImage {
  name: string;
  mime: string;
  /** 紧凑 Base64 编码内容（较 JSON 字节数组减少 ~65% 体积与 V8 堆开销）。 */
  data: string;
  sizeBytes: number;
}

interface ChatInputProps {
  onSend: (text: string, attachments?: Attachment[]) => void;
  /** 轮中实时纠偏回调（`POST /sessions/{id}/steer`）：运行中按 Enter 直接注入纠偏而非阻塞。 */
  onSteer?: (text: string) => void;
  /** 输入框斜杠命令分派（`/compact`、`/rewind`、`/undo`、`/mode ...`、`/model ...`、`/diff` 等）。 */
  onSlashCommand?: (command: string) => void;
  /** 当前工作区根目录文件/目录列表（供 `@` 路径自动补全使用）。 */
  workspaceFiles?: string[];
  /** `Shift+Tab` 快捷键切换 `Plan` ↔ `Auto` 权限模式回调。 */
  onToggleMode?: () => void;
  onCancel?: () => void;
  /** 回合运行中（跨多步工具调用始终为 true，右侧固定显示红色停止按钮）。 */
  isStreaming: boolean;
  /** 已点击停止，等待后端确认中止。 */
  isCancelling?: boolean;
  /** 运行中禁止发送普通消息（若提供 `onSteer` 则切换为轮中纠偏模式）。 */
  sendDisabled?: boolean;
  /** 输入框硬禁用（会话不可用等场景）。 */
  disabled?: boolean;
}

interface CompletionItem {
  insert: string;
  label: string;
  desc: string;
  executeImmediately?: boolean;
}

const SLASH_SUGGESTIONS: CompletionItem[] = [
  { insert: "/compact", label: "/compact", desc: "压缩当前对话上下文", executeImmediately: true },
  { insert: "/undo", label: "/undo", desc: "检查点：仅还原最近一步代码改动（保留对话）", executeImmediately: true },
  { insert: "/rewind", label: "/rewind", desc: "检查点：还原代码并回退对话到上一检查点", executeImmediately: true },
  { insert: "/redo-rewind", label: "/redo-rewind", desc: "撤销最近一次检查点回溯", executeImmediately: true },
  { insert: "/mode auto", label: "/mode auto", desc: "切换「智能自动」模式（自动编辑+安全测试）", executeImmediately: true },
  { insert: "/mode plan", label: "/mode plan", desc: "切换「规划（只读）」模式", executeImmediately: true },
  { insert: "/mode default", label: "/mode default", desc: "切换「严格审批」模式", executeImmediately: true },
  { insert: "/model ", label: "/model <name>", desc: "在当前会话热切换模型" },
  { insert: "/diff", label: "/diff", desc: "查看 Shadow Git 工作区改动", executeImmediately: true },
  { insert: "/trace", label: "/trace", desc: "打开/关闭运行流程时间线", executeImmediately: true },
];

/** 输入框最大高度（与 `max-h-32` 一致，超出滚动）。 */
const MAX_HEIGHT = 128;

/** 输入历史 localStorage key（跨页面刷新持久化，参考 shell history 语义）。 */
const HISTORY_STORAGE_KEY = "minicoding.inputHistory";
/** 输入历史容量上限（防无限增长）。 */
const HISTORY_LIMIT = 200;

/** 读取持久化输入历史（localStorage 缺失/损坏时回退空数组）。 */
function loadInputHistory(): string[] {
  try {
    const raw = window.localStorage.getItem(HISTORY_STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) && parsed.every((x) => typeof x === "string")
      ? (parsed as string[])
      : [];
  } catch {
    return [];
  }
}

/** 追加输入历史并持久化（与上一条相同则不重复，容量超限裁头）。 */
function pushInputHistory(history: string[], text: string): void {
  if (history[history.length - 1] === text) return;
  history.push(text);
  if (history.length > HISTORY_LIMIT) history.splice(0, history.length - HISTORY_LIMIT);
  try {
    window.localStorage.setItem(HISTORY_STORAGE_KEY, JSON.stringify(history));
  } catch {
    // localStorage 不可用（隐私模式/配额满）时仅内存历史可用，不阻塞发送
  }
}

export function ChatInput({
  onSend,
  onSteer,
  onSlashCommand,
  workspaceFiles = [],
  onToggleMode,
  onCancel,
  isStreaming,
  isCancelling = false,
  sendDisabled,
  disabled,
}: ChatInputProps) {
  const [text, setText] = useState("");
  const [images, setImages] = useState<PendingImage[]>([]);
  const [menuIndex, setMenuIndex] = useState(0);
  const [menuDismissed, setMenuDismissed] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  // 历史浏览游标：null = 正在编辑新内容；否则指向 inputHistory 下标
  const [histIndex, setHistIndex] = useState<number | null>(null);
  // 按 ↑ 前保存的编辑中草稿（按 ↓ 回到末尾时恢复）
  const [draft, setDraft] = useState("");
  // 跨刷新持久化的输入历史（模块级内存 + localStorage 双层，见 handleSend）
  const historyRef = useRef<string[]>(loadInputHistory());
  // 运行中或附件超限时的轻量提示文本（2s 后自动消退）
  const [blockedHint, setBlockedHint] = useState<string | null>(null);

  // 会话切换/挂载时重新加载持久化历史（跨刷新恢复）
  useEffect(() => {
    historyRef.current = loadInputHistory();
    setHistIndex(null);
  }, []);

  // 提示自动消退（2s 后清除）
  useEffect(() => {
    if (!blockedHint) return;
    const t = setTimeout(() => setBlockedHint(null), 2_000);
    return () => clearTimeout(t);
  }, [blockedHint]);

  const canSend = (text.trim().length > 0 || images.length > 0) && !sendDisabled && !disabled;

  // 计算 `/` 斜杠命令或 `@file` 路径自动补全候选项
  const activeMenu: { kind: "slash" | "at"; tokenStart: number; items: CompletionItem[] } | null = (() => {
    if (menuDismissed || disabled || isStreaming) return null;
    if (text.startsWith("/") && !text.includes("\n")) {
      const q = text.trim().toLowerCase();
      const matched = SLASH_SUGGESTIONS.filter(
        (s) => s.label.toLowerCase().includes(q) || s.desc.toLowerCase().includes(q),
      );
      if (matched.length > 0) {
        return { kind: "slash", tokenStart: 0, items: matched.slice(0, 8) };
      }
      return null;
    }
    const atMatch = /(?:^|\s)@([^\s]*)$/.exec(text);
    if (atMatch && workspaceFiles.length > 0) {
      const prefix = atMatch[1].toLowerCase();
      const tokenStart = text.lastIndexOf("@");
      const matched: CompletionItem[] = workspaceFiles
        .filter((f) => !prefix || f.toLowerCase().includes(prefix))
        .slice(0, 8)
        .map((f) => ({
          insert: `@${f} `,
          label: `@${f}`,
          desc: f.endsWith("/") ? "目录" : "工作区文件",
        }));
      if (matched.length > 0) {
        return { kind: "at", tokenStart, items: matched };
      }
    }
    return null;
  })();

  const applyCompletion = (item: CompletionItem) => {
    if (!activeMenu) return;
    if (activeMenu.kind === "slash") {
      if (item.executeImmediately && onSlashCommand) {
        setText("");
        setMenuIndex(0);
        const el = textareaRef.current;
        if (el) el.style.height = "auto";
        onSlashCommand(item.insert);
        return;
      }
      setText(item.insert);
      setMenuIndex(0);
      setMenuDismissed(true);
      textareaRef.current?.focus();
      return;
    }
    const nextText = `${text.slice(0, activeMenu.tokenStart)}${item.insert}`;
    setText(nextText);
    setMenuIndex(0);
    setMenuDismissed(false);
    textareaRef.current?.focus();
  };

  const appendImageFiles = async (files: FileList | File[]) => {
    const incoming = Array.from(files);
    const added: PendingImage[] = [];
    for (const file of incoming) {
      if (images.length + added.length >= 4) {
        setBlockedHint("单条消息最多附加 4 张图片");
        break;
      }
      const mime = file.type.trim().toLowerCase();
      if (!ALLOWED_IMAGE_MIMES.has(mime)) {
        setBlockedHint(`不支持的图片格式：${file.type || file.name}`);
        continue;
      }
      if (file.size > MAX_IMAGE_BYTES) {
        setBlockedHint(`图片 ${file.name} 超过 4 MiB 上限`);
        continue;
      }
      try {
        const buf = await file.arrayBuffer();
        const bytes = new Uint8Array(buf);
        added.push({
          name: file.name || "pasted-image",
          mime,
          data: bytesToBase64(bytes),
          sizeBytes: bytes.byteLength,
        });
      } catch {
        setBlockedHint(`读取图片 ${file.name || "剪贴板图片"} 失败`);
      }
    }
    if (added.length > 0) {
      setImages((prev) => [...prev, ...added].slice(0, 4));
    }
  };

  const handlePaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const pastedFiles = Array.from(e.clipboardData.items)
      .filter((item) => item.kind === "file" && item.type.startsWith("image/"))
      .map((item) => item.getAsFile())
      .filter((f): f is File => f !== null);
    if (pastedFiles.length > 0) {
      e.preventDefault();
      void appendImageFiles(pastedFiles);
    }
  };

  const handleSend = () => {
    const trimmed = text.trim();
    if (!trimmed && images.length === 0) return;
    if (disabled) {
      return;
    }
    if (trimmed.startsWith("/") && images.length === 0 && onSlashCommand && !sendDisabled) {
      setText("");
      setHistIndex(null);
      setMenuDismissed(false);
      const el = textareaRef.current;
      if (el) el.style.height = "auto";
      onSlashCommand(trimmed);
      return;
    }
    if (sendDisabled) {
      if (onSteer && trimmed) {
        onSteer(trimmed);
        setText("");
        pushInputHistory(historyRef.current, trimmed);
        setHistIndex(null);
        const el = textareaRef.current;
        if (el) el.style.height = "auto";
        setBlockedHint("已发送轮中纠偏指令（将在当前工具批次结束后注入）");
        return;
      }
      setBlockedHint("任务仍在运行，可点击停止按钮打断后再发送");
      return;
    }
    const attachments: Attachment[] | undefined =
      images.length > 0
        ? images.map((img) => ({ type: "image", mime: img.mime, data: img.data }))
        : undefined;
    onSend(trimmed, attachments);
    setText("");
    setImages([]);
    // 发送成功后记入历史（跨刷新持久化，重开对话按 ↑ 可回读），游标复位
    if (trimmed) pushInputHistory(historyRef.current, trimmed);
    setHistIndex(null);
    // 发送后重置高度（回到单行）
    const el = textareaRef.current;
    if (el) el.style.height = "auto";
  };

  const handleChange = (e: ChangeEvent<HTMLTextAreaElement>) => {
    setText(e.target.value);
    // 手动编辑时退出历史浏览模式并恢复补全菜单
    setHistIndex(null);
    setBlockedHint(null);
    setMenuDismissed(false);
    setMenuIndex(0);
    // 自适应高度：先复位再取 scrollHeight，受 MAX_HEIGHT 上限约束
    const el = e.target;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, MAX_HEIGHT)}px`;
  };

  const handleKey = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Tab" && e.shiftKey && !e.nativeEvent.isComposing && onToggleMode) {
      e.preventDefault();
      onToggleMode();
      return;
    }
    if (activeMenu && activeMenu.items.length > 0) {
      const clamped = Math.min(menuIndex, activeMenu.items.length - 1);
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setMenuIndex((clamped + 1) % activeMenu.items.length);
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        setMenuIndex((clamped - 1 + activeMenu.items.length) % activeMenu.items.length);
        return;
      }
      if (
        e.key === "Tab" ||
        (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing && e.keyCode !== 229)
      ) {
        e.preventDefault();
        applyCompletion(activeMenu.items[clamped]);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        setMenuDismissed(true);
        return;
      }
    }
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing && e.keyCode !== 229) {
      e.preventDefault();
      handleSend();
      return;
    }
    if (e.key === "ArrowUp") {
      // 多行编辑中：光标不在首行时让 ↑ 正常移动光标（不劫持历史浏览）
      const el = textareaRef.current;
      if (el) {
        const caretLine = text.slice(0, el.selectionStart).split("\n").length - 1;
        if (caretLine > 0) return;
      }
      if (historyRef.current.length === 0) return;
      e.preventDefault();
      if (histIndex === null) setDraft(text);
      const next =
        histIndex === null ? historyRef.current.length - 1 : Math.max(0, histIndex - 1);
      setHistIndex(next);
      setText(historyRef.current[next]);
      return;
    }
    if (e.key === "ArrowDown") {
      if (histIndex === null) return;
      e.preventDefault();
      if (histIndex >= historyRef.current.length - 1) {
        // 回到最新一条以下：恢复编辑中草稿
        setHistIndex(null);
        setText(draft);
      } else {
        const next = histIndex + 1;
        setHistIndex(next);
        setText(historyRef.current[next]);
      }
    }
  };

  return (
    <div className="border-t border-[var(--color-border)] bg-[var(--color-bg)]/85 px-4 py-3 backdrop-blur-sm">
      <div className="relative mx-auto max-w-3xl">
        {activeMenu && activeMenu.items.length > 0 && (
          <div className="mb-2 overflow-hidden rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)] p-1 shadow-lg">
            <div className="px-2 py-1 text-[10px] uppercase tracking-wider text-[var(--color-text-muted)]">
              {activeMenu.kind === "slash" ? "斜杠命令（↑↓ 选择 · Tab/Enter 执行）" : "工作区文件引用（@）"}
            </div>
            {activeMenu.items.map((item, idx) => {
              const selected = idx === Math.min(menuIndex, activeMenu.items.length - 1);
              return (
                <button
                  key={item.label}
                  type="button"
                  onMouseEnter={() => setMenuIndex(idx)}
                  onMouseDown={(e) => {
                    e.preventDefault();
                    applyCompletion(item);
                  }}
                  className={cn(
                    "flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-xs transition-colors",
                    selected
                      ? "bg-[var(--color-accent)]/15 text-[var(--color-text)]"
                      : "text-[var(--color-text-muted)] hover:bg-[var(--color-surface-2)]",
                  )}
                >
                  <span className="font-mono font-medium text-[var(--color-text)]">{item.label}</span>
                  <span className="truncate text-[11px] text-[var(--color-text-muted)]">{item.desc}</span>
                </button>
              );
            })}
          </div>
        )}
        {blockedHint && (
          <div className="mb-2 flex items-center gap-1.5 rounded-lg border border-[var(--color-risk-medium)]/35 bg-[var(--color-risk-medium)]/10 px-2.5 py-1.5 text-xs text-[var(--color-risk-medium)]">
            <TriangleAlert className="h-3.5 w-3.5 shrink-0" />
            {blockedHint}
          </div>
        )}
        {images.length > 0 && (
          <div className="mb-2 flex flex-wrap gap-1.5">
            {images.map((img, idx) => (
              <span
                key={`${img.name}-${idx}`}
                className="inline-flex items-center gap-1.5 rounded-md border border-[var(--color-border)] bg-[var(--color-surface)] px-2 py-0.5 text-xs text-[var(--color-text-muted)]"
              >
                <span>
                  {img.name} ({Math.max(1, Math.round(img.sizeBytes / 1024))} KiB)
                </span>
                <button
                  type="button"
                  onClick={() => setImages((prev) => prev.filter((_, i) => i !== idx))}
                  className="hover:text-[var(--color-text)]"
                  aria-label={`移除附件 ${img.name}`}
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            ))}
          </div>
        )}
        <div
          className={cn(
            "flex items-end gap-1.5 rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)] px-2.5 py-2 shadow-[var(--shadow-soft)] transition-colors",
            "focus-within:border-[var(--color-accent)]",
          )}
        >
          <input
            ref={fileInputRef}
            type="file"
            accept="image/png,image/jpeg,image/webp,image/gif"
            multiple
            className="hidden"
            onChange={(e) => {
              if (e.target.files) void appendImageFiles(e.target.files);
              e.target.value = "";
            }}
          />
          <Button
            type="button"
            variant="ghost"
            size="icon"
            disabled={disabled || sendDisabled}
            onClick={() => fileInputRef.current?.click()}
            title="附加图片（PNG/JPEG/WebP/GIF，≤ 4 MiB；亦支持 Ctrl+V 粘贴截图）"
          >
            <Paperclip className="h-4 w-4" />
          </Button>
          <textarea
            ref={textareaRef}
            value={text}
            onChange={handleChange}
            onKeyDown={handleKey}
            onPaste={handlePaste}
            placeholder={
              isStreaming
                ? onSteer
                  ? "运行中… 输入补充要求按 Enter 实时纠偏，或点右侧停止（Esc）"
                  : "正在运行… 可点击右侧停止按钮随时中止"
                : "输入任务，`/` 命令，`@` 文件，Shift+Tab 切 Plan/Auto，Shift+Enter 换行，Ctrl+V 贴图…"
            }
            rows={1}
            disabled={disabled}
            className={cn(
              "flex-1 resize-none bg-transparent py-1 text-sm leading-relaxed text-[var(--color-text)] outline-none",
              "max-h-32 min-h-[1.5rem] placeholder:text-[var(--color-text-muted)]/80",
              "disabled:opacity-50",
            )}
            style={{ height: "auto" }}
          />
          {isStreaming ? (
            <div className="flex shrink-0 items-center gap-1.5">
              {onSteer && text.trim().length > 0 && (
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  onClick={handleSend}
                  title="发送轮中纠偏指令（Enter）"
                  className="h-8 px-2.5"
                >
                  <CornerDownLeft className="h-3.5 w-3.5" />
                  纠偏
                </Button>
              )}
              <Button
                type="button"
                variant="danger"
                size="sm"
                onClick={onCancel}
                disabled={isCancelling}
                title="停止当前执行（Esc）"
                className="h-8 px-3"
              >
                {isCancelling ? (
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <Square className="h-3 w-3 fill-current" />
                )}
                <span>{isCancelling ? "停止中" : "停止"}</span>
              </Button>
            </div>
          ) : (
            <Button
              type="button"
              size="icon"
              onClick={handleSend}
              disabled={!canSend}
              title="发送（Enter）"
            >
              <Send className="h-4 w-4" />
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
