import type { EventDto } from "../api/client";
import type { JsonValue } from "../api/generated/bindings/serde_json/JsonValue";
import type { ToolResult } from "../api/generated";

/** 进行中的工具调用（供 UI 渲染工具卡片，见 AGENTS.md §8.5 流式状态）。 */
export interface ActiveTool {
  callId: string;
  tool: string;
  /** ：工具输入参数（`tool_call_started` 事件携带），用于卡片显示命令/路径等。 */
  input?: JsonValue;
  status: "running" | "ok" | "err";
  result?: ToolResult;
}

/** 等待用户确认的权限请求（`permission_requested` → resolved/turn_end 之间）。 */
export interface WaitingPermission {
  id: string;
  tool: string;
  summary: string;
  risk: "low" | "medium" | "high";
  /** prompt 提供的决策选项（`GET /permissions/pending` 快照携带；
   * 实时 SSE 事件 DTO 暂无此字段，缺失时前端按全按钮渲染、core 折叠兜底）。 */
  options?: string[];
  /** 可选紧凑行级 Diff 预览（`GET /permissions/pending` 快照携带，经 C-04 脱敏）。 */
  preview?: string | null;
}

/**
 * SSE 事件流的纯状态（从 `useSSEStream` 抽出，供 record/replay
 * 快照测试——同一事件序列在任何环境下归约出相同终态）。
 */
export interface ChatStreamState {
  streamingText: string;
  streamingReasoning: string;
  /** ：已完成的思考过程存档（本轮 turn 的 reasoning 在 message_appended 时按
   * 消息 id 存入，而非堆到末尾）。此前 reasoningHistory 是平铺数组，全部显示在
   * 对话末尾，与实际发生位置不符。 */
  reasoningByMessageId: Record<string, string>;
  isStreaming: boolean;
  activeTools: ActiveTool[];
  waitingPermission: WaitingPermission | null;
  permissionDeniedMsg: string | null;
  /** Plan 模式是否激活（`permission_mode_changed` 驱动，遗留：Plan 可视化） */
  planActive: boolean;
}

export const initialChatState: ChatStreamState = {
  streamingText: "",
  streamingReasoning: "",
  reasoningByMessageId: {},
  isStreaming: false,
  activeTools: [],
  waitingPermission: null,
  permissionDeniedMsg: null,
  planActive: false,
};

/**
 * 归约产生的副作用（由 hook 层映射到 TanStack Query invalidate，纯函数不触网）。
 * - `messages`：消息快照失效（message_appended / tool_call_finished 等）
 * - `workspace`：工作区树/预览/diff 失效（文件改动后）
 * - `sessions`：会话列表失效（task 计数刷新）
 */
export type ChatEffect = "invalidate-messages" | "invalidate-workspace" | "invalidate-sessions";

/**
 * 归约单条 SSE 事件到下一状态（纯函数， record/replay 的核心）。
 *
 * 逻辑与原 `useSSEStream.handleEvent` 一致：
 * - `token`/`reasoning_delta` 增量追加；
 * - `message_appended` 清空瞬态渲染并失效消息快照；
 * - `turn_end` 无条件清空本 turn 瞬态（interrupted 残留清理），未决权限提示超时拒绝；
 * - 工具卡片 running → ok/err；完成后失效消息与工作区缓存；
 * - 权限请求弹窗联动 / resolved 后清除（deny 时留提示）。
 */
export function applyChatEvent(
  state: ChatStreamState,
  event: EventDto,
): { state: ChatStreamState; effects: ChatEffect[] } {
  const effects: ChatEffect[] = [];
  let next = state;
  const set = (patch: Partial<ChatStreamState>) => {
    next = { ...next, ...patch };
  };

  switch (event.type) {
    case "turn_streaming_started":
      set({
        streamingText: "",
        streamingReasoning: "",
        isStreaming: true,
        activeTools: [],
        waitingPermission: null,
        permissionDeniedMsg: null,
      });
      break;
    case "step_started":
      set({
        isStreaming: true,
      });
      break;
    case "token":
      set({ streamingText: next.streamingText + event.text, isStreaming: true });
      break;
    case "reasoning_delta":
      set({ streamingReasoning: next.streamingReasoning + event.text, isStreaming: true });
      break;
    case "message_appended":
      // 思考过程归档并清空当前 LLM 流式文本缓冲；
      // **绝不在此将 `isStreaming` 置为 false**：多步工具调用期间（assistant 工具请求 → step_started →
      // tool_call_started → tool 执行数十秒 → tool_call_finished → 下一轮推理）本轮 turn 仍在运行，
      // 只有 `turn_end` 才是整轮结束的权威信号，确保用户在整个执行过程中随时可点击停止/取消且按钮不闪烁。
      set({
        streamingText: "",
        streamingReasoning: "",
        reasoningByMessageId: {
          ...next.reasoningByMessageId,
          ...(next.streamingReasoning.trim() ? { [event.message.id]: next.streamingReasoning } : {}),
        },
      });
      effects.push("invalidate-messages");
      break;
    case "turn_end": {
      set({
        isStreaming: false,
        streamingText: "",
        streamingReasoning: "",
        activeTools: [],
      });
      effects.push("invalidate-messages");
      // 权限请求未获响应（后端默认 300s 超时自动 Deny，不发 resolved 事件）：
      // 在 turn 结束时提示原因，避免"静默失败"
      if (event.stop_reason !== "interrupted") {
        const w = next.waitingPermission;
        if (w) {
          set({
            permissionDeniedMsg: `权限请求未及时确认，已自动拒绝：${w.tool}（超过响应时限）`,
            waitingPermission: null,
          });
        }
      } else {
        set({ waitingPermission: null });
      }
      break;
    }
    case "tool_call_started":
      set({
        isStreaming: true,
        activeTools: [
          ...next.activeTools.filter((t) => t.callId !== event.call_id),
          {
            callId: event.call_id,
            tool: event.tool,
            input: event.input,
            status: "running",
          },
        ],
      });
      break;
    case "tool_call_finished": {
      set({
        isStreaming: true,
        activeTools: next.activeTools.map((t) =>
          t.callId === event.call_id
            ? {
                ...t,
                status: event.result.is_error ? ("err" as const) : ("ok" as const),
                result: event.result,
              }
            : t,
        ),
      });
      // 工具完成后仅刷新工作区与消息（由 useChat 合并落盘消息，避免高频整表 refetch 抖动）
      effects.push("invalidate-messages", "invalidate-workspace");
      break;
    }
    case "permission_requested":
      set({
        isStreaming: true,
        waitingPermission: {
          id: event.id,
          tool: event.tool,
          summary: event.summary,
          risk: event.risk,
          options: event.options,
        },
        permissionDeniedMsg: null,
      });
      break;
    case "permission_resolved": {
      const w = next.waitingPermission;
      if (w && w.id === event.id) {
        // Decision = "allow" | "allow_always" | { deny: string } | { deny_always: string }
        const reason =
          typeof event.decision === "object"
            ? ("deny" in event.decision
              ? event.decision.deny
              : event.decision.deny_always)
            : null;
        set({
          waitingPermission: null,
          ...(reason !== null
            ? { permissionDeniedMsg: `权限请求已被拒绝：${w.tool}（${reason}）` }
            : {}),
        });
      }
      break;
    }
    case "task_updated":
      effects.push("invalidate-sessions");
      break;
    case "permission_mode_changed": {
      // Plan 模式可视化（遗留）：跟踪 mode 切换。
      // EventDto 是 `{seq} & (…|…)` 的判别联合，switch 已把
      // event 窄化为 permission_mode_changed 变体——直接读 `to` 字段
      //（原 `as { to?: string }` 把强类型 PermissionMode 弱化成 string）
      if (event.to === "plan") {
        set({ planActive: true });
      } else {
        set({ planActive: false });
        effects.push("invalidate-messages");
      }
      break;
    }
    case "session_created":
    case "config_changed":
      effects.push("invalidate-messages");
      break;
    // sessions_listed/session_retrieved/command_error 为 NDJSON 专用
    //（NdjsonCommandKind），SSE 流永不出现——死分支已随类型拆分移除
  }
  return { state: next, effects };
}
