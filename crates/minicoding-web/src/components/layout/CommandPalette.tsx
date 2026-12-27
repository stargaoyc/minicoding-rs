import { useEffect, useMemo, useRef, useState } from "react";
import { AnimatePresence, motion } from "framer-motion";
import {
  Activity,
  Cpu,
  FileDiff,
  History,
  MessageSquare,
  Minimize2,
  Moon,
  PanelLeft,
  Plus,
  RotateCw,
  Search,
  Settings,
  ShieldCheck,
  Sun,
  Undo2,
} from "lucide-react";
import { useUIStore, PERMISSION_MODE_OPTIONS } from "../../stores/ui";
import { useTraceStore } from "../../stores/trace";
import { useSessions } from "../../hooks/useSessions";
import { useSetPermissionMode, useSetSessionModel } from "../../hooks/useTurnControl";
import { notifyToast } from "../../stores/toast";
import { cn, truncate } from "../../lib/utils";
import type { PermissionMode } from "../../api/generated";

interface CommandItem {
  id: string;
  group: "快捷操作" | "权限模式" | "切换会话模型" | "切换会话";
  label: string;
  subtitle?: string;
  shortcut?: string;
  icon: typeof Plus;
  disabled?: boolean;
  onSelect: () => void;
}

interface CommandPaletteProps {
  turnBusy: boolean;
  currentModel?: string;
  onCompact: () => void;
  onRewind: () => void;
  onRedoRewind: () => void;
  onUndo: () => void;
}

/**
 * 全局命令面板（`Cmd/Ctrl+K`，对标 Cursor / Claude Code / OpenCode）。
 *
 * 支持键盘上下导航、Enter 执行与 Esc 关闭，统一收纳新建会话、会话切换、
 * 权限模式切换（含 Auto Mode）、压缩/回溯/撤销、工作区 Diff、主题与设置。
 */
export function CommandPalette({
  turnBusy,
  currentModel,
  onCompact,
  onRewind,
  onRedoRewind,
  onUndo,
}: CommandPaletteProps) {
  const {
    commandPaletteOpen,
    setCommandPaletteOpen,
    activeSessionId,
    setActiveSession,
    setNewSessionOpen,
    setSettingsOpen,
    setDiffOpen,
    toggleSidebar,
    theme,
    toggleTheme,
    permissionMode,
    setPermissionMode,
  } = useUIStore();
  const traceOpen = useTraceStore((s) => s.open);
  const traceSetOpen = useTraceStore((s) => s.setOpen);
  const { data: sessions } = useSessions();
  const setModeApi = useSetPermissionMode();
  const setModelApi = useSetSessionModel();

  const [query, setQuery] = useState("");
  const [selectedIdx, setSelectedIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);

  // 全局 Cmd/Ctrl+K 监听
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        useUIStore.getState().toggleCommandPalette();
      } else if (e.key === "Escape" && useUIStore.getState().commandPaletteOpen) {
        e.preventDefault();
        useUIStore.getState().setCommandPaletteOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  useEffect(() => {
    if (commandPaletteOpen) {
      setQuery("");
      setSelectedIdx(0);
      requestAnimationFrame(() => inputRef.current?.focus());
    }
  }, [commandPaletteOpen]);

  const items = useMemo<CommandItem[]>(() => {
    const close = () => setCommandPaletteOpen(false);
    const list: CommandItem[] = [
      {
        id: "new-session",
        group: "快捷操作",
        label: "新建会话",
        subtitle: "选择工作目录与权限模式创建新对话",
        icon: Plus,
        onSelect: () => {
          close();
          setNewSessionOpen(true);
        },
      },
      {
        id: "open-diff",
        group: "快捷操作",
        label: "查看工作区文件改动（Shadow Git Diff）",
        subtitle: "检查本会话所有文件创建/编辑/删除差异",
        icon: FileDiff,
        disabled: !activeSessionId,
        onSelect: () => {
          close();
          setDiffOpen(true);
        },
      },
      {
        id: "compact",
        group: "快捷操作",
        label: "压缩当前上下文（V2 Compaction）",
        subtitle: "折叠过期读盘记录并结构化摘要长历史",
        icon: Minimize2,
        disabled: !activeSessionId || turnBusy,
        onSelect: () => {
          close();
          onCompact();
        },
      },
      {
        id: "undo",
        group: "快捷操作",
        label: "检查点回溯：仅还原代码改动（保留对话）",
        subtitle: "对应 /undo，撤销最近一步工作区文件变更",
        icon: Undo2,
        disabled: !activeSessionId || turnBusy,
        onSelect: () => {
          close();
          onUndo();
        },
      },
      {
        id: "rewind",
        group: "快捷操作",
        label: "检查点回溯：还原代码并回退对话",
        subtitle: "对应 /rewind，恢复至上一轮 Shadow Git 检查点",
        icon: History,
        disabled: !activeSessionId || turnBusy,
        onSelect: () => {
          close();
          onRewind();
        },
      },
      {
        id: "redo-rewind",
        group: "快捷操作",
        label: "撤销上次检查点回溯（/redo-rewind）",
        subtitle: "反悔并恢复回溯前的代码与对话状态",
        icon: RotateCw,
        disabled: !activeSessionId || turnBusy,
        onSelect: () => {
          close();
          onRedoRewind();
        },
      },
      {
        id: "toggle-trace",
        group: "快捷操作",
        label: traceOpen ? "关闭运行流程时间线" : "打开运行流程时间线（Trace）",
        icon: Activity,
        disabled: !activeSessionId,
        onSelect: () => {
          close();
          traceSetOpen(!traceOpen);
        },
      },
      {
        id: "toggle-sidebar",
        group: "快捷操作",
        label: "折叠 / 展开左侧边栏",
        icon: PanelLeft,
        onSelect: () => {
          close();
          toggleSidebar();
        },
      },
      {
        id: "toggle-theme",
        group: "快捷操作",
        label: theme === "dark" ? "切换到亮色主题" : "切换到暗色主题",
        icon: theme === "dark" ? Sun : Moon,
        onSelect: () => {
          close();
          toggleTheme();
        },
      },
      {
        id: "open-settings",
        group: "快捷操作",
        label: "打开 Provider 与模型设置",
        icon: Settings,
        onSelect: () => {
          close();
          setSettingsOpen(true);
        },
      },
    ];

    // 权限模式快速切换（3 主档：规划 / 智能自动 / 严格审批）
    if (activeSessionId) {
      for (const opt of PERMISSION_MODE_OPTIONS) {
        const targetMode: PermissionMode = opt.key;
        list.push({
          id: `mode-${opt.key}`,
          group: "权限模式",
          label: `切换权限模式：${opt.label}${permissionMode === opt.key ? "（当前）" : ""}`,
          subtitle: opt.hint,
          icon: ShieldCheck,
          onSelect: () => {
            close();
            if (targetMode === permissionMode) return;
            void setModeApi(activeSessionId, targetMode)
              .then(() => {
                setPermissionMode(targetMode);
                notifyToast(`权限模式已切换为「${opt.label}」`, "success");
              })
              .catch((e: unknown) => {
                notifyToast(
                  `切换权限模式失败：${e instanceof Error ? e.message : String(e)}`,
                  "error",
                );
              });
          },
        });
      }
    }

    // 会话内快捷切换任意模型（直接输入模型 ID 回车即切，不硬编码过时列表）
    if (activeSessionId) {
      const trimmedQ = query.trim();
      if (trimmedQ.length >= 2 && !trimmedQ.includes(" ")) {
        list.push({
          id: `model-custom-${trimmedQ}`,
          group: "切换会话模型",
          label: `切换模型：${trimmedQ}`,
          subtitle: currentModel
            ? `当前：${currentModel} · 会话内热切换（窗口缩小自动预压缩）`
            : "会话内热切换至你输入的模型 ID（窗口缩小自动预压缩）",
          icon: Cpu,
          disabled: turnBusy || currentModel === trimmedQ,
          onSelect: () => {
            close();
            if (currentModel === trimmedQ) return;
            void setModelApi(activeSessionId, trimmedQ)
              .then(() => notifyToast(`当前会话已切换模型为「${trimmedQ}」`, "success"))
              .catch((e: unknown) =>
                notifyToast(
                  `切换模型失败：${e instanceof Error ? e.message : String(e)}`,
                  "error",
                ),
              );
          },
        });
      } else if (currentModel) {
        list.push({
          id: "model-current-hint",
          group: "切换会话模型",
          label: `当前模型：${currentModel}`,
          subtitle: "直接输入任意 OpenAI 兼容模型 ID 即可热切换",
          icon: Cpu,
          disabled: true,
          onSelect: () => {},
        });
      }
    }

    // 历史会话快速跳转（前 15 条）
    for (const s of (sessions ?? []).slice(0, 15)) {
      const display =
        s.summary?.trim() ||
        (s.tasks[0]?.content ? truncate(s.tasks[0].content.trim(), 36) : `会话 ${s.id.slice(-8)}`);
      list.push({
        id: `session-${s.id}`,
        group: "切换会话",
        label: display,
        subtitle: s.id === activeSessionId ? "当前会话" : s.id.slice(-8),
        icon: MessageSquare,
        onSelect: () => {
          close();
          setActiveSession(s.id);
        },
      });
    }

    return list;
  }, [
    activeSessionId,
    currentModel,
    onCompact,
    onRedoRewind,
    onRewind,
    onUndo,
    permissionMode,
    query,
    sessions,
    setActiveSession,
    setCommandPaletteOpen,
    setDiffOpen,
    setModeApi,
    setModelApi,
    setNewSessionOpen,
    setPermissionMode,
    setSettingsOpen,
    theme,
    toggleSidebar,
    toggleTheme,
    traceOpen,
    traceSetOpen,
    turnBusy,
  ]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return items.filter((item) => {
      if (item.disabled) return false;
      if (!q) return true;
      return (
        item.label.toLowerCase().includes(q) ||
        (item.subtitle?.toLowerCase().includes(q) ?? false) ||
        item.group.toLowerCase().includes(q)
      );
    });
  }, [items, query]);

  const clampedIdx = filtered.length > 0 ? Math.min(selectedIdx, filtered.length - 1) : 0;

  return (
    <AnimatePresence>
      {commandPaletteOpen && (
        <motion.div
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          className="fixed inset-0 z-50 flex items-start justify-center bg-black/55 pt-[14vh] backdrop-blur-sm"
          onClick={(e) => e.target === e.currentTarget && setCommandPaletteOpen(false)}
        >
          <motion.div
            initial={{ opacity: 0, scale: 0.96, y: -8 }}
            animate={{ opacity: 1, scale: 1, y: 0 }}
            exit={{ opacity: 0, scale: 0.96, y: -8 }}
            transition={{ duration: 0.14 }}
            className="glass flex w-full max-w-xl flex-col overflow-hidden rounded-2xl border border-[var(--color-border)] shadow-2xl"
          >
            <div className="flex items-center gap-2.5 border-b border-[var(--color-border)] px-4 py-3">
              <Search className="h-4 w-4 text-[var(--color-text-muted)]" />
              <input
                ref={inputRef}
                value={query}
                onChange={(e) => {
                  setQuery(e.target.value);
                  setSelectedIdx(0);
                }}
                onKeyDown={(e) => {
                  if (e.key === "ArrowDown") {
                    e.preventDefault();
                    setSelectedIdx((i) => Math.min(i + 1, Math.max(0, filtered.length - 1)));
                  } else if (e.key === "ArrowUp") {
                    e.preventDefault();
                    setSelectedIdx((i) => Math.max(0, i - 1));
                  } else if (e.key === "Enter" && filtered[clampedIdx]) {
                    e.preventDefault();
                    filtered[clampedIdx].onSelect();
                  }
                }}
                placeholder="输入命令、权限模式或会话关键词…"
                className="flex-1 bg-transparent text-sm text-[var(--color-text)] placeholder-[var(--color-text-muted)] outline-none"
              />
              <kbd className="rounded border border-[var(--color-border)] bg-[var(--color-surface-2)] px-1.5 py-0.5 font-mono text-[10px] text-[var(--color-text-muted)]">
                ESC
              </kbd>
            </div>

            <div className="max-h-[52vh] overflow-y-auto p-2">
              {filtered.length === 0 ? (
                <div className="py-8 text-center text-xs text-[var(--color-text-muted)]">
                  未匹配到相关命令或会话
                </div>
              ) : (
                filtered.map((item, idx) => {
                  const Icon = item.icon;
                  const active = idx === clampedIdx;
                  return (
                    <button
                      key={item.id}
                      type="button"
                      onMouseEnter={() => setSelectedIdx(idx)}
                      onClick={() => item.onSelect()}
                      className={cn(
                        "flex w-full items-center gap-3 rounded-lg px-3 py-2 text-left transition-colors",
                        active
                          ? "bg-[var(--color-accent)]/15 text-[var(--color-text)]"
                          : "text-[var(--color-text-muted)] hover:bg-[var(--color-surface-2)]",
                      )}
                    >
                      <Icon
                        className={cn(
                          "h-4 w-4 shrink-0",
                          active ? "text-[var(--color-accent-hover)]" : "text-[var(--color-text-muted)]",
                        )}
                      />
                      <div className="min-w-0 flex-1">
                        <div className="truncate text-xs font-medium text-[var(--color-text)]">
                          {item.label}
                        </div>
                        {item.subtitle && (
                          <div className="truncate text-[10px] text-[var(--color-text-muted)]">
                            {item.subtitle}
                          </div>
                        )}
                      </div>
                      <span className="shrink-0 rounded bg-[var(--color-surface-2)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)]">
                        {item.group}
                      </span>
                    </button>
                  );
                })
              )}
            </div>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}
