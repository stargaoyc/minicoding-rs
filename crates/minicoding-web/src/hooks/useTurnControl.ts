import { useCallback } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  cancelTurn,
  compactSession,
  getContextBreakdown,
  getServerConfig,
  getSessionCost,
  probeModels,
  redoRewindSession,
  rewindSession,
  setApiBase,
  setApiToken,
  setPermissionMode,
  setSessionModel,
  setSessionTitle,
  steerSession,
  undoSession,
} from "../api/client";

/**
 * ：turn 控制与连接配置的 hooks 封装。
 *
 * AGENTS.md §8.3 分层令：组件不直接调 `api/`，必须经 `hooks/` 封装（缓存/
 * 重试/失效统一管理）。此前 `App.tsx` 直调 `cancelTurn`/`undoSession`/
 * `setApiBase`，`SetupDialog` 直调 `getServerConfig`——本 hook 收口全部
 * turn 生命周期入口。
 */

/** 同步 apiBase 到 HTTP/SSE 客户端（sidecar 启动后注入端口）。
 * 连接级副作用（非服务端状态），不进 TanStack Query 缓存。 */
export function useSetApiBase() {
  return useCallback((base: string) => setApiBase(base), []);
}

/** ：设置鉴权 token（Web 直连模式从 localStorage 恢复，Tauri 由 sidecar 注入）。 */
export function useSetApiToken() {
  return useCallback((token: string) => setApiToken(token), []);
}

/** 取消当前 turn。返回是否请求成功，由调用方给出非阻塞反馈。 */
export function useCancelTurn() {
  return useCallback(async (sessionId: string | null): Promise<boolean> => {
    if (!sessionId) return false;
    await cancelTurn(sessionId);
    return true;
  }, []);
}

/** 回滚最近一步文件改动；成功后失效消息与全部工作区缓存（含目录树、文件预览与 diff）。
 * 返回冲突文件列表供 UI 提示（空数组 = 全部回滚成功）。 */
export function useUndoSession() {
  const qc = useQueryClient();
  return useCallback(
    async (sessionId: string) => {
      const r = await undoSession(sessionId);
      void qc.invalidateQueries({ queryKey: ["messages", sessionId] });
      void qc.invalidateQueries({ queryKey: ["workspace"] });
      return r;
    },
    [qc],
  );
}

/** 拉取 server 端 provider 配置（Setup 流程用；一次性读取，不走缓存键）。
 * 失败抛出由调用方处理（Setup 对话框自行降级默认值）。 */
export function useServerConfig() {
  return useCallback(() => getServerConfig(), []);
}

/** 短超时探测 OpenAI 兼容网关可用模型列表（SetupDialog 一键发现用）。 */
export function useProbeModels() {
  return useCallback((apiBase?: string) => probeModels(apiBase), []);
}

/** 重命名并锁定会话标题（`POST /sessions/{id}/title`），成功后刷新侧栏会话列表。 */
export function useSetSessionTitle() {
  const qc = useQueryClient();
  return useCallback(
    async (sessionId: string, title: string) => {
      const r = await setSessionTitle(sessionId, title);
      void qc.invalidateQueries({ queryKey: ["sessions"] });
      return r;
    },
    [qc],
  );
}

/** 运行时切换会话权限模式（`POST /sessions/{id}/permission-mode`）。
 * 成功同步 UI store；失败抛错由调用方 toast 展示。
 * `confirmDanger`：升级到 `bypass_permissions` 需 C-22 二次确认。 */
export function useSetPermissionMode() {
  const qc = useQueryClient();
  return useCallback(
    async (
      sessionId: string,
      mode: import("../api/generated").PermissionMode,
      confirmDanger?: boolean,
    ) => {
      await setPermissionMode(sessionId, mode, confirmDanger);
      void qc.invalidateQueries({ queryKey: ["sessions"] });
    },
    [qc],
  );
}

/** 运行时切换当前会话模型（`POST /sessions/{id}/model`，窗口缩小时自动预压缩）。 */
export function useSetSessionModel() {
  const qc = useQueryClient();
  return useCallback(
    async (sessionId: string, model: string) => {
      const r = await setSessionModel(sessionId, model);
      qc.setQueryData<string>(["session-model", sessionId], r.model);
      // 切到更小窗口模型可能触发后端 ModelSwitch 预压缩，同步刷新消息（含压缩分割线）与上下文水位
      void qc.invalidateQueries({ queryKey: ["messages", sessionId] });
      void qc.invalidateQueries({ queryKey: ["context", sessionId] });
      void qc.invalidateQueries({ queryKey: ["sessions"] });
      return r;
    },
    [qc],
  );
}

/** 轮中纠偏（`POST /sessions/{id}/steer`）：向运行中 turn 注入补充指令。 */
export function useSteerSession() {
  return useCallback(async (sessionId: string, text: string) => {
    return steerSession(sessionId, text);
  }, []);
}

/** 主动触发正交 V2 结构化上下文压缩（`POST /sessions/{id}/compact`）。 */
export function useCompactSession() {
  const qc = useQueryClient();
  return useCallback(
    async (sessionId: string, focus?: string) => {
      const r = await compactSession(sessionId, focus);
      void qc.invalidateQueries({ queryKey: ["messages", sessionId] });
      void qc.invalidateQueries({ queryKey: ["context", sessionId] });
      void qc.invalidateQueries({ queryKey: ["cost", sessionId] });
      return r;
    },
    [qc],
  );
}

/** 经 Shadow Git 检查点回溯代码与对话（`POST /sessions/{id}/rewind`）。 */
export function useRewindSession() {
  const qc = useQueryClient();
  return useCallback(
    async (
      sessionId: string,
      steps = 1,
      mode: "code_only" | "conversation_only" | "both" = "both",
    ) => {
      const r = await rewindSession(sessionId, steps, mode);
      void qc.invalidateQueries({ queryKey: ["messages", sessionId] });
      void qc.invalidateQueries({ queryKey: ["context", sessionId] });
      void qc.invalidateQueries({ queryKey: ["workspace"] });
      return r;
    },
    [qc],
  );
}

/** 撤销最近一次 `/rewind`（`POST /sessions/{id}/redo-rewind`）。 */
export function useRedoRewindSession() {
  const qc = useQueryClient();
  return useCallback(
    async (sessionId: string) => {
      const r = await redoRewindSession(sessionId);
      void qc.invalidateQueries({ queryKey: ["messages", sessionId] });
      void qc.invalidateQueries({ queryKey: ["context", sessionId] });
      void qc.invalidateQueries({ queryKey: ["workspace"] });
      return r;
    },
    [qc],
  );
}

/** 查询会话上下文 token 占用透视（`GET /sessions/{id}/context`）。 */
export function useContextBreakdown(sessionId: string | null) {
  return useQuery({
    queryKey: ["context", sessionId],
    queryFn: () => getContextBreakdown(sessionId!),
    enabled: !!sessionId,
  });
}

/** 查询会话实时 token、Prompt Cache 命中率与美元花费（`GET /sessions/{id}/cost`）。 */
export function useSessionCost(sessionId: string | null, isStreaming: boolean) {
  return useQuery({
    queryKey: ["cost", sessionId],
    queryFn: () => getSessionCost(sessionId!),
    enabled: !!sessionId,
    refetchInterval: isStreaming ? 5_000 : false,
    refetchIntervalInBackground: false,
  });
}
