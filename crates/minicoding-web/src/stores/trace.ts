/**
 * 可观测性 trace 存储（前端全流程可观测）。
 *
 * 记录每个 SSE 事件的摘要（类型、时间、载荷摘要），供 TracePanel 展示
 * agent loop 的完整运行流程（step 边界、工具调用、思考过程、权限请求等）。
 * Token 事件高频节流；缓存 `call_id -> tool_name` 使完成事件展示真实工具名而非 `text`/`json`。
 */
import { create } from "zustand";
import type { EventDto } from "../api/client";

/** 单条事件日志。 */
export interface TraceEntry {
  /** 单调递增序号（同 SSE seq）。 */
  seq: number;
  /** 事件类型（简短名）。 */
  type: string;
  /** 事件发生时间（毫秒）。 */
  ts: number;
  /** 是否为错误事件（供 TracePanel 高亮警示色）。 */
  isError?: boolean;
  /** 人类可读摘要（纯文本，图标由 TracePanel 矢量渲染，零 Emoji 噪声）。 */
  summary: string;
  /** 原始载荷（JSON 缩略，可展开查看全文）。 */
  detail: string;
}

interface TraceState {
  entries: TraceEntry[];
  open: boolean;
  push: (event: EventDto) => void;
  toggle: () => void;
  clear: () => void;
  setOpen: (v: boolean) => void;
}

const MAX_TRACE_ENTRIES = 500;
const MAX_TRACE_DETAIL_CHARS = 4_000;
const MAX_REASONING_ACCUM_CHARS = 16_000;

function clipDetail(text: string): string {
  return text.length > MAX_TRACE_DETAIL_CHARS
    ? `${text.slice(0, MAX_TRACE_DETAIL_CHARS)}\n…[truncated ${text.length - MAX_TRACE_DETAIL_CHARS} chars]`
    : text;
}

function formatMessageDetail(message: unknown): string {
  try {
    const raw = JSON.stringify(
      message,
      (key, value: unknown) => {
        if (key === "data" && typeof value === "string" && value.length > 256) {
          return `[base64 data: ${value.length} chars]`;
        }
        return value;
      },
      2,
    );
    return clipDetail(raw ?? "");
  } catch {
    return "[unserializable message]";
  }
}

function appendCapped(entries: TraceEntry[], entry: TraceEntry): TraceEntry[] {
  const next =
    entries.length >= MAX_TRACE_ENTRIES
      ? entries.slice(entries.length - MAX_TRACE_ENTRIES + 1)
      : entries.slice();
  next.push(entry);
  return next;
}

let tokenCount = 0;
let reasoningAccum = "";
let reasoningSeq = -1;
/** `call_id -> { tool, startedAt }` 缓存，使 `tool_call_finished` 显示真实工具名与耗时。 */
const toolCallsMeta = new Map<string, { tool: string; startedAt: number }>();

export const useTraceStore = create<TraceState>((set, get) => ({
  entries: [],
  open: false,
  push: (event: EventDto) => {
    const { entries } = get();
    const ts = Date.now();
    const type = event.type;
    let summary = "";
    let detail = "";
    let isError = false;

    if (type === "token") {
      tokenCount++;
      if (tokenCount === 1) {
        summary = `流式输出开始: "${event.text.slice(0, 36)}${event.text.length > 36 ? "…" : ""}"`;
        detail = event.text;
      } else {
        if (tokenCount % 100 !== 0 && !get().open) return;
        const next = [...entries];
        if (next.length > 0 && next[next.length - 1].type === "token") {
          next[next.length - 1] = {
            seq: event.seq,
            type: "token",
            ts,
            summary: `流式输出: ${tokenCount} 个片段`,
            detail: `${tokenCount} 个片段，末尾: "${event.text.slice(0, 40)}${event.text.length > 40 ? "…" : ""}"`,
          };
          set({ entries: next });
          return;
        }
        summary = `流式输出: ${tokenCount} 个片段`;
        detail = `${tokenCount} 个片段`;
      }
    } else if (type === "reasoning_delta") {
      if (reasoningAccum.length < MAX_REASONING_ACCUM_CHARS) {
        reasoningAccum += event.text.slice(0, MAX_REASONING_ACCUM_CHARS - reasoningAccum.length);
      }
      if (!get().open) return;
      const rSummary = `思考过程: ${reasoningAccum.length} 字符`;
      const rDetail = clipDetail(reasoningAccum);
      if (reasoningSeq >= 0) {
        const idx = entries.findIndex((e) => e.seq === reasoningSeq);
        if (idx >= 0) {
          const next = entries.slice();
          next[idx] = { seq: event.seq, type: "reasoning_delta", ts, summary: rSummary, detail: rDetail };
          reasoningSeq = event.seq;
          set({ entries: next });
          return;
        }
      }
      reasoningSeq = event.seq;
      set({
        entries: appendCapped(entries, {
          seq: event.seq,
          type: "reasoning_delta",
          ts,
          summary: rSummary,
          detail: rDetail,
        }),
      });
      return;
    } else if (type === "message_appended") {
      const roleMap: Record<string, string> = {
        user: "用户消息",
        assistant: "助手消息",
        tool: "工具结果",
        system: "系统消息",
      };
      summary = `落盘 ${roleMap[event.message.role] ?? event.message.role} (${event.message.id.slice(-6)})`;
      detail = formatMessageDetail(event.message);
      tokenCount = 0;
      reasoningAccum = "";
      reasoningSeq = -1;
    } else if (type === "turn_streaming_started") {
      summary = "模型开始推理";
      tokenCount = 0;
      reasoningAccum = "";
      reasoningSeq = -1;
    } else if (type === "turn_end") {
      const reason =
        typeof event.stop_reason === "string"
          ? event.stop_reason
          : JSON.stringify(event.stop_reason);
      summary = `本轮结束 (${reason})`;
      detail = reason;
    } else if (type === "tool_call_started") {
      toolCallsMeta.set(event.call_id, { tool: event.tool, startedAt: ts });
      if (toolCallsMeta.size > 200) {
        const firstKey = toolCallsMeta.keys().next().value;
        if (firstKey) toolCallsMeta.delete(firstKey);
      }
      const input =
        event.input && typeof event.input === "object"
          ? JSON.stringify(event.input, null, 2)
          : String(event.input ?? "");
      summary = `调用 ${event.tool}`;
      detail = clipDetail(`call_id: ${event.call_id}\n${input}`);
    } else if (type === "tool_call_finished") {
      const meta = toolCallsMeta.get(event.call_id);
      const toolLabel = meta?.tool ?? event.call_id.slice(-6);
      const elapsed = meta ? ` · ${Math.max(1, ts - meta.startedAt)}ms` : "";
      isError = event.result.is_error;
      summary = `${toolLabel} ${isError ? "执行失败" : "完成"}${elapsed}`;
      detail = clipDetail(JSON.stringify(event.result, null, 2));
    } else if (type === "permission_requested") {
      summary = `权限审批: ${event.tool} (${event.risk})`;
      detail = event.summary;
    } else if (type === "permission_resolved") {
      const decision =
        typeof event.decision === "string" ? event.decision : JSON.stringify(event.decision);
      summary = `权限决策: ${decision}`;
      detail = JSON.stringify(event.decision, null, 2);
    } else if (type === "step_started") {
      summary = `步骤 #${event.iter + 1} 开始 (${event.tool_call_ids.length} 个调用)`;
      detail = `tool_calls: ${event.tool_call_ids.join(", ")}`;
    } else if (type === "step_ended") {
      summary = `步骤 #${event.iter + 1} 完成`;
    } else if (type === "permission_mode_changed") {
      summary = `权限模式: ${event.from} → ${event.to}`;
    } else if (type === "task_updated") {
      summary = `任务状态: ${event.task.status}`;
      detail = clipDetail(JSON.stringify(event.task, null, 2));
    } else if (type === "config_changed") {
      summary = "配置热更新";
    } else if (type === "session_created") {
      summary = `创建会话 (${event.id.slice(-6)})`;
      detail = event.id;
    } else if (type === "llm_retrying") {
      const secs = Math.max(1, Math.ceil(event.delay_ms / 1000));
      summary = `限流重试：${secs}s 后第 ${event.attempt}/${event.max_retries} 次`;
      detail = event.reason;
    } else {
      summary = type;
      detail = clipDetail(JSON.stringify(event));
    }

    set({
      entries: appendCapped(entries, {
        seq: event.seq,
        type,
        ts,
        isError,
        summary,
        detail,
      }),
    });
  },
  toggle: () => set((s) => ({ open: !s.open })),
  clear: () => {
    tokenCount = 0;
    reasoningAccum = "";
    reasoningSeq = -1;
    toolCallsMeta.clear();
    set({ entries: [] });
  },
  setOpen: (v) => set({ open: v }),
}));
