/** Q5 拆分：SetupDialog 共享常量。 */
import { cn } from "../../lib/utils";

export const PROVIDER_OPTIONS: {
  value: string;
  label: string;
  api_base: string;
  model: string;
}[] = [
  {
    value: "openai",
    label: "OpenAI / 兼容网关（Chat Completions）",
    api_base: "https://api.openai.com/v1",
    model: "",
  },
  {
    value: "openai-responses",
    label: "OpenAI Responses API（/v1/responses）",
    api_base: "https://api.openai.com/v1",
    model: "",
  },
];

/** 本机环回 OpenAI 兼容网关免 API Key 判定（Ollama `/v1`、vLLM、LM Studio）。 */
export function isLoopbackApiBase(apiBase: string): boolean {
  const trimmed = apiBase.trim();
  const rest = trimmed.replace(/^https?:\/\//i, "");
  const authority = rest.split(/[/?#]/)[0] ?? "";
  const hostPort = authority.split("@").pop() ?? authority;
  const host = hostPort.startsWith("[")
    ? hostPort.slice(1).split("]")[0] ?? ""
    : hostPort.split(":")[0] ?? "";
  const lower = host.toLowerCase();
  return lower === "localhost" || lower === "127.0.0.1" || lower === "::1";
}

/** 模型/上下文参数默认值（与 `RuntimeConfig::default()` 对齐）。 */
export const PARAM_DEFAULTS = {
  timeout_sec: 120,
  max_retries: 3,
  turn_timeout_sec: 600,
  compress: true,
};

export const DEFAULTS = PROVIDER_OPTIONS[0];

/** 输入控件统一样式。 */
export const INPUT_CLASS = cn(
  "w-full rounded-lg border border-[var(--color-border)] bg-[var(--color-surface)] px-3 py-2",
  "text-sm text-[var(--color-text)] outline-none transition-colors",
  "focus:border-[var(--color-accent)]/50 placeholder:text-[var(--color-text-muted)]",
  "disabled:opacity-50",
);
