import { useState } from "react";
import {
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  FileCode2,
  FileDiff,
  FolderOpen,
  Globe,
  ListChecks,
  Loader2,
  Search,
  ShieldAlert,
  Terminal,
  Wrench,
  XCircle,
} from "lucide-react";
import type { JsonValue } from "../../api/generated/bindings/serde_json/JsonValue";
import type { SandboxDenyInfo as SandboxDenyInfoDto, ToolContent, ToolResult } from "../../api/generated";
import { formatToolResultSummary, sandboxDenyLabel, summarizeToolContent } from "../../lib/message";
import { parseLayeredDenial } from "../../lib/denialParser";
import { cn } from "../../lib/utils";

/** 配对后的单条工具执行记录（已落盘与运行中统一模型，消除双份渲染跳动）。 */
export interface ToolStepItem {
  callId: string;
  tool: string;
  input?: JsonValue;
  status: "running" | "ok" | "err";
  resultContent?: ToolContent;
  resultText?: string;
  isError?: boolean;
  sandboxDenied?: SandboxDenyInfoDto | null;
  result?: ToolResult;
}

interface ActionMeta {
  verb: string;
  target: string;
  icon: typeof Wrench;
}

const TASK_STATUS_LABEL: Record<string, string> = {
  pending: "待处理",
  inprogress: "进行中",
  completed: "已完成",
  cancelled: "已取消",
};

function clip(s: string, max = 72): string {
  const clean = s.replace(/\s+/g, " ").trim();
  return clean.length > max ? `${clean.slice(0, max)}…` : clean;
}

/** 将工具名 + 原始 JSON 入参翻译为人类易读的语义动作与目标。 */
export function describeToolAction(tool: string, input?: JsonValue): ActionMeta {
  const rec =
    input && typeof input === "object" && !Array.isArray(input)
      ? (input as Record<string, unknown>)
      : null;
  const str = (key: string): string => (rec && typeof rec[key] === "string" ? rec[key] : "");

  switch (tool) {
    case "fs.list":
      return { verb: "列出目录", target: clip(str("path") || "."), icon: FolderOpen };
    case "fs.read":
      return { verb: "读取文件", target: clip(str("path")), icon: FileCode2 };
    case "fs.write":
      return { verb: "写入文件", target: clip(str("path")), icon: FileDiff };
    case "fs.edit":
    case "fs.multiedit":
      return { verb: "编辑文件", target: clip(str("path")), icon: FileDiff };
    case "fs.delete":
      return { verb: "删除文件", target: clip(str("path")), icon: FileDiff };
    case "fs.glob":
      return { verb: "查找文件", target: clip(str("pattern") || str("path")), icon: Search };
    case "fs.grep":
      return { verb: "搜索代码", target: clip(str("pattern") || str("query")), icon: Search };
    case "shell.run":
      return { verb: "运行命令", target: clip(str("command"), 84), icon: Terminal };
    case "task.create":
      return { verb: "创建任务", target: clip(str("content")), icon: ListChecks };
    case "task.update": {
      const status = str("status");
      const label = TASK_STATUS_LABEL[status] ?? status;
      const summary = str("summary") || str("content");
      return {
        verb: "更新任务",
        target: clip(summary ? `${label} · ${summary}` : label || str("task_id")),
        icon: ListChecks,
      };
    }
    case "task.list":
      return { verb: "查看任务列表", target: "", icon: ListChecks };
    case "web.fetch":
      return { verb: "抓取网页", target: clip(str("url")), icon: Globe };
    case "web.search":
      return { verb: "联网搜索", target: clip(str("query")), icon: Globe };
    case "repo.map":
    case "repo.symbol": {
      const action = str("action");
      if (!action || action === "map") {
        return { verb: "生成代码地图", target: clip(str("path") || "."), icon: FolderOpen };
      }
      const verb =
        action === "definition"
          ? "跳转定义"
          : action === "references"
            ? "查找引用"
            : action === "outline"
              ? "文件大纲"
              : "检索符号";
      return {
        verb,
        target: clip(str("symbol") || str("query") || str("path")),
        icon: action === "definition" || action === "outline" ? FileCode2 : Search,
      };
    }
    case "tool.search":
      return { verb: "加载扩展工具", target: clip(str("query")), icon: Search };
    case "memory.read":
      return { verb: "读取记忆", target: clip(str("topic") || str("query")), icon: Search };
    case "memory.write":
      return { verb: "写入记忆", target: clip(str("topic") || str("content")), icon: ListChecks };
    default: {
      const fallbackTarget =
        str("path") || str("command") || str("query") || str("pattern") || str("url") || "";
      return { verb: tool, target: clip(fallbackTarget), icon: Wrench };
    }
  }
}

/** 提取高可读的右侧结果短摘要（替代直接展示一大坨原始 JSON）。 */
function describeToolResultBrief(step: ToolStepItem): string {
  if (step.status === "running") return "执行中…";
  if (step.sandboxDenied) return `沙箱拒绝 · ${sandboxDenyLabel(step.sandboxDenied.kind)}`;

  const raw =
    step.resultText ??
    summarizeToolContent(step.resultContent ?? step.result?.content);
  const trimmed = raw.trim();
  if (!trimmed) return step.status === "err" ? "执行失败" : "完成";

  if (step.isError || step.status === "err") {
    const parsed = parseLayeredDenial(trimmed);
    if (parsed) {
      return `${parsed.badge} · ${clip(parsed.summary, 42)}`;
    }
    return clip(trimmed, 64);
  }

  // 针对高频 JSON 返回做简洁人类可读摘要
  if (step.tool === "fs.list") {
    if (trimmed === "[]" || trimmed === "") return "空目录";
    try {
      const parsed = JSON.parse(trimmed) as unknown;
      if (Array.isArray(parsed)) return `${parsed.length} 项`;
    } catch {
      const lines = trimmed.split("\n").filter(Boolean);
      return `${lines.length} 项`;
    }
  }
  if (step.tool === "task.create") return "已创建";
  if (step.tool === "task.update") {
    try {
      const parsed = JSON.parse(trimmed) as { status?: string };
      if (parsed.status && TASK_STATUS_LABEL[parsed.status]) {
        return TASK_STATUS_LABEL[parsed.status];
      }
    } catch {
      // ignore
    }
    return "已更新";
  }

  const formatted = formatToolResultSummary(trimmed, false);
  // 若仍是原始 JSON 对象/数组，右侧保持简洁提示“查看输出”
  if ((formatted.startsWith("{") && formatted.endsWith("}")) || (formatted.startsWith("[") && formatted.endsWith("]"))) {
    return "完成";
  }
  return clip(formatted, 48);
}

function formatPrettyDetail(value: unknown): string {
  if (value === undefined || value === null) return "";
  if (typeof value === "string") {
    try {
      const parsed = JSON.parse(value) as unknown;
      return JSON.stringify(parsed, null, 2);
    } catch {
      return value;
    }
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

/** 单行紧凑工具执行条目，点击平滑展开入参和输出详情。 */
function ToolStepRow({ step }: { step: ToolStepItem }) {
  const defaultOpen = Boolean(step.sandboxDenied || step.status === "err");
  const [expanded, setExpanded] = useState(defaultOpen);
  const meta = describeToolAction(step.tool, step.input);
  const ActionIcon = meta.icon;
  const brief = describeToolResultBrief(step);

  const rawOutput =
    step.resultText ??
    summarizeToolContent(step.resultContent ?? step.result?.content);
  const parsedDenial =
    step.isError || step.status === "err" ? parseLayeredDenial(rawOutput) : null;
  const hasDetails =
    (step.input !== undefined && step.input !== null) ||
    Boolean(rawOutput.trim()) ||
    Boolean(step.sandboxDenied);

  return (
    <div
      className={cn(
        "rounded-lg border transition-colors",
        step.sandboxDenied || step.status === "err"
          ? "border-[var(--color-risk-high)]/35 bg-[var(--color-risk-high)]/5"
          : "border-transparent hover:border-[var(--color-border)] hover:bg-[var(--color-surface-2)]/70",
        expanded && !step.sandboxDenied && step.status !== "err" && "border-[var(--color-border)] bg-[var(--color-surface)]",
      )}
    >
      <button
        type="button"
        disabled={!hasDetails}
        onClick={() => hasDetails && setExpanded((v) => !v)}
        className="flex w-full items-center gap-2 px-2.5 py-1.5 text-left text-xs disabled:cursor-default"
      >
        {step.status === "running" ? (
          <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-[var(--color-accent)]" />
        ) : step.sandboxDenied ? (
          <ShieldAlert className="h-3.5 w-3.5 shrink-0 text-[var(--color-risk-high)]" />
        ) : step.status === "err" ? (
          <XCircle className="h-3.5 w-3.5 shrink-0 text-[var(--color-risk-high)]" />
        ) : (
          <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-[var(--color-risk-low)]" />
        )}

        <ActionIcon className="h-3.5 w-3.5 shrink-0 text-[var(--color-text-muted)]" />
        <span className="shrink-0 font-medium text-[var(--color-text)]">{meta.verb}</span>
        {meta.target && (
          <span
            className="min-w-0 flex-1 truncate font-mono text-[11px] text-[var(--color-text-muted)]"
            title={meta.target}
          >
            {meta.target}
          </span>
        )}
        {!meta.target && <span className="flex-1" />}

        <span
          className={cn(
            "shrink-0 text-[11px]",
            step.status === "err" || step.sandboxDenied
              ? "font-medium text-[var(--color-risk-high)]"
              : step.status === "running"
                ? "text-[var(--color-accent)]"
                : "text-[var(--color-text-muted)]",
          )}
        >
          {brief}
        </span>

        {hasDetails && (
          <ChevronRight
            className={cn(
              "h-3 w-3 shrink-0 text-[var(--color-text-muted)]/70 transition-transform",
              expanded && "rotate-90",
            )}
          />
        )}
      </button>

      {expanded && hasDetails && (
        <div className="space-y-2 border-t border-[var(--color-border)]/70 px-3 py-2 text-[11px]">
          {step.sandboxDenied && (
            <div className="rounded-md bg-[var(--color-risk-high)]/10 px-2.5 py-1.5 text-[var(--color-risk-high)]">
              <span className="font-medium">沙箱拒绝 · {sandboxDenyLabel(step.sandboxDenied.kind)}：</span>
              <span className="break-all font-mono">{step.sandboxDenied.detail}</span>
            </div>
          )}
          {step.input !== undefined && step.input !== null && (
            <div>
              <div className="mb-1 text-[10px] font-medium uppercase tracking-wide text-[var(--color-text-muted)]">
                入参（{step.tool}）
              </div>
              <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-all rounded-md bg-[var(--color-surface-2)] p-2 font-mono text-[11px] leading-relaxed text-[var(--color-text)]">
                {formatPrettyDetail(step.input)}
              </pre>
            </div>
          )}
          {rawOutput.trim() &&
            (parsedDenial ? (
              <div className="space-y-1.5 rounded-md border border-[var(--color-risk-high)]/30 bg-[var(--color-risk-high)]/8 p-2.5 text-[var(--color-text)]">
                <div className="flex items-center gap-2">
                  <span className="rounded bg-[var(--color-risk-high)]/15 px-1.5 py-0.5 text-[10px] font-semibold text-[var(--color-risk-high)]">
                    {parsedDenial.badge}
                  </span>
                  <span className="font-medium text-[var(--color-risk-high)]">
                    {parsedDenial.title}
                  </span>
                </div>
                <p className="text-xs leading-relaxed text-[var(--color-text)]">
                  {parsedDenial.summary}
                </p>
                <p className="text-[11px] leading-relaxed text-[var(--color-text-muted)]">
                  建议：{parsedDenial.suggestion}
                </p>
                <details className="pt-1">
                  <summary className="cursor-pointer text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]">
                    查看技术详情
                  </summary>
                  <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-all rounded bg-[var(--color-surface-2)] p-2 font-mono text-[10px] text-[var(--color-text-muted)]">
                    {parsedDenial.rawDetail}
                  </pre>
                </details>
              </div>
            ) : (
              <div>
                <div className="mb-1 text-[10px] font-medium uppercase tracking-wide text-[var(--color-text-muted)]">
                  输出
                </div>
                <pre
                  className={cn(
                    "max-h-56 overflow-auto whitespace-pre-wrap break-all rounded-md p-2 font-mono text-[11px] leading-relaxed",
                    step.status === "err"
                      ? "bg-[var(--color-risk-high)]/10 text-[var(--color-risk-high)]"
                      : "bg-[var(--color-surface-2)] text-[var(--color-text)]",
                  )}
                >
                  {formatPrettyDetail(rawOutput)}
                </pre>
              </div>
            ))}
        </div>
      )}
    </div>
  );
}

/**
 * 连续工具执行步骤组（对标 Claude Code / Cursor Agent 步骤折叠条）。
 *
 * - 将多步工具调用 + 工具结果聚合为紧凑的工程卡片；
 * - 执行中默认展开显示最新进度；完成后若步骤较多可一键折叠收起，减少阅读干扰。
 */
export function ToolActivityGroup({ steps }: { steps: ToolStepItem[] }) {
  const hasRunning = steps.some((s) => s.status === "running");
  const hasError = steps.some((s) => s.status === "err" || s.sandboxDenied);
  // 步骤超过 4 条且全部正常完成时默认折叠，保持对话流清爽；否则默认展开
  const [groupOpen, setGroupOpen] = useState(hasRunning || hasError || steps.length <= 4);

  const okCount = steps.filter((s) => s.status === "ok").length;
  const errCount = steps.filter((s) => s.status === "err" || s.sandboxDenied).length;
  const runningCount = steps.filter((s) => s.status === "running").length;

  return (
    <div className="rounded-xl border border-[var(--color-border)] bg-[var(--color-surface)]/95 shadow-[var(--shadow-soft)]">
      {steps.length > 1 && (
        <button
          type="button"
          onClick={() => setGroupOpen((v) => !v)}
          className="flex w-full items-center gap-2 border-b border-[var(--color-border)]/70 px-3 py-2 text-left text-xs transition-colors hover:bg-[var(--color-surface-2)]/50"
        >
          {groupOpen ? (
            <ChevronDown className="h-3.5 w-3.5 shrink-0 text-[var(--color-text-muted)]" />
          ) : (
            <ChevronRight className="h-3.5 w-3.5 shrink-0 text-[var(--color-text-muted)]" />
          )}
          {runningCount > 0 ? (
            <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-[var(--color-accent)]" />
          ) : errCount > 0 ? (
            <XCircle className="h-3.5 w-3.5 shrink-0 text-[var(--color-risk-high)]" />
          ) : (
            <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-[var(--color-risk-low)]" />
          )}
          <span className="font-medium text-[var(--color-text)]">
            {runningCount > 0
              ? `正在执行步骤（已完成 ${okCount}/${steps.length}）`
              : `已执行 ${steps.length} 个步骤`}
          </span>
          {errCount > 0 && (
            <span className="rounded bg-[var(--color-risk-high)]/12 px-1.5 py-0.5 text-[10px] font-medium text-[var(--color-risk-high)]">
              {errCount} 失败
            </span>
          )}
          <span className="ml-auto text-[11px] text-[var(--color-text-muted)]">
            {groupOpen ? "收起" : "展开详情"}
          </span>
        </button>
      )}
      {(groupOpen || steps.length === 1) && (
        <div className="space-y-0.5 p-1.5">
          {steps.map((step) => (
            <ToolStepRow key={step.callId} step={step} />
          ))}
        </div>
      )}
    </div>
  );
}
