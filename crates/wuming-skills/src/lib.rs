pub mod builtin;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use wuming_protocol::SkillSummary;

pub const MAX_SKILL_BYTES: usize = 200 * 1024;
pub const MAX_RESOURCE_BYTES: usize = 64 * 1024;
pub const MAX_POLICY_BYTES: usize = 32 * 1024;

#[derive(Debug, Error)]
pub enum SkillError {
    #[error("skill not found: {0}")]
    NotFound(String),
    #[error("skill rejected: {0}")]
    Rejected(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedSkill {
    pub summary: SkillSummary,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRoute {
    pub skill: SkillSummary,
    pub score: usize,
    pub reasons: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SkillsStateFile {
    disabled_ids: HashSet<String>,
}

type ManagedEnabledFn = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;

#[derive(Clone)]
pub struct SkillManager {
    data_dir: PathBuf,
    managed_enabled: Option<ManagedEnabledFn>,
}

impl SkillManager {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            managed_enabled: None,
        }
    }

    /// Attach a dynamic managed-enabled predicate (e.g. `pi-dive` follows Desktop Settings).
    pub fn with_managed_enabled<F>(mut self, f: F) -> Self
    where
        F: Fn(&str) -> Option<bool> + Send + Sync + 'static,
    {
        self.managed_enabled = Some(Arc::new(f));
        self
    }

    fn state_path(&self) -> PathBuf {
        self.data_dir.join("skills-state.json")
    }

    fn global_skills_dir(&self) -> PathBuf {
        self.data_dir.join("skills")
    }

    fn load_disabled(&self) -> HashSet<String> {
        fs::read_to_string(self.state_path())
            .ok()
            .and_then(|s| serde_json::from_str::<SkillsStateFile>(&s).ok())
            .map(|f| f.disabled_ids)
            .unwrap_or_default()
    }

    fn save_disabled(&self, disabled: &HashSet<String>) -> Result<(), SkillError> {
        fs::create_dir_all(&self.data_dir)?;
        let file = SkillsStateFile {
            disabled_ids: disabled.clone(),
        };
        fs::write(self.state_path(), serde_json::to_string_pretty(&file)?)?;
        Ok(())
    }

    fn effective_enabled(&self, id: &str, scope: &str, disabled: &HashSet<String>) -> bool {
        if let Some(managed) = self.managed_enabled.as_ref().and_then(|f| f(id)) {
            return managed;
        }
        let scoped_key = format!("{scope}:{id}");
        !disabled.contains(id) && !disabled.contains(&scoped_key)
    }

    pub fn set_enabled(&self, skill_id: &str, enabled: bool) -> Result<(), SkillError> {
        let bare = normalize_skill_id(skill_id);
        if bare.is_empty() {
            return Err(SkillError::NotFound(skill_id.to_string()));
        }
        if self
            .managed_enabled
            .as_ref()
            .and_then(|f| f(bare))
            .is_some()
        {
            return Err(SkillError::Rejected(format!(
                "built-in skill '{}' is managed in Settings > Computer Use",
                bare
            )));
        }
        let mut disabled = self.load_disabled();
        // Clean legacy prefixed keys so bare ID stays authoritative
        for prefix in ["workspace", "global", "builtin"] {
            disabled.remove(&format!("{prefix}:{bare}"));
        }
        if enabled {
            disabled.remove(bare);
            disabled.remove(skill_id);
        } else {
            disabled.insert(bare.to_string());
        }
        self.save_disabled(&disabled)
    }

    fn collect_candidates(&self, workspace_root: Option<&Path>) -> Vec<LoadedSkill> {
        let disabled = self.load_disabled();
        let mut results = Vec::new();
        let mut seen = HashSet::new();

        // Precedence 1: workspace user skills (.wuming/skills)
        if let Some(ws) = workspace_root {
            let dot_wuming = ws.join(".wuming");
            let skills_dir = dot_wuming.join("skills");
            if !is_symlink(&dot_wuming) && !is_symlink(&skills_dir) {
                for loaded in scan_skills_dir(&skills_dir, "workspace", &disabled, |id, scope, dis| {
                    self.effective_enabled(id, scope, dis)
                }) {
                    if seen.insert(loaded.summary.id.clone()) {
                        results.push(loaded);
                    }
                }
            }
        }

        // Precedence 2: global user skills (<data_dir>/skills)
        let global_dir = self.global_skills_dir();
        if !is_symlink(&global_dir) {
            for loaded in scan_skills_dir(&global_dir, "global", &disabled, |id, scope, dis| {
                self.effective_enabled(id, scope, dis)
            }) {
                if seen.insert(loaded.summary.id.clone()) {
                    results.push(loaded);
                }
            }
        }

        // Precedence 3: embedded built-in skills
        for spec in builtin::BUILTIN_SKILLS {
            if seen.contains(spec.id) {
                continue;
            }
            let enabled = self.effective_enabled(spec.id, "builtin", &disabled);
            if let Some(loaded) = parse_skill_str(
                spec.raw_skill_md,
                spec.id,
                "builtin",
                "builtin",
                &format!("builtin-skills/{}/SKILL.md", spec.id),
                enabled,
                None,
                false,
            ) {
                seen.insert(loaded.summary.id.clone());
                results.push(loaded);
            }
        }

        results
    }

    pub fn discover(&self, workspace_root: Option<&Path>) -> Vec<SkillSummary> {
        let mut found: Vec<SkillSummary> = self
            .collect_candidates(workspace_root)
            .into_iter()
            .map(|l| l.summary)
            .collect();
        found.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.name.cmp(&b.name)));
        found
    }

    pub fn load_skill(
        &self,
        workspace_root: Option<&Path>,
        id_or_name: &str,
        allow_disabled: bool,
    ) -> Result<LoadedSkill, SkillError> {
        let bare = normalize_skill_id(id_or_name);
        let candidates = self.collect_candidates(workspace_root);

        let skill = candidates
            .into_iter()
            .find(|s| {
                s.summary.id == id_or_name
                    || s.summary.id == bare
                    || s.summary.name == id_or_name
                    || s.summary.name == bare
            })
            .ok_or_else(|| SkillError::NotFound(id_or_name.to_string()))?;

        if !allow_disabled && !skill.summary.enabled {
            return Err(SkillError::Rejected(format!(
                "skill '{}' is disabled",
                skill.summary.name
            )));
        }
        if !allow_disabled && skill.summary.truncated {
            return Err(SkillError::Rejected(format!(
                "skill '{}' exceeds 200 KiB limit and cannot be loaded for execution",
                skill.summary.name
            )));
        }
        Ok(skill)
    }

    /// Model-initiated implicit skill load (enforces `enabled` and `allow_implicit_invocation`).
    pub fn load_skill_for_model(
        &self,
        workspace_root: Option<&Path>,
        id_or_name: &str,
    ) -> Result<LoadedSkill, SkillError> {
        let loaded = self.load_skill(workspace_root, id_or_name, false)?;
        if !loaded.summary.allow_implicit_invocation {
            return Err(SkillError::Rejected(format!(
                "skill '{}' requires explicit user selection and cannot be implicitly loaded",
                loaded.summary.id
            )));
        }
        Ok(loaded)
    }

    /// Read a UTF-8 supporting text resource under `references/`, `scripts/`, or `assets/` of a skill.
    pub fn read_resource(
        &self,
        workspace_root: Option<&Path>,
        id_or_name: &str,
        resource_path: &str,
        for_model: bool,
    ) -> Result<String, SkillError> {
        let loaded = if for_model {
            self.load_skill_for_model(workspace_root, id_or_name)?
        } else {
            self.load_skill(workspace_root, id_or_name, false)?
        };
        let norm_rel = validate_resource_rel_path(resource_path)?;

        if loaded.summary.source == "builtin" {
            return builtin::read_builtin_resource(&loaded.summary.id, &norm_rel)
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    SkillError::NotFound(format!("{}:{}", loaded.summary.id, norm_rel))
                });
        }

        let skill_dir = Path::new(&loaded.summary.path)
            .parent()
            .ok_or_else(|| SkillError::Rejected("invalid skill directory".into()))?;
        let base_canon = fs::canonicalize(skill_dir)?;
        let candidate = skill_dir.join(&norm_rel);

        // Verify no symlink along path components inside the skill directory
        let mut cursor = skill_dir.to_path_buf();
        for comp in Path::new(&norm_rel).components() {
            cursor.push(comp);
            if is_symlink(&cursor) {
                return Err(SkillError::Rejected(
                    "symlink skill resource is rejected".into(),
                ));
            }
        }
        if !candidate.is_file() {
            return Err(SkillError::NotFound(format!(
                "{}:{}",
                loaded.summary.id, norm_rel
            )));
        }
        let target_canon = fs::canonicalize(&candidate)?;
        if !target_canon.starts_with(&base_canon) {
            return Err(SkillError::Rejected(
                "skill resource path escapes skill directory".into(),
            ));
        }

        let mut file = File::open(&target_canon)?;
        let mut buf = Vec::new();
        (&mut file)
            .take((MAX_RESOURCE_BYTES + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > MAX_RESOURCE_BYTES {
            return Err(SkillError::Rejected(
                "skill resource exceeds 64 KiB limit".into(),
            ));
        }
        String::from_utf8(buf).map_err(|_| {
            SkillError::Rejected(
                "skill resource is not UTF-8 text; binary assets cannot be read as text".into(),
            )
        })
    }

    pub fn install_global_skill(
        &self,
        id: &str,
        name: &str,
        description: &str,
        body: &str,
    ) -> Result<SkillSummary, SkillError> {
        self.save_skill(None, "global", id, name, description, body, &[])
    }

    /// Create or update a user-owned skill (global or workspace-scoped) with optional supporting
    /// text resources under `references/`, `scripts/`, or `assets/`.
    #[allow(clippy::too_many_arguments)]
    pub fn save_skill(
        &self,
        workspace_root: Option<&Path>,
        scope: &str,
        id: &str,
        name: &str,
        description: &str,
        body: &str,
        extra_files: &[(String, String)],
    ) -> Result<SkillSummary, SkillError> {
        let safe_id = sanitize_skill_id(id);
        if safe_id.is_empty() {
            return Err(SkillError::Rejected("invalid skill id".into()));
        }
        if builtin::find_builtin_skill(&safe_id).is_some() {
            return Err(SkillError::Rejected(format!(
                "cannot overwrite built-in system skill '{safe_id}'; choose a custom id"
            )));
        }
        let name = name.trim();
        let description = description.trim();
        let body = body.trim();
        if name.is_empty() || description.is_empty() || body.is_empty() {
            return Err(SkillError::Rejected(
                "skill name, description, and body are required".into(),
            ));
        }

        let norm_scope = if scope == "workspace" {
            "workspace"
        } else {
            "global"
        };
        let target_dir = if norm_scope == "workspace" {
            let ws = workspace_root.ok_or_else(|| {
                SkillError::Rejected("workspace root required for workspace-scoped skill".into())
            })?;
            let ws_canon = fs::canonicalize(ws)?;
            ws_canon.join(".wuming").join("skills").join(&safe_id)
        } else {
            self.global_skills_dir().join(&safe_id)
        };

        let content = format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}\n",
            serde_yaml::to_string(name)
                .unwrap_or_else(|_| name.into())
                .trim(),
            serde_yaml::to_string(description)
                .unwrap_or_else(|_| description.into())
                .trim(),
            body
        );
        if content.len() > MAX_SKILL_BYTES {
            return Err(SkillError::Rejected(format!(
                "skill SKILL.md exceeds {} bytes limit",
                MAX_SKILL_BYTES
            )));
        }

        fs::create_dir_all(&target_dir)?;
        let skill_file = target_dir.join("SKILL.md");
        fs::write(&skill_file, content)?;

        for (rel_raw, file_body) in extra_files {
            if file_body.len() > MAX_RESOURCE_BYTES {
                return Err(SkillError::Rejected(format!(
                    "supporting file '{}' exceeds {} bytes limit",
                    rel_raw, MAX_RESOURCE_BYTES
                )));
            }
            let rel_clean = rel_raw.trim().replace('\\', "/");
            if !rel_clean.starts_with("references/")
                && !rel_clean.starts_with("scripts/")
                && !rel_clean.starts_with("assets/")
            {
                return Err(SkillError::Rejected(format!(
                    "supporting file '{}' must live under references/, scripts/, or assets/",
                    rel_raw
                )));
            }
            let rel_path = Path::new(&rel_clean);
            for comp in rel_path.components() {
                match comp {
                    Component::Normal(_) => {}
                    _ => {
                        return Err(SkillError::Rejected(format!(
                            "unsafe supporting file path '{}'",
                            rel_raw
                        )))
                    }
                }
            }
            let dest = target_dir.join(rel_path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dest, file_body)?;
        }

        let _ = self.set_enabled(&safe_id, true);
        let loaded = parse_skill_file(&skill_file, &safe_id, norm_scope, "user", true, true)
            .ok_or_else(|| SkillError::Rejected("failed to parse saved skill".into()))?;
        Ok(loaded.summary)
    }

    pub fn install_from_workspace(
        &self,
        workspace_root: &Path,
        source_path: &str,
        scope: &str,
        custom_id: Option<&str>,
    ) -> Result<SkillSummary, SkillError> {
        let ws_canon = fs::canonicalize(workspace_root)?;
        let raw_src = Path::new(source_path.trim());
        let src_candidate = if raw_src.is_absolute() {
            raw_src.to_path_buf()
        } else {
            ws_canon.join(raw_src)
        };
        if is_symlink(&src_candidate) {
            return Err(SkillError::Rejected(
                "symlink skill source is rejected".into(),
            ));
        }
        let src_canon = fs::canonicalize(&src_candidate)?;
        if !src_canon.starts_with(&ws_canon) {
            return Err(SkillError::Rejected(
                "skill source path must stay inside workspace".into(),
            ));
        }

        let src_dir = if src_canon.is_file()
            && src_canon.file_name().and_then(|n| n.to_str()) == Some("SKILL.md")
        {
            src_canon
                .parent()
                .ok_or_else(|| SkillError::Rejected("invalid SKILL.md parent".into()))?
                .to_path_buf()
        } else if src_canon.is_dir() {
            src_canon
        } else {
            return Err(SkillError::Rejected(
                "sourcePath must be a skill directory or SKILL.md file".into(),
            ));
        };

        let skill_md = src_dir.join("SKILL.md");
        if is_symlink(&skill_md) || !skill_md.is_file() {
            return Err(SkillError::Rejected(
                "source directory missing SKILL.md".into(),
            ));
        }

        let raw_id = custom_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| src_dir.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "skill".into());
        let safe_id = sanitize_skill_id(&raw_id);
        if safe_id.is_empty() {
            return Err(SkillError::Rejected("invalid skill id".into()));
        }

        let norm_scope = if scope == "workspace" {
            "workspace"
        } else {
            "global"
        };
        let dest_base = if norm_scope == "workspace" {
            ws_canon.join(".wuming").join("skills")
        } else {
            self.global_skills_dir()
        };
        let dest_dir = dest_base.join(&safe_id);
        fs::create_dir_all(&dest_dir)?;

        // Copy SKILL.md, supporting subdirectories (references/scripts/assets/agents), and regular files
        copy_skill_tree(&src_dir, &dest_dir, 0)?;

        let installed_md = dest_dir.join("SKILL.md");
        let loaded = parse_skill_file(&installed_md, &safe_id, norm_scope, "user", true, true)
            .ok_or_else(|| {
                SkillError::Rejected(
                    "SKILL.md frontmatter invalid (requires name & description)".into(),
                )
            })?;
        let _ = self.set_enabled(&safe_id, true);
        Ok(loaded.summary)
    }

    pub fn uninstall_skill(
        &self,
        workspace_root: Option<&Path>,
        skill_id: &str,
        scope_hint: Option<&str>,
    ) -> Result<(), SkillError> {
        let (parsed_scope, dir_name) = match skill_id.split_once(':') {
            Some((s, n)) => (Some(s), n),
            None => (scope_hint, skill_id),
        };
        if parsed_scope == Some("builtin") {
            return Err(SkillError::Rejected(
                "Only installed user skills can be removed".into(),
            ));
        }
        let safe_name = sanitize_skill_id(dir_name);
        if safe_name.is_empty() {
            return Err(SkillError::NotFound(skill_id.to_string()));
        }

        let mut removed = false;
        let scopes: Vec<&str> = match parsed_scope {
            Some("workspace") => vec!["workspace"],
            Some("global") => vec!["global"],
            _ => vec!["workspace", "global"],
        };
        for sc in scopes {
            let candidate = if sc == "workspace" {
                match workspace_root {
                    Some(ws) => ws.join(".wuming").join("skills").join(&safe_name),
                    None => continue,
                }
            } else {
                self.global_skills_dir().join(&safe_name)
            };
            if candidate.exists() && !is_symlink(&candidate) {
                fs::remove_dir_all(&candidate)?;
                removed = true;
            }
        }
        if !removed {
            if builtin::find_builtin_skill(&safe_name).is_some() {
                return Err(SkillError::Rejected(
                    "Only installed user skills can be removed".into(),
                ));
            }
            return Err(SkillError::NotFound(skill_id.to_string()));
        }
        let mut disabled = self.load_disabled();
        disabled.remove(skill_id);
        disabled.remove(&safe_name);
        for prefix in ["workspace", "global", "builtin"] {
            disabled.remove(&format!("{prefix}:{safe_name}"));
        }
        let _ = self.save_disabled(&disabled);
        Ok(())
    }
}

/// Build the compact skill-discovery context block injected into system prompts so the model
/// automatically sees enabled, implicitly-invocable skills and loads them via `skill_load`.
pub fn skill_discovery_prompt(
    skills: &[SkillSummary],
    max_chars: usize,
    recommended_ids: &[String],
) -> Option<String> {
    let mut available: Vec<&SkillSummary> = skills
        .iter()
        .filter(|s| s.enabled && !s.truncated && s.allow_implicit_invocation)
        .collect();
    if available.is_empty() {
        return None;
    }
    available.sort_by(|a, b| a.id.cmp(&b.id));

    let budget = max_chars.clamp(512, 8000);
    let header = "可用技能清单（仅摘要，不含执行步骤）：请按任务的核心意图与排除条件判断是否适用；若某技能适用，请在正式动手读写文件或改代码之前先调用 skill_load 加载完整指南。无关技能直接跳过，遇到报错或失败后重新评估是否需要加载调试/验证类技能。技能不会授予额外权限。";
    let mut lines = vec![header.to_string()];
    let mut size = header.len();

    if !recommended_ids.is_empty() {
        let rec_line = format!(
            "与当前请求可能匹配的候选技能：{}（如确认任务符合其适用范围而非排除场景，优先使用 skill_load 加载）。",
            recommended_ids.join(", ")
        );
        size += rec_line.len() + 1;
        lines.push(rec_line);
    }

    let per_desc_limit = ((budget.saturating_sub(500)) / available.len().max(1))
        .saturating_sub(120)
        .clamp(80, 420);

    let mut included = 0usize;
    for skill in &available {
        let desc = truncate_chars(&skill.description, per_desc_limit);
        let line = serde_json::json!({
            "id": skill.id,
            "source": skill.source,
            "description": desc,
        })
        .to_string();
        if size + line.len() + 80 > budget {
            break;
        }
        size += line.len() + 1;
        lines.push(line);
        included += 1;
    }
    lines.push(format!(
        "已列出 {}/{} 个技能。如需查看更多可用技能可调用 skill_list。",
        included,
        available.len()
    ));
    Some(lines.join("\n"))
}

/// Lightweight bilingual (Chinese + English) skill router used to suggest high-confidence
/// candidate skills for a user prompt without overriding exclusions or auto-launching `team`.
pub fn route_skills(
    query: &str,
    skills: &[SkillSummary],
    max_skills: usize,
    min_score: usize,
) -> Vec<SkillRoute> {
    let q_lower = query.to_lowercase();
    let query_en = extract_en_tokens(&q_lower);
    let query_zh_chars = contains_cjk(query);

    let mut routes = Vec::new();
    for skill in skills {
        if !skill.enabled || skill.truncated || !skill.allow_implicit_invocation {
            continue;
        }
        // Never implicitly auto-route `team` without explicit user team request
        if skill.id == "team" {
            continue;
        }

        let mut score = 0usize;
        let mut reasons = Vec::new();

        // Direct ID mention (e.g. `code-review`, `$debug`, `/verify-app`)
        let id_lower = skill.id.to_lowercase();
        if contains_ascii_identifier(&q_lower, &id_lower) {
            score += 3;
            reasons.push(format!("直接提及技能 ID: {}", skill.id));
        }

        // Split description before English "Not ..." / "Exclude ..." exclusion clause so exclusions don't false-match
        let positive_desc = split_positive_description(&skill.description);
        let meta_text = format!("{} {} {}", skill.id, skill.name, positive_desc);

        // English token matches
        let skill_en = extract_en_tokens(&meta_text.to_lowercase());
        for tok in &query_en {
            if skill_en.contains(tok) {
                score += 1;
                reasons.push(format!("匹配关键词: {tok}"));
            }
        }

        // Chinese phrase matches (extract CJK phrases from positive description & check substring in query)
        if query_zh_chars {
            let mut matched_zh = HashSet::new();
            for phrase in extract_zh_phrases(&meta_text) {
                if phrase.chars().count() >= 2
                    && query.contains(&phrase)
                    && matched_zh.insert(phrase.clone())
                {
                    score += 2;
                    reasons.push(format!("匹配中文意图: {phrase}"));
                }
            }
        }

        if score >= min_score {
            routes.push(SkillRoute {
                skill: skill.clone(),
                score,
                reasons,
            });
        }
    }

    routes.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.skill.id.cmp(&b.skill.id)));
    routes.truncate(max_skills);
    routes
}

fn copy_skill_tree(src: &Path, dst: &Path, depth: usize) -> Result<(), SkillError> {
    if depth > 4 {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)?.flatten() {
        let p = entry.path();
        if is_symlink(&p) {
            continue;
        }
        let target = dst.join(entry.file_name());
        if p.is_file() {
            if target != p {
                fs::copy(&p, &target)?;
            }
        } else if p.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if matches!(
                name.as_str(),
                "references" | "scripts" | "assets" | "agents"
            ) {
                copy_skill_tree(&p, &target, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn validate_resource_rel_path(raw: &str) -> Result<String, SkillError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SkillError::Rejected("empty skill resource path".into()));
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/')
        || normalized.contains(':')
        || !(normalized.starts_with("references/")
            || normalized.starts_with("scripts/")
            || normalized.starts_with("assets/"))
    {
        return Err(SkillError::Rejected(
            "Only relative references, scripts or assets inside the skill can be read".into(),
        ));
    }
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(SkillError::Rejected(
                    "Invalid traversal component in skill resource path".into(),
                ));
            }
        }
    }
    Ok(normalized)
}

fn normalize_skill_id(raw: &str) -> &str {
    match raw.trim().split_once(':') {
        Some(("workspace" | "global" | "builtin", rest)) => rest.trim(),
        _ => raw.trim(),
    }
}

fn sanitize_skill_id(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .take(199)
        .collect()
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn scan_skills_dir<F>(
    dir: &Path,
    scope: &str,
    disabled: &HashSet<String>,
    effective_enabled: F,
) -> Vec<LoadedSkill>
where
    F: Fn(&str, &str, &HashSet<String>) -> bool,
{
    let Ok(entries) = fs::read_dir(dir) else {
        return vec![];
    };
    let mut results = Vec::new();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if is_symlink(&entry_path) || !entry_path.is_dir() {
            continue;
        }
        let skill_md = entry_path.join("SKILL.md");
        if is_symlink(&skill_md) || !skill_md.is_file() {
            continue;
        }
        let dir_id = entry.file_name().to_string_lossy().to_string();
        if dir_id.is_empty() || dir_id.starts_with('.') {
            continue;
        }
        let enabled = effective_enabled(&dir_id, scope, disabled);
        if let Some(parsed) = parse_skill_file(&skill_md, &dir_id, scope, "user", enabled, false) {
            results.push(parsed);
        }
    }
    results
}

fn read_openai_policy_override(skill_dir: &Path) -> Option<bool> {
    let agents_dir = skill_dir.join("agents");
    if is_symlink(&agents_dir) || !agents_dir.is_dir() {
        return None;
    }
    let yaml_path = agents_dir.join("openai.yaml");
    if is_symlink(&yaml_path) || !yaml_path.is_file() {
        return None;
    }
    let mut file = File::open(&yaml_path).ok()?;
    let mut buf = Vec::new();
    (&mut file)
        .take((MAX_POLICY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_POLICY_BYTES {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    let yaml: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    yaml.as_mapping()?
        .get(serde_yaml::Value::String("policy".into()))?
        .as_mapping()?
        .get(serde_yaml::Value::String(
            "allow_implicit_invocation".into(),
        ))?
        .as_bool()
}

fn parse_skill_file(
    path: &Path,
    id: &str,
    scope: &str,
    source: &str,
    enabled: bool,
    require_frontmatter: bool,
) -> Option<LoadedSkill> {
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::new();
    (&mut file)
        .take((MAX_SKILL_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    let truncated = buf.len() > MAX_SKILL_BYTES;
    if truncated {
        buf.truncate(MAX_SKILL_BYTES);
    }
    let text = String::from_utf8_lossy(&buf);
    let policy_override = path.parent().and_then(read_openai_policy_override);
    let mut loaded = parse_skill_str(
        &text,
        id,
        scope,
        source,
        &path.to_string_lossy(),
        enabled,
        policy_override,
        require_frontmatter,
    )?;
    loaded.summary.truncated = truncated;
    Some(loaded)
}

#[allow(clippy::too_many_arguments)]
fn parse_skill_str(
    raw: &str,
    id: &str,
    scope: &str,
    source: &str,
    path_display: &str,
    enabled: bool,
    openai_policy_override: Option<bool>,
    require_frontmatter: bool,
) -> Option<LoadedSkill> {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (mut name, mut description, body, mut allow_implicit) = match split_frontmatter(clean) {
        Some((frontmatter, body)) => {
            let yaml: serde_yaml::Value = serde_yaml::from_str(frontmatter).ok()?;
            let map = yaml.as_mapping()?;
            let mut parsed_name = None;
            let mut parsed_desc = None;
            let mut implicit = true;
            for (k, v) in map {
                let Some(key_str) = k.as_str() else { continue };
                match key_str.to_ascii_lowercase().as_str() {
                    "name" => {
                        if let Some(s) = v.as_str() {
                            let t = s.trim();
                            if !t.is_empty() {
                                parsed_name = Some(truncate_chars(t, 200));
                            }
                        }
                    }
                    "description" => {
                        if let Some(s) = v.as_str() {
                            let t = s.trim();
                            if !t.is_empty() {
                                parsed_desc = Some(truncate_chars(t, 2000));
                            }
                        }
                    }
                    "disable-model-invocation" => {
                        if let Some(b) = v.as_bool() {
                            implicit = !b;
                        }
                    }
                    _ => {}
                }
            }
            if require_frontmatter && (parsed_name.is_none() || parsed_desc.is_none()) {
                return None;
            }
            (
                parsed_name.unwrap_or_else(|| id.to_string()),
                parsed_desc.unwrap_or_default(),
                body,
                implicit,
            )
        }
        None => {
            if require_frontmatter {
                return None;
            }
            (id.to_string(), String::new(), clean, true)
        }
    };

    if openai_policy_override == Some(false) {
        allow_implicit = false;
    }

    if description.is_empty() {
        description = body
            .split("\n\n")
            .map(|p| p.trim())
            .find(|p| !p.is_empty() && !p.starts_with('#'))
            .map(|p| truncate_chars(p, 2000))
            .unwrap_or_default();
    }
    if name.is_empty() {
        name = id.to_string();
    }
    if require_frontmatter && description.is_empty() {
        return None;
    }

    Some(LoadedSkill {
        summary: SkillSummary {
            id: id.to_string(),
            name,
            description,
            scope: scope.to_string(),
            source: source.to_string(),
            path: path_display.to_string(),
            enabled,
            truncated: raw.len() > MAX_SKILL_BYTES,
            allow_implicit_invocation: allow_implicit,
        },
        body: body.to_string(),
    })
}

fn split_frontmatter(input: &str) -> Option<(&str, &str)> {
    let rest = if let Some(r) = input.strip_prefix("---\r\n") {
        r
    } else if let Some(r) = input.strip_prefix("---\n") {
        r
    } else {
        return None;
    };

    if let Some(pos) = rest.find("\r\n---\r\n") {
        return Some((&rest[..pos], &rest[pos + 7..]));
    }
    if let Some(pos) = rest.find("\r\n---\n") {
        return Some((&rest[..pos], &rest[pos + 6..]));
    }
    if let Some(pos) = rest.find("\n---\r\n") {
        return Some((&rest[..pos], &rest[pos + 6..]));
    }
    if let Some(pos) = rest.find("\n---\n") {
        return Some((&rest[..pos], &rest[pos + 5..]));
    }
    if let Some(stripped) = rest.strip_suffix("\r\n---") {
        return Some((stripped, ""));
    }
    if let Some(stripped) = rest.strip_suffix("\n---") {
        return Some((stripped, ""));
    }
    None
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn split_positive_description(desc: &str) -> &str {
    for marker in ["Not ", "Exclude ", "Do not "] {
        if let Some(idx) = desc.find(marker) {
            return &desc[..idx];
        }
    }
    desc
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(is_cjk)
}

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

fn extract_zh_phrases(s: &str) -> Vec<String> {
    let mut phrases = Vec::new();
    let mut current = String::new();
    for ch in s.chars() {
        if is_cjk(ch) {
            current.push(ch);
        } else if !current.is_empty() {
            phrases.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        phrases.push(current);
    }
    phrases
}

fn extract_en_tokens(s: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "from", "this", "that", "task", "please", "help", "need",
        "make", "create", "fix", "implement", "review", "latest", "current", "use", "build",
        "run", "not", "only", "into", "when", "using", "project", "existing", "actual",
    ];
    let stop_set: HashMap<&str, ()> = STOP.iter().map(|&w| (w, ())).collect();
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            if cur.len() >= 3 && !stop_set.contains_key(cur.as_str()) {
                out.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 3 && !stop_set.contains_key(cur.as_str()) {
        out.insert(cur);
    }
    out
}

fn contains_ascii_identifier(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0
            || !bytes[abs - 1].is_ascii_alphanumeric() && bytes[abs - 1] != b'_' && bytes[abs - 1] != b'-';
        let end = abs + needle.len();
        let after_ok = end == bytes.len()
            || !bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_' && bytes[end] != b'-';
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;

    #[test]
    fn discovers_builtin_workspace_and_global_skills_with_precedence() {
        let data = tempdir().unwrap();
        let ws = tempdir().unwrap();

        // Add a custom workspace skill AND override builtin `debug`
        let custom_dir = ws.path().join(".wuming").join("skills").join("rust-review");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(
            custom_dir.join("SKILL.md"),
            "---\nname: rust-review\ndescription: Review Rust code cleanly\n---\n\nCheck ownership and errors.\n",
        )
        .unwrap();

        let override_dir = ws.path().join(".wuming").join("skills").join("debug");
        fs::create_dir_all(&override_dir).unwrap();
        fs::write(
            override_dir.join("SKILL.md"),
            "---\nname: custom-debug\ndescription: Workspace override debug\n---\n\nCustom debug workflow.\n",
        )
        .unwrap();

        let cu_enabled = Arc::new(AtomicBool::new(false));
        let cu_flag = cu_enabled.clone();
        let mgr = SkillManager::new(data.path()).with_managed_enabled(move |id| {
            if id == "pi-dive" {
                Some(cu_flag.load(Ordering::SeqCst))
            } else {
                None
            }
        });
        mgr.install_global_skill("deploy", "deploy-check", "Check release", "Run cargo test")
            .unwrap();

        let list = mgr.discover(Some(ws.path()));
        // 9 built-ins (with `debug` overridden by workspace) + `rust-review` + `deploy` = 11
        assert_eq!(list.len(), 11);

        let debug_item = list.iter().find(|s| s.id == "debug").unwrap();
        assert_eq!(debug_item.source, "user");
        assert_eq!(debug_item.scope, "workspace");
        assert_eq!(debug_item.name, "custom-debug");

        let review_builtin = list.iter().find(|s| s.id == "code-review").unwrap();
        assert_eq!(review_builtin.source, "builtin");
        assert_eq!(review_builtin.scope, "builtin");
        assert!(review_builtin.enabled);

        // pi-dive follows managed setting
        let cu_item = list.iter().find(|s| s.id == "pi-dive").unwrap();
        assert!(!cu_item.enabled);
        assert!(mgr.set_enabled("pi-dive", true).is_err());

        cu_enabled.store(true, Ordering::SeqCst);
        let list2 = mgr.discover(Some(ws.path()));
        assert!(list2.iter().find(|s| s.id == "pi-dive").unwrap().enabled);

        // Built-in skill cannot be uninstalled
        assert!(mgr.uninstall_skill(Some(ws.path()), "code-review", None).is_err());

        // Uninstalling workspace override restores built-in `debug`
        mgr.uninstall_skill(Some(ws.path()), "debug", Some("workspace"))
            .unwrap();
        let restored = mgr.load_skill(Some(ws.path()), "debug", false).unwrap();
        assert_eq!(restored.summary.source, "builtin");

        // Disable / re-enable check
        let loaded = mgr.load_skill(Some(ws.path()), "rust-review", false).unwrap();
        assert!(loaded.body.contains("Check ownership"));
        mgr.set_enabled(&loaded.summary.id, false).unwrap();
        assert!(mgr.load_skill(Some(ws.path()), "rust-review", false).is_err());
        assert!(mgr.load_skill(Some(ws.path()), "rust-review", true).is_ok());
    }

    #[test]
    fn reads_builtin_resource_and_blocks_traversal() {
        let data = tempdir().unwrap();
        let mgr = SkillManager::new(data.path());

        let text = mgr
            .read_resource(None, "skill-authoring", "references/project-launch.md", true)
            .unwrap();
        assert!(!text.trim().is_empty());

        assert!(mgr
            .read_resource(None, "skill-authoring", "../debug/SKILL.md", true)
            .is_err());
        assert!(mgr
            .read_resource(None, "skill-authoring", "SKILL.md", true)
            .is_err());
    }

    #[test]
    fn enforces_manual_only_invocation_policy() {
        let data = tempdir().unwrap();
        let ws = tempdir().unwrap();
        let skill_dir = ws.path().join(".wuming").join("skills").join("manual-deploy");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: manual-deploy\ndescription: Manual production release\ndisable-model-invocation: true\n---\n\nRun deploy.\n",
        )
        .unwrap();

        let mgr = SkillManager::new(data.path());
        let list = mgr.discover(Some(ws.path()));
        let item = list.iter().find(|s| s.id == "manual-deploy").unwrap();
        assert!(!item.allow_implicit_invocation);

        // Explicit load succeeds, model implicit load is rejected
        assert!(mgr.load_skill(Some(ws.path()), "manual-deploy", false).is_ok());
        assert!(mgr
            .load_skill_for_model(Some(ws.path()), "manual-deploy")
            .is_err());

        // Excluded from discovery prompt
        let prompt = skill_discovery_prompt(&list, 6000, &[]).unwrap();
        assert!(!prompt.contains("manual-deploy"));
        assert!(prompt.contains("code-review"));
    }

    #[test]
    fn routes_chinese_and_english_prompts_and_skips_team() {
        let data = tempdir().unwrap();
        let mgr = SkillManager::new(data.path());
        let skills = mgr.discover(None);

        let zh = route_skills("帮我做一下代码审查，看看有没有回归风险", &skills, 3, 2);
        assert_eq!(zh.first().map(|r| r.skill.id.as_str()), Some("code-review"));

        let dbg = route_skills("这里启动报错了，测试失败帮我排查一下", &skills, 3, 2);
        assert_eq!(dbg.first().map(|r| r.skill.id.as_str()), Some("debug"));

        let team_try = route_skills("用 agent team 协作讨论一下团队架构", &skills, 3, 2);
        assert!(team_try.iter().all(|r| r.skill.id != "team"));
    }
}
