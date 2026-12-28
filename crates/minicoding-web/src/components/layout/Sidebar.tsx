import { useMemo, useState } from "react";
import {
  Plus,
  MessageSquare,
  PanelLeftClose,
  PanelLeft,
  Sun,
  Moon,
  Search,
  Sparkles,
  Trash2,
  Pencil,
  Check,
  X,
  Loader2,
  ShieldAlert,
} from "lucide-react";
import { Button } from "../ui/button";
import { Badge } from "../ui/badge";
import { ScrollArea } from "../ui/scroll-area";
import { useSessions, useCreateSession, useDeleteSession } from "../../hooks/useSessions";
import { useSetPermissionMode, useSetSessionTitle } from "../../hooks/useTurnControl";
import {
  useUIStore,
  PERMISSION_MODE_OPTIONS,
  FULL_ACCESS_MODE_OPTION,
} from "../../stores/ui";
import { notifyToast } from "../../stores/toast";
import { isTauri } from "../../api/tauri";
import { loadSavedWebSettings } from "../../stores/webSettings";
import type { CreateSessionBody } from "../../api/client";
import { cn, formatTime, truncate } from "../../lib/utils";
import type { SessionMeta, PermissionMode } from "../../api/generated";
import type { SessionModeKey } from "./NewSessionDialog";
import { WorkspacePanel } from "../workspace/WorkspacePanel";
import { NewSessionDialog } from "./NewSessionDialog";

function modeToPermissionMode(mode: SessionModeKey): PermissionMode {
  switch (mode) {
    case "default":
      return "default";
    case "auto":
      return "auto";
    case "plan":
      return "plan";
    case "full_access":
      return "bypass_permissions";
  }
}

export function Sidebar() {
  const { data: sessions, isLoading } = useSessions();
  const createSession = useCreateSession();
  const deleteSessionMut = useDeleteSession();
  const setSessionTitle = useSetSessionTitle();
  const {
    activeSessionId,
    setActiveSession,
    sidebarCollapsed,
    toggleSidebar,
    theme,
    toggleTheme,
    setPermissionMode,
    newSessionOpen,
    setNewSessionOpen,
  } = useUIStore();
  const [searchQuery, setSearchQuery] = useState("");

  const filteredSessions = useMemo(() => {
    if (!sessions) return [];
    const q = searchQuery.trim().toLowerCase();
    if (!q) return sessions;
    return sessions.filter((s) => {
      const text = [s.id, s.summary ?? "", ...s.tasks.map((t) => t.content)].join(" ").toLowerCase();
      return text.includes(q);
    });
  }, [sessions, searchQuery]);

  const handleDeleteSession = (sessionId: string) => {
    deleteSessionMut.mutate(sessionId, {
      onSuccess: () => {
        if (activeSessionId === sessionId) {
          setActiveSession(null);
        }
        notifyToast("已删除会话", "success", 2_000);
      },
      onError: (e) => {
        notifyToast(`删除会话失败：${e instanceof Error ? e.message : String(e)}`, "error");
      },
    });
  };

  const handleRenameSession = async (sessionId: string, title: string) => {
    try {
      await setSessionTitle(sessionId, title);
      notifyToast("已重命名会话", "success", 2_000);
    } catch (e) {
      notifyToast(`重命名失败：${e instanceof Error ? e.message : String(e)}`, "error");
    }
  };

  const handleNewSession = (
    workdir?: string,
    mode: SessionModeKey = "auto",
    dangerConfirmed = false,
  ) => {
    // Web 模式：仅当用户在设置面板中显式保存过覆盖项时才透传；否则留空让 server 沿用 CLI 参数 / config.toml
    // Tauri 模式：sidecar 启动时已读 config.toml，无需注入
    let body: CreateSessionBody | undefined;
    if (!isTauri()) {
      const settings = loadSavedWebSettings();
      if (settings) {
        body = {
          provider: settings.default,
          api_base: settings.api_base,
          model: settings.model,
          timeout_sec: settings.timeout_sec,
          max_retries: settings.max_retries,
          small_model: settings.small_model,
          turn_timeout_sec: settings.turn_timeout_sec,
          compress: settings.compress,
        };
      }
    }
    if (mode === "auto") {
      body = { ...body, permission_mode: "auto" };
    } else if (mode === "plan") {
      body = { ...body, plan_mode: true };
    } else if (mode === "full_access") {
      body = { ...body, preset: "full-access", confirm_danger: dangerConfirmed };
    }
    if (workdir) {
      body = { ...body, workdir };
    }
    createSession.mutate(body, {
      onSuccess: (resp) => {
        setNewSessionOpen(false);
        setActiveSession(resp.session_id);
        setPermissionMode(modeToPermissionMode(mode));
        notifyToast("已创建新会话", "success", 2_000);
      },
    });
  };

  if (sidebarCollapsed) {
    return (
      <div className="flex w-14 shrink-0 flex-col items-center gap-2 border-r border-[var(--color-border)] bg-[var(--color-surface)] py-3">
        <Button variant="ghost" size="icon" onClick={toggleSidebar} title="展开侧栏">
          <PanelLeft className="h-4 w-4" />
        </Button>
        <Button variant="ghost" size="icon" onClick={() => setNewSessionOpen(true)} title="新会话">
          <Plus className="h-4 w-4" />
        </Button>
        <Button
          variant="ghost"
          size="icon"
          onClick={toggleTheme}
          title={theme === "dark" ? "切换到亮色" : "切换到暗色"}
        >
          {theme === "dark" ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
        </Button>
      </div>
    );
  }

  return (
    <div className="flex w-72 shrink-0 flex-col border-r border-[var(--color-border)] bg-[var(--color-surface)]">
      {/* Header */}
      <div className="flex h-12 shrink-0 items-center justify-between border-b border-[var(--color-border)] px-3.5">
        <div className="flex items-center gap-2">
          <div className="flex h-6 w-6 items-center justify-center rounded-md bg-[var(--color-accent)] text-white shadow-2xs">
            <Sparkles className="h-3.5 w-3.5" />
          </div>
          <span className="text-sm font-semibold tracking-tight text-[var(--color-text)]">minicoding</span>
        </div>
        <div className="flex items-center gap-0.5">
          <Button
            variant="ghost"
            size="icon"
            onClick={toggleTheme}
            title={theme === "dark" ? "切换到亮色" : "切换到暗色"}
          >
            {theme === "dark" ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
          </Button>
          <Button variant="ghost" size="icon" onClick={toggleSidebar} title="折叠侧栏">
            <PanelLeftClose className="h-4 w-4" />
          </Button>
        </div>
      </div>

      {/* 新建会话 + 会话过滤搜索 */}
      <div className="space-y-2 p-3 pb-2">
        <Button
          className="w-full justify-start"
          variant="default"
          size="sm"
          onClick={() => setNewSessionOpen(true)}
          disabled={createSession.isPending}
        >
          <Plus className="h-4 w-4" />
          {createSession.isPending ? "创建中…" : "新建会话"}
        </Button>
        <div className="relative flex items-center">
          <Search className="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-[var(--color-text-muted)]" />
          <input
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            placeholder="搜索会话…"
            className="w-full rounded-lg border border-[var(--color-border)] bg-[var(--color-bg)] py-1.5 pr-7 pl-8 text-xs text-[var(--color-text)] placeholder-[var(--color-text-muted)] outline-none focus:border-[var(--color-accent)]"
          />
          {searchQuery && (
            <button
              type="button"
              onClick={() => setSearchQuery("")}
              className="absolute right-2 text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
              aria-label="清空搜索"
            >
              <X className="h-3 w-3" />
            </button>
          )}
        </div>
      </div>

      {/* 会话列表（移除 framer-motion layout，彻底消除 10s 轮询列表抖动） */}
      <ScrollArea className="flex-1 px-2 py-1">
        {isLoading ? (
          <div className="px-3 py-8 text-center text-xs text-[var(--color-text-muted)]">
            加载中…
          </div>
        ) : filteredSessions.length > 0 ? (
          <div className="space-y-0.5">
            {filteredSessions.map((s) => (
              <SessionItem
                key={s.id}
                session={s}
                active={s.id === activeSessionId}
                onClick={() => setActiveSession(s.id)}
                onRename={(title) => handleRenameSession(s.id, title)}
                onDelete={() => handleDeleteSession(s.id)}
              />
            ))}
          </div>
        ) : (
          <div className="px-3 py-8 text-center text-xs text-[var(--color-text-muted)]">
            {searchQuery.trim() ? "无匹配会话" : "暂无会话"}
          </div>
        )}
      </ScrollArea>

      {/* 权限模式切换（对话栏旁，运行中切换四个模式） */}
      <PermissionModeSwitcher sessionId={activeSessionId} />

      {/* 项目工作区（文件树 + 预览 + diff + 切换，见 design.md §26.9） */}
      <WorkspacePanel sessionId={activeSessionId} />

      <NewSessionDialog
        open={newSessionOpen}
        creating={createSession.isPending}
        error={createSession.error instanceof Error ? createSession.error.message : null}
        onConfirm={handleNewSession}
        onClose={() => setNewSessionOpen(false)}
      />
    </div>
  );
}

function SessionItem({
  session,
  active,
  onClick,
  onRename,
  onDelete,
}: {
  session: SessionMeta;
  active: boolean;
  onClick: () => void;
  onRename: (title: string) => Promise<void>;
  onDelete: () => void;
}) {
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [editing, setEditing] = useState(false);
  const [draftTitle, setDraftTitle] = useState("");
  const [savingTitle, setSavingTitle] = useState(false);
  const name = useMemo(() => {
    if (session.summary && session.summary.trim().length > 0) return session.summary;
    const firstTask = session.tasks[0]?.content;
    if (firstTask && firstTask.trim().length > 0) return truncate(firstTask.trim(), 30);
    return `会话 ${session.id.slice(-6)}`;
  }, [session]);

  const startEditing = () => {
    setConfirmDelete(false);
    setDraftTitle(session.summary?.trim() || name);
    setEditing(true);
  };

  const commitRename = async () => {
    const trimmed = draftTitle.trim();
    if (!trimmed || savingTitle) {
      setEditing(false);
      return;
    }
    setSavingTitle(true);
    try {
      await onRename(trimmed);
    } finally {
      setSavingTitle(false);
      setEditing(false);
    }
  };

  if (editing) {
    return (
      <div className="flex w-full items-center gap-1 rounded-lg bg-[var(--color-surface-2)] px-2.5 py-2 ring-1 ring-[var(--color-accent)]/40">
        <input
          type="text"
          value={draftTitle}
          onChange={(e) => setDraftTitle(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              void commitRename();
            } else if (e.key === "Escape") {
              setEditing(false);
            }
          }}
          disabled={savingTitle}
          maxLength={120}
          placeholder="输入会话标题"
          className="min-w-0 flex-1 rounded border border-[var(--color-border)] bg-[var(--color-surface)] px-1.5 py-0.5 text-xs text-[var(--color-text)] outline-none focus:border-[var(--color-accent)]"
        />
        <button
          type="button"
          onClick={() => void commitRename()}
          disabled={savingTitle}
          className="rounded p-1 text-[var(--color-accent)] hover:bg-[var(--color-accent)]/15"
          title="保存标题"
        >
          <Check className="h-3.5 w-3.5" />
        </button>
        <button
          type="button"
          onClick={() => setEditing(false)}
          disabled={savingTitle}
          className="rounded p-1 text-[var(--color-text-muted)] hover:bg-[var(--color-surface)]"
          title="取消"
        >
          <X className="h-3.5 w-3.5" />
        </button>
      </div>
    );
  }

  return (
    <div
      onMouseLeave={() => setConfirmDelete(false)}
      className={cn(
        "group flex w-full items-start gap-1 rounded-lg px-2.5 py-2 transition-colors",
        active
          ? "bg-[var(--color-accent)]/10 text-[var(--color-text)] ring-1 ring-[var(--color-accent)]/25"
          : "text-[var(--color-text-muted)] hover:bg-[var(--color-surface-2)] hover:text-[var(--color-text)]",
      )}
    >
      <button
        type="button"
        onClick={onClick}
        className="flex min-w-0 flex-1 flex-col gap-1 text-left"
      >
        <div className="flex items-center gap-2">
          <MessageSquare
            className={cn(
              "h-3.5 w-3.5 shrink-0",
              active ? "text-[var(--color-accent)]" : "text-[var(--color-text-muted)]",
            )}
          />
          <span className={cn("flex-1 truncate text-xs", active ? "font-medium text-[var(--color-text)]" : "text-[var(--color-text)]/90")}>
            {name}
          </span>
          <span className="shrink-0 text-[10px] text-[var(--color-text-muted)]">
            {formatTime(session.last_message_at)}
          </span>
        </div>
        {(session.tasks.length > 0 ||
          session.turn_running ||
          session.pending_permissions_count > 0) && (
          <div className="flex flex-wrap items-center gap-1.5 pl-5">
            {session.pending_permissions_count > 0 && (
              <span
                className="inline-flex items-center gap-1 rounded-full border border-[var(--color-risk-medium)]/40 bg-[var(--color-risk-medium)]/15 px-1.5 py-0.5 text-[10px] font-medium text-[var(--color-risk-medium)]"
                title="该会话正在等待你的权限审批，点击立即处理"
              >
                <ShieldAlert className="h-2.5 w-2.5 animate-pulse" />
                待审批 ({session.pending_permissions_count})
              </span>
            )}
            {session.turn_running && session.pending_permissions_count === 0 && (
              <span
                className="inline-flex items-center gap-1 rounded-full border border-[var(--color-accent)]/35 bg-[var(--color-accent)]/12 px-1.5 py-0.5 text-[10px] font-medium text-[var(--color-accent)]"
                title="该会话后台运行中"
              >
                <Loader2 className="h-2.5 w-2.5 animate-spin" />
                运行中
              </span>
            )}
            {session.tasks.length > 0 && (
              <Badge variant="default">{session.tasks.length} 任务</Badge>
            )}
          </div>
        )}
      </button>

      {confirmDelete ? (
        <div className="flex shrink-0 items-center gap-0.5 pt-0.5">
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setConfirmDelete(false);
              onDelete();
            }}
            className="rounded p-1 text-[var(--color-risk-high)] hover:bg-[var(--color-risk-high)]/15"
            title="确认删除此会话"
          >
            <Check className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setConfirmDelete(false);
            }}
            className="rounded p-1 text-[var(--color-text-muted)] hover:bg-[var(--color-surface)]"
            title="取消"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      ) : (
        <div className="flex shrink-0 items-center gap-0.5 opacity-0 transition-opacity group-hover:opacity-100">
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              startEditing();
            }}
            className="rounded p-1 text-[var(--color-text-muted)] hover:bg-[var(--color-surface)] hover:text-[var(--color-text)]"
            title="重命名会话"
            aria-label="重命名会话"
          >
            <Pencil className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={(e) => {
              e.stopPropagation();
              setConfirmDelete(true);
            }}
            className="rounded p-1 text-[var(--color-text-muted)] hover:bg-[var(--color-risk-high)]/15 hover:text-[var(--color-risk-high)]"
            title="删除会话"
            aria-label="删除会话"
          >
            <Trash2 className="h-3.5 w-3.5" />
          </button>
        </div>
      )}
    </div>
  );
}

/**
 * 权限模式切换器（对话栏旁，运行中切换四个权限模式）。
 *
 * 四模式与 NewSessionDialog 对齐：默认 / 编辑自动 / 规划 / 全自动（沙箱外）。
 * 当前模式来自 UI store（由 SSE `permission_mode_changed` 事件同步）；
 * 点击后调 `POST /sessions/{id}/permission-mode` 切换，成功同步 store，
 * 失败 toast 展示错误。
 */
function PermissionModeSwitcher({ sessionId }: { sessionId: string | null }) {
  const { permissionMode, setPermissionMode } = useUIStore();
  const setMode = useSetPermissionMode();
  const [switching, setSwitching] = useState(false);
  const [confirmingFullAccess, setConfirmingFullAccess] = useState(false);

  if (!sessionId) return null;

  const applyMode = async (mode: PermissionMode) => {
    if (mode === permissionMode || switching) return;
    setSwitching(true);
    try {
      await setMode(sessionId, mode, mode === "bypass_permissions" ? true : undefined);
      setPermissionMode(mode);
      setConfirmingFullAccess(false);
      const allOpts = [...PERMISSION_MODE_OPTIONS, FULL_ACCESS_MODE_OPTION];
      const label = allOpts.find((o) => o.key === mode)?.label ?? mode;
      notifyToast(`权限模式已切换为「${label}」`, "success", 2_000);
    } catch (e) {
      notifyToast(
        `权限模式切换失败：${e instanceof Error ? e.message : String(e)}`,
        "error",
      );
    } finally {
      setSwitching(false);
    }
  };

  const handleClick = (mode: PermissionMode) => {
    if (mode === permissionMode || switching) return;
    // 切换到 bypass_permissions 需 C-22 内联二次确认（不阻塞事件循环，零 window.confirm）
    if (mode === "bypass_permissions") {
      setConfirmingFullAccess(true);
      return;
    }
    setConfirmingFullAccess(false);
    void applyMode(mode);
  };

  const isFullAccess = permissionMode === "bypass_permissions";

  return (
    <div className="border-t border-[var(--color-border)] px-3 py-2">
      <div className="mb-1.5 flex items-center justify-between text-[10px] font-medium text-[var(--color-text-muted)]">
        <span>权限模式</span>
        <button
          type="button"
          disabled={switching}
          onClick={() => handleClick(isFullAccess ? "auto" : "bypass_permissions")}
          className={cn(
            "rounded px-1.5 py-0.5 text-[10px] transition-colors",
            isFullAccess
              ? "bg-[var(--color-risk-high)]/15 text-[var(--color-risk-high)] ring-1 ring-[var(--color-risk-high)]/40"
              : "text-[var(--color-text-muted)]/75 hover:bg-[var(--color-risk-high)]/10 hover:text-[var(--color-risk-high)]",
          )}
          title={FULL_ACCESS_MODE_OPTION.hint}
        >
          {isFullAccess ? "容器全自动 · 开" : "容器全自动"}
        </button>
      </div>
      {confirmingFullAccess && (
        <div className="mb-2 rounded-md border border-[var(--color-risk-high)]/40 bg-[var(--color-risk-high)]/8 p-2 text-[10px]">
          <div className="font-medium text-[var(--color-risk-high)]">
            容器全自动：绕过沙箱且免弹窗，仅限隔离容器内使用（C-22）
          </div>
          <div className="mt-1.5 flex items-center justify-end gap-1.5">
            <button
              type="button"
              disabled={switching}
              onClick={() => setConfirmingFullAccess(false)}
              className="rounded px-1.5 py-0.5 text-[var(--color-text-muted)] hover:bg-[var(--color-surface-2)]"
            >
              取消
            </button>
            <button
              type="button"
              disabled={switching}
              onClick={() => void applyMode("bypass_permissions")}
              className="rounded bg-[var(--color-risk-high)] px-1.5 py-0.5 font-medium text-white hover:opacity-90"
            >
              确认开启
            </button>
          </div>
        </div>
      )}
      <div className="grid grid-cols-3 gap-1">
        {PERMISSION_MODE_OPTIONS.map((opt) => {
          const active = opt.key === permissionMode;
          return (
            <button
              key={opt.key}
              type="button"
              disabled={switching}
              onClick={() => handleClick(opt.key)}
              className={cn(
                "rounded-md px-1.5 py-1 text-center text-[10px] font-medium transition-colors",
                active
                  ? "bg-[var(--color-accent)]/12 text-[var(--color-accent)] ring-1 ring-[var(--color-accent)]/30"
                  : "text-[var(--color-text-muted)] hover:bg-[var(--color-surface-2)] hover:text-[var(--color-text)]",
              )}
              title={opt.hint}
            >
              {opt.label}
            </button>
          );
        })}
      </div>
    </div>
  );
}
