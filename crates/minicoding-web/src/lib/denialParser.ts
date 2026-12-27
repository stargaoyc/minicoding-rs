/**
 * 后端分层拒绝归因前缀解析器（对齐 `minicoding-core` 第 16 轮分层归因前缀）。
 *
 * 将 `[policy:L0]` / `[project_rules]` / `[policy:persist]` / `[hook:<name>]` /
 * `[sandbox:<platform>]` / `[user_denied]` 原始错误拆分为：
 * - 人话标题与归因徽章；
 * - 精简中文原因与下一步建议；
 * - 完整技术原始详情（供 UI 默认折叠收纳）。
 */

export type DenialLayer =
  | "policy_l0"
  | "project_rules"
  | "policy_persist"
  | "hook"
  | "sandbox"
  | "user_denied";

export interface ParsedDenial {
  layer: DenialLayer;
  badge: string;
  title: string;
  summary: string;
  suggestion: string;
  rawDetail: string;
}

const DENIAL_TAG_RE =
  /\[(policy:L0|project_rules|policy:persist|hook:[^\]\s]+|sandbox:[^\]\s]+|user_denied)\]\s*/i;

/**
 * 解析工具拒绝或错误文本；若命中后端分层归因前缀则返回结构化人话视图，否则返回 `null`。
 */
export function parseLayeredDenial(raw: string): ParsedDenial | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const match = DENIAL_TAG_RE.exec(trimmed);
  if (!match) return null;

  const tag = match[1];
  const lowerTag = tag.toLowerCase();
  const afterTag = trimmed.slice(match.index + match[0].length).trim();
  const summary = afterTag || trimmed;

  if (lowerTag === "policy:l0") {
    return {
      layer: "policy_l0",
      badge: "L0 安全底线",
      title: "已由安全底线规则拦截",
      summary,
      suggestion: "此操作命中不可覆盖的安全黑名单（如保护文件或高危命令）；如确需执行请人工处理。",
      rawDetail: trimmed,
    };
  }
  if (lowerTag === "project_rules") {
    return {
      layer: "project_rules",
      badge: "项目规则",
      title: "已由项目权限规则拒绝",
      summary,
      suggestion: "可检查或调整工作区 `.minicoding/permissions.toml` 中的 `deny` / `allow` 规则。",
      rawDetail: trimmed,
    };
  }
  if (lowerTag === "policy:persist") {
    return {
      layer: "policy_persist",
      badge: "持久化拒绝",
      title: "命中已记住的始终拒绝规则",
      summary,
      suggestion: "可在 `~/.minicoding/policy.toml` 移除对应的持久化 `deny` 条目后重试。",
      rawDetail: trimmed,
    };
  }
  if (lowerTag.startsWith("hook:")) {
    const hookName = tag.slice(5) || "custom";
    return {
      layer: "hook",
      badge: `Hook · ${hookName}`,
      title: `已由自定义钩子「${hookName}」拦截`,
      summary,
      suggestion: "可检查 `~/.minicoding/config.toml` 中对应 `PreToolUse` Hook 脚本规则与输出。",
      rawDetail: trimmed,
    };
  }
  if (lowerTag.startsWith("sandbox:")) {
    const platform = tag.slice(8) || "os";
    return {
      layer: "sandbox",
      badge: `沙箱 · ${platform}`,
      title: `已由系统内核沙箱（${platform}）拦截`,
      summary,
      suggestion: "该操作超出工作区写入或网络隔离边界，可收窄路径范围或按需切换安全预设。",
      rawDetail: trimmed,
    };
  }
  return {
    layer: "user_denied",
    badge: "用户拒绝",
    title: "你已拒绝本次操作",
    summary,
    suggestion: "如需调整方案，可直接在下方输入框补充说明让助手改写后重试。",
    rawDetail: trimmed,
  };
}
