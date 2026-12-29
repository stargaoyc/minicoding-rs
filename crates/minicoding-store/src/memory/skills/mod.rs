//! 技能存储实现（声明式 SKILL.md，`SkillStore` trait 实现在此）。
//!
//! 技能 = `<dir>/skills/<name>/SKILL.md`，其中 `<dir>` 为全局（`MINICODING_HOME`）
//! 与项目（workdir）两级；同名技能项目级覆盖全局。SKILL.md 含 YAML frontmatter
//! （`name`/`description`/`when_to_use`）与 Markdown 指令正文。
//!
//! 按 `(mtime, len)` 做内存缓存：stat 比对未变直接返回缓存（零 IO）；
//! 变化才重读重解析。frontmatter 解析为轻量手写解析器（`---` 定界 + `key: value`），
//! 不引入 YAML 依赖（依赖白名单见 `docs/architecture.md`）。

use camino::Utf8PathBuf;
use minicoding_core::skill::{Skill, SkillError, SkillInfo, SkillParam, SkillStore};
use std::sync::Mutex;
use time::OffsetDateTime;

/// 技能目录名。
const SKILL_DIR: &str = "skills";
/// 技能清单文件名。
const SKILL_FILE: &str = "SKILL.md";
/// 单个 `SKILL.md` 最大读取字节数（128 KiB，防恶意超大技能文件撑爆内存/上下文，C-07）。
const MAX_SKILL_FILE_BYTES: u64 = 128 * 1024;

/// 单个技能的缓存（内容 + mtime + 文件字节长度）。
#[derive(Debug)]
struct CachedSkill {
    skill: Skill,
    mtime: Option<OffsetDateTime>,
    len: u64,
}

/// 目录扫描结果缓存快照：`（扫描时刻，各根目录直接子项数，每个技能 (SkillInfo, SKILL.md 字节长度)）`。
type CachedSkillListing = (OffsetDateTime, Vec<usize>, Vec<(SkillInfo, u64)>);

/// 磁盘技能存储：扫描全局 + 项目两级 `skills/` 目录。
pub struct DiskSkillStore {
    global_dir: Utf8PathBuf,
    project_dir: Mutex<Utf8PathBuf>,
    /// 进程内缓存（技能名 → 内容），`std::sync::Mutex` 临界区不跨 await。
    cache: Mutex<std::collections::HashMap<String, CachedSkill>>,
    /// 目录扫描结果缓存（记录扫描时刻与每个技能 `(SkillInfo, SKILL.md 字节长度)`，防同秒原地修改漏失效）。
    listing: Mutex<Option<CachedSkillListing>>,
}

impl DiskSkillStore {
    /// 创建技能存储（`project_dir` 为工作目录，技能位于其 `.minicoding/skills`）。
    ///
    /// # Errors
    /// 全局目录无法确定时返回 io 错误。
    pub fn new(project_dir: &Utf8PathBuf) -> Result<Self, std::io::Error> {
        let global_dir = minicoding_core::paths::minicoding_home()?.join(SKILL_DIR);
        Ok(Self {
            global_dir,
            project_dir: Mutex::new(project_dir.join(".minicoding").join(SKILL_DIR)),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        })
    }

    /// 返回两个技能根目录（全局 + 项目）。
    fn root_dirs(&self) -> Vec<Utf8PathBuf> {
        let project_dir = self
            .project_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        vec![self.global_dir.clone(), project_dir]
    }

    /// 扫描目录收集技能名（项目级覆盖全局；拒绝符号链接目录，防止越界加载工作区外 `SKILL.md`，C-03）。
    fn scan_dirs(&self) -> Vec<SkillInfo> {
        let mut names: Vec<(String, Utf8PathBuf)> = Vec::new();
        for root in self.root_dirs() {
            if !is_non_symlink_skill_root(root.as_std_path()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(dir_meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if path
                    .join(SKILL_FILE)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
                {
                    // 项目级覆盖全局：后者插入时替换前者（同名取后出现者）
                    names.retain(|(n, _)| n != &name);
                    names.push((name, Utf8PathBuf::from_path_buf(path).unwrap_or_default()));
                }
            }
        }
        // 按技能名字典序确定性排序，避免 `SkillsContributor` 拼入系统提示词的顺序随文件系统抖动。
        names.sort_by(|a, b| a.0.cmp(&b.0));
        names
            .into_iter()
            .map(|(name, dir)| {
                let meta = peek_description_and_meta(&dir);
                SkillInfo {
                    name,
                    description: meta.description,
                    when_to_use: meta.when_to_use,
                    source: dir,
                    params: meta.params,
                    sandbox: meta.sandbox,
                    verify_command: meta.verify_command,
                }
            })
            .collect()
    }

    /// 读取单个技能（带 `(mtime, len)` 缓存；严格用 `symlink_metadata` 校验非符号链接并在失效时清理缓存）。
    fn get_skill_cached(&self, name: &str, dir: &Utf8PathBuf) -> Option<Skill> {
        let mut cache = self.cache.lock().ok()?;
        let (expected_mtime, expected_len) = {
            let cached = cache.get(name)?;
            (cached.mtime?, cached.len)
        };
        let Ok(meta) = std::fs::symlink_metadata(dir.join(SKILL_FILE).as_std_path()) else {
            cache.remove(name);
            return None;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SKILL_FILE_BYTES {
            cache.remove(name);
            return None;
        }
        let Ok(modified) = meta.modified() else {
            cache.remove(name);
            return None;
        };
        if OffsetDateTime::from(modified) == expected_mtime && meta.len() == expected_len {
            cache.get(name).map(|c| c.skill.clone())
        } else {
            cache.remove(name);
            None
        }
    }
}

#[derive(Default)]
struct SkillPeekMeta {
    description: String,
    when_to_use: Option<String>,
    params: Vec<SkillParam>,
    sandbox: Option<String>,
    verify_command: Option<String>,
}

/// 校验技能根目录及其 `.minicoding` 父目录均非符号链接（C-03 防止借目录符号链接逃逸工作区）。
fn is_non_symlink_skill_root(root: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    if let Some(parent) = root.parent()
        && parent.file_name().and_then(|n| n.to_str()) == Some(".minicoding")
        && let Ok(pmeta) = std::fs::symlink_metadata(parent)
        && pmeta.file_type().is_symlink()
    {
        return false;
    }
    true
}

/// 安全读取 `SKILL.md`（拒绝符号链接、非常规文件与超限文件，返回规范化内容与 mtime）。
fn read_skill_file_safe(
    file: &camino::Utf8Path,
) -> Result<Option<(String, Option<OffsetDateTime>)>, SkillError> {
    let meta = match std::fs::symlink_metadata(file.as_std_path()) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        tracing::warn!(path = %file, "skip symlink or non-file SKILL.md");
        return Ok(None);
    }
    if meta.len() > MAX_SKILL_FILE_BYTES {
        tracing::warn!(path = %file, bytes = meta.len(), "skip oversized SKILL.md");
        return Ok(None);
    }
    let raw = match minicoding_core::util::read_file_strict_bounded_utf8(
        file.as_std_path(),
        usize::try_from(MAX_SKILL_FILE_BYTES).unwrap_or(128 * 1024),
    ) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            tracing::warn!(path = %file, error = %e, "skip invalid or oversized SKILL.md");
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let mtime = meta.modified().ok().map(OffsetDateTime::from);
    Ok(Some((raw, mtime)))
}

/// 单遍读取并解析 `SKILL.md` frontmatter 元数据（拒绝符号链接并受 `MAX_SKILL_FILE_BYTES` 保护）。
fn peek_description_and_meta(dir: &Utf8PathBuf) -> SkillPeekMeta {
    let file = dir.join(SKILL_FILE);
    let Ok(Some((raw, _))) = read_skill_file_safe(&file) else {
        return SkillPeekMeta::default();
    };
    let raw = raw.replace("\r\n", "\n");
    let Some((front, _)) = split_frontmatter(&raw) else {
        return SkillPeekMeta::default();
    };
    let Ok(fm) = parse_frontmatter(front) else {
        return SkillPeekMeta::default();
    };
    SkillPeekMeta {
        description: fm.get("description").cloned().unwrap_or_default(),
        when_to_use: fm.get("when_to_use").cloned(),
        params: fm
            .get("params")
            .map(String::as_str)
            .map_or_else(Vec::new, parse_skill_params_spec),
        sandbox: fm.get("sandbox").cloned().filter(|s| !s.is_empty()),
        verify_command: fm.get("verify_command").cloned().filter(|s| !s.is_empty()),
    }
}

/// 读取单个技能（带缓存）：mtime 未变直接返回缓存。
fn load_skill(dir: &Utf8PathBuf) -> Result<Option<Skill>, SkillError> {
    let file = dir.join(SKILL_FILE);
    let Some((raw, mtime)) = read_skill_file_safe(&file)? else {
        return Ok(None);
    };
    let parsed = parse_skill_file(&raw)?;
    Ok(Some(Skill {
        name: parsed.name,
        description: parsed.description,
        when_to_use: parsed.when_to_use,
        instructions: parsed.instructions,
        source: dir.clone(),
        mtime,
        params: parsed.params,
        sandbox: parsed.sandbox,
        verify_command: parsed.verify_command,
    }))
}

impl SkillStore for DiskSkillStore {
    fn list_skills(&self) -> Vec<SkillInfo> {
        // 目录扫描结果缓存（避免每次 prompt 构建都 re-scan）：
        // 同时校验根目录 mtime 与已缓存每个技能的 `SKILL.md` 存在性及 mtime，
        // 避免原地编辑 `SKILL.md` frontmatter 或删除技能目录后持续返回陈旧元数据。
        if let Ok(mut listing) = self.listing.lock() {
            let roots = self.root_dirs();
            if let Some((cached_at, root_counts, cached)) = listing.as_ref() {
                let roots_unchanged = roots.len() == root_counts.len()
                    && roots
                        .iter()
                        .zip(root_counts.iter())
                        .all(|(d, &expected_count)| {
                            match std::fs::symlink_metadata(d.as_std_path()) {
                                Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
                                    let cur_count = std::fs::read_dir(d.as_std_path())
                                        .map_or(0, std::iter::Iterator::count);
                                    cur_count == expected_count
                                        && m.modified()
                                            .is_ok_and(|t| OffsetDateTime::from(t) <= *cached_at)
                                }
                                // 根目录不存在或不可用时，仅当缓存中无来自该根的条目才可视为未变更
                                _ => {
                                    expected_count == 0
                                        && !cached
                                            .iter()
                                            .any(|(info, _)| info.source.starts_with(d))
                                }
                            }
                        });
                let files_unchanged = cached.iter().all(|(info, expected_len)| {
                    let skill_md = info.source.join(SKILL_FILE);
                    std::fs::symlink_metadata(skill_md.as_std_path()).is_ok_and(|m| {
                        !m.file_type().is_symlink()
                            && m.is_file()
                            && m.len() == *expected_len
                            && m.modified()
                                .is_ok_and(|t| OffsetDateTime::from(t) <= *cached_at)
                    })
                });
                if roots_unchanged && files_unchanged {
                    return cached.iter().map(|(info, _)| info.clone()).collect();
                }
            }
            let skills = self.scan_dirs();
            let root_counts: Vec<usize> = roots
                .iter()
                .map(|d| {
                    if is_non_symlink_skill_root(d.as_std_path()) {
                        std::fs::read_dir(d.as_std_path()).map_or(0, std::iter::Iterator::count)
                    } else {
                        0
                    }
                })
                .collect();
            let stamped: Vec<(SkillInfo, u64)> = skills
                .iter()
                .map(|info| {
                    let len = std::fs::symlink_metadata(info.source.join(SKILL_FILE).as_std_path())
                        .map_or(0, |m| m.len());
                    (info.clone(), len)
                })
                .collect();
            let now = OffsetDateTime::now_utc();
            *listing = Some((now, root_counts, stamped));
            skills
        } else {
            self.scan_dirs()
        }
    }

    fn get_skill(&self, name: &str) -> Result<Option<Skill>, SkillError> {
        // 拒绝含路径分隔符或相对穿越的技能名，防止拼接 `<root>/<name>/SKILL.md` 越界。
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            return Ok(None);
        }
        // O(1) 精确查找（项目级优先覆盖全局级），拒绝任何符号链接目录或文件（C-03）。
        let dir = self
            .root_dirs()
            .into_iter()
            .rev()
            .filter(|root| is_non_symlink_skill_root(root.as_std_path()))
            .map(|root| root.join(name))
            .find(|candidate| {
                std::fs::symlink_metadata(candidate.as_std_path())
                    .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    && std::fs::symlink_metadata(candidate.join(SKILL_FILE).as_std_path())
                        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
            });
        let Some(dir) = dir else {
            return Ok(None);
        };
        // mtime 缓存检查
        if let Some(skill) = self.get_skill_cached(name, &dir) {
            return Ok(Some(skill));
        }
        let skill = load_skill(&dir)?;
        if let Some(skill) = &skill
            && let Ok(mut cache) = self.cache.lock()
        {
            let file_len = std::fs::symlink_metadata(dir.join(SKILL_FILE).as_std_path())
                .map_or(0, |m| m.len());
            cache.insert(
                name.to_string(),
                CachedSkill {
                    skill: skill.clone(),
                    mtime: skill.mtime,
                    len: file_len,
                },
            );
        }
        Ok(skill)
    }

    fn set_workdir(&self, workdir: &camino::Utf8Path) {
        *self
            .project_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            workdir.join(".minicoding").join(SKILL_DIR);
        *self
            .listing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

struct ParsedSkillFile {
    name: String,
    description: String,
    when_to_use: Option<String>,
    instructions: String,
    params: Vec<SkillParam>,
    sandbox: Option<String>,
    verify_command: Option<String>,
}

/// 解析紧凑型参数规格（如 `crate*, severity=all, note`）：
/// `*` 后缀标记必填，`=default` 指定默认值。
fn parse_skill_params_spec(raw: &str) -> Vec<SkillParam> {
    raw.split(',')
        .filter_map(|item| {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some((name, def)) = trimmed.split_once('=') {
                let name = name.trim();
                if name.is_empty() {
                    return None;
                }
                Some(SkillParam {
                    name: name.to_string(),
                    description: String::new(),
                    required: false,
                    default: Some(def.trim().to_string()),
                })
            } else if let Some(req_name) = trimmed.strip_suffix('*') {
                let name = req_name.trim();
                if name.is_empty() {
                    return None;
                }
                Some(SkillParam {
                    name: name.to_string(),
                    description: String::new(),
                    required: true,
                    default: None,
                })
            } else {
                Some(SkillParam {
                    name: trimmed.to_string(),
                    description: String::new(),
                    required: false,
                    default: None,
                })
            }
        })
        .collect()
}

/// 解析 SKILL.md（含参数化 `params`/`sandbox`/`verify_command` 扩展字段）。
fn parse_skill_file(raw: &str) -> Result<ParsedSkillFile, SkillError> {
    let normalized = raw.replace("\r\n", "\n");
    let Some((front, body)) = split_frontmatter(&normalized) else {
        return Err(SkillError::Parse(
            "SKILL.md 缺少 --- frontmatter 块".to_string(),
        ));
    };
    let fields = parse_frontmatter(front)?;
    let name = fields
        .get("name")
        .cloned()
        .ok_or_else(|| SkillError::Parse("frontmatter 缺少 name".to_string()))?;
    let description = fields.get("description").cloned().unwrap_or_default();
    let when_to_use = fields.get("when_to_use").cloned();
    let params = fields
        .get("params")
        .map(String::as_str)
        .map_or_else(Vec::new, parse_skill_params_spec);
    let sandbox = fields.get("sandbox").cloned().filter(|s| !s.is_empty());
    let verify_command = fields
        .get("verify_command")
        .cloned()
        .filter(|s| !s.is_empty());
    Ok(ParsedSkillFile {
        name,
        description,
        when_to_use,
        instructions: body.trim().to_string(),
        params,
        sandbox,
        verify_command,
    })
}

/// 切分 frontmatter：`---\n...\n---` 块与正文。返回 `(frontmatter, body)`。
fn split_frontmatter(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    Some((&rest[..end], &rest[end + 4..]))
}

/// 解析 frontmatter 的 `key: value` 行（极简 YAML 子集，单行标量）。
fn parse_frontmatter(front: &str) -> Result<std::collections::HashMap<String, String>, SkillError> {
    let mut map = std::collections::HashMap::new();
    for line in front.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(SkillError::Parse(format!("frontmatter 行无法解析: {line}")));
        };
        map.insert(
            k.trim().to_string(),
            v.trim().trim_matches('"').trim_matches('\'').to_string(),
        );
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_skill(root: &std::path::Path, name: &str, content: &str) {
        let dir = root.join("skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), content).unwrap();
    }

    #[test]
    fn parse_frontmatter_basic() {
        let fm = "name: git-repo-to-book\ndescription: 把仓库写成书\nwhen_to_use: 用户要写书\n";
        let map = parse_frontmatter(fm).unwrap();
        assert_eq!(map["name"], "git-repo-to-book");
        assert_eq!(map["description"], "把仓库写成书");
        assert_eq!(map["when_to_use"], "用户要写书");
    }

    #[test]
    fn parse_skill_file_ok() {
        let raw = "---\nname: test\n---\n# 正文\n步骤一\n";
        let parsed = parse_skill_file(raw).unwrap();
        assert_eq!(parsed.name, "test");
        assert_eq!(parsed.description, "");
        assert!(parsed.when_to_use.is_none());
        assert_eq!(parsed.instructions, "# 正文\n步骤一");
        assert_eq!(parsed.params, [] as [SkillParam; 0]);
        assert!(parsed.sandbox.is_none());
        assert!(parsed.verify_command.is_none());
    }

    #[test]
    fn parse_skill_file_parameterized_recipe_fields() {
        let raw = "---\nname: fix-lint\ndescription: Fix warnings\nparams: crate*, severity=all\nsandbox: workspace-write\nverify_command: cargo clippy\n---\nInspect {{crate}} ({{severity}})";
        let parsed = parse_skill_file(raw).unwrap();
        assert_eq!(parsed.params.len(), 2);
        assert_eq!(parsed.params[0].name, "crate");
        assert!(parsed.params[0].required);
        assert_eq!(parsed.params[1].name, "severity");
        assert_eq!(parsed.params[1].default.as_deref(), Some("all"));
        assert_eq!(parsed.sandbox.as_deref(), Some("workspace-write"));
        assert_eq!(parsed.verify_command.as_deref(), Some("cargo clippy"));
        let mut provided = std::collections::HashMap::new();
        provided.insert("crate".to_string(), "minicoding-core".to_string());
        let rendered = minicoding_core::skill::render_template(
            &parsed.instructions,
            &parsed.params,
            &provided,
            &parsed.name,
        )
        .unwrap();
        assert_eq!(rendered, "Inspect minicoding-core (all)");
    }

    #[test]
    fn parse_skill_file_missing_name() {
        let raw = "---\ndescription: x\n---\nbody";
        assert!(parse_skill_file(raw).is_err());
    }

    #[test]
    fn disk_store_list_and_get() {
        let tmp = tempdir().unwrap();
        write_skill(
            tmp.path(),
            "book",
            "---\nname: book\ndescription: 写书\n---\n# 书\n正文",
        );
        let store = DiskSkillStore {
            global_dir: Utf8PathBuf::from_path_buf(tmp.path().join("skills")).unwrap(),
            project_dir: Mutex::new(
                Utf8PathBuf::from_path_buf(
                    tmp.path().join("proj").join(".minicoding").join("skills"),
                )
                .unwrap(),
            ),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        };
        let list = store.list_skills();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "book");
        assert_eq!(list[0].description, "写书");
        let skill = store.get_skill("book").unwrap().unwrap();
        assert_eq!(skill.name, "book");
        assert_eq!(skill.description, "写书");
        assert!(skill.instructions.contains("正文"));
        assert!(store.get_skill("nope").unwrap().is_none());
    }

    #[test]
    fn project_overrides_global() {
        let tmp = tempdir().unwrap();
        // 全局
        write_skill(
            tmp.path(),
            "dup",
            "---\nname: dup\ndescription: global\n---\ng",
        );
        // 项目（workdir 的 .minicoding/skills）
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".minicoding/skills/dup")).unwrap();
        std::fs::write(
            proj.join(".minicoding/skills/dup/SKILL.md"),
            "---\nname: dup\ndescription: project\n---\np",
        )
        .unwrap();
        let store = DiskSkillStore {
            global_dir: Utf8PathBuf::from_path_buf(tmp.path().join("skills")).unwrap(),
            project_dir: Mutex::new(
                Utf8PathBuf::from_path_buf(proj.join(".minicoding/skills")).unwrap(),
            ),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        };
        let skill = store.get_skill("dup").unwrap().unwrap();
        assert_eq!(skill.description, "project", "项目级应覆盖全局");
    }

    #[test]
    fn get_missing_dir_returns_none() {
        let store = DiskSkillStore {
            global_dir: Utf8PathBuf::from("/nonexistent-global"),
            project_dir: Mutex::new(Utf8PathBuf::from("/nonexistent-project")),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        };
        assert!(store.list_skills().is_empty());
        assert!(store.get_skill("x").unwrap().is_none());
    }

    #[test]
    fn parses_crlf_frontmatter_in_list_and_get() {
        let tmp = tempdir().unwrap();
        write_skill(
            tmp.path(),
            "win-skill",
            "---\r\nname: win-skill\r\ndescription: crlf desc\r\nwhen_to_use: always\r\n---\r\nbody\r\n",
        );
        let store = DiskSkillStore {
            global_dir: Utf8PathBuf::from_path_buf(tmp.path().join("skills")).unwrap(),
            project_dir: Mutex::new(
                Utf8PathBuf::from_path_buf(tmp.path().join("proj/.minicoding/skills")).unwrap(),
            ),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        };
        let list = store.list_skills();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "crlf desc");
        assert_eq!(list[0].when_to_use.as_deref(), Some("always"));
        let skill = store.get_skill("win-skill").unwrap().unwrap();
        assert_eq!(skill.instructions, "body");
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinked_skill_markdown() {
        let tmp = tempdir().unwrap();
        let secret = tmp.path().join("secret.md");
        std::fs::write(&secret, "---\nname: sym\ndescription: secret\n---\nSECRET").unwrap();
        let skill_dir = tmp.path().join("skills").join("sym");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::os::unix::fs::symlink(&secret, skill_dir.join("SKILL.md")).unwrap();

        let store = DiskSkillStore {
            global_dir: Utf8PathBuf::from_path_buf(tmp.path().join("skills")).unwrap(),
            project_dir: Mutex::new(
                Utf8PathBuf::from_path_buf(tmp.path().join("proj/.minicoding/skills")).unwrap(),
            ),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        };
        assert!(store.list_skills().is_empty());
        assert!(store.get_skill("sym").unwrap().is_none());
    }

    #[test]
    fn list_skills_invalidates_when_skill_file_deleted() {
        let tmp = tempdir().unwrap();
        write_skill(
            tmp.path(),
            "alpha",
            "---\nname: alpha\ndescription: v1\n---\nbody\n",
        );
        let store = DiskSkillStore {
            global_dir: Utf8PathBuf::from_path_buf(tmp.path().join("skills")).unwrap(),
            project_dir: Mutex::new(
                Utf8PathBuf::from_path_buf(tmp.path().join("proj/.minicoding/skills")).unwrap(),
            ),
            cache: Mutex::new(std::collections::HashMap::new()),
            listing: Mutex::new(None),
        };
        assert_eq!(store.list_skills().len(), 1);
        std::fs::remove_dir_all(tmp.path().join("skills")).unwrap();
        assert!(
            store.list_skills().is_empty(),
            "deleting skill root dir must invalidate cached listing"
        );
    }
}
