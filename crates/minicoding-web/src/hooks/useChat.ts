import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState, useCallback } from "react";
import { useUIStore } from "../stores/ui";
import { useTraceStore } from "../stores/trace";
import { bytesToBase64 } from "../lib/message";
import {
  getSession,
  getPendingPermissions,
  sendMessage,
  subscribeEvents,
  type EventDto,
} from "../api/client";
import type { Message } from "../api/generated";
import {
  applyChatEvent,
  initialChatState,
  type ChatEffect,
  type ChatStreamState,
  type WaitingPermission,
} from "./chatReducer";

// ActiveTool/WaitingPermission 类型与 SSE 归约逻辑在 `chatReducer.ts`
// （抽出纯函数，供 record/replay 快照测试）；此处再导出保持兼容。
export type { ActiveTool, WaitingPermission } from "./chatReducer";

/**
 * 对话 hook：消息快照 + SSE 流式增量（见 AGENTS.md §8.5）。
 *
 * - `useMessages`：TanStack Query 拉取历史消息快照（`GET /sessions/{id}`）
 * - `useSSEStream`：EventSource 订阅事件流，`Token` 增量追加到当前 streaming
 *   消息，`MessageAppended` 替换整条消息并 invalidate 快照缓存；
 *   `PermissionRequested` / `TaskUpdated` 通过回调通知调用方
 * - `useSendMessage`：发送消息（阻塞至 turn 完成），乐观更新立即显示用户消息
 */
export function useMessages(sessionId: string | null) {
  return useQuery({
    queryKey: ["messages", sessionId],
    queryFn: () => getSession(sessionId!).then((r) => r.messages),
    enabled: !!sessionId,
  });
}

/**
 * 会话 turn 运行状态（`GET /sessions/{id}` 的 `turn_running` 字段），
 * 用于 SSE 断线或页面刷新后恢复 `isStreaming` 指示。
 */
export function useTurnRunning(sessionId: string | null) {
  return useQuery({
    queryKey: ["turn-running", sessionId],
    queryFn: () => getSession(sessionId!).then((r) => r.turn_running),
    enabled: !!sessionId,
    // 轮询兜底：SSE 断线期间无事件驱动，靠轮询保持状态新鲜
    refetchInterval: (query) => (query.state.data ? 5_000 : false),
    refetchIntervalInBackground: false,
  });
}

export type SendMessagePayload =
  | string
  | { text: string; attachments?: import("../api/generated").Attachment[] };

export function useSendMessage(sessionId: string | null) {
  const qc = useQueryClient();
  //  乐观消息 id 唯一性计数器（跨会话单调，防同毫秒双发冲突）。
  const optimisticSeq = useRef(0);
  return useMutation({
    // POST /messages 返回 202 Accepted，实际流式结果由 SSE 推送。
    mutationFn: (payload: SendMessagePayload) => {
      const text = typeof payload === "string" ? payload : payload.text;
      const attachments = typeof payload === "string" ? undefined : payload.attachments;
      return sendMessage(sessionId!, text, attachments);
    },
    // 乐观更新：发送时立即在 UI 显示用户消息（含图片附件预览，不等 POST 完成）
    onMutate: async (payload: SendMessagePayload) => {
      if (!sessionId) return {};
      const text = typeof payload === "string" ? payload : payload.text;
      const attachments = typeof payload === "string" ? undefined : payload.attachments;
      // 取消进行中的 refetch，避免覆盖乐观更新
      await qc.cancelQueries({ queryKey: ["messages", sessionId] });
      const prev = qc.getQueryData<Message[]>(["messages", sessionId]);
      const contentBlocks: import("../api/generated").ContentBlock[] = [];
      if (text) {
        contentBlocks.push({ type: "text", text });
      }
      if (attachments) {
        for (const att of attachments) {
          if (att.type === "image") {
            contentBlocks.push({
              type: "image",
              mime: att.mime,
              data: typeof att.data === "string" ? att.data : bytesToBase64(att.data),
            });
          }
        }
      }
      if (contentBlocks.length === 0) {
        contentBlocks.push({ type: "text", text });
      }
      //  `optimistic-${Date.now()}` 同毫秒双发会 key 冲突（乐观占位
      // 被 message_appended 剥除时按 id 前缀过滤）——追加单调计数保证唯一。
      const optimistic: Message = {
        id: `optimistic-${Date.now()}-${optimisticSeq.current++}`,
        role: "user",
        content: contentBlocks,
        tool_calls: [],
        tool_call_id: null,
        created_at: new Date().toISOString(),
        metadata: { tokens: null, pinned: false, summarized: false, source: "user", compressed_range: null },
      };
      qc.setQueryData<Message[]>(["messages", sessionId], (old) => [...(old ?? []), optimistic]);
      return { prev };
    },
    // POST 失败时回滚
    onError: (_err, _text, context) => {
      if (sessionId && context?.prev) {
        qc.setQueryData(["messages", sessionId], context.prev);
      }
    },
    // POST 成功后 invalidate（SSE message_appended 也会 invalidate，这里兜底）
    onSuccess: () => qc.invalidateQueries({ queryKey: ["messages", sessionId] }),
  });
}

interface SSEStreamOptions {
  onPermissionRequested?: (e: {
    id: string;
    tool: string;
    summary: string;
    risk: "low" | "medium" | "high";
    /** pending 快照携带的 options，SSE 实时事件无此字段 */
    options?: string[];
    /** pending 快照携带的紧凑行级 Diff 预览 */
    preview?: string | null;
  }) => void;
  /**  ：权限已决/本 turn 结束时回调——前端弹窗须自动关闭
   * （服务端超时 Deny 或他端已裁决时，pending 弹窗不再残留）。 */
  onPermissionResolved?: () => void;
  onTaskUpdated?: () => void;
}

/**
 * SSE 流式 token 订阅。
 *
 * 返回当前正在流式生成的文本（`streamingText`）与是否在流式中（`isStreaming`）。
 * `MessageAppended` 事件 invalidate 消息快照，保证最终一致性。
 */
export function useSSEStream(
  sessionId: string | null,
  options?: SSEStreamOptions,
  /**  ：外部 turn 运行信号（`useTurnRunning` 轮询结果）。SSE 断线/
   * 刷新后据此恢复 isStreaming——服务端 turn 仍在跑而 SSE 无事件时，
   * 前端此前误判空闲导致新消息排队/UI 无运行指示。 */
  turnRunning?: boolean,
) {
  const qc = useQueryClient();
  // SSE 归约状态集中在单一对象（归约逻辑在 chatReducer.ts，可 record/replay 测试）
  const [chatState, setChatState] = useState<ChatStreamState>(initialChatState);
  const { streamingText, streamingReasoning, reasoningByMessageId, isStreaming, activeTools, waitingPermission, permissionDeniedMsg, planActive } =
    chatState;
  // 归约用最新状态引用（handleEvent 闭包稳定，不随状态重建订阅）
  const chatStateRef = useRef<ChatStreamState>(initialChatState);
  const waitingRef = useRef<WaitingPermission | null>(null);
  // turn 开始时刻（`turn_streaming_started` 或首个 `tool_call_started`），供 elapsed 计时
  const turnStartedAt = useRef<number | null>(null);
  const subRef = useRef<ReturnType<typeof subscribeEvents> | null>(null);
  const optsRef = useRef(options);
  optsRef.current = options;

  /** 处理一条权限请求（SSE 实时事件或 pending 快照恢复共用）。 */
  const handlePermissionRequested = useCallback(
    (e: {
      id: string;
      tool: string;
      summary: string;
      risk: "low" | "medium" | "high";
      options?: string[];
      preview?: string | null;
    }) => {
      const w: WaitingPermission = {
        id: e.id,
        tool: e.tool,
        summary: e.summary,
        risk: e.risk,
        options: e.options,
        preview: e.preview,
      };
      waitingRef.current = w;
      setChatState((prev) => {
        const next = { ...prev, waitingPermission: w, permissionDeniedMsg: null };
        chatStateRef.current = next;
        return next;
      });
      optsRef.current?.onPermissionRequested?.(w);
    },
    [],
  );

  /** 副作用映射：reducer 产出的失效指令 → TanStack Query invalidate。 */
  const runEffects = useCallback(
    (effects: ChatEffect[]) => {
      for (const e of effects) {
        switch (e) {
          case "invalidate-messages":
            qc.invalidateQueries({ queryKey: ["messages", sessionId] });
            break;
          case "invalidate-workspace":
            qc.invalidateQueries({ queryKey: ["workspace", "root", sessionId] });
            qc.invalidateQueries({ queryKey: ["workspace", "list", sessionId] });
            qc.invalidateQueries({ queryKey: ["workspace", "diff", sessionId] });
            qc.invalidateQueries({ queryKey: ["workspace", "file", sessionId] });
            break;
          case "invalidate-sessions":
            qc.invalidateQueries({ queryKey: ["sessions"] });
            break;
        }
      }
    },
    [qc, sessionId],
  );

  const handleEvent = useCallback(
    (event: EventDto) => {
      // 可观测性——记录事件到 trace store（Agent Loop 全流程回放）
      useTraceStore.getState().push(event);
      if (event.type === "turn_streaming_started") {
        turnStartedAt.current = Date.now();
      }
      // 权限模式切换（SSE 事件）同步到 UI store——侧栏模式切换器据此刻画高亮
      if (event.type === "permission_mode_changed") {
        useUIStore.getState().setPermissionMode(event.to);
      }
      const { state, effects } = applyChatEvent(chatStateRef.current, event);
      chatStateRef.current = state;
      setChatState(state);
      // 真实用户消息已落盘——先剥乐观占位再失效，消除短暂重复渲染窗口
      if (event.type === "message_appended") {
        qc.setQueryData<import("../api/generated").Message[]>(
          ["messages", sessionId],
          (old) => old?.filter((m) => !m.id.startsWith("optimistic-")),
        );
      }
      runEffects(effects);
      if (event.type === "permission_requested") {
        waitingRef.current = state.waitingPermission;
        optsRef.current?.onPermissionRequested?.(state.waitingPermission!);
        // 异步补拉 pending 快照，为实时弹窗补齐完整 options 与行级 Diff preview
        if (sessionId) {
          const requestedId = event.id;
          getPendingPermissions(sessionId)
            .then(({ pending }) => {
              if (waitingRef.current?.id !== requestedId) return;
              const matched = pending.find((p) => p.id === requestedId);
              if (matched) {
                handlePermissionRequested({
                  id: matched.id,
                  tool: matched.tool,
                  summary: matched.summary,
                  risk: matched.risk,
                  options: matched.options,
                  preview: matched.preview,
                });
              }
            })
            .catch(() => {});
        }
      } else if (event.type === "permission_resolved" || event.type === "turn_end") {
        waitingRef.current = state.waitingPermission;
        //  权限已决/回合结束 → 前端弹窗自动关闭（服务端超时 Deny、
        // 他端已裁决等场景，避免弹窗残留致用户点"允许"得 404）。
        optsRef.current?.onPermissionResolved?.();
      }
      if (event.type === "task_updated") {
        optsRef.current?.onTaskUpdated?.();
      }
    },
    [qc, runEffects, sessionId, handlePermissionRequested],
  );

  useEffect(() => {
    if (!sessionId) return;
    // 切换会话时清空上一条会话的可观测性日志
    useTraceStore.getState().clear();
    // 拉取未决权限快照，恢复丢失的弹窗（`PermissionRequested` 是瞬态事件，
    // SSE 断线/事件丢失时重放不可用，见 server `sse.rs`）。幂等：同 pid
    // 重复设置 waitingPermission 无副作用；已决请求会从快照消失。
    const refreshPending = () => {
      getPendingPermissions(sessionId)
        .then(({ pending }) => {
          for (const p of pending) {
            handlePermissionRequested({
              id: p.id,
              tool: p.tool,
              summary: p.summary,
              risk: p.risk,
              // 快照携带真实 options 与 Diff 预览，前端据此渲染按钮与改动对比
              options: p.options,
              preview: p.preview,
            });
          }
        })
        .catch(() => {
          // 快照拉取失败不影响后续事件流
        });
    };
    subRef.current = subscribeEvents(
      sessionId,
      handleEvent,
      () => {
        console.warn(`SSE connection error for session ${sessionId}`);
      },
      refreshPending,
      // RehydrateRequired → 重拉消息 snapshot。
      // 此前该信号被静默丢弃，broadcast 溢出/断线丢失的事件区间永久缺失。
      () => {
        qc.invalidateQueries({ queryKey: ["messages", sessionId] });
        qc.invalidateQueries({ queryKey: ["sessions"] });
        refreshPending();
      },
    );
    return () => subRef.current?.close();
  }, [sessionId, handleEvent, handlePermissionRequested]);

  // 权限弹窗兜底轮询：仅在活跃生成或存在未决权限时每 5s 拉一次快照（空闲与后台标签页不空转），
  // 若远端已裁决或超时导致 pending 清空，同步关闭前端陈旧弹窗。
  const shouldPollPending = isStreaming || waitingPermission !== null;
  useEffect(() => {
    if (!sessionId || !shouldPollPending) return;
    const pollTimer = setInterval(() => {
      if (typeof document !== "undefined" && document.hidden) return;
      getPendingPermissions(sessionId)
        .then(({ pending }) => {
          if (pending.length === 0) {
            if (waitingRef.current !== null) {
              waitingRef.current = null;
              setChatState((prev) => {
                if (prev.waitingPermission === null) return prev;
                const next = { ...prev, waitingPermission: null };
                chatStateRef.current = next;
                return next;
              });
              optsRef.current?.onPermissionResolved?.();
            }
            return;
          }
          for (const p of pending) {
            handlePermissionRequested({
              id: p.id,
              tool: p.tool,
              summary: p.summary,
              risk: p.risk,
              options: p.options,
              preview: p.preview,
            });
          }
        })
        .catch(() => {
          // 快照拉取失败静默（下次轮询重试）
        });
    }, 5_000);
    return () => clearInterval(pollTimer);
  }, [sessionId, shouldPollPending, handlePermissionRequested]);

  // turn 进行中 elapsed 秒数（1s tick；无事件期间用户可感知"还在运行"而非"卡死"）
  const [elapsedSec, setElapsedSec] = useState(0);
  useEffect(() => {
    if (!isStreaming || turnStartedAt.current === null) {
      setElapsedSec(0);
      return;
    }
    const timer = setInterval(() => {
      setElapsedSec(Math.floor((Date.now() - (turnStartedAt.current ?? Date.now())) / 1000));
    }, 1000);
    return () => clearInterval(timer);
  }, [isStreaming]);

  //  外部 turn 运行信号同步——SSE 断线/刷新后 `turn_running` 轮询
  // 为 true 而前端 isStreaming 为 false（turn_streaming_started 事件丢失），
  // 恢复"运行中"指示，避免用户误以为空闲再发消息排队。SSE 事件驱动的
  // turn_end 仍优先（reducer 置 false），此同步只做 true 方向的恢复。
  useEffect(() => {
    if (turnRunning && !chatStateRef.current.isStreaming) {
      setChatState((prev) => {
        if (prev.isStreaming) return prev;
        const next = { ...prev, isStreaming: true };
        chatStateRef.current = next;
        return next;
      });
    }
  }, [turnRunning]);

  return {
    streamingText,
    streamingReasoning,
    reasoningByMessageId,
    isStreaming,
    activeTools,
    elapsedSec,
    waitingPermission,
    permissionDeniedMsg,
    planActive,
  };
}
