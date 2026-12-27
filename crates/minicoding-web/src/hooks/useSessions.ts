import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { createSession, deleteSession, listSessions, type CreateSessionBody } from "../api/client";

/**
 * 会话列表 hook（TanStack Query 管理服务端状态，见 AGENTS.md §8.5）。
 *
 * `useSessions` 拉取列表；`useCreateSession` / `useDeleteSession` 变更后自动刷新列表缓存。
 */
export function useSessions() {
  return useQuery({
    queryKey: ["sessions"],
    queryFn: listSessions,
    // 有后台会话正在执行或等待审批时提速至 3s 感知并发状态；全部空闲回落 10s 省流
    refetchInterval: (query) => {
      const list = query.state.data?.sessions;
      const hasActive = list?.some(
        (s) => s.turn_running || (s.pending_permissions_count ?? 0) > 0,
      );
      return hasActive ? 3_000 : 10_000;
    },
    select: (data) => data.sessions,
  });
}

export function useCreateSession() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (config?: CreateSessionBody) => createSession(config),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["sessions"] }),
  });
}

export function useDeleteSession() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (sessionId: string) => deleteSession(sessionId),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["sessions"] }),
  });
}
