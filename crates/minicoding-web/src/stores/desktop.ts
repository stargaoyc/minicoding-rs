import { create } from "zustand";
import { listen } from "@tauri-apps/api/event";
import {
  isTauri,
  startSession,
  getProviderConfig,
  getContextConfig,
  saveProviderConfig,
  getConfigRevision,
  storeApiKey,
  loadApiKey,
  saveContextConfig,
  type ProviderConfig,
} from "../api/tauri";
import { setApiBase, setApiToken } from "../api/client";
import { loadWebSettings, saveWebSettings, type WebProviderSettings } from "./webSettings";

/**
 * 桌面端启动阶段（M9，见 AGENTS.md §8.1、design.md §26.5）。
 *
 * - `loading`：初始化中（检查配置 / 启动 sidecar）
 * - `needs-config`：缺少 provider 配置或 API key，需弹 SetupDialog
 * - `ready`：sidecar 已启动，API base 已注入，可正常使用
 * - `error`：初始化失败（如 sidecar 启动失败、keyring 不可用）
 */
export type DesktopPhase = "loading" | "needs-config" | "ready" | "error";

/** SetupDialog 表单提交时的 provider 输入（API key 单独走 keyring，C-04）。 */
export interface ProviderInput {
  /** Provider 标识：`openai` / `anthropic` / `ollama`。 */
  default: string;
  /** API base URL。 */
  api_base: string;
  /** 模型名（如 `gpt-4o`）。 */
  model: string;
  /** API key（明文，仅用于写入 keyring，不落 config.toml）。 */
  apiKey: string;
  /** LLM 请求超时（秒，默认 120）。 */
  timeout_sec: number;
  /** LLM 请求最大重试（默认 3，C-13）。 */
  max_retries: number;
  /** 小 LLM 模型名（摘要/压缩降本，空串 = 不启用，见 design.md §3.8）。 */
  small_model: string;
  /** 单 turn 超时（秒，默认 600）。 */
  turn_timeout_sec: number;
  /** 上下文压缩开关（默认开启，C-18 软约束）。 */
  compress: boolean;
}

/** 桌面端状态（客户端状态，不进 TanStack Query，见 AGENTS.md §8.5）。 */
interface DesktopState {
  /** 当前启动阶段。 */
  phase: DesktopPhase;
  /** 细粒度启动进度提示（替代通用"正在初始化…"）。 */
  loadingStage: string;
  /** sidecar 启动后的 API base（`http://127.0.0.1:{port}`）；Web 模式为空串。 */
  apiBase: string;
  /** 错误信息（`phase === 'error'` 时非空）。 */
  error: string | null;
  /** 编辑模式保存成功后设置为 true，提示用户需要重启。 */
  restartRequired: boolean;
  /** 初始化桌面环境（App mount 时调用；幂等——并发调用复用首次 promise）。 */
  init: () => Promise<void>;
  /** 首次 init 的共享 promise（幂等守卫内部用）。 */
  initPromise: Promise<void> | null;
  /** 实际初始化逻辑（由 init 首次调用）。 */
  initInner: () => Promise<void>;
  /** 保存 provider 配置 + API key。首次启动后自动 init；编辑模式仅保存并提示重启。 */
  saveConfig: (input: ProviderInput) => Promise<void>;
  /** 清除 restartRequired 标志（用户确认后）。 */
  clearRestartRequired: () => void;
}

/** 默认 provider 配置（与 Rust `ProviderConfig::default` 对齐）。 */
const DEFAULT_PROVIDER: ProviderConfig = {
  default: "openai",
  name: null,
  api_base: "https://api.openai.com/v1",
  api_key: "",
  model: "gpt-4o",
  timeout_sec: 120,
  max_retries: 3,
  small: null,
};

/**
 * 判定是否需要首次配置。
 *
 * 满足以下任一条件即视为"需要配置"：
 * - `config.toml` 不存在（provider 字段为默认 `openai` + 默认 api_base）
 * - OS keyring 中无 API key
 *
 * 注意：用户主动配置过 `ollama`（无需 API key）时，`loadApiKey` 返回 `null`，
 * 此处不强制要求 key，仅当 provider 仍为默认且 key 缺失时才弹窗。
 */
function isProviderUnconfigured(provider: ProviderConfig, apiKey: string | null): boolean {
  // ollama 本地无需 API key，直接视为已配置
  if (provider.default === "ollama") return false;
  // 非 ollama provider 必须有 API key
  return apiKey === null || apiKey.length === 0;
}

export const useDesktopStore = create<DesktopState>((set, get) => ({
  phase: "loading",
  loadingStage: "正在检查本地配置…",
  apiBase: "",
  error: null,
  restartRequired: false,

  clearRestartRequired: () => set({ restartRequired: false }),

  // init 幂等守卫——React StrictMode dev 双挂载
  // 会并发调用 init()，此前两次都会走到 startSession() 拉起两个 sidecar
  // （SidecarProcess 只存最后一个句柄，前者成孤儿）。用模块级 promise 复用
  // 首次调用。
  initPromise: null as Promise<void> | null,

  init: async () => {
    const existing = get().initPromise;
    if (existing) {
      return existing;
    }
    const p = (async () => {
      try {
        await get().initInner();
      } finally {
        set({ initPromise: null });
      }
    })();
    set({ initPromise: p });
    return p;
  },

  initInner: async () => {
    // Web 模式（非 Tauri）：直接就绪，API base 走同源 / VITE_API_BASE
    if (!isTauri()) {
      setApiBase("");
      // Web 模式从 localStorage 加载设置（供创建会话时注入）
      loadWebSettings();
      set({ phase: "ready", apiBase: "", error: null });
      return;
    }

    set({ phase: "loading", loadingStage: "正在读取本地配置与凭证…", error: null });
    try {
      const provider = await getProviderConfig();
      const apiKey = await loadApiKey();

      if (isProviderUnconfigured(provider, apiKey)) {
        set({ phase: "needs-config", error: null });
        return;
      }

      set({ loadingStage: "正在启动本地安全执行引擎（sidecar）…" });
      // 配置就绪，启动 sidecar
      const session = await startSession();
      const base = `http://127.0.0.1:${session.port}`;
      setApiBase(base);
      setApiToken(session.token);
      set({ phase: "ready", apiBase: base, error: null });
      // sidecar 崩溃通知——Rust 侧 `sidecar-exited` 事件此前
      // 无前端消费，崩溃静默（半修）。监听并置 error 阶段，用户看到
      // 明确错误而非"接口静默无响应"。
      listen("sidecar-exited", () => {
        set({
          phase: "error",
          error: "后端进程意外退出（sidecar-exited）。请重启应用。",
          apiBase: "",
        });
      }).catch(() => {
        // 事件订阅失败不影响主流程（非 Tauri 环境 listen 会 reject）
      });
    } catch (e) {
      set({
        phase: "error",
        error: e instanceof Error ? e.message : String(e),
        apiBase: "",
      });
    }
  },

  saveConfig: async (input) => {
    // Web 模式：存 localStorage，无需 keyring/sidecar
    if (!isTauri()) {
      try {
        const settings: WebProviderSettings = {
          default: input.default,
          api_base: input.api_base,
          model: input.model,
          timeout_sec: input.timeout_sec,
          max_retries: input.max_retries,
          small_model: input.small_model.trim() || undefined,
          turn_timeout_sec: input.turn_timeout_sec,
          compress: input.compress,
        };
        saveWebSettings(settings);
        // Web 模式无需重启，直接关闭弹窗
      } catch (e) {
        set({
          phase: "error",
          error: e instanceof Error ? e.message : String(e),
        });
      }
      return;
    }

    const wasReady = get().phase === "ready";

    // 读取现有配置以保留未被表单编辑的高级字段（如 fallbacks / roles / max_budget_usd）
    const existingProvider = await getProviderConfig().catch(() => DEFAULT_PROVIDER);
    const existingContext = await getContextConfig().catch(() => ({
      turn_timeout_sec: input.turn_timeout_sec,
      compress: input.compress,
    }));

    // 构造完整 ProviderConfig（C-04：api_key 留空，凭证走 keyring / 0600 credentials）
    const provider: ProviderConfig = {
      ...DEFAULT_PROVIDER,
      ...existingProvider,
      default: input.default,
      api_base: input.api_base,
      model: input.model,
      api_key: "",
      timeout_sec: input.timeout_sec,
      max_retries: input.max_retries,
      small: input.small_model.trim()
        ? { model: input.small_model.trim(), api_base: null, api_key: null }
        : null,
    };
    // 保存前锁定 revision 基准（防陈旧写：并发的另一客户端已保存则 StaleWrite 拒绝）
    const revision = await getConfigRevision();
    await saveProviderConfig(provider, revision);
    // [context] 段：turn 超时 / 压缩开关（sidecar 启动时 `minicoding serve` 读取生效）
    // saveProviderConfig 已把 revision 自增，重新锁定基准后再写 context 段
    const contextRevision = await getConfigRevision();
    await saveContextConfig(
      {
        ...existingContext,
        turn_timeout_sec: input.turn_timeout_sec,
        compress: input.compress,
      },
      contextRevision,
    );

    // API key 单独走 keyring / 0600 credentials（ollama 无 key 时跳过）
    if (input.apiKey.length > 0) {
      await storeApiKey(input.apiKey);
    }

    if (wasReady) {
      // 编辑模式：sidecar 已在运行，标记 restartRequired 提示重启应用生效。
      set({ restartRequired: true });
    } else {
      // 首次启动：配置已落盘，重新初始化并拉起 sidecar
      await get().init();
    }
  },
}));
