import { useCallback, useState } from "react";
import { motion } from "framer-motion";
import { Check, Copy, ExternalLink, X } from "lucide-react";
import { useWorkspaceFile, useWorkspaceRoot } from "../../hooks/useWorkspace";
import { useUIStore } from "../../stores/ui";
import { isTauri, openWorkspaceFile } from "../../api/tauri";
import { notifyToast } from "../../stores/toast";
import { Button } from "../ui/button";

/**
 * 文件内容预览面板（底部滑出）。
 *
 * 只读视图（≤ 64 KiB，超出截断标记，C-07），内容来自后端
 * `GET /sessions/{id}/workspace/read`（C-03 路径沙箱在后端强制）。
 * 桌面端提供"用系统编辑器打开"（Tauri `open_workspace_file` 命令，
 * 走系统默认编辑器，不经前端权限链路）。
 */
export function FilePreview({ sessionId }: { sessionId: string | null }) {
  const { previewPath, previewOpen, setPreview } = useUIStore();
  const { data: root } = useWorkspaceRoot(sessionId);
  const { data, isLoading, isError } = useWorkspaceFile(sessionId, previewPath);
  const [copied, setCopied] = useState(false);

  const handleCopy = useCallback(() => {
    if (!data?.content) return;
    void navigator.clipboard
      ?.writeText(data.content)
      .then(() => {
        setCopied(true);
        notifyToast("已复制文件内容", "success", 2_000);
        window.setTimeout(() => setCopied(false), 1_500);
      })
      .catch(() => {
        notifyToast("复制失败：当前环境不支持剪贴板写入", "warning");
      });
  }, [data?.content]);

  const handleOpenExternal = useCallback(() => {
    if (!isTauri() || !previewPath) return;
    const absPath = root?.path
      ? `${root.path.replace(/[\\/]+$/, "")}/${previewPath.replace(/^[\\/]+/, "")}`
      : previewPath;
    void openWorkspaceFile(absPath).catch((e: unknown) => {
      notifyToast(
        `打开外部编辑器失败：${e instanceof Error ? e.message : String(e)}`,
        "error",
      );
    });
  }, [previewPath, root?.path]);

  if (!sessionId || !previewOpen || !previewPath) return null;

  return (
    <motion.div
      initial={{ y: "100%" }}
      animate={{ y: 0 }}
      exit={{ y: "100%" }}
      transition={{ type: "spring", stiffness: 300, damping: 32 }}
      className="flex h-72 flex-col border-t border-[var(--color-border)] bg-[var(--color-surface)]"
    >
      {/* 头部：文件名 + 操作 */}
      <div className="flex items-center gap-2 border-b border-[var(--color-border)] px-4 py-2">
        <span className="flex-1 truncate font-mono text-xs text-[var(--color-text)]">
          {previewPath}
        </span>
        {data && (
          <span className="text-[10px] text-[var(--color-text-muted)]">
            {data.size} B{data.truncated ? " · 已截断（≤ 64 KiB）" : ""}
          </span>
        )}
        {data && (
          <Button
            variant="ghost"
            size="sm"
            className="h-6 px-2 text-[10px]"
            onClick={handleCopy}
            title="复制文件内容"
          >
            {copied ? <Check className="h-3 w-3 text-emerald-400" /> : <Copy className="h-3 w-3" />}
            {copied ? "已复制" : "复制"}
          </Button>
        )}
        {isTauri() && (
          <Button
            variant="ghost"
            size="sm"
            className="h-6 px-2 text-[10px]"
            onClick={handleOpenExternal}
          >
            <ExternalLink className="h-3 w-3" />
            系统编辑器打开
          </Button>
        )}
        <Button
          variant="ghost"
          size="icon"
          className="h-6 w-6"
          onClick={() => setPreview(null)}
          title="关闭预览"
        >
          <X className="h-3.5 w-3.5" />
        </Button>
      </div>

      {/* 内容 */}
      <div className="min-h-0 flex-1 overflow-auto p-4">
        {isLoading ? (
          <p className="text-xs text-[var(--color-text-muted)]">加载中…</p>
        ) : isError ? (
          <p className="text-xs text-[var(--color-risk-high)]">文件读取失败（可能越界或不存在）</p>
        ) : data ? (
          <pre className="whitespace-pre-wrap font-mono text-[11px] leading-relaxed text-[var(--color-text)]">
            {data.content}
          </pre>
        ) : null}
      </div>
    </motion.div>
  );
}
