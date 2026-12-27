import { useCallback, useEffect, useState } from "react";
import {
  ListTodo,
  Loader2,
  AlertCircle,
  Settings,
  ShieldAlert,
  ShieldX,
  Sparkles,
  Undo2,
  Activity,
  History,
  Minimize2,
  RefreshCw,
  Search,
  Plus,
} from "lucide-react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { GridBackground } from "./components/GridBackground";
import { Sidebar } from "./components/layout/Sidebar";
import { CommandPalette } from "./components/layout/CommandPalette";
import { Toaster } from "./components/ui/Toaster";
import { MessageList } from "./components/chat/MessageList";
import { PlanPanel } from "./components/chat/PlanPanel";
import { ChatInput } from "./components/chat/ChatInput";
import { PermissionDialog } from "./components/permission/PermissionDialog";
import { TaskPanel } from "./components/tasks/TaskPanel";
import { SetupDialog } from "./components/setup/SetupDialog";
import { FilePreview } from "./components/workspace/FilePreview";
import { TracePanel } from "./components/trace/TracePanel";
import { Button } from "./components/ui/button";
import { notifyToast } from "./stores/toast";
import {
  useCompactedThroughMessageId,
  useMessages,
  useSendMessage,
  useSSEStream,
  useTurnRunning,
} from "./hooks/useChat";
import { usePermissions } from "./hooks/usePermissions";
import { useUIStore } from "./stores/ui";
import { useDesktopStore } from "./stores/desktop";
import { useTraceStore } from "./stores/trace";
import { useSessions } from "./hooks/useSessions";
import { isTauri } from "./api/tauri";
import { loadServerToken } from "./stores/webSettings";
import {
  useCancelTurn,
  useCompactSession,
  useRedoRewindSession,
  useRewindSession,
  useSessionCost,
  useSetApiBase,
  useSetApiToken,
  useSetPermissionMode,
  useSteerSession,
  useUndoSession,
} from "./hooks/useTurnControl";
import type { Task } from "./api/generated";

const queryClient = new QueryClient({
  defaultOptions: {
    queries: { staleTime: 5_000, refetchOnWindowFocus: false },
  },
});

export default function App() {
  return (
    <QueryClientProvider client={queryClient}>
      <DesktopGate />
      <GridBackground />
    </QueryClientProvider>
  );
}

/**
 * 桌面端启动门控（M9，见 AGENTS.md §8.1、design.md §26.5）。
 *
 * 根据桌面初始化阶段决定渲染加载屏 / 配置弹窗 / 错误屏 / 主界面：
 * - `loading`：初始化中（检查配置 / 启动 sidecar）
 * - `needs-config`：缺少 provider 配置或 API key，弹 SetupDialog
 * - `error`：初始化失败，显示错误信息 + 重试按钮
 * - `ready`：sidecar 已启动，渲染主界面
 *
 * SetupDialog 在 `needs-config` / `ready` 阶段保持挂载，由其内部
 * AnimatePresence 根据 phase 控制可见性（保证退出动画播放）。
 */
function DesktopGate() {
  // 连接级副作用经 hook 封装
  const setApiBaseClient = useSetApiBase();
  const setApiTokenClient = useSetApiToken();

  const phase = useDesktopStore((s) => s.phase);
  const loadingStage = useDesktopStore((s) => s.loadingStage);
  const apiBase = useDesktopStore((s) => s.apiBase);
  const error = useDesktopStore((s) => s.error);
  const init = useDesktopStore((s) => s.init);

  // mount 时初始化桌面环境（Web 模式直接 ready，Tauri 模式检查配置并启动 sidecar）
  useEffect(() => {
    void init();
  }, [init]);

  // apiBase 变化时同步到 HTTP/SSE 客户端（sidecar 启动后注入端口）
  useEffect(() => {
    setApiBaseClient(apiBase);
  }, [apiBase, setApiBaseClient]);

  // 仅 Web 直连模式从 localStorage 恢复鉴权 token；Tauri 模式由 sidecar 启动后注入随机 token，
  // 避免残留的 localStorage token 覆盖桌面端 sidecar 令牌引发 401。
  useEffect(() => {
    if (!isTauri()) {
      setApiTokenClient(loadServerToken());
    }
  }, [setApiTokenClient]);

  if (phase === "loading") {
    return <LoadingScreen stage={loadingStage} />;
  }

  if (phase === "error") {
    return <ErrorScreen message={error ?? "未知错误"} onRetry={() => void init()} />;
  }

  // needs-config / ready：SetupDialog 常驻（内部按 phase 控制可见性）
  return (
    <>
      {phase === "ready" && <AppInner />}
      <SetupDialog />
    </>
  );
}

/** 加载屏（初始化 sidecar 期间显示细粒度阶段提示）。 */
function LoadingScreen({ stage }: { stage: string }) {
  return (
    <div className="flex h-screen w-screen flex-col items-center justify-center gap-3">
      <Loader2 className="h-8 w-8 animate-spin text-[var(--color-accent-hover)]" />
      <p className="text-sm text-[var(--color-text-muted)]">{stage}</p>
    </div>
  );
}

/** 错误屏（初始化失败时显示，提供重试按钮）。 */
function ErrorScreen({ message, onRetry }: { message: string; onRetry: () => void }) {
  return (
    <div className="flex h-screen w-screen flex-col items-center justify-center gap-4 px-6 text-center">
      <div className="flex h-12 w-12 items-center justify-center rounded-xl bg-[var(--color-risk-high)]/15">
        <AlertCircle className="h-6 w-6 text-[var(--color-risk-high)]" />
      </div>
      <div className="space-y-1">
        <h2 className="text-base font-semibold">启动失败</h2>
        <p className="max-w-md text-sm text-[var(--color-text-muted)]">{message}</p>
      </div>
      <Button variant="secondary" size="sm" onClick={onRetry}>
        重试
      </Button>
    </div>
  );
}

function AppInner() {
  const {
    activeSessionId,
    taskPanelOpen,
    toggleTaskPanel,
    setSettingsOpen,
    setCommandPaletteOpen,
    setNewSessionOpen,
    permissionMode,
    setPermissionMode,
  } = useUIStore();
  const traceOpen = useTraceStore((s) => s.open);
  const traceSetOpen = useTraceStore((s) => s.setOpen);
  const permissions = usePermissions();
  const { data: sessions } = useSessions();

  // 从 session list 提取当前会话的任务列表
  const activeSession = sessions?.find((s) => s.id === activeSessionId);
  const tasks: Task[] = activeSession?.tasks ?? [];

  // 消息 + SSE 流（含权限请求回调）
  const { data: messages, isLoading } = useMessages(activeSessionId);
  //  turn 运行状态轮询（SSE 断线/刷新后恢复 isStreaming）
  const { data: turnRunning } = useTurnRunning(activeSessionId);
  const { data: compactedThroughMessageId } = useCompactedThroughMessageId(activeSessionId);
  const {
    streamingText,
    streamingReasoning,
    reasoningByMessageId,
    isStreaming,
    isTurnActive,
    retryNotice,
    activeTools,
    elapsedSec,
    waitingPermission,
    permissionDeniedMsg,
    planActive,
    markTurnStarted,
    markTurnStopped,
  } = useSSEStream(activeSessionId, {
    onPermissionRequested: (e) => {
      if (activeSessionId) {
        permissions.requestPermission({
          sessionId: activeSessionId,
          id: e.id,
          tool: e.tool,
          summary: e.summary,
          risk: e.risk,
          options: e.options,
          preview: e.preview,
        });
      }
    },
    onPermissionResolved: () => permissions.dismiss(),
  }, turnRunning);
  const sendMessage = useSendMessage(activeSessionId);
  const cancelTurnById = useCancelTurn();
  const undoSessionById = useUndoSession();
  const compactSessionById = useCompactSession();
  const rewindSessionById = useRewindSession();
  const redoRewindSessionById = useRedoRewindSession();
  const setPermissionModeById = useSetPermissionMode();
  const steerSessionById = useSteerSession();
  const [isCancelling, setIsCancelling] = useState(false);

  const turnBusy = sendMessage.isPending || isTurnActive || isStreaming;
  const { data: sessionCost } = useSessionCost(activeSessionId, turnBusy);

  useEffect(() => {
    if (!turnBusy) {
      setIsCancelling(false);
    }
  }, [turnBusy]);

  const handleSend = useCallback(
    (text: string, attachments?: import("./api/generated").Attachment[]) => {
      if (!activeSessionId) return;
      // 发消息瞬间即刻置位全回合运行态，立即展示停止按钮，消除 202 返回后的空白期
      markTurnStarted();
      sendMessage.mutate(
        attachments && attachments.length > 0 ? { text, attachments } : text,
        {
          onError: () => {
            markTurnStopped();
          },
        },
      );
    },
    [activeSessionId, markTurnStarted, markTurnStopped, sendMessage],
  );

  const handleSteer = useCallback(
    (text: string) => {
      if (!activeSessionId) return;
      steerSessionById(activeSessionId, text)
        .then(() => {
          notifyToast("已注入轮中纠偏指令", "info", 2_000);
        })
        .catch((e: unknown) => {
          notifyToast(
            `纠偏失败：${e instanceof Error ? e.message : String(e)}`,
            "error",
          );
        });
    },
    [activeSessionId, steerSessionById],
  );

  // 停止当前 turn（带状态锁与 Toast 反馈，支持工具执行中随时即时中止）
  const handleCancel = useCallback(() => {
    if (!activeSessionId || isCancelling) return;
    setIsCancelling(true);
    void cancelTurnById(activeSessionId)
      .then(() => {
        notifyToast("已发送停止信号，正在中止当前执行…", "info", 2_500);
      })
      .catch((e: unknown) => {
        setIsCancelling(false);
        notifyToast(
          `停止失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, cancelTurnById, isCancelling]);

  // 运行中按 Esc 快捷停止（存在权限弹窗、命令面板、设置或 Diff 弹窗时不抢占 Esc）
  useEffect(() => {
    if (!turnBusy) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      const ui = useUIStore.getState();
      if (
        permissions.pending ||
        ui.commandPaletteOpen ||
        ui.settingsOpen ||
        ui.newSessionOpen ||
        ui.diffOpen
      ) {
        return;
      }
      e.preventDefault();
      handleCancel();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [turnBusy, permissions.pending, handleCancel]);

  const handleUndo = useCallback(() => {
    if (!activeSessionId) return;
    undoSessionById(activeSessionId)
      .then((r) => {
        if (r.failed_files.length > 0) {
          notifyToast(
            `已回滚 ${r.restored_files.length} 个文件；${r.failed_files.length} 个文件存在冲突未覆盖`,
            "warning",
            5_000,
          );
        } else {
          notifyToast(`已回滚 ${r.restored_files.length} 个文件改动`, "success");
        }
      })
      .catch((e: unknown) => {
        notifyToast(
          `回滚失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, undoSessionById]);

  const handleCompact = useCallback(() => {
    if (!activeSessionId) return;
    compactSessionById(activeSessionId)
      .then((r) => {
        const saved = Math.max(0, r.tokens_before - r.tokens_after);
        notifyToast(
          `上下文已压缩：${r.tokens_before} → ${r.tokens_after} tokens（节省 ${saved}）`,
          "success",
        );
      })
      .catch((e: unknown) => {
        notifyToast(
          `压缩失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, compactSessionById]);

  const handleRewind = useCallback(() => {
    if (!activeSessionId) return;
    rewindSessionById(activeSessionId, 1, "both")
      .then((r) => {
        notifyToast(`已回溯至检查点 ${r.checkpoint_id.slice(-8)}`, "success");
      })
      .catch((e: unknown) => {
        notifyToast(
          `回溯失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, rewindSessionById]);

  const handleRedoRewind = useCallback(() => {
    if (!activeSessionId) return;
    redoRewindSessionById(activeSessionId)
      .then((r) => {
        notifyToast(`已恢复至检查点 ${r.checkpoint_id.slice(-8)}`, "success");
      })
      .catch((e: unknown) => {
        notifyToast(
          `取消回溯失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, redoRewindSessionById]);

  const handleSwitchToAuto = useCallback(() => {
    if (!activeSessionId) return;
    void setPermissionModeById(activeSessionId, "auto")
      .then(() => {
        setPermissionMode("auto");
        permissions.resolve("allow");
        notifyToast("已切换至智能自动模式（工作区内编辑与安全测试自动放行，保留 L0 与沙箱防护）", "success");
      })
      .catch((e: unknown) => {
        notifyToast(
          `切换模式失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, permissions, setPermissionMode, setPermissionModeById]);

  const handleTogglePlanAuto = useCallback(() => {
    if (!activeSessionId) return;
    const nextMode = permissionMode === "plan" ? "auto" : "plan";
    void setPermissionModeById(activeSessionId, nextMode)
      .then(() => {
        setPermissionMode(nextMode);
        notifyToast(
          nextMode === "auto"
            ? "已切换至「智能自动」模式（Shift+Tab 切回规划模式）"
            : "已切换至「规划（只读）」模式（Shift+Tab 切回智能自动）",
          "info",
          2_000,
        );
      })
      .catch((e: unknown) => {
        notifyToast(
          `切换模式失败：${e instanceof Error ? e.message : String(e)}`,
          "error",
        );
      });
  }, [activeSessionId, permissionMode, setPermissionMode, setPermissionModeById]);

  return (
    <div className="flex h-screen w-screen overflow-hidden bg-[var(--color-bg)]">
      <Sidebar />

      {/* Main chat area */}
      <div className="flex min-w-0 flex-1 flex-col">
        {/* Top bar：固定右侧按钮槽位，绝不因运行态切换左右横跳 */}
        <div className="flex h-12 shrink-0 items-center justify-between border-b border-[var(--color-border)] bg-[var(--color-surface)]/85 px-4 backdrop-blur-sm">
          <div className="flex min-w-0 items-center gap-2.5">
            {activeSessionId ? (
              <span className="truncate text-sm font-semibold text-[var(--color-text)]">
                {activeSession?.summary?.trim() || `会话 ${activeSessionId.slice(-8)}`}
              </span>
            ) : (
              <span className="text-sm text-[var(--color-text-muted)]">选择或创建一个会话</span>
            )}
            {turnBusy && (
              <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full border border-[var(--color-accent)]/30 bg-[var(--color-accent)]/10 px-2 py-0.5 text-[11px] font-medium text-[var(--color-accent)]">
                <Loader2 className="h-3 w-3 animate-spin" />
                <span>{isCancelling ? "正在停止" : `运行中${elapsedSec > 0 ? ` · ${elapsedSec}s` : ""}`}</span>
              </span>
            )}
            {activeSessionId && sessionCost && (
              <span
                className="hidden shrink-0 rounded-md border border-[var(--color-border)] bg-[var(--color-surface-2)] px-2 py-0.5 font-mono text-[11px] text-[var(--color-text-muted)] lg:inline-flex"
                title={`calls=${sessionCost.llm_calls} in=${sessionCost.input_tokens} out=${sessionCost.output_tokens} cache_read=${sessionCost.cache_read_tokens}`}
              >
                ${sessionCost.total_cost_usd.toFixed(4)} · Cache{" "}
                {sessionCost.cache_hit_ratio_pct.toFixed(0)}%
              </span>
            )}
          </div>
          <div className="flex shrink-0 items-center gap-1">
            <button
              type="button"
              onClick={() => setCommandPaletteOpen(true)}
              title="打开全局命令面板（Ctrl/Cmd+K）"
              className="mr-1 hidden items-center gap-1.5 rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] px-2.5 py-1 text-xs text-[var(--color-text-muted)] transition-colors hover:border-[var(--color-accent)]/50 hover:text-[var(--color-text)] md:inline-flex"
            >
              <Search className="h-3.5 w-3.5" />
              <span>命令</span>
              <kbd className="rounded bg-[var(--color-surface-2)] px-1 font-mono text-[10px]">
                ⌘K
              </kbd>
            </button>
            <Button
              variant="ghost"
              size="sm"
              onClick={handleCompact}
              disabled={!activeSessionId || turnBusy}
              title="主动压缩上下文（V2 Compaction）"
            >
              <Minimize2 className="h-3.5 w-3.5" />
              压缩
            </Button>
            <Button
              variant="ghost"
              size="sm"
              onClick={handleRewind}
              disabled={!activeSessionId || turnBusy}
              title="Shadow Git 检查点回溯代码与对话（/rewind）"
            >
              <History className="h-3.5 w-3.5" />
              回溯
            </Button>
            <Button
              variant="ghost"
              size="sm"
              onClick={handleUndo}
              disabled={!activeSessionId || turnBusy}
              title="回滚最近一步文件改动（undo）"
            >
              <Undo2 className="h-3.5 w-3.5" />
              回滚
            </Button>
            <Button
              variant="ghost"
              size="sm"
              onClick={toggleTaskPanel}
              disabled={!activeSessionId || tasks.length === 0}
            >
              <ListTodo className="h-3.5 w-3.5" />
              任务
              {tasks.length > 0 && (
                <span className="ml-0.5 rounded bg-[var(--color-surface-2)] px-1 font-mono text-[11px] text-[var(--color-text)]">
                  {tasks.length}
                </span>
              )}
            </Button>
            <Button
              variant={traceOpen ? "secondary" : "ghost"}
              size="sm"
              onClick={() => traceSetOpen(!traceOpen)}
              disabled={!activeSessionId}
              title="Agent Loop 运行日志（可观测性 / 回放）"
            >
              <Activity className="h-3.5 w-3.5" />
              运行日志
            </Button>
            <Button variant="ghost" size="icon" onClick={() => setSettingsOpen(true)} title="设置">
              <Settings className="h-4 w-4" />
            </Button>
          </div>
        </div>

        {/* Messages */}
        {activeSessionId ? (
          <>
            <PlanPanel active={planActive} />
            <MessageList
              sessionId={activeSessionId}
              messages={messages}
              compactedThroughMessageId={compactedThroughMessageId}
              streamingText={streamingText}
              streamingReasoning={streamingReasoning}
              reasoningByMessageId={reasoningByMessageId}
              isStreaming={turnBusy}
              isLoading={isLoading}
              activeTools={activeTools}
              onQuickPrompt={handleSend}
            />
            {sendMessage.isError && (
              <div className="border-t border-[var(--color-risk-high)]/30 bg-[var(--color-risk-high)]/10 px-4 py-2 text-xs text-[var(--color-risk-high)]">
                发送失败：
                {sendMessage.error instanceof Error
                  ? sendMessage.error.message
                  : String(sendMessage.error)}
              </div>
            )}
            {retryNotice && (
              <div className="flex items-center gap-2 border-t border-[var(--color-risk-medium)]/35 bg-[var(--color-risk-medium)]/10 px-4 py-2 text-xs text-[var(--color-risk-medium)]">
                <RefreshCw className="h-3.5 w-3.5 shrink-0 animate-spin" />
                <span className="min-w-0 flex-1 truncate">
                  {retryNotice.remainingSec > 0
                    ? `模型接口触发限流或瞬时故障，将在 ${retryNotice.remainingSec}s 后进行第 ${retryNotice.attempt}/${retryNotice.maxRetries} 次自动重试`
                    : `正在发起第 ${retryNotice.attempt}/${retryNotice.maxRetries} 次自动重试…`}
                  {retryNotice.reason ? `（${retryNotice.reason}）` : ""}
                </span>
              </div>
            )}
            {waitingPermission && (
              <div className="flex items-center gap-2 border-t border-[var(--color-risk-medium)]/35 bg-[var(--color-risk-medium)]/10 px-4 py-2 text-xs text-[var(--color-risk-medium)]">
                <ShieldAlert className="h-4 w-4 shrink-0" />
                <span>
                  等待权限确认：
                  <code className="rounded bg-[var(--color-surface)] px-1.5 py-0.5 font-mono text-[11px]">
                    {waitingPermission.tool}
                  </code>
                  <span className="ml-1">请在弹窗中按 Y 允许或 N/Esc 拒绝</span>
                </span>
              </div>
            )}
            {permissionDeniedMsg && !waitingPermission && (
              <div className="flex items-center gap-2 border-t border-[var(--color-risk-high)]/30 bg-[var(--color-risk-high)]/10 px-4 py-2 text-xs text-[var(--color-risk-high)]">
                <ShieldX className="h-4 w-4 shrink-0" />
                <span>{permissionDeniedMsg}</span>
              </div>
            )}
            <ChatInput
              onSend={handleSend}
              onSteer={handleSteer}
              onToggleMode={handleTogglePlanAuto}
              onCancel={handleCancel}
              isStreaming={turnBusy}
              isCancelling={isCancelling}
              sendDisabled={turnBusy}
            />
          </>
        ) : (
          <EmptyState
            onNewSession={() => setNewSessionOpen(true)}
            onOpenPalette={() => setCommandPaletteOpen(true)}
          />
        )}

        {/* 工作区文件预览（底部滑出面板） */}
        <FilePreview sessionId={activeSessionId} />
      </div>

      {/* Task panel (right side, collapsible) */}
      <TaskPanel tasks={tasks} open={taskPanelOpen} onClose={toggleTaskPanel} />

      {/* Permission dialog (overlay) */}
      <PermissionDialog
        pending={permissions.pending}
        onResolve={permissions.resolve}
        currentMode={permissionMode}
        onSwitchToAuto={handleSwitchToAuto}
      />

      {/* 可观测性：Agent Loop 运行流程时间线面板 */}
      <TracePanel />

      {/* 全局命令面板（Cmd/Ctrl+K）与非阻塞 Toast 通知栈 */}
      <CommandPalette
        turnBusy={turnBusy}
        onCompact={handleCompact}
        onRewind={handleRewind}
        onRedoRewind={handleRedoRewind}
        onUndo={handleUndo}
      />
      <Toaster />
    </div>
  );
}

function EmptyState({
  onNewSession,
  onOpenPalette,
}: {
  onNewSession: () => void;
  onOpenPalette: () => void;
}) {
  return (
    <div className="flex flex-1 flex-col items-center justify-center gap-5 px-6">
      <div className="flex h-14 w-14 items-center justify-center rounded-2xl bg-[var(--color-accent)] text-white shadow-md">
        <Sparkles className="h-7 w-7" />
      </div>
      <div className="space-y-1.5 text-center">
        <h1 className="text-2xl font-bold tracking-tight text-[var(--color-text)]">minicoding</h1>
        <p className="text-sm text-[var(--color-text-muted)]">
          安全优先的 Rust AI Coding Agent · 终端 / Web / 桌面
        </p>
      </div>
      <div className="flex items-center gap-2.5">
        <Button onClick={onNewSession} size="sm">
          <Plus className="h-4 w-4" />
          新建会话
        </Button>
        <Button variant="secondary" size="sm" onClick={onOpenPalette}>
          <Search className="h-3.5 w-3.5" />
          命令面板（Ctrl/⌘ K）
        </Button>
      </div>
    </div>
  );
}
