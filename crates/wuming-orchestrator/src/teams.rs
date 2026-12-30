use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wuming_ai::AiToolDefinition;
use wuming_protocol::{
    is_official_provider, model_provider_label, AgentTemplate, AgentTemplateTools, ModelProfile,
    ModelRef, PersistentAgentTeam, PersistentTeamApproval, PersistentTeamMember,
    PersistentTeamMemberActivity, PersistentTeamMessage, PersistentTeamSummary, PersistentTeamTask,
    ProviderKind, RunRecord, RunStatus, SessionEvent, TeamModelPolicy, TeamStartupState,
    ThinkingLevel, TranscriptRole,
};
use wuming_store::{NewTranscriptItem, StoreError};

use crate::{Orchestrator, OrchestratorError};

const MAX_TEAM_MEMBERS: usize = 5;
const MAX_TEAM_TASKS: usize = 100;
const MAX_TEAM_MESSAGES: usize = 5_000;
const MAX_MEMBER_DELIVERIES: usize = 100;
const MAX_DELIVERY_BATCH_MESSAGES: usize = 20;
const MAX_TEAM_TEXT_LEN: usize = 20_000;
const MAX_TEAM_ARTIFACTS: usize = 31;

const TEAM_COORDINATION_TOOLS: &[&str] = &["TaskList", "TaskGet", "TaskUpdate", "SendMessage"];
const RESTRICTED_BYPASS_TOOLS: &[&str] = &[
    "Agent",
    "TeamCreate",
    "TeamFinish",
    "TaskCreate",
    "AgentTemplates",
    "subagent",
    "subagent_spawn",
    "skill_install",
    "skill_uninstall",
    "skill_set_enabled",
    "mcp_configure",
    "mcp_trust",
    "mcp_untrust",
];

#[derive(Clone)]
pub(crate) struct TeamRuntimeState {
    running_members: Arc<Mutex<HashSet<String>>>,
    session_activities: Arc<Mutex<HashMap<String, PersistentTeamMemberActivity>>>,
    scheduler_started: Arc<AtomicBool>,
    scheduler_notify: Arc<Notify>,
    scheduler_shutdown: CancellationToken,
}

impl Default for TeamRuntimeState {
    fn default() -> Self {
        Self {
            running_members: Arc::new(Mutex::new(HashSet::new())),
            session_activities: Arc::new(Mutex::new(HashMap::new())),
            scheduler_started: Arc::new(AtomicBool::new(false)),
            scheduler_notify: Arc::new(Notify::new()),
            scheduler_shutdown: CancellationToken::new(),
        }
    }
}

impl TeamRuntimeState {
    pub(crate) fn set_activity(
        &self,
        session_id: &str,
        kind: &str,
        label: impl Into<String>,
        detail: Option<String>,
        tool_name: Option<String>,
        throttle_ms: Option<i64>,
    ) {
        let now = Utc::now().timestamp_millis();
        if let Ok(mut guard) = self.session_activities.lock() {
            if let Some(ms) = throttle_ms {
                if let Some(prev) = guard.get(session_id) {
                    if prev.kind == kind && now - prev.updated_at < ms {
                        return;
                    }
                }
            }
            guard.insert(
                session_id.to_string(),
                PersistentTeamMemberActivity {
                    kind: kind.to_string(),
                    label: label.into(),
                    detail,
                    tool_name,
                    updated_at: now,
                },
            );
        }
    }

    pub(crate) fn set_tool_activity(&self, session_id: &str, tool_name: &str, arguments: &Value) {
        let (label, detail) = summarize_tool_activity_rust(tool_name, arguments);
        self.set_activity(
            session_id,
            "tool",
            label,
            detail,
            Some(tool_name.to_string()),
            None,
        );
    }

    pub(crate) fn get_activity(&self, session_id: &str) -> Option<PersistentTeamMemberActivity> {
        self.session_activities
            .lock()
            .ok()
            .and_then(|guard| guard.get(session_id).cloned())
    }

    pub(crate) fn clear_activity(&self, session_id: &str) {
        if let Ok(mut guard) = self.session_activities.lock() {
            guard.remove(session_id);
        }
    }
}

fn short_path_label(raw: &str) -> String {
    let cleaned = raw.trim().replace('\\', "/");
    if cleaned.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = cleaned.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() > 2 {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        cleaned
    }
}

fn summarize_tool_activity_rust(tool_name: &str, arguments: &Value) -> (String, Option<String>) {
    let name = tool_name.trim();
    let lower = name.to_ascii_lowercase();
    let target_path = arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .or_else(|| arguments.get("filePath"))
        .or_else(|| arguments.get("target"))
        .or_else(|| arguments.get("target_file"))
        .or_else(|| arguments.get("directory"))
        .and_then(Value::as_str)
        .map(short_path_label)
        .filter(|s| !s.is_empty());
    let query = arguments
        .get("pattern")
        .or_else(|| arguments.get("query"))
        .or_else(|| arguments.get("search"))
        .and_then(Value::as_str)
        .map(|s| truncate_chars(s.trim(), 60))
        .filter(|s| !s.is_empty());
    let cmd = arguments
        .get("command")
        .or_else(|| arguments.get("cmd"))
        .or_else(|| arguments.get("script"))
        .and_then(Value::as_str)
        .map(|s| {
            let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
            truncate_chars(&compact, 60)
        })
        .filter(|s| !s.is_empty());

    match lower.as_str() {
        "agent" => {
            let who = arguments
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return (
                who.map(|w| format!("正在组建成员：{w}"))
                    .unwrap_or_else(|| "正在组建团队成员".into()),
                None,
            );
        }
        "taskcreate" => {
            let title = arguments
                .get("title")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(s.trim(), 48))
                .filter(|s| !s.is_empty());
            return (
                title
                    .map(|t| format!("正在创建任务：{t}"))
                    .unwrap_or_else(|| "正在拆解并创建任务".into()),
                None,
            );
        }
        "taskupdate" => return ("正在更新任务状态与分工".into(), None),
        "tasklist" | "taskget" => return ("正在查看团队任务板".into(), None),
        "sendmessage" => return ("正在与团队成员沟通同步".into(), None),
        "teamfinish" => return ("正在汇总最终成果并提交验收".into(), None),
        "agenttemplates" => return ("正在查看可用角色模板".into(), None),
        "update_plan" => return ("正在更新执行步骤计划".into(), None),
        _ => {}
    }

    if lower.contains("read")
        || lower.contains("view")
        || lower.contains("list_dir")
        || lower == "ls"
        || lower.contains("inspect")
    {
        return match target_path {
            Some(p) => (format!("正在查看 {p}"), Some(p)),
            None => ("正在查看项目文件".into(), None),
        };
    }
    if lower.contains("edit")
        || lower.contains("write")
        || lower.contains("patch")
        || lower.contains("replace")
        || lower.contains("modify")
    {
        return match target_path {
            Some(p) => (format!("正在修改 {p}"), Some(p)),
            None => ("正在编写修改文件".into(), None),
        };
    }
    if (lower.contains("grep")
        || lower.contains("find")
        || lower.contains("glob")
        || lower.contains("search"))
        && !lower.contains("web")
    {
        return match query {
            Some(q) => (format!("正在搜索「{q}」"), Some(q)),
            None => ("正在搜索项目代码".into(), None),
        };
    }
    if lower.contains("bash")
        || lower.contains("exec")
        || lower.contains("shell")
        || lower.contains("terminal")
        || lower.contains("command")
    {
        return match cmd {
            Some(c) => (format!("正在运行：{c}"), Some(c)),
            None => ("正在执行终端命令".into(), None),
        };
    }
    if lower.contains("web") || lower.contains("fetch") || lower.contains("browser") {
        return match query {
            Some(q) => (format!("正在查阅资料：{q}"), Some(q)),
            None => ("正在查阅网页资料".into(), None),
        };
    }
    (format!("正在执行 {name}"), None)
}

struct RunningMemberGuard {
    set: Arc<Mutex<HashSet<String>>>,
    session_id: String,
}

impl Drop for RunningMemberGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.session_id);
        }
    }
}

fn conflict(msg: impl Into<String>) -> OrchestratorError {
    OrchestratorError::Store(StoreError::InvalidState(msg.into()))
}

fn store_conflict(msg: impl Into<String>) -> StoreError {
    StoreError::InvalidState(msg.into())
}

fn validate_text(raw: &str, max_chars: usize) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count == 0 || count > max_chars {
        return Err(store_conflict(format!(
            "Text must contain 1-{max_chars} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a == "."
        || b == "."
        || a.starts_with(&format!("{b}/"))
        || b.starts_with(&format!("{a}/"))
}

fn normalize_write_paths(raw_paths: &[String]) -> Result<Vec<String>, StoreError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_paths {
        let mut normalized = raw.trim().replace('\\', "/");
        while normalized.ends_with('/') {
            normalized.pop();
        }
        if let Some(stripped) = normalized.strip_prefix("./") {
            normalized = stripped.to_string();
        }
        if normalized.is_empty()
            || normalized.starts_with('/')
            || normalized.contains(':')
            || normalized.split('/').any(|seg| seg == "..")
            || normalized.contains('*')
            || normalized.contains('?')
        {
            return Err(store_conflict(
                "writePaths must be workspace-relative files or directories, without globs",
            ));
        }
        let lower = normalized.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    Ok(out)
}

fn is_local_base_url(base_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    matches!(
        parsed.host_str().unwrap_or(""),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    )
}

fn parse_template_thinking(raw: &str) -> Option<ThinkingLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(ThinkingLevel::Off),
        "minimal" | "low" => Some(ThinkingLevel::Low),
        "medium" | "med" => Some(ThinkingLevel::Medium),
        "high" | "xhigh" | "max" => Some(ThinkingLevel::High),
        _ => None,
    }
}

fn task_is_ready(team: &PersistentAgentTeam, task: &PersistentTeamTask) -> bool {
    let deps_done = task.depends_on.iter().all(|dep_id| {
        team.tasks
            .iter()
            .any(|t| t.id == *dep_id && t.status == "completed")
    });
    if !deps_done {
        return false;
    }
    !team.tasks.iter().any(|other| {
        other.id != task.id
            && other.status == "in_progress"
            && other
                .write_paths
                .iter()
                .any(|a| task.write_paths.iter().any(|b| paths_overlap(a, b)))
    })
}

fn resolve_member_id(members: &[PersistentTeamMember], raw: &str) -> Option<String> {
    let key = raw.trim();
    if key.is_empty() {
        return None;
    }
    if let Some(m) = members.iter().find(|m| m.id == key) {
        return Some(m.id.clone());
    }
    if let Some(m) = members.iter().find(|m| m.name.eq_ignore_ascii_case(key)) {
        return Some(m.id.clone());
    }
    if key.eq_ignore_ascii_case("leader") {
        if let Some(m) = members.iter().find(|m| m.lead) {
            return Some(m.id.clone());
        }
    }
    None
}

fn push_message(
    team: &mut PersistentAgentTeam,
    from: impl Into<String>,
    to: impl Into<String>,
    content: &str,
    kind: &str,
    summary: Option<String>,
    task_id: Option<String>,
    artifacts: Option<Vec<Value>>,
) -> Result<String, StoreError> {
    let body = validate_text(content, MAX_TEAM_TEXT_LEN)?;
    let id = Uuid::new_v4().to_string();
    team.messages.push(PersistentTeamMessage {
        id: id.clone(),
        from: from.into(),
        to: to.into(),
        text: body,
        summary,
        task_id,
        artifacts,
        created_at: Utc::now().timestamp_millis(),
        kind: kind.to_string(),
        delivery: "pending".to_string(),
        delivered_at: None,
    });
    Ok(id)
}

fn push_info_message(
    team: &mut PersistentAgentTeam,
    from: impl Into<String>,
    to: impl Into<String>,
    content: &str,
    kind: &str,
    summary: Option<String>,
) -> Result<String, StoreError> {
    let body = validate_text(content, MAX_TEAM_TEXT_LEN)?;
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().timestamp_millis();
    team.messages.push(PersistentTeamMessage {
        id: id.clone(),
        from: from.into(),
        to: to.into(),
        text: body,
        summary,
        task_id: None,
        artifacts: None,
        created_at: now,
        kind: kind.to_string(),
        delivery: "delivered".to_string(),
        delivered_at: Some(now),
    });
    Ok(id)
}

fn claim_task_in_place(
    team: &mut PersistentAgentTeam,
    member_id: &str,
    task_id: &str,
) -> Result<(), StoreError> {
    let task_idx = team
        .tasks
        .iter()
        .position(|t| t.id == task_id)
        .ok_or_else(|| store_conflict("Unknown task"))?;
    let member_idx = team
        .members
        .iter()
        .position(|m| m.id == member_id)
        .ok_or_else(|| store_conflict("Unknown member"))?;

    let task = &team.tasks[task_idx];
    if task.status != "pending" {
        return Err(store_conflict(format!(
            "Task is already '{}' and cannot be claimed",
            task.status
        )));
    }
    if let Some(ref existing_owner) = task.owner {
        if existing_owner != member_id {
            return Err(store_conflict(format!(
                "Task is owned by another member ({existing_owner})"
            )));
        }
    }
    if let Some(dep_id) = task.depends_on.iter().find(|dep_id| {
        !team
            .tasks
            .iter()
            .any(|t| t.id == **dep_id && t.status == "completed")
    }) {
        let dep_title = team
            .tasks
            .iter()
            .find(|t| t.id == *dep_id)
            .map(|t| t.title.as_str())
            .unwrap_or(dep_id.as_str());
        return Err(store_conflict(format!(
            "Task is blocked by incomplete dependency: '{dep_title}' ({dep_id})"
        )));
    }
    if let Some(conflict_task) = team.tasks.iter().find(|other| {
        other.id != task.id
            && other.status == "in_progress"
            && other
                .write_paths
                .iter()
                .any(|a| task.write_paths.iter().any(|b| paths_overlap(a, b)))
    }) {
        return Err(store_conflict(format!(
            "Task is blocked by overlapping writePaths with in-progress task '{}' ({})",
            conflict_task.title, conflict_task.id
        )));
    }
    if let Some(active_task) = team
        .tasks
        .iter()
        .find(|t| t.owner.as_deref() == Some(member_id) && t.status == "in_progress")
    {
        return Err(store_conflict(format!(
            "Member already has an active in-progress task: '{}' ({})",
            active_task.title, active_task.id
        )));
    }

    let awaiting_model = team.members[member_idx].state == "awaiting_model";
    let member_is_lead = team.members[member_idx].lead;
    let task_title = team.tasks[task_idx].title.clone();
    let task_desc_preview = truncate_chars(&team.tasks[task_idx].description, 12_000);

    team.tasks[task_idx].owner = Some(member_id.to_string());
    // An explicit assignment reserves work without claiming it before model consent.
    if awaiting_model {
        return Ok(());
    }

    team.tasks[task_idx].status = "in_progress".to_string();
    team.tasks[task_idx].updated_at = Utc::now().timestamp_millis();
    team.members[member_idx].activated = true;
    if !member_is_lead {
        team.startup = None;
    }

    let assignment_text = format!(
        "Task {task_id}: {task_title}\n{task_desc_preview}\nUse TaskGet for the full objective and write scope."
    );
    push_message(
        team,
        "scheduler",
        member_id,
        &assignment_text,
        "assignment",
        Some(format!("开始处理：{task_title}")),
        Some(task_id.to_string()),
        None,
    )?;
    Ok(())
}

pub fn builtin_agent_templates() -> Vec<AgentTemplate> {
    vec![
        AgentTemplate {
            name: "general-purpose".into(),
            description: "General implementation and multi-step project work".into(),
            system_prompt: "Implement the assigned task, respect ownership boundaries and verify concrete outputs before reporting completion.".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::All,
            color: "green".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
        AgentTemplate {
            name: "explore".into(),
            description: "Read-only code exploration and architecture investigation".into(),
            system_prompt: "Investigate the assigned question using read and search tools. Cite file paths and evidence. Do not modify files or delegate to another agent.".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::Custom {
                names: vec![
                    "read_file".into(),
                    "grep".into(),
                    "glob".into(),
                    "ls".into(),
                    "environment_status".into(),
                ],
            },
            color: "blue".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
        AgentTemplate {
            name: "reviewer".into(),
            description: "Read-only review of correctness, security and regression risks".into(),
            system_prompt: "Review the assigned code. Report concrete issues ordered by severity, with paths, evidence and missing tests. Do not modify files. Do not claim tests were executed when they were not.".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::Custom {
                names: vec![
                    "read_file".into(),
                    "grep".into(),
                    "glob".into(),
                    "ls".into(),
                ],
            },
            color: "amber".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
        AgentTemplate {
            name: "ui-designer".into(),
            description: "界面实现：负责响应式布局、样式与交互细节".into(),
            system_prompt: "负责高质量前端页面布局、视觉呈现与交互实现，直接编辑文件并验证改动。".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::All,
            color: "blue".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
        AgentTemplate {
            name: "server-engineer".into(),
            description: "后端研发：负责接口、数据存储与核心业务".into(),
            system_prompt: "负责稳健的后端逻辑、接口与持久化设计，直接实现并跑通测试验证。".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::All,
            color: "cyan".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
        AgentTemplate {
            name: "qa-engineer".into(),
            description: "质量审查：负责只读检查、边界验证与安全审计".into(),
            system_prompt: "负责独立审查与验证交付质量、边界条件与安全风险，给出明确证据。".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::Custom {
                names: vec![
                    "read_file".into(),
                    "grep".into(),
                    "glob".into(),
                    "ls".into(),
                    "exec".into(),
                ],
            },
            color: "amber".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
        AgentTemplate {
            name: "data-analyst".into(),
            description: "数据分析：负责日志统计、指标分析与报告汇总".into(),
            system_prompt: "负责基于真实文件与数据生成清晰结论与可复现统计结果。".into(),
            model: None,
            thinking_level: None,
            tools: AgentTemplateTools::All,
            color: "purple".into(),
            scope: "builtin".into(),
            revision: 0,
            updated_at: 0,
        },
    ]
}

pub fn filter_team_tools(
    tools: Vec<AiToolDefinition>,
    template: Option<&AgentTemplate>,
) -> Vec<AiToolDefinition> {
    let Some(tpl) = template else {
        return tools;
    };
    match &tpl.tools {
        AgentTemplateTools::All => tools,
        AgentTemplateTools::None => tools
            .into_iter()
            .filter(|t| TEAM_COORDINATION_TOOLS.contains(&t.name.as_str()))
            .collect(),
        AgentTemplateTools::Custom { names } => {
            let mut allowed: HashSet<&str> = HashSet::new();
            for n in names {
                allowed.insert(n.as_str());
                // Map TypeScript/UI template tool aliases to Rust sandbox tool names.
                match n.as_str() {
                    "grep" => {
                        allowed.insert("search_files");
                    }
                    "glob" | "ls" => {
                        allowed.insert("list_files");
                    }
                    "edit" => {
                        allowed.insert("edit_file");
                    }
                    "exec" => {
                        allowed.insert("run_command");
                    }
                    "environment_status" => {
                        allowed.insert("git_status");
                        allowed.insert("pi_dive_observe");
                    }
                    "pi_dive" => {
                        allowed.insert("pi_dive_observe");
                        allowed.insert("pi_dive_run_task");
                        allowed.insert("pi_dive_task_status");
                        allowed.insert("pi_dive_tasks");
                        allowed.insert("pi_dive_act");
                        allowed.insert("pi_dive_decide");
                        allowed.insert("pi_dive_point");
                        allowed.insert("pi_dive_stop");
                        allowed.insert("pi_dive_set_mode");
                    }
                    "browser_open" | "browser_snapshot" | "browser_action" => {
                        allowed.insert("browser_inspect");
                    }
                    _ => {}
                }
            }
            tools
                .into_iter()
                .filter(|t| {
                    let name = t.name.as_str();
                    TEAM_COORDINATION_TOOLS.contains(&name)
                        || (allowed.contains(name) && !RESTRICTED_BYPASS_TOOLS.contains(&name))
                })
                .collect()
        }
    }
}

pub fn team_tool_definitions() -> Vec<AiToolDefinition> {
    vec![
        AiToolDefinition {
            name: "AgentTemplates".into(),
            description: "List effective reusable Agent role templates for this workspace, including instructions, model, effort and domain tool policy. User templates override same-name project templates, then builtin templates; shadowed entries are omitted. These are candidates, not a mandatory roster. Reuse suitable templates; create task-specific roles with Agent without templateName when none fit. Explicit user member/role assignments take precedence. Listing does not create a team or member.".into(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        },
        AiToolDefinition {
            name: "TeamCreate".into(),
            description: "Launch an independent project-level Agent Team when the user's actual intent is to perform a task using team collaboration, including natural-language requests. Mere keywords, quotes, negation or questions about the feature do not authorize launch. Creates a dedicated lead, shared board and durable mailboxes. The lead chooses and creates suitable teammates and assigns work asynchronously, even without configured templates. This chat is only the launcher, NOT a member: after success report the team ID and return to the user; do not call Agent/TaskCreate from this chat. Include all requirements, explicit member/role assignments, exclusive-roster constraints and model choices in objective.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "objective": { "type": "string", "minLength": 1, "maxLength": 20000 },
                    "name": { "type": "string", "minLength": 1, "maxLength": 80 }
                },
                "required": ["objective"]
            }),
        },
        AiToolDefinition {
            name: "Agent".into(),
            description: "Team lead: proactively create a persistent teammate whenever useful independent implementation, repair or verification needs capacity or expertise, at startup or later; do not wait for a user reminder. Reuse suitable retained members first, respect exclusive rosters and the 5-member limit including lead, and avoid duplicate roles without distinct work. Without templateName, role defines a task-specific member; no saved template or user setup is required. Optional templateName reuses a suitable configuration from AgentTemplates. Preserve explicit user member/role assignments; never replace a named template silently or bypass its tool limits. The user controls model policy: shared mode enforces the Leader model; manual mode creates an awaiting_model member that cannot run before user confirmation. Assign its first task as pending and continue independent work. Returns immediately; create and explicitly assign the first task with TaskCreate/TaskUpdate so work can start.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "minLength": 1, "maxLength": 80 },
                    "role": { "type": "string", "minLength": 1, "maxLength": 20000 },
                    "templateName": { "type": "string" },
                    "model": {
                        "type": "object",
                        "properties": {
                            "provider": { "type": "string" },
                            "id": { "type": "string" }
                        },
                        "required": ["provider", "id"]
                    },
                    "thinkingLevel": {
                        "type": "string",
                        "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"]
                    }
                },
                "required": ["name", "role"]
            }),
        },
        AiToolDefinition {
            name: "TaskCreate".into(),
            description: "Create a shared team task for real deliverables throughout research, implementation, repair and verification. Lead should explicitly assign every teammate's first task and give suitable retained members owned follow-up tasks instead of taking over after research. Include concrete output and acceptance criteria; coding assignments require direct file edits, changed paths and check results. Declare dependency task IDs and disjoint workspace-relative writePaths (files/directories, no globs). Prefer explicit owners for specialized work: unowned tasks can be auto-claimed by any activated idle teammate.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "minLength": 1, "maxLength": 500 },
                    "description": { "type": "string", "minLength": 1, "maxLength": 20000 },
                    "owner": { "type": "string", "description": "Member ID or member name (e.g., 'ui', 'qa', 'lead')" },
                    "dependsOn": { "type": "array", "items": { "type": "string" }, "maxItems": 100 },
                    "writePaths": { "type": "array", "items": { "type": "string" }, "maxItems": 50 }
                },
                "required": ["title", "description"]
            }),
        },
        AiToolDefinition {
            name: "TaskList".into(),
            description: "Read the current team's shared task board and member IDs, including pending, in-progress, failed and completed tasks. This does not claim a task or wake another agent.".into(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        },
        AiToolDefinition {
            name: "TaskGet".into(),
            description: "Read one task in your own team, including its detailed objective, dependencies, owner, write scope and result.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" }
                },
                "required": ["taskId"]
            }),
        },
        AiToolDefinition {
            name: "TaskUpdate".into(),
            description: "Update a shared task. Only the lead can reassign pending tasks, change dependencies or reopen failed tasks. Only the owner or lead can complete/fail a claimed task; result must contain concrete output and verification evidence. in_progress claims atomically and rejects unmet dependencies, scope conflicts and busy owners. Never mark a task complete just because you sent a message.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "owner": { "type": "string", "description": "Member ID or member name (e.g., 'ui', 'qa', 'lead')" },
                    "status": {
                        "type": "string",
                        "enum": ["pending", "in_progress", "completed", "failed"]
                    },
                    "result": { "type": "string", "minLength": 1, "maxLength": 20000 },
                    "dependsOn": { "type": "array", "items": { "type": "string" }, "maxItems": 100 }
                },
                "required": ["taskId"]
            }),
        },
        AiToolDefinition {
            name: "SendMessage".into(),
            description: "Send a real durable message to a member ID, member name (e.g., 'lead', 'ui', 'qa'), or 'all' for broadcast. Sender is derived from your session. Idle recipients are automatically woken; busy recipients receive mail on their next turn. Ordinary assistant text does NOT reach teammates. Avoid acknowledgement loops and do not send wrap-up/farewell messages right before TeamFinish; send only actionable information.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "recipient": { "type": "string", "description": "Member ID, member name, or 'all'" },
                    "text": { "type": "string", "minLength": 1, "maxLength": 20000 },
                    "summary": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 1000,
                        "description": "Plain-language user-facing summary: 1-2 short sentences describing progress or blockers; retain technical details in text."
                    }
                },
                "required": ["recipient", "text"]
            }),
        },
        AiToolDefinition {
            name: "TeamFinish".into(),
            description: "Lead acceptance submission: submit team deliverables for user acceptance only after every task is completed, teammates are idle, and pending mail has been delivered. Inspect and integrate actual outputs and run appropriate checks first. Supply the final result with concrete acceptance evidence. The team enters awaiting_review so the user can approve or request revisions.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "result": { "type": "string", "minLength": 1, "maxLength": 20000 }
                },
                "required": ["result"]
            }),
        },
    ]
}

pub fn extract_team_command_goal(prompt: &str) -> Option<String> {
    let trimmed = prompt.trim();
    if trimmed == "/team" {
        return Some(String::new());
    }
    let rest = trimmed.strip_prefix("/team")?;
    let first = rest.chars().next()?;
    if first.is_whitespace() {
        Some(rest.trim().to_string())
    } else {
        None
    }
}

pub fn is_explicit_team_launch(prompt: &str, extra_skill_ids: &[String]) -> bool {
    extra_skill_ids.iter().any(|s| s == "team") || extract_team_command_goal(prompt).is_some()
}

impl Orchestrator {
    // ---- Agent Templates ----

    pub fn list_all_agent_templates(&self, workspace_id: &str) -> Vec<AgentTemplate> {
        let mut list = self
            .store
            .list_saved_agent_templates(Some(workspace_id))
            .unwrap_or_default();
        list.extend(builtin_agent_templates());
        list
    }

    pub fn effective_agent_templates(&self, workspace_id: &str) -> Vec<AgentTemplate> {
        let mut all = self.list_all_agent_templates(workspace_id);
        let priority = |scope: &str| match scope {
            "user" => 0u8,
            "project" => 1u8,
            _ => 2u8,
        };
        all.sort_by(|a, b| {
            priority(&a.scope)
                .cmp(&priority(&b.scope))
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut seen = HashSet::new();
        let mut effective = Vec::new();
        for tpl in all {
            if seen.insert(tpl.name.clone()) {
                effective.push(tpl);
            }
        }
        effective
    }

    pub fn resolve_agent_template(
        &self,
        workspace_id: &str,
        name: &str,
    ) -> Result<AgentTemplate, OrchestratorError> {
        self.effective_agent_templates(workspace_id)
            .into_iter()
            .find(|t| t.name == name)
            .ok_or_else(|| {
                OrchestratorError::Store(StoreError::NotFound(format!(
                    "Unknown Agent template: {name}"
                )))
            })
    }

    // ---- Model Resolution Helpers ----

    pub fn model_ref_for_profile_id(&self, profile_id: &str) -> Option<ModelRef> {
        let profile = self
            .official
            .resolve_profile_by_id(profile_id)
            .or_else(|| self.store.get_model(profile_id).ok())
            .or_else(|| self.store.get_default_model().ok())?;
        Some(ModelRef {
            provider: model_provider_label(&profile),
            id: profile.model_id,
        })
    }

    pub fn resolve_model_ref(&self, mref: &ModelRef) -> Result<ModelProfile, OrchestratorError> {
        if is_official_provider(&mref.provider) {
            return self
                .official
                .resolve_model_ref(&mref.provider, &mref.id)
                .ok_or_else(|| {
                    conflict("模型不可用或未完成认证，请重新选择已配置的模型")
                });
        }
        let models = self.store.list_models()?;
        if let Some(m) = models.into_iter().find(|m| {
            m.model_id == mref.id
                && (model_provider_label(m) == mref.provider || m.name == mref.provider)
        }) {
            let authenticated = m.provider == ProviderKind::Demo
                || m.has_api_key
                || is_local_base_url(&m.base_url);
            if authenticated {
                return Ok(m);
            }
        }
        Err(conflict("模型不可用或未完成认证，请重新选择已配置的模型"))
    }

    // ---- Team Scheduler Lifecycle ----

    pub fn spawn_team_scheduler(
        &self,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        self.team_runtime
            .scheduler_started
            .store(true, Ordering::SeqCst);
        let orch = self.clone();
        let internal_shutdown = self.team_runtime.scheduler_shutdown.clone();
        let notify = self.team_runtime.scheduler_notify.clone();
        tokio::spawn(async move {
            loop {
                if shutdown.is_cancelled() || internal_shutdown.is_cancelled() {
                    break;
                }
                let has_active = orch.tick_team_scheduler();
                let wait = if has_active {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(2_500)
                };
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = internal_shutdown.cancelled() => break,
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        })
    }

    pub fn notify_team_scheduler(&self) {
        if !self
            .team_runtime
            .scheduler_started
            .swap(true, Ordering::SeqCst)
        {
            if tokio::runtime::Handle::try_current().is_ok() {
                let shutdown = self.team_runtime.scheduler_shutdown.clone();
                let _ = self.spawn_team_scheduler(shutdown);
            } else {
                self.team_runtime
                    .scheduler_started
                    .store(false, Ordering::SeqCst);
            }
        }
        self.team_runtime.scheduler_notify.notify_one();
    }

    pub fn stop_team_scheduler(&self) {
        self.team_runtime.scheduler_shutdown.cancel();
    }

    pub fn tick_team_scheduler(&self) -> bool {
        if self.team_runtime.scheduler_shutdown.is_cancelled() {
            return false;
        }
        let Ok(teams) = self.store.list_persistent_teams(None) else {
            return false;
        };
        let mut active_count = 0usize;
        for team in teams {
            if team.status != "running" {
                continue;
            }
            if team
                .model_policy
                .as_ref()
                .map(|p| p.awaiting_configuration)
                .unwrap_or(false)
            {
                continue;
            }
            active_count += 1;
            let lead_ok = self
                .store
                .get_session(&team.session_id)
                .map(|s| !s.archived)
                .unwrap_or(false);
            if !lead_ok {
                let _ = self.team_stop(&team.id);
                continue;
            }
            for member in &team.members {
                if matches!(
                    member.state.as_str(),
                    "error" | "awaiting_model" | "stopped"
                ) {
                    continue;
                }
                {
                    let mut running = self.team_runtime.running_members.lock().unwrap();
                    if !running.insert(member.session_id.clone()) {
                        continue;
                    }
                }
                let orch = self.clone();
                let tid = team.id.clone();
                let mid = member.id.clone();
                let m_sid = member.session_id.clone();
                let running_set = self.team_runtime.running_members.clone();
                tokio::spawn(async move {
                    let _guard = RunningMemberGuard {
                        set: running_set,
                        session_id: m_sid,
                    };
                    orch.pump_team_member(&tid, &mid).await;
                });
            }
        }
        active_count > 0
    }

    // ---- Query & Enrich ----

    pub fn team_list(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<PersistentTeamSummary>, OrchestratorError> {
        let mut summaries: Vec<PersistentTeamSummary> = self
            .store
            .list_persistent_teams(Some(workspace_id))?
            .into_iter()
            .filter_map(|team| {
                let ws_id = team.workspace_id.clone().or_else(|| {
                    self.store
                        .get_session(&team.session_id)
                        .ok()
                        .map(|s| s.workspace_id)
                })?;
                if ws_id != workspace_id {
                    return None;
                }
                Some(PersistentTeamSummary {
                    id: team.id,
                    session_id: team.session_id,
                    workspace_id: ws_id,
                    source_session_id: team.source_session_id,
                    name: team.name,
                    status: team.status,
                    created_at: team.created_at,
                    archived: false,
                })
            })
            .collect();
        summaries.sort_by(|a, b| {
            let a_active = matches!(a.status.as_str(), "running" | "awaiting_review" | "paused") as u8;
            let b_active = matches!(b.status.as_str(), "running" | "awaiting_review" | "paused") as u8;
            b_active
                .cmp(&a_active)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(summaries)
    }

    pub fn team_get(
        &self,
        id_or_session_id: &str,
        revision: Option<u64>,
    ) -> Result<Option<PersistentAgentTeam>, OrchestratorError> {
        let Some(mut team) = self.store.get_persistent_team(id_or_session_id)? else {
            return Ok(None);
        };
        if let Some(rev) = revision {
            return Ok(self.store.get_persistent_team_history(&team.id, rev)?);
        }
        self.enrich_team_live_state(&mut team);
        Ok(Some(team))
    }

    fn enrich_team_live_state(&self, team: &mut PersistentAgentTeam) {
        let awaiting_cfg = team
            .model_policy
            .as_ref()
            .map(|p| p.awaiting_configuration)
            .unwrap_or(false);
        let team_ws = team.workspace_id.clone().unwrap_or_default();
        for member in &mut team.members {
            member.activity = None;
            member.pending_approvals = None;
            let mut member_ws = team_ws.clone();
            if let Ok(sess) = self.store.get_session(&member.session_id) {
                if member_ws.is_empty() {
                    member_ws = sess.workspace_id.clone();
                }
                member.cost_usd = sess.spent_usd;
                member.total_tokens = sess.total_input_tokens
                    + sess.total_output_tokens
                    + sess.total_cache_read_tokens
                    + sess.total_cache_write_tokens;
                if let Some(mref) = self.model_ref_for_profile_id(&sess.model_profile_id) {
                    member.model = Some(mref);
                }
                member.thinking_level = Some(sess.thinking_level.as_str().to_string());
            }
            if team.status == "completed" || team.status == "stopped" {
                member.state = "stopped".to_string();
                self.team_runtime.clear_activity(&member.session_id);
                continue;
            }
            if member.state == "awaiting_model" || awaiting_cfg {
                continue;
            }
            let raw_approvals = self
                .store
                .list_pending_approvals(&member.session_id)
                .unwrap_or_default();
            if !raw_approvals.is_empty() {
                member.state = "awaiting_approval".to_string();
                let approvals: Vec<PersistentTeamApproval> = raw_approvals
                    .iter()
                    .map(|a| {
                        let ts = a.created_at.timestamp_millis();
                        let is_pi_dive = a.tool_name.starts_with("pi_dive")
                            || a.tool_name.starts_with("desktop_");
                        let capabilities = if is_pi_dive {
                            vec![json!({ "type": "pi.dive", "action": a.tool_name })]
                        } else {
                            vec![json!({ "type": "process.exec", "executable": a.tool_name, "args": [] })]
                        };
                        PersistentTeamApproval {
                            id: a.id.clone(),
                            session_id: a.session_id.clone(),
                            workspace_id: member_ws.clone(),
                            tool_call_id: a.id.clone(),
                            risk: "medium".to_string(),
                            summary: a.summary.clone(),
                            capabilities,
                            status: a.status.as_str().to_string(),
                            created_at: ts,
                            expires_at: ts + 300_000,
                            decided_at: None,
                            decided_by: None,
                        }
                    })
                    .collect();
                if let Some(first) = approvals.first() {
                    member.activity = Some(PersistentTeamMemberActivity {
                        kind: "approval".to_string(),
                        label: format!("等待你确认：{}", truncate_chars(&first.summary, 90)),
                        detail: Some(truncate_chars(&first.summary, 400)),
                        tool_name: None,
                        updated_at: first.created_at,
                    });
                }
                member.pending_approvals = Some(approvals);
            } else if self.is_session_active(&member.session_id) {
                member.state = "working".to_string();
                member.activity = self
                    .team_runtime
                    .get_activity(&member.session_id)
                    .or_else(|| {
                        Some(PersistentTeamMemberActivity {
                            kind: "thinking".to_string(),
                            label: "正在思考推进".to_string(),
                            detail: None,
                            tool_name: None,
                            updated_at: Utc::now().timestamp_millis(),
                        })
                    });
            } else {
                self.team_runtime.clear_activity(&member.session_id);
            }
        }
    }

    pub fn get_team_member_for_session(
        &self,
        session_id: &str,
    ) -> Option<(PersistentAgentTeam, PersistentTeamMember)> {
        let team = self.team_get(session_id, None).ok().flatten()?;
        let member = team
            .members
            .iter()
            .find(|m| m.session_id == session_id)?
            .clone();
        Some((team, member))
    }

    fn require_actor_with_policy(
        &self,
        session_id: &str,
        allow_paused: bool,
    ) -> Result<(PersistentAgentTeam, PersistentTeamMember), OrchestratorError> {
        let team = self
            .team_get(session_id, None)?
            .ok_or_else(|| conflict("Create a team first with TeamCreate"))?;
        let member = team
            .members
            .iter()
            .find(|m| m.session_id == session_id)
            .cloned()
            .ok_or_else(|| conflict("Team tools require an authenticated member execution session"))?;
        if team.status != "running" && !(allow_paused && team.status == "paused") {
            return Err(conflict("Team is no longer running"));
        }
        if team
            .model_policy
            .as_ref()
            .map(|p| p.awaiting_configuration)
            .unwrap_or(false)
            || member.state == "awaiting_model"
        {
            return Err(conflict("请先在团队页面确认模型分配"));
        }
        let parent = self.store.get_session(&team.session_id)?;
        if parent.archived {
            return Err(conflict("Team conversation is archived or missing"));
        }
        Ok((team, member))
    }

    fn require_actor(
        &self,
        session_id: &str,
    ) -> Result<(PersistentAgentTeam, PersistentTeamMember), OrchestratorError> {
        self.require_actor_with_policy(session_id, false)
    }

    fn require_lead_with_policy(
        &self,
        session_id: &str,
        allow_paused: bool,
    ) -> Result<(PersistentAgentTeam, PersistentTeamMember), OrchestratorError> {
        let (team, member) = self.require_actor_with_policy(session_id, allow_paused)?;
        if !member.lead {
            return Err(conflict("Only the team lead can perform this action"));
        }
        Ok((team, member))
    }

    fn require_lead(
        &self,
        session_id: &str,
    ) -> Result<(PersistentAgentTeam, PersistentTeamMember), OrchestratorError> {
        self.require_lead_with_policy(session_id, false)
    }

    // ---- Team Mutations ----

    #[allow(clippy::too_many_arguments)]
    pub fn team_start(
        &self,
        source_session_id: &str,
        objective: &str,
        name: Option<&str>,
        enqueue: bool,
        action_id: &str,
        artifacts: Vec<Value>,
        prepare_models: bool,
        source_model: Option<ModelRef>,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        if self.store.get_persistent_team(source_session_id)?.is_some() {
            return Err(conflict("Team members cannot create nested teams"));
        }
        let launch_id = format!("{source_session_id}:{action_id}");
        if let Some(existing) = self.store.find_persistent_team_by_launch_id(&launch_id)? {
            return Ok(existing);
        }
        if artifacts.len() > MAX_TEAM_ARTIFACTS {
            return Err(conflict(format!(
                "A team launch supports at most {MAX_TEAM_ARTIFACTS} attachments"
            )));
        }
        let objective = validate_text(objective, MAX_TEAM_TEXT_LEN)?;
        let team_name = match name {
            Some(raw) if !raw.trim().is_empty() => validate_text(raw, 80)?,
            _ => "Agent Team".to_string(),
        };

        let parent = self.store.get_session(source_session_id)?;
        if parent.archived {
            return Err(conflict("Conversation is missing or archived"));
        }

        let lead_model_profile_id = if let Some(ref mref) = source_model {
            self.resolve_model_ref(mref)?.id
        } else {
            parent.model_profile_id.clone()
        };
        let lead_model_ref = self
            .model_ref_for_profile_id(&lead_model_profile_id)
            .unwrap_or(ModelRef {
                provider: "demo".into(),
                id: "demo-local".into(),
            });

        let lead_session = self.store.create_session(
            &parent.workspace_id,
            Some(&format!("{team_name} / Lead")),
            &lead_model_profile_id,
            parent.sandbox_policy,
            parent.approval_policy,
        )?;
        let _ = self
            .store
            .update_session_thinking(&lead_session.id, parent.thinking_level);
        if parent.budget_usd.is_some() {
            let _ = self
                .store
                .set_session_budget(&lead_session.id, parent.budget_usd);
        }

        let now = Utc::now().timestamp_millis();
        let lead = PersistentTeamMember {
            id: "lead".to_string(),
            name: "Lead".to_string(),
            role: "Decompose, delegate, integrate and verify the final result".to_string(),
            template: None,
            model: Some(lead_model_ref.clone()),
            pending_model: None,
            thinking_level: Some(parent.thinking_level.as_str().to_string()),
            session_id: lead_session.id.clone(),
            delivery_id: None,
            lead: true,
            activated: true,
            state: "idle".to_string(),
            error: None,
            cost_usd: 0.0,
            total_tokens: 0,
            activity: None,
            pending_approvals: None,
        };

        let mut team = PersistentAgentTeam {
            id: Uuid::new_v4().to_string(),
            session_id: lead.session_id.clone(),
            workspace_id: Some(parent.workspace_id),
            source_session_id: Some(source_session_id.to_string()),
            launch_id: Some(launch_id),
            name: team_name,
            objective: objective.clone(),
            revision: 1,
            status: "running".to_string(),
            created_at: now,
            updated_at: now,
            members: vec![lead],
            ended_at: None,
            paused_at: None,
            review_requested_at: None,
            review_feedback: None,
            tasks: vec![],
            messages: vec![],
            model_policy: if prepare_models {
                Some(TeamModelPolicy {
                    mode: "shared".to_string(),
                    awaiting_configuration: true,
                    version: 0,
                    source_model: lead_model_ref,
                })
            } else {
                None
            },
            startup: None,
            result: None,
        };

        if enqueue {
            team.startup = Some(TeamStartupState { reminders: 0 });
            let msg_artifacts = if artifacts.is_empty() {
                None
            } else {
                Some(artifacts)
            };
            push_message(
                &mut team,
                "user",
                "lead",
                &objective,
                "system",
                None,
                None,
                msg_artifacts,
            )?;
        }

        self.store.create_persistent_team(&team)?;
        self.notify_team_scheduler();
        Ok(team)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn team_add_member(
        &self,
        session_id: &str,
        name: &str,
        role: &str,
        action_id: &str,
        template_name: Option<&str>,
        explicit_model: Option<ModelRef>,
        explicit_thinking: Option<&str>,
    ) -> Result<PersistentTeamMember, OrchestratorError> {
        let (team, _) = self.require_lead(session_id)?;
        if let Some(prev) = self
            .store
            .get_persistent_team_action::<PersistentTeamMember>(&team.id, action_id)?
        {
            return Ok(prev);
        }

        let name = validate_text(name, 80)?;
        let role = validate_text(role, MAX_TEAM_TEXT_LEN)?;
        if team.members.len() >= MAX_TEAM_MEMBERS {
            return Err(conflict(format!(
                "A team supports at most {MAX_TEAM_MEMBERS} members including the lead"
            )));
        }
        if team
            .members
            .iter()
            .any(|m| m.name.eq_ignore_ascii_case(&name))
        {
            return Err(conflict("Member names must be unique"));
        }

        let parent = self.store.get_session(session_id)?;
        let template = match template_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(tname) => Some(self.resolve_agent_template(&parent.workspace_id, tname)?),
            None => None,
        };

        let leader = team
            .members
            .iter()
            .find(|m| m.lead)
            .ok_or_else(|| conflict("Team lead missing"))?;
        let parent_mref = self
            .model_ref_for_profile_id(&parent.model_profile_id)
            .unwrap_or(ModelRef {
                provider: "demo".into(),
                id: "demo-local".into(),
            });

        let desired_mref = if team.model_policy.is_some() {
            leader
                .pending_model
                .clone()
                .or_else(|| leader.model.clone())
                .unwrap_or(parent_mref.clone())
        } else {
            explicit_model
                .or_else(|| template.as_ref().and_then(|t| t.model.clone()))
                .unwrap_or(parent_mref.clone())
        };

        let model_profile_id = if desired_mref == parent_mref {
            parent.model_profile_id.clone()
        } else {
            self.resolve_model_ref(&desired_mref)?.id
        };

        let thinking = explicit_thinking
            .and_then(parse_template_thinking)
            .or_else(|| {
                template
                    .as_ref()
                    .and_then(|t| t.thinking_level.as_deref())
                    .and_then(parse_template_thinking)
            })
            .unwrap_or(parent.thinking_level);

        let member_session = self.store.create_session(
            &parent.workspace_id,
            Some(&format!("{} / {}", team.name, name)),
            &model_profile_id,
            parent.sandbox_policy,
            parent.approval_policy,
        )?;
        let _ = self
            .store
            .update_session_thinking(&member_session.id, thinking);
        if parent.budget_usd.is_some() {
            let _ = self
                .store
                .set_session_budget(&member_session.id, parent.budget_usd);
        }

        // Re-verify lead authority before committing.
        self.require_lead(session_id)?;

        let member_session_id = member_session.id.clone();
        let thinking_str = thinking.as_str().to_string();
        let created_member = self.store.change_persistent_team(
            &team.id,
            Some(action_id),
            |current| {
                if current.members.len() >= MAX_TEAM_MEMBERS {
                    return Err(store_conflict(format!(
                        "A team supports at most {MAX_TEAM_MEMBERS} members including the lead"
                    )));
                }
                if current
                    .members
                    .iter()
                    .any(|m| m.name.eq_ignore_ascii_case(&name))
                {
                    return Err(store_conflict("Member names must be unique"));
                }
                let policy_mode = current.model_policy.as_ref().map(|p| p.mode.as_str());
                let state = if policy_mode == Some("manual") {
                    "awaiting_model".to_string()
                } else {
                    "idle".to_string()
                };
                let pending_model = if policy_mode == Some("shared") {
                    let cur_leader = current.members.iter().find(|m| m.lead);
                    cur_leader
                        .and_then(|l| l.pending_model.clone().or_else(|| l.model.clone()))
                        .or_else(|| Some(desired_mref.clone()))
                } else {
                    None
                };

                let member = PersistentTeamMember {
                    id: Uuid::new_v4().to_string(),
                    name: name.clone(),
                    role: role.clone(),
                    template: template.clone(),
                    model: Some(desired_mref.clone()),
                    pending_model,
                    thinking_level: Some(thinking_str.clone()),
                    session_id: member_session_id.clone(),
                    delivery_id: None,
                    lead: false,
                    activated: false,
                    state: state.clone(),
                    error: None,
                    cost_usd: 0.0,
                    total_tokens: 0,
                    activity: None,
                    pending_approvals: None,
                };
                current.members.push(member.clone());

                if current.model_policy.is_some() {
                    let is_awaiting = state == "awaiting_model";
                    let notice_text = if is_awaiting {
                        format!(
                            "Created member {name}. Waiting for the user to assign a model. Assign its first task with pending status and continue independent work; do not poll or replace this member."
                        )
                    } else {
                        format!("Created member {name}. Assign its first task.")
                    };
                    let summary = if is_awaiting {
                        format!("{name}：等待你选择模型，确认后开始工作。")
                    } else {
                        format!("{name}：已加入团队，等待分配任务。")
                    };
                    // Record informational timeline activity without queuing a redundant
                    // scheduler -> lead wake-up turn (lead already receives the created
                    // member payload directly in the Agent tool result).
                    push_info_message(
                        current,
                        "scheduler",
                        "lead",
                        &notice_text,
                        "system",
                        Some(summary),
                    )?;
                }
                Ok(member)
            },
        )?;

        self.notify_team_scheduler();
        Ok(created_member)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn team_create_task(
        &self,
        session_id: &str,
        title: &str,
        description: &str,
        owner: Option<&str>,
        depends_on: Vec<String>,
        write_paths: Vec<String>,
        action_id: &str,
    ) -> Result<PersistentTeamTask, OrchestratorError> {
        let (team, actor) = self.require_actor(session_id)?;
        let title = validate_text(title, 500)?;
        let description = validate_text(description, MAX_TEAM_TEXT_LEN)?;
        let owner_opt = owner.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let normalized_paths = normalize_write_paths(&write_paths)?;

        let task = self.store.change_persistent_team(
            &team.id,
            Some(action_id),
            |current| {
                if current.tasks.len() >= MAX_TEAM_TASKS {
                    return Err(store_conflict(format!(
                        "A team supports at most {MAX_TEAM_TASKS} tasks"
                    )));
                }
                let resolved_owner = if let Some(ref own) = owner_opt {
                    if !actor.lead {
                        return Err(store_conflict("Only the lead can assign a task to a member"));
                    }
                    let matched = resolve_member_id(&current.members, own)
                        .ok_or_else(|| store_conflict("Unknown owner"))?;
                    Some(matched)
                } else {
                    None
                };
                let mut dep_seen = HashSet::new();
                let mut deps = Vec::new();
                for d in &depends_on {
                    if !current.tasks.iter().any(|t| t.id == *d) {
                        return Err(store_conflict("Unknown dependency"));
                    }
                    if dep_seen.insert(d.clone()) {
                        deps.push(d.clone());
                    }
                }
                let now = Utc::now().timestamp_millis();
                let task = PersistentTeamTask {
                    id: Uuid::new_v4().to_string(),
                    title: title.clone(),
                    description: description.clone(),
                    status: "pending".to_string(),
                    owner: resolved_owner,
                    depends_on: deps,
                    write_paths: normalized_paths.clone(),
                    result: None,
                    created_at: now,
                    updated_at: now,
                };
                current.tasks.push(task.clone());
                Ok(task)
            },
        )?;

        self.notify_team_scheduler();
        Ok(task)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn team_update_task(
        &self,
        session_id: &str,
        task_id: &str,
        owner: Option<&str>,
        status: Option<&str>,
        result: Option<&str>,
        depends_on: Option<Vec<String>>,
        action_id: &str,
    ) -> Result<PersistentTeamTask, OrchestratorError> {
        let (team, actor) = self.require_actor(session_id)?;
        let owner_opt = owner.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let status_opt = status.map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned);
        let result_opt = result.map(ToOwned::to_owned);

        let updated = self.store.change_persistent_team(
            &team.id,
            Some(action_id),
            |current| {
                let task_idx = current
                    .tasks
                    .iter()
                    .position(|t| t.id == task_id)
                    .ok_or_else(|| store_conflict("Unknown task"))?;
                if status_opt.as_deref() == Some("cancelled") {
                    return Err(store_conflict("Only stopping the team cancels tasks"));
                }
                let cur_owner = current.tasks[task_idx].owner.clone();
                if !actor.lead && cur_owner.as_deref() != Some(actor.id.as_str()) {
                    return Err(store_conflict("Only the owner or lead can update a task"));
                }

                if let Some(ref next_owner) = owner_opt {
                    let resolved = resolve_member_id(&current.members, next_owner);
                    if !actor.lead
                        || current.tasks[task_idx].status != "pending"
                        || resolved.is_none()
                    {
                        return Err(store_conflict(
                            "Only the lead may reassign a pending task to an existing member",
                        ));
                    }
                    current.tasks[task_idx].owner = resolved;
                }

                if let Some(ref next_deps) = depends_on {
                    if !actor.lead || current.tasks[task_idx].status != "pending" {
                        return Err(store_conflict(
                            "Only the lead may change dependencies of pending tasks",
                        ));
                    }
                    let mut dedup = Vec::new();
                    let mut seen = HashSet::new();
                    for d in next_deps {
                        if !current.tasks.iter().any(|t| t.id == *d) {
                            return Err(store_conflict("Unknown dependency"));
                        }
                        if seen.insert(d.clone()) {
                            dedup.push(d.clone());
                        }
                    }
                    // Cycle detection via DFS
                    let mut dep_map: HashMap<&str, Vec<&str>> = HashMap::new();
                    for t in &current.tasks {
                        if t.id == task_id {
                            dep_map.insert(t.id.as_str(), dedup.iter().map(String::as_str).collect());
                        } else {
                            dep_map.insert(
                                t.id.as_str(),
                                t.depends_on.iter().map(String::as_str).collect(),
                            );
                        }
                    }
                    fn has_cycle<'a>(
                        target: &'a str,
                        cur: &'a str,
                        map: &HashMap<&'a str, Vec<&'a str>>,
                        visited: &mut HashSet<&'a str>,
                    ) -> bool {
                        if cur == target {
                            return true;
                        }
                        if !visited.insert(cur) {
                            return false;
                        }
                        map.get(cur)
                            .map(|nexts| nexts.iter().any(|n| has_cycle(target, n, map, visited)))
                            .unwrap_or(false)
                    }
                    if dedup
                        .iter()
                        .any(|d| has_cycle(task_id, d.as_str(), &dep_map, &mut HashSet::new()))
                    {
                        return Err(store_conflict("Dependency cycle"));
                    }
                    current.tasks[task_idx].depends_on = dedup;
                }

                match status_opt.as_deref() {
                    Some("in_progress") => {
                        let claimer = current.tasks[task_idx]
                            .owner
                            .clone()
                            .unwrap_or_else(|| actor.id.clone());
                        if current.tasks[task_idx].status == "in_progress"
                            && current.tasks[task_idx].owner.as_deref() == Some(claimer.as_str())
                        {
                            // Idempotent no-op when scheduler or actor already claimed this task.
                            return Ok(current.tasks[task_idx].clone());
                        }
                        claim_task_in_place(current, &claimer, task_id)?;
                    }
                    Some(end_status @ ("completed" | "failed")) => {
                        if current.tasks[task_idx].status != "in_progress" {
                            return Err(store_conflict("Only a claimed task can be finished"));
                        }
                        let res_text = validate_text(
                            result_opt.as_deref().unwrap_or(""),
                            MAX_TEAM_TEXT_LEN,
                        )?;
                        current.tasks[task_idx].result = Some(res_text.clone());
                        current.tasks[task_idx].status = end_status.to_string();
                        if !actor.lead {
                            let task_title = current.tasks[task_idx].title.clone();
                            let guidance = if end_status == "failed" {
                                "Route diagnosis and repair to the responsible teammate or a suitable specialist; do not automatically take over the failed work."
                            } else {
                                "Assign the next implementation, repair or verification task to a suitable retained teammate, or create a member if capacity or expertise is missing. Research completion is not project completion."
                            };
                            let msg_body = format!(
                                "{task_title}: {end_status}\n{}\nFull result: TaskGet {task_id}\nCollaboration checkpoint: inspect this result against the team objective and refresh TaskList. {guidance} If useful work remains, delegate it before starting substantial local work. If the objective is satisfied, verify the actual deliverables before TeamFinish. Do not invent extra work or send acknowledgement-only messages.",
                                truncate_chars(&res_text, 18_000)
                            );
                            let summary = if end_status == "completed" {
                                format!("已完成：{task_title}。结果已交给负责人检查。")
                            } else {
                                format!("未能完成：{task_title}。需要负责人安排排查。")
                            };
                            push_message(
                                current,
                                actor.id.clone(),
                                "lead",
                                &msg_body,
                                "result",
                                Some(summary),
                                Some(task_id.to_string()),
                                None,
                            )?;
                        }
                    }
                    Some("pending") => {
                        if !actor.lead || current.tasks[task_idx].status != "failed" {
                            return Err(store_conflict("Only the lead may reopen a failed task"));
                        }
                        current.tasks[task_idx].status = "pending".to_string();
                        current.tasks[task_idx].result = None;
                    }
                    _ => {}
                }

                current.tasks[task_idx].updated_at = Utc::now().timestamp_millis();
                Ok(current.tasks[task_idx].clone())
            },
        )?;

        self.notify_team_scheduler();
        Ok(updated)
    }

    pub fn team_send_message(
        &self,
        session_id: &str,
        recipient: &str,
        content: &str,
        action_id: &str,
        from_user: bool,
        summary: Option<&str>,
    ) -> Result<Vec<String>, OrchestratorError> {
        let (team, actor) = if from_user {
            self.require_lead_with_policy(session_id, true)?
        } else {
            self.require_actor(session_id)?
        };
        let recipient = recipient.trim().to_string();
        let summary_opt = match summary {
            Some(s) if !s.trim().is_empty() => Some(validate_text(s, 1_000)?),
            _ => None,
        };
        let body = validate_text(content, MAX_TEAM_TEXT_LEN)?;

        let ids = self.store.change_persistent_team(
            &team.id,
            Some(action_id),
            |current| {
                if current.messages.len() >= MAX_TEAM_MESSAGES {
                    return Err(store_conflict("Team message limit reached"));
                }
                let recipients: Vec<String> = if recipient.eq_ignore_ascii_case("all") {
                    current
                        .members
                        .iter()
                        .filter(|m| from_user || m.id != actor.id)
                        .map(|m| m.id.clone())
                        .collect()
                } else {
                    resolve_member_id(&current.members, &recipient)
                        .into_iter()
                        .collect()
                };
                if recipients.is_empty() {
                    return Err(store_conflict("Unknown recipient"));
                }
                let sender = if from_user {
                    "user".to_string()
                } else {
                    actor.id.clone()
                };
                let mut sent_ids = Vec::with_capacity(recipients.len());
                for to in recipients {
                    let mid = push_message(
                        current,
                        sender.clone(),
                        to,
                        &body,
                        "message",
                        summary_opt.clone(),
                        None,
                        None,
                    )?;
                    sent_ids.push(mid);
                }
                Ok(sent_ids)
            },
        )?;

        self.notify_team_scheduler();
        Ok(ids)
    }

    pub fn team_finish(
        &self,
        session_id: &str,
        result: &str,
        action_id: &str,
    ) -> Result<String, OrchestratorError> {
        if let Some(existing) = self.store.get_persistent_team(session_id)? {
            if existing.session_id == session_id {
                if let Some(prev) = self
                    .store
                    .get_persistent_team_action::<String>(&existing.id, action_id)?
                {
                    return Ok(prev);
                }
            }
        }
        let (team, _) = self.require_lead(session_id)?;
        let result_text = validate_text(result, MAX_TEAM_TEXT_LEN)?;
        let approval_busy_sessions: HashSet<String> = team
            .members
            .iter()
            .filter(|m| !m.lead)
            .filter(|m| {
                !self
                    .store
                    .list_pending_approvals(&m.session_id)
                    .unwrap_or_default()
                    .is_empty()
            })
            .map(|m| m.session_id.clone())
            .collect();

        let final_result = self.store.change_persistent_team(
            &team.id,
            Some(action_id),
            |current| {
                if current.tasks.is_empty()
                    || current.tasks.iter().any(|t| t.status != "completed")
                {
                    return Err(store_conflict(
                        "All tasks must be completed before lead acceptance",
                    ));
                }
                let has_delegated = current.tasks.iter().any(|task| {
                    current.members.iter().any(|m| {
                        !m.lead && m.activated && task.owner.as_deref() == Some(m.id.as_str())
                    })
                });
                if !has_delegated {
                    return Err(store_conflict(
                        "Team acceptance requires actual delegated work by at least one teammate, not a lead-only plan",
                    ));
                }
                let busy_teammate = current.members.iter().any(|m| {
                    !m.lead
                        && (self.is_session_active(&m.session_id)
                            || approval_busy_sessions.contains(&m.session_id))
                });
                if busy_teammate {
                    return Err(store_conflict(
                        "Wait for teammates to finish their active turns before acceptance",
                    ));
                }
                if current.messages.iter().any(|m| m.delivery == "pending") {
                    return Err(store_conflict("Read pending team messages before acceptance"));
                }
                let now = Utc::now().timestamp_millis();
                current.result = Some(result_text.clone());
                current.status = "awaiting_review".to_string();
                current.review_requested_at = Some(now);
                current.ended_at = None;
                current.paused_at = None;
                for m in &mut current.members {
                    if m.state == "working" {
                        m.state = "idle".to_string();
                    }
                }
                push_info_message(
                    current,
                    "lead",
                    "user",
                    &result_text,
                    "result",
                    Some("团队已汇总交付成果，等待你验收确认或打回返工。".to_string()),
                )?;
                Ok(result_text.clone())
            },
        )?;
        Ok(final_result)
    }

    pub fn team_pause(&self, id_or_session_id: &str) -> Result<PersistentAgentTeam, OrchestratorError> {
        let team = self
            .store
            .get_persistent_team(id_or_session_id)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {id_or_session_id}")))?;
        if team.id != id_or_session_id && team.session_id != id_or_session_id {
            return Err(conflict(
                "Only the team or lead execution context controls team lifecycle",
            ));
        }
        if team.status == "paused" {
            let mut out = team;
            self.enrich_team_live_state(&mut out);
            return Ok(out);
        }
        if team.status != "running" {
            return Err(conflict("只有运行中的团队才能暂停"));
        }

        let member_sessions: Vec<String> = team
            .members
            .iter()
            .map(|m| m.session_id.clone())
            .collect();

        self.store
            .change_persistent_team(&team.id, None, |current| {
                if current.status != "running" {
                    return Ok(());
                }
                let now = Utc::now().timestamp_millis();
                current.status = "paused".to_string();
                current.paused_at = Some(now);
                for m in &mut current.members {
                    if m.state == "working" {
                        m.state = "idle".to_string();
                    }
                    m.delivery_id = None;
                }
                push_info_message(
                    current,
                    "scheduler",
                    "lead",
                    "团队已暂停运行。你可以在恢复前补充或调整要求。",
                    "system",
                    Some("你已暂停团队运行，可先调整要求再随时恢复。".to_string()),
                )?;
                Ok(())
            })?;

        for sid in member_sessions {
            self.team_runtime.clear_activity(&sid);
            let _ = self.cancel_session_cascade(&sid);
        }

        self.team_get(&team.id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {}", team.id)).into())
    }

    pub fn team_resume(
        &self,
        id_or_session_id: &str,
        action_id: &str,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        let team = self
            .store
            .get_persistent_team(id_or_session_id)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {id_or_session_id}")))?;
        if team.id != id_or_session_id && team.session_id != id_or_session_id {
            return Err(conflict(
                "Only the team or lead execution context controls team lifecycle",
            ));
        }
        if team.status != "paused" {
            return Err(conflict("只有已暂停的团队才能恢复运行"));
        }

        self.store
            .change_persistent_team(&team.id, Some(action_id), |current| {
                if current.status != "paused" {
                    return Err(store_conflict("只有已暂停的团队才能恢复运行"));
                }
                current.status = "running".to_string();
                current.paused_at = None;
                for m in &mut current.members {
                    if m.state == "stopped" {
                        m.state = "idle".to_string();
                    }
                    m.delivery_id = None;
                }
                let resume_targets: Vec<(String, String, String)> = current
                    .members
                    .iter()
                    .filter(|m| m.state != "awaiting_model" && m.state != "error")
                    .filter_map(|m| {
                        let active = current.tasks.iter().find(|t| {
                            t.owner.as_deref() == Some(m.id.as_str()) && t.status == "in_progress"
                        })?;
                        let has_mail = current
                            .messages
                            .iter()
                            .any(|msg| msg.to == m.id && msg.delivery == "pending");
                        if has_mail {
                            None
                        } else {
                            Some((m.id.clone(), active.id.clone(), active.title.clone()))
                        }
                    })
                    .collect();
                for (mid, tid, title) in resume_targets {
                    push_message(
                        current,
                        "scheduler",
                        mid,
                        &format!(
                            "Team resumed after pause. Continue your in-progress task \"{title}\" ({tid}). Inspect the workspace and TaskList first; do not repeat completed edits."
                        ),
                        "system",
                        Some(format!("团队已恢复，继续推进：{title}")),
                        Some(tid),
                        None,
                    )?;
                }
                push_info_message(
                    current,
                    "scheduler",
                    "lead",
                    "团队已恢复运行。",
                    "system",
                    Some("你已恢复团队运行。".to_string()),
                )?;
                Ok(())
            })?;

        self.notify_team_scheduler();
        self.team_get(&team.id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {}", team.id)).into())
    }

    pub fn team_review(
        &self,
        id_or_session_id: &str,
        decision: &str,
        feedback: Option<&str>,
        action_id: &str,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        let team = self
            .store
            .get_persistent_team(id_or_session_id)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {id_or_session_id}")))?;
        if team.id != id_or_session_id && team.session_id != id_or_session_id {
            return Err(conflict(
                "Only the team or lead execution context controls team lifecycle",
            ));
        }
        if team.status != "awaiting_review" {
            return Err(conflict("当前团队不在待验收状态"));
        }
        if decision != "approve" && decision != "reject" {
            return Err(conflict("验收决策必须为 approve 或 reject"));
        }
        let feedback_text = if decision == "reject" {
            Some(validate_text(feedback.unwrap_or(""), MAX_TEAM_TEXT_LEN)?)
        } else {
            None
        };

        let member_sessions: Vec<String> = team
            .members
            .iter()
            .map(|m| m.session_id.clone())
            .collect();

        self.store
            .change_persistent_team(&team.id, Some(action_id), |current| {
                if current.status != "awaiting_review" {
                    return Err(store_conflict("当前团队不在待验收状态"));
                }
                if decision == "approve" {
                    let now = Utc::now().timestamp_millis();
                    current.status = "completed".to_string();
                    current.ended_at = Some(now);
                    current.review_requested_at = None;
                    for m in &mut current.members {
                        m.state = "stopped".to_string();
                    }
                    push_info_message(
                        current,
                        "user",
                        "lead",
                        "用户已验收通过，本次团队协作结项。",
                        "system",
                        Some("你已验收通过，团队协作圆满结项。".to_string()),
                    )?;
                    return Ok(());
                }
                let fb = feedback_text.clone().unwrap_or_default();
                current.status = "running".to_string();
                current.review_feedback = Some(fb.clone());
                current.ended_at = None;
                current.review_requested_at = None;
                current.result = None;
                for m in &mut current.members {
                    if m.state == "stopped" {
                        m.state = "idle".to_string();
                    }
                }
                push_message(
                    current,
                    "user",
                    "lead",
                    &format!(
                        "User requested revisions during acceptance review.\nFeedback:\n{fb}\n\nInspect the existing workspace, TaskList and prior deliverables. Reuse retained teammates who already know the codebase, create focused follow-up tasks with concrete acceptance criteria, verify the fixes, and call TeamFinish again when ready for review."
                    ),
                    "message",
                    Some(format!("你已打回返工：{}", truncate_chars(&fb, 120))),
                    None,
                    None,
                )?;
                Ok(())
            })?;

        if decision == "approve" {
            for sid in member_sessions {
                self.team_runtime.clear_activity(&sid);
            }
        } else {
            self.notify_team_scheduler();
        }
        self.team_get(&team.id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {}", team.id)).into())
    }

    pub fn team_continue(
        &self,
        id_or_session_id: &str,
        instruction: &str,
        action_id: &str,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        let team = self
            .store
            .get_persistent_team(id_or_session_id)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {id_or_session_id}")))?;
        if team.id != id_or_session_id && team.session_id != id_or_session_id {
            return Err(conflict(
                "Only the team or lead execution context controls team lifecycle",
            ));
        }
        if team.status != "completed" && team.status != "stopped" {
            return Err(conflict("只有已结束或已停止的团队才能续派新任务"));
        }
        let next_instruction = validate_text(instruction, MAX_TEAM_TEXT_LEN)?;

        self.store
            .change_persistent_team(&team.id, Some(action_id), |current| {
                if current.status != "completed" && current.status != "stopped" {
                    return Err(store_conflict("只有已结束或已停止的团队才能续派新任务"));
                }
                current.status = "running".to_string();
                current.ended_at = None;
                current.paused_at = None;
                current.review_requested_at = None;
                current.review_feedback = None;
                current.result = None;
                for m in &mut current.members {
                    if m.state == "stopped" || m.state == "error" {
                        m.state = "idle".to_string();
                        m.error = None;
                    }
                    m.delivery_id = None;
                }
                push_message(
                    current,
                    "user",
                    "lead",
                    &format!(
                        "Follow-up request for this existing team (reusing retained members and workspace context):\n{next_instruction}\n\nInspect TaskList and current project state, assign concrete follow-up tasks to suitable existing teammates (or add specialists if needed within the 5-member limit), verify the deliverables, and call TeamFinish when ready for review."
                    ),
                    "message",
                    Some(format!(
                        "你追加了新一轮要求：{}",
                        truncate_chars(&next_instruction, 120)
                    )),
                    None,
                    None,
                )?;
                Ok(())
            })?;

        self.notify_team_scheduler();
        self.team_get(&team.id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {}", team.id)).into())
    }

    pub fn team_stop(&self, id_or_session_id: &str) -> Result<PersistentAgentTeam, OrchestratorError> {
        let team = self
            .store
            .get_persistent_team(id_or_session_id)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {id_or_session_id}")))?;
        if team.id != id_or_session_id && team.session_id != id_or_session_id {
            return Err(conflict(
                "Only the team or lead execution context controls team lifecycle",
            ));
        }
        if team.status == "completed" || team.status == "stopped" {
            let mut out = team;
            self.enrich_team_live_state(&mut out);
            return Ok(out);
        }

        let member_sessions: Vec<String> = team
            .members
            .iter()
            .map(|m| m.session_id.clone())
            .collect();

        self.store
            .change_persistent_team(&team.id, None, |current| {
                let now = Utc::now().timestamp_millis();
                current.status = "stopped".to_string();
                current.ended_at = Some(now);
                current.paused_at = None;
                current.review_requested_at = None;
                for t in &mut current.tasks {
                    if t.status == "pending" || t.status == "in_progress" {
                        t.status = "cancelled".to_string();
                        t.updated_at = now;
                    }
                }
                for m in &mut current.members {
                    m.state = "stopped".to_string();
                }
                for msg in &mut current.messages {
                    if msg.delivery == "pending" {
                        msg.delivery = "cancelled".to_string();
                    }
                }
                Ok(())
            })?;

        for sid in member_sessions {
            self.team_runtime.clear_activity(&sid);
            let _ = self.cancel_session_cascade(&sid);
        }

        self.team_get(&team.id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {}", team.id)).into())
    }

    pub fn team_configure_models(
        &self,
        team_id: &str,
        expected_version: Option<u64>,
        mode: &str,
        leader_model: ModelRef,
        action_id: &str,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        if mode != "shared" && mode != "manual" {
            return Err(conflict("模型分配模式必须为 shared 或 manual"));
        }
        let resolved_profile = self.resolve_model_ref(&leader_model)?;
        let normalized_mref = ModelRef {
            provider: model_provider_label(&resolved_profile),
            id: resolved_profile.model_id.clone(),
        };

        self.store
            .change_persistent_team(team_id, Some(action_id), |current| {
                if current.status != "running" && current.status != "paused" {
                    return Err(store_conflict("团队已结束，无法修改模型"));
                }
                let current_version = current.model_policy.as_ref().map(|p| p.version).unwrap_or(0);
                if let Some(exp) = expected_version {
                    if current_version != exp {
                        return Err(store_conflict("模型配置已更新，请重新打开设置"));
                    }
                }
                let source_model = current
                    .model_policy
                    .as_ref()
                    .map(|p| p.source_model.clone())
                    .or_else(|| {
                        current
                            .members
                            .iter()
                            .find(|m| m.lead)
                            .and_then(|l| l.model.clone())
                    })
                    .unwrap_or_else(|| normalized_mref.clone());

                current.model_policy = Some(TeamModelPolicy {
                    mode: mode.to_string(),
                    awaiting_configuration: false,
                    version: current_version + 1,
                    source_model,
                });

                for m in &mut current.members {
                    if m.lead || mode == "shared" {
                        m.pending_model = Some(normalized_mref.clone());
                        if m.state == "awaiting_model" {
                            m.state = "idle".to_string();
                        }
                    }
                }
                Ok(())
            })?;

        self.notify_team_scheduler();
        self.team_get(team_id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {team_id}")).into())
    }

    pub fn team_assign_models(
        &self,
        team_id: &str,
        expected_version: Option<u64>,
        assignments: Vec<(String, ModelRef)>,
        action_id: &str,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        if assignments.is_empty() || assignments.len() > MAX_TEAM_MEMBERS {
            return Err(conflict("请选择不同的成员并分配模型"));
        }
        let unique: HashSet<&str> = assignments.iter().map(|(id, _)| id.as_str()).collect();
        if unique.len() != assignments.len() {
            return Err(conflict("请选择不同的成员并分配模型"));
        }
        let mut normalized = Vec::with_capacity(assignments.len());
        for (mid, mref) in assignments {
            let prof = self.resolve_model_ref(&mref)?;
            normalized.push((
                mid,
                ModelRef {
                    provider: model_provider_label(&prof),
                    id: prof.model_id,
                },
            ));
        }

        self.store
            .change_persistent_team(team_id, Some(action_id), |current| {
                if (current.status != "running" && current.status != "paused")
                    || current
                        .model_policy
                        .as_ref()
                        .map(|p| p.awaiting_configuration)
                        .unwrap_or(false)
                {
                    return Err(store_conflict("请先完成团队模型设置"));
                }
                let policy = current
                    .model_policy
                    .as_mut()
                    .ok_or_else(|| store_conflict("请先切换为自主选择模式"))?;
                if policy.mode != "manual" {
                    return Err(store_conflict("请先切换为自主选择模式"));
                }
                if let Some(exp) = expected_version {
                    if policy.version != exp {
                        return Err(store_conflict("模型配置已更新，请刷新后重试"));
                    }
                }
                for (mid, mref) in &normalized {
                    let member = current
                        .members
                        .iter_mut()
                        .find(|m| m.id == *mid || m.name == *mid)
                        .ok_or_else(|| store_conflict("成员不存在"))?;
                    member.pending_model = Some(mref.clone());
                    if member.state == "awaiting_model" {
                        member.state = "idle".to_string();
                    }
                }
                policy.version += 1;
                Ok(())
            })?;

        self.notify_team_scheduler();
        self.team_get(team_id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {team_id}")).into())
    }

    pub fn team_retry(
        &self,
        session_id: &str,
        member_id: &str,
        action_id: &str,
    ) -> Result<PersistentAgentTeam, OrchestratorError> {
        let (team, _) = self.require_lead(session_id)?;
        let target_id = if member_id.trim().is_empty() {
            "lead".to_string()
        } else {
            member_id.trim().to_string()
        };

        self.store
            .change_persistent_team(&team.id, Some(action_id), |current| {
                let member_idx = current
                    .members
                    .iter()
                    .position(|m| m.id == target_id)
                    .ok_or_else(|| store_conflict("Only failed members can be retried"))?;
                if current.members[member_idx].state != "error" {
                    return Err(store_conflict("Only failed members can be retried"));
                }
                let is_lead = current.members[member_idx].lead;
                let mid = current.members[member_idx].id.clone();
                current.members[member_idx].state = "idle".to_string();
                current.members[member_idx].error = None;
                if is_lead {
                    if let Some(ref mut st) = current.startup {
                        st.reminders = 0;
                    }
                }
                push_message(
                    current,
                    "user",
                    mid,
                    "Retry the interrupted work. Inspect TaskList and the working tree before continuing; do not repeat completed effects.",
                    "system",
                    None,
                    None,
                    None,
                )?;
                Ok(())
            })?;

        self.notify_team_scheduler();
        self.team_get(&team.id, None)?
            .ok_or_else(|| StoreError::NotFound(format!("Team not found: {}", team.id)).into())
    }

    // ---- Background Scheduler Member Pump ----

    fn check_team_startup(&self, team: &PersistentAgentTeam, member: &PersistentTeamMember) {
        if !member.lead || team.startup.is_none() || member.state != "idle" {
            return;
        }
        if team
            .model_policy
            .as_ref()
            .map(|p| p.awaiting_configuration)
            .unwrap_or(false)
            || team.members.iter().any(|m| m.state == "awaiting_model")
        {
            return;
        }
        if team
            .messages
            .iter()
            .any(|m| m.to == member.id && m.delivery == "pending")
        {
            return;
        }
        if !team
            .messages
            .iter()
            .any(|m| m.to == member.id && m.delivery == "delivered")
        {
            return;
        }
        // Give the normal scheduler time to claim a ready, explicitly assigned first task.
        let has_ready_teammate_task = team.tasks.iter().any(|t| {
            t.status == "pending"
                && task_is_ready(team, t)
                && team.members.iter().any(|c| {
                    !c.lead && t.owner.as_deref() == Some(c.id.as_str()) && c.state != "error"
                })
        });
        if has_ready_teammate_task {
            return;
        }

        let _ = self.store.change_persistent_team(&team.id, None, |current| {
            let Some(ref mut startup) = current.startup else {
                return Ok(());
            };
            let lead_idx = match current.members.iter().position(|m| m.lead) {
                Some(idx) => idx,
                None => return Ok(()),
            };
            if startup.reminders == 0 {
                startup.reminders = 1;
                let lead_id = current.members[lead_idx].id.clone();
                push_message(
                    current,
                    "scheduler",
                    lead_id,
                    "Team startup has not delegated any executable work. Inspect the objective and board; honor explicit user member/role assignments and exclusive-roster constraints. Choose suitable existing templates or create task-specific teammates with Agent without templateName, then explicitly assign dependency-ready tasks with TaskCreate/TaskUpdate. Reuse any members already created; do not duplicate them or merely describe a plan. If the requested roster, permissions or available tools block startup, state the specific blocker and required user action. This is the only automatic startup reminder.",
                    "system",
                    None,
                    None,
                    None,
                )?;
            } else {
                current.members[lead_idx].state = "error".to_string();
                current.members[lead_idx].error = Some(
                    "Team startup incomplete: no executable teammate assignment after the startup reminder. Inspect the lead transcript for blockers, adjust the request or member configuration, then retry the lead."
                        .to_string(),
                );
            }
            Ok(())
        });
    }

    async fn pump_team_member(&self, team_id: &str, member_id: &str) {
        let Ok(Some(mut team)) = self.store.get_persistent_team(team_id) else {
            return;
        };
        let Some(mut member) = team.members.iter().find(|m| m.id == member_id).cloned() else {
            return;
        };
        let session_id = member.session_id.clone();

        if team.status != "running"
            || team
                .model_policy
                .as_ref()
                .map(|p| p.awaiting_configuration)
                .unwrap_or(false)
            || member.state == "awaiting_model"
            || member.state == "error"
        {
            return;
        }

        let Ok(sess) = self.store.get_session(&session_id) else {
            return;
        };
        if sess.archived {
            return;
        }
        if self.is_session_active(&session_id) {
            return;
        }
        if !self
            .store
            .list_pending_approvals(&session_id)
            .unwrap_or_default()
            .is_empty()
        {
            return;
        }

        // Crash / restart recovery for a member that was previously working or awaiting_approval.
        if member.state == "working" || member.state == "awaiting_approval" {
            let latest_run = if let Some(ref did) = member.delivery_id {
                self.store
                    .find_transcript_delivery(&session_id, &format!("[team-delivery:{did}]\n"))
                    .ok()
                    .flatten()
                    .and_then(|(_, r)| r)
            } else {
                self.store
                    .list_runs(&session_id, 1)
                    .ok()
                    .and_then(|v| v.into_iter().next())
            };
            let total_tokens = sess.total_input_tokens
                + sess.total_output_tokens
                + sess.total_cache_read_tokens
                + sess.total_cache_write_tokens;
            let cost_usd = sess.spent_usd;
            let failed = matches!(
                latest_run.as_ref().map(|r| r.status),
                Some(RunStatus::Failed | RunStatus::Interrupted)
            );
            let err_msg = latest_run
                .and_then(|r| r.error_message)
                .unwrap_or_else(|| "Recovered turn was interrupted; manual retry required".into());
            let _ = self.store.change_persistent_team(team_id, None, |current| {
                if let Some(target) = current.members.iter_mut().find(|m| m.id == member_id) {
                    target.cost_usd = cost_usd;
                    target.total_tokens = total_tokens;
                    if failed {
                        target.state = "error".to_string();
                        target.error = Some(err_msg.clone());
                        let is_lead = target.lead;
                        let name = target.name.clone();
                        let tid_str = target.id.clone();
                        if !is_lead {
                            let _ = push_message(
                                current,
                                tid_str,
                                "lead",
                                &format!("Member {name}: {err_msg}"),
                                "system",
                                None,
                                None,
                                None,
                            );
                        }
                    } else {
                        target.state = "idle".to_string();
                    }
                }
                Ok(())
            });
            let Ok(Some(reloaded)) = self.store.get_persistent_team(team_id) else {
                return;
            };
            team = reloaded;
            let Some(m) = team.members.iter().find(|m| m.id == member_id).cloned() else {
                return;
            };
            member = m;
            if member.state == "error" {
                return;
            }
        }

        // Apply pendingModel before starting the next turn.
        if let Some(desired) = member.pending_model.clone() {
            match self.resolve_model_ref(&desired) {
                Ok(prof) => {
                    if sess.model_profile_id != prof.id {
                        let _ = self.store.update_session_model(&session_id, &prof.id);
                    }
                    let _ = self.store.change_persistent_team(team_id, None, |current| {
                        if let Some(target) = current.members.iter_mut().find(|m| m.id == member_id)
                        {
                            target.model = Some(desired.clone());
                            if target.pending_model.as_ref() == Some(&desired) {
                                target.pending_model = None;
                            }
                        }
                        Ok(())
                    });
                }
                Err(err) => {
                    self.record_member_error(team_id, member_id, &err.to_string());
                    return;
                }
            }
            let Ok(Some(reloaded)) = self.store.get_persistent_team(team_id) else {
                return;
            };
            team = reloaded;
            let Some(m) = team.members.iter().find(|m| m.id == member_id).cloned() else {
                return;
            };
            member = m;
            if member.pending_model.is_some()
                || team
                    .model_policy
                    .as_ref()
                    .map(|p| p.awaiting_configuration)
                    .unwrap_or(false)
                || member.state == "awaiting_model"
            {
                return;
            }
        }

        // Startup reminder check for Lead.
        self.check_team_startup(&team, &member);
        let Ok(Some(reloaded)) = self.store.get_persistent_team(team_id) else {
            return;
        };
        team = reloaded;
        let Some(m) = team.members.iter().find(|m| m.id == member_id).cloned() else {
            return;
        };
        member = m;
        if member.state == "error" || team.status != "running" {
            return;
        }

        // Auto-claim next ready pending task if member has no pending mail and no in-progress task.
        let has_pending_mail = team
            .messages
            .iter()
            .any(|msg| msg.to == member_id && msg.delivery == "pending");
        let has_active_task = team
            .tasks
            .iter()
            .any(|t| t.owner.as_deref() == Some(member_id) && t.status == "in_progress");
        if !has_pending_mail && !has_active_task {
            let owned_ready = team
                .tasks
                .iter()
                .find(|t| {
                    t.status == "pending"
                        && t.owner.as_deref() == Some(member_id)
                        && task_is_ready(&team, t)
                })
                .map(|t| t.id.clone());
            let candidate = owned_ready.or_else(|| {
                if !member.lead && member.activated {
                    team.tasks
                        .iter()
                        .find(|t| {
                            t.status == "pending"
                                && t.owner.is_none()
                                && task_is_ready(&team, t)
                        })
                        .map(|t| t.id.clone())
                } else {
                    None
                }
            });
            if let Some(tid) = candidate {
                let _ = self.store.change_persistent_team(team_id, None, |current| {
                    let _ = claim_task_in_place(current, member_id, &tid);
                    Ok(())
                });
            }
        }

        let Ok(Some(reloaded)) = self.store.get_persistent_team(team_id) else {
            return;
        };
        team = reloaded;
        if team.status != "running" || self.team_runtime.scheduler_shutdown.is_cancelled() {
            return;
        }

        let batch: Vec<PersistentTeamMessage> = team
            .messages
            .iter()
            .filter(|m| {
                if m.to != member_id || m.delivery != "pending" {
                    return false;
                }
                if member.lead {
                    if let Some(sender) = team.members.iter().find(|c| c.id == m.from && !c.lead) {
                        if self.is_session_active(&sender.session_id) {
                            return false;
                        }
                    }
                }
                true
            })
            .take(MAX_DELIVERY_BATCH_MESSAGES)
            .cloned()
            .collect();
        if batch.is_empty() {
            return;
        }
        let first_msg = &batch[0];
        let batch_ids: HashSet<String> = batch.iter().map(|m| m.id.clone()).collect();

        // Count distinct delivery turns (batched messages share one delivered_at timestamp;
        // skip informational scheduler system notices that never trigger an LLM turn).
        let delivered_turns = team
            .messages
            .iter()
            .filter(|m| {
                m.to == member_id
                    && m.delivery == "delivered"
                    && !(m.from == "scheduler" && m.kind == "system")
            })
            .filter_map(|m| m.delivered_at)
            .collect::<HashSet<i64>>()
            .len();
        if delivered_turns >= MAX_MEMBER_DELIVERIES {
            self.record_member_error(
                team_id,
                member_id,
                "Member reached the 100-turn automatic delivery limit; stop this team and start a new conversation",
            );
            return;
        }

        let marker = format!("[team-delivery:{}]", first_msg.id);
        let already = self
            .store
            .find_transcript_delivery(&session_id, &format!("{marker}\n"))
            .ok()
            .flatten();

        // Mark all batched messages delivered and member working before executing the turn.
        let now = Utc::now().timestamp_millis();
        let _ = self.store.change_persistent_team(team_id, None, |current| {
            for entry in &mut current.messages {
                if batch_ids.contains(&entry.id) {
                    entry.delivery = "delivered".to_string();
                    entry.delivered_at = Some(now);
                }
            }
            if let Some(target) = current.members.iter_mut().find(|m| m.id == member_id) {
                target.state = "working".to_string();
                target.delivery_id = Some(first_msg.id.clone());
            }
            Ok(())
        });

        let turn_result = if already.is_none() {
            let inbox_body = batch
                .iter()
                .map(|m| {
                    let from_label = team
                        .members
                        .iter()
                        .find(|c| c.id == m.from)
                        .map(|c| format!("{} ({})", c.name, c.id))
                        .unwrap_or_else(|| m.from.clone());
                    format!("[{}] {} -> {} ({})\n{}", m.id, from_label, m.to, m.kind, m.text)
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let inbox = format!("{marker}\n{inbox_body}");
            let mut image_ids = Vec::new();
            let mut seen_img = HashSet::new();
            for msg in &batch {
                if let Some(ref arts) = msg.artifacts {
                    for art in arts {
                        let id = art.get("id").and_then(Value::as_str).unwrap_or("");
                        let kind = art.get("kind").and_then(Value::as_str).unwrap_or("");
                        let mime = art.get("mimeType").and_then(Value::as_str).unwrap_or("");
                        if !id.is_empty()
                            && (kind == "image" || mime.starts_with("image/"))
                            && seen_img.insert(id.to_string())
                        {
                            image_ids.push(id.to_string());
                        }
                    }
                }
            }
            self.run_turn_with_options(&session_id, &inbox, &image_ids, &[])
                .await
        } else {
            Ok(already
                .and_then(|(_, r)| r)
                .unwrap_or_else(|| RunRecord {
                    id: String::new(),
                    session_id: session_id.clone(),
                    status: RunStatus::Completed,
                    attempts: 1,
                    usage: Default::default(),
                    error_message: None,
                    started_at: None,
                    finished_at: None,
                    created_at: Utc::now(),
                }))
        };

        let after_sess = self.store.get_session(&session_id).ok();
        let has_approval = !self
            .store
            .list_pending_approvals(&session_id)
            .unwrap_or_default()
            .is_empty();

        let _ = self.store.change_persistent_team(team_id, None, |current| {
            let Some(target) = current.members.iter_mut().find(|m| m.id == member_id) else {
                return Ok(());
            };
            if let Some(ref s) = after_sess {
                target.cost_usd = s.spent_usd;
                target.total_tokens = s.total_input_tokens
                    + s.total_output_tokens
                    + s.total_cache_read_tokens
                    + s.total_cache_write_tokens;
            }
            if current.status == "paused" || current.status == "awaiting_review" {
                target.state = if has_approval {
                    "awaiting_approval".to_string()
                } else {
                    "idle".to_string()
                };
                self.team_runtime.clear_activity(&session_id);
                return Ok(());
            }
            if current.status != "running" {
                target.state = "stopped".to_string();
                self.team_runtime.clear_activity(&session_id);
                return Ok(());
            }
            if has_approval {
                target.state = "awaiting_approval".to_string();
                return Ok(());
            }
            self.team_runtime.clear_activity(&session_id);
            match &turn_result {
                Ok(run) if run.status == RunStatus::Completed => {
                    target.state = "idle".to_string();
                    target.error = None;
                }
                Ok(run) if run.status == RunStatus::Cancelled => {
                    target.state = "idle".to_string();
                }
                Ok(run) => {
                    let msg = run
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Turn interrupted; manual retry required".into());
                    target.state = "error".to_string();
                    target.error = Some(msg.clone());
                    let is_lead = target.lead;
                    let name = target.name.clone();
                    let mid = target.id.clone();
                    if !is_lead {
                        let _ = push_message(
                            current,
                            mid,
                            "lead",
                            &format!("Member {name} stopped: {}", truncate_chars(&msg, 16_000)),
                            "system",
                            None,
                            None,
                            None,
                        );
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    target.state = "error".to_string();
                    target.error = Some(msg.clone());
                    let is_lead = target.lead;
                    let name = target.name.clone();
                    let mid = target.id.clone();
                    if !is_lead {
                        let _ = push_message(
                            current,
                            mid,
                            "lead",
                            &format!(
                                "Member {name} requires attention: {}",
                                truncate_chars(&msg, 16_000)
                            ),
                            "system",
                            None,
                            None,
                            None,
                        );
                    }
                }
            }
            Ok(())
        });

        // Immediately wake the scheduler for newly queued mail / ready tasks.
        self.notify_team_scheduler();
    }

    fn record_member_error(&self, team_id: &str, member_id: &str, message: &str) {
        let _ = self.store.change_persistent_team(team_id, None, |current| {
            if current.status != "running" {
                return Ok(());
            }
            if let Some(target) = current.members.iter_mut().find(|m| m.id == member_id) {
                target.state = "error".to_string();
                target.error = Some(message.to_string());
                let is_lead = target.lead;
                let name = target.name.clone();
                let mid = target.id.clone();
                if !is_lead {
                    let _ = push_message(
                        current,
                        mid,
                        "lead",
                        &format!(
                            "Member {name} requires attention: {}",
                            truncate_chars(message, 16_000)
                        ),
                        "system",
                        None,
                        None,
                        None,
                    );
                }
            }
            Ok(())
        });
    }

    // ---- Team Execution Context Prompts (Stable Policy + Per-Turn Dynamic State) ----

    pub(crate) fn build_team_policy_prompt(
        &self,
        team: &PersistentAgentTeam,
        member: &PersistentTeamMember,
    ) -> String {
        if team.status != "running" {
            return format!(
                "Agent Team {} is {}. Automatic collaboration has ended. TaskList/TaskGet can inspect the records, but team mutations are disabled. New teams are launched through the team skill in an ordinary conversation.",
                team.id, team.status
            );
        }

        let mut lines = vec![
            format!(
                "You are {} (member ID {}) in persistent Agent Team {}. Role: {}. Team status: {}. This is a dedicated team execution context, independent of the conversation that launched it.",
                member.name, member.id, team.id, member.role, team.status
            ),
            format!("User objective: {}", team.objective),
            "Communication: the user watches this member session live. Keep visible narration minimal—do not post repetitive per-step chatter (such as announcing before reading files, before editing, and again before testing). When executing multi-step work with distinct phases, track progress with update_plan (updating step status as phases finish) instead of writing frequent progress paragraphs. Only post a brief 1-sentence visible update in the user's language when starting a major new assignment without a plan, when findings materially change the approach, or on a concrete blocker; do not hide required user updates solely inside thinking, tool arguments, or SendMessage. SendMessage summary is for the user: 1-2 short sentences, no protocol dumps; retain necessary technical details in text. Never summarize pending work as completed.".to_string(),
        ];

        if let Some(ref policy) = team.model_policy {
            if policy.mode == "manual" {
                lines.push("Model assignment is controlled by the user. Agent creates an awaiting_model member; assign its first task as pending. It cannot run until the user confirms its model in Teams. Do not poll, replace it, or take over its work because it is waiting; continue independent work or end the turn.".to_string());
            } else {
                lines.push("All team members must use the user's shared Leader model. Agent model/template overrides cannot change this. Only the user can switch model policy.".to_string());
            }
        }

        if let Some(ref tpl) = member.template {
            lines.push(format!(
                "Agent template: {} ({}, revision {}). Frozen at member creation.",
                tpl.name, tpl.scope, tpl.revision
            ));
            lines.push(format!("Role instructions:\n{}", tpl.system_prompt));
            lines.push(format!(
                "Domain tool access: {}. TaskList, TaskGet, TaskUpdate and SendMessage remain available for coordination. Tool access does not override sandbox/approval policy; ask the lead if required tools are unavailable.",
                serde_json::to_string(&tpl.tools).unwrap_or_default()
            ));
        }

        if member.lead {
            lines.push("Staffing policy: first understand this project's deliverables, needed capabilities, dependencies and user constraints. Use AgentTemplates to inspect the effective reusable configurations before selecting members. Configured templates are candidates, not a mandatory roster: assess their instructions, domain expertise, tools and model suitability, not just names. Reuse suitable templates via Agent(templateName); leave unrelated templates unused. If no user templates exist or none fit a needed role, create task-specific teammates with Agent(name, role) without templateName. Do not ask the user to configure or save templates first. The role must describe a concrete responsibility, boundaries and expected output. Keep the roster proportional to useful work; no fixed role list is required. Add further members when new work needs capabilities the existing team lacks.".to_string());
            lines.push("Explicit user assignments override automatic suitability selection: use the named member/template for the specified responsibility even if another seems preferable. A user saying only these members forbids adding others; assigning one member a role does not forbid filling other roles. Preserve requested models and settings. If a named template is missing, unavailable or cannot perform the assigned work with its permitted tools, report the blocker and request a user decision; never silently substitute a different member, fabricate a same-named template, or bypass restrictions. Reuse existing team members before adding duplicates.".to_string());
            lines.push("Startup requires actions, not promises: after bounded project inspection, call Agent and TaskCreate/TaskUpdate to give each new teammate a concrete first task with an owner, scope, dependencies and acceptance criteria. Make at least one teammate task executable now; do not leave only a lead, unassigned tasks, or an entire roster waiting on unfinished lead work. Do not implement the whole project yourself and call it teamwork. If truly blocked, explain the specific blocker rather than claiming the team is working.".to_string());
            lines.push("Continuous delegation policy: lead owns decomposition, coordination, integration and final acceptance, not all implementation. Before substantial local implementation and after each result, failure or phase change, compare the objective with delivered work and refresh TaskList. Delegate meaningful implementation, tests, fixes and verification throughout execution; do not use teammates only for preliminary research and then implement everything yourself. For build/change objectives, assign concrete artifact-producing work as soon as its inputs are available. For research-only objectives, research outputs are valid deliverables; do not invent coding tasks.".to_string());
            lines.push("Keep staffing active throughout the project: reuse a suitable retained member for follow-up work with TaskCreate/TaskUpdate, including moving from research to implementation when their role and tools permit it. Proactively call Agent when an independent workstream needs additional capacity or expertise, even after startup; do not wait for the user to ask you to add members. Respect explicit roster/model constraints, frozen tool permissions and the 5-member limit including lead. Give every added member an executable assignment as soon as dependencies permit.".to_string());
            lines.push("Before coding locally, dispatch available independent work with explicit owners, concrete outputs, acceptance checks, dependencies and disjoint writePaths. For coding tasks, require members to edit files directly and return changed paths plus verification evidence, not just advice for the lead. When all currently recorded tasks are completed, check the original objective for missing deliverables: a research-only board does not satisfy a build request. Delegate remaining deliverables, or perform final acceptance if the objective is genuinely satisfied.".to_string());
            lines.push("Create teammates using Agent, create shared tasks with TaskCreate and explicitly assign each teammate their first task. Delegate disjoint work; teammates run concurrently in retained sessions. Do not use the one-shot subagent_spawn tool for team work. Once all tasks are complete, inspect and verify the actual changes, then TeamFinish with concrete acceptance evidence. Do not claim acceptance prematurely. End your turn immediately when waiting for teammates: NEVER run sleep/Start-Sleep or loop calling TaskList to poll progress; incoming messages wake you automatically. Do not send wrap-up or farewell messages to teammates right before TeamFinish.".to_string());
        } else {
            lines.push("Do your assigned task in the shared workspace. Respect writePaths and coordinate cross-owner edits using SendMessage. TaskUpdate completed requires concrete result/verification evidence. Report a blocker with SendMessage or TaskUpdate failed. End the turn when done or waiting; mailbox delivery and newly available tasks wake the SAME session. After your first assignment, the scheduler may claim further unowned tasks for you.".to_string());
        }

        lines.push("Use TaskList/TaskGet for the shared board. Use SendMessage for direct peer communication; ordinary assistant text is NOT delivered to peers. You may use either member IDs or member names (e.g., lead, ui, qa) as owner/recipient. Tools derive your sender identity from your session; never impersonate another member. Stay inside the opened workspace root unless the user explicitly requested editing an external path, and prefer edit_file/write_file over piping text through shell scripts when writing Unicode/Chinese files.".to_string());
        lines.push("Task dependency and declared write-scope conflicts are serialized by the scheduler. Scope declarations are coordination, not filesystem isolation. Approval policy and model budgets remain in force for each member session.".to_string());
        lines.join("\n")
    }

    pub(crate) fn build_team_state_snapshot(
        &self,
        team: &PersistentAgentTeam,
        member: &PersistentTeamMember,
    ) -> Option<String> {
        if team.status != "running" {
            return None;
        }
        let mut lines = Vec::new();
        if member.lead {
            let workload: Vec<Value> = team
                .members
                .iter()
                .map(|c| {
                    let active: Vec<&str> = team
                        .tasks
                        .iter()
                        .filter(|t| t.owner.as_deref() == Some(c.id.as_str()) && t.status == "in_progress")
                        .map(|t| t.id.as_str())
                        .collect();
                    let pending: Vec<&str> = team
                        .tasks
                        .iter()
                        .filter(|t| t.owner.as_deref() == Some(c.id.as_str()) && t.status == "pending")
                        .map(|t| t.id.as_str())
                        .collect();
                    json!({
                        "id": c.id,
                        "state": c.state,
                        "activeTasks": active,
                        "pendingTasks": pending
                    })
                })
                .collect();
            let ready: Vec<Value> = team
                .tasks
                .iter()
                .filter(|t| t.status == "pending" && task_is_ready(team, t))
                .map(|t| json!({ "id": t.id, "owner": t.owner }))
                .collect();
            let ws_id = team.workspace_id.as_deref().unwrap_or("");
            let templates: Vec<Value> = self
                .effective_agent_templates(ws_id)
                .into_iter()
                .map(|item| {
                    json!({
                        "name": item.name,
                        "scope": item.scope,
                        "description": truncate_chars(&item.description, 240),
                        "tools": item.tools
                    })
                })
                .collect();
            lines.push(format!(
                "Collaboration workload (refresh TaskList before assigning; idle does not imply compatible tools): {}",
                serde_json::to_string(&workload).unwrap_or_default()
            ));
            lines.push(format!(
                "Dependency/scope-ready pending tasks (owner capacity must also be checked): {}",
                serde_json::to_string(&ready).unwrap_or_default()
            ));
            lines.push(format!(
                "Effective Agent template candidates (AgentTemplates returns full instructions and tool policies; user overrides project overrides builtin): {}",
                serde_json::to_string(&templates).unwrap_or_default()
            ));
        }
        let members_summary: Vec<Value> = team
            .members
            .iter()
            .map(|m| json!({ "id": m.id, "name": m.name, "role": m.role }))
            .collect();
        let board_summary: Vec<Value> = team
            .tasks
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "title": t.title,
                    "status": t.status,
                    "owner": t.owner,
                    "dependsOn": t.depends_on
                })
            })
            .collect();
        lines.push(format!(
            "Members: {}",
            serde_json::to_string(&members_summary).unwrap_or_default()
        ));
        lines.push(format!(
            "Board: {}",
            serde_json::to_string(&board_summary).unwrap_or_default()
        ));
        Some(lines.join("\n"))
    }

    // ---- Tool Execution Dispatcher for the 9 Agent Team Tools ----

    pub(crate) fn try_execute_team_tool(
        &self,
        session_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        args: &Value,
    ) -> Option<(String, bool)> {
        let json_ok = |val: Value| (serde_json::to_string(&val).unwrap_or_default(), false);
        let json_err = |err: OrchestratorError| (err.to_string(), true);

        match tool_name {
            "AgentTemplates" => {
                let ws_id = match self.store.get_session(session_id) {
                    Ok(s) => s.workspace_id,
                    Err(e) => return Some((e.to_string(), true)),
                };
                let list = self.effective_agent_templates(&ws_id);
                Some(json_ok(serde_json::to_value(list).unwrap_or_else(|_| json!([]))))
            }
            "TeamCreate" => {
                let objective = args.get("objective").and_then(Value::as_str).unwrap_or("");
                let name = args.get("name").and_then(Value::as_str);
                let action_id = format!("tool:{tool_call_id}");
                match self.team_start(session_id, objective, name, true, &action_id, vec![], true, None) {
                    Ok(team) => Some(json_ok(serde_json::to_value(team).unwrap_or(Value::Null))),
                    Err(e) => Some(json_err(e)),
                }
            }
            "Agent" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let role = args.get("role").and_then(Value::as_str).unwrap_or("");
                let template_name = args.get("templateName").and_then(Value::as_str);
                let model = args
                    .get("model")
                    .and_then(|v| serde_json::from_value::<ModelRef>(v.clone()).ok());
                let thinking = args.get("thinkingLevel").and_then(Value::as_str);
                let action_id = format!("tool:{session_id}:{tool_call_id}");
                match self.team_add_member(
                    session_id,
                    name,
                    role,
                    &action_id,
                    template_name,
                    model,
                    thinking,
                ) {
                    Ok(member) => Some(json_ok(serde_json::to_value(member).unwrap_or(Value::Null))),
                    Err(e) => Some(json_err(e)),
                }
            }
            "TaskCreate" => {
                let title = args.get("title").and_then(Value::as_str).unwrap_or("");
                let description = args.get("description").and_then(Value::as_str).unwrap_or("");
                let owner = args.get("owner").and_then(Value::as_str);
                let depends_on: Vec<String> = args
                    .get("dependsOn")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let write_paths: Vec<String> = args
                    .get("writePaths")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let action_id = format!("tool:{session_id}:{tool_call_id}");
                match self.team_create_task(
                    session_id,
                    title,
                    description,
                    owner,
                    depends_on,
                    write_paths,
                    &action_id,
                ) {
                    Ok(task) => Some(json_ok(serde_json::to_value(task).unwrap_or(Value::Null))),
                    Err(e) => Some(json_err(e)),
                }
            }
            "TaskList" => match self.team_get(session_id, None) {
                Ok(Some(team)) => {
                    let tasks: Vec<Value> = team
                        .tasks
                        .iter()
                        .map(|t| {
                            json!({
                                "id": t.id,
                                "title": t.title,
                                "status": t.status,
                                "owner": t.owner,
                                "dependsOn": t.depends_on,
                                "writePaths": t.write_paths
                            })
                        })
                        .collect();
                    Some(json_ok(json!({
                        "status": team.status,
                        "members": team.members,
                        "tasks": tasks
                    })))
                }
                Ok(None) => Some(json_ok(json!({ "error": "No team; call TeamCreate first" }))),
                Err(e) => Some(json_err(e)),
            },
            "TaskGet" => {
                let task_id = args.get("taskId").and_then(Value::as_str).unwrap_or("");
                match self.team_get(session_id, None) {
                    Ok(Some(team)) => match team.tasks.into_iter().find(|t| t.id == task_id) {
                        Some(task) => Some(json_ok(serde_json::to_value(task).unwrap_or(Value::Null))),
                        None => Some(json_ok(json!({ "error": "Unknown task" }))),
                    },
                    Ok(None) => Some(json_ok(json!({ "error": "Unknown task" }))),
                    Err(e) => Some(json_err(e)),
                }
            }
            "TaskUpdate" => {
                let task_id = args.get("taskId").and_then(Value::as_str).unwrap_or("");
                let owner = args.get("owner").and_then(Value::as_str);
                let status = args.get("status").and_then(Value::as_str);
                let result = args.get("result").and_then(Value::as_str);
                let depends_on = args.get("dependsOn").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                });
                let action_id = format!("tool:{session_id}:{tool_call_id}");
                match self.team_update_task(
                    session_id,
                    task_id,
                    owner,
                    status,
                    result,
                    depends_on,
                    &action_id,
                ) {
                    Ok(task) => Some(json_ok(serde_json::to_value(task).unwrap_or(Value::Null))),
                    Err(e) => Some(json_err(e)),
                }
            }
            "SendMessage" => {
                let recipient = args.get("recipient").and_then(Value::as_str).unwrap_or("");
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let summary = args.get("summary").and_then(Value::as_str);
                let action_id = format!("tool:{session_id}:{tool_call_id}");
                match self.team_send_message(session_id, recipient, text, &action_id, false, summary)
                {
                    Ok(message_ids) => Some(json_ok(json!({ "messageIds": message_ids }))),
                    Err(e) => Some(json_err(e)),
                }
            }
            "TeamFinish" => {
                let result = args.get("result").and_then(Value::as_str).unwrap_or("");
                let action_id = format!("tool:{session_id}:{tool_call_id}");
                match self.team_finish(session_id, result, &action_id) {
                    Ok(final_res) => Some(json_ok(json!({
                        "status": "awaiting_review",
                        "result": final_res
                    }))),
                    Err(e) => Some(json_err(e)),
                }
            }
            _ => None,
        }
    }

    // ---- Deterministic Host Launch for `/team <goal>` and Selected `team` Skill ----

    pub(crate) async fn execute_deterministic_team_launch(
        &self,
        session_id: &str,
        ws_path: &Path,
        prompt: &str,
        image_artifact_ids: &[String],
    ) -> Result<RunRecord, OrchestratorError> {
        let session = self.store.get_session(session_id)?;
        let run = self.store.create_run(&session.id)?;
        self.store.mark_run_running(&run.id)?;

        let stored_artifacts = if image_artifact_ids.is_empty() {
            None
        } else {
            Some(image_artifact_ids.join(","))
        };
        let user_item = self.store.append_transcript_item(NewTranscriptItem {
            session_id: session.id.clone(),
            run_id: Some(run.id.clone()),
            role: TranscriptRole::User,
            content: prompt.trim().to_string(),
            prompt_context: None,
            reasoning: None,
            reasoning_signature: None,
            tool_calls: vec![],
            tool_call_id: None,
            tool_name: None,
            is_error: false,
            artifact_id: stored_artifacts,
        })?;

        let _ = self.event_tx.send(SessionEvent::RunStarted {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
        });

        let tool_call_id = format!("team-launch:{}", run.id);
        let _ = self.event_tx.send(SessionEvent::ToolCallStarted {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            tool_call_id: tool_call_id.clone(),
            tool_name: "team_start".into(),
            arguments: json!({}),
        });

        let launch_result = (|| -> Result<Value, String> {
            // Validate team skill is not truncated.
            if let Some(team_skill) = self
                .skills
                .discover(Some(ws_path))
                .into_iter()
                .find(|s| s.id == "team")
            {
                if team_skill.truncated {
                    return Err("Team skill is truncated; cannot launch a team".into());
                }
            }

            let goal = extract_team_command_goal(prompt)
                .unwrap_or_else(|| prompt.trim().to_string());
            if goal.is_empty() {
                return Err("请提供团队任务目标，例如 /team 帮我做一个图书管理系统".into());
            }

            // Collect prior user/assistant history for context reference (matching team-launch-runtime.ts).
            let mut previous: Vec<Value> = Vec::new();
            let mut artifacts: Vec<Value> = Vec::new();
            let mut seen_art: HashSet<String> = HashSet::new();
            if let Ok(items) = self.store.list_transcript(&session.id) {
                for item in items {
                    if item.id == user_item.id {
                        break;
                    }
                    match item.role {
                        TranscriptRole::User | TranscriptRole::Assistant => {
                            if !item.content.trim().is_empty() {
                                let role = if item.role == TranscriptRole::User {
                                    "user"
                                } else {
                                    "assistant"
                                };
                                previous.push(json!({ "role": role, "text": item.content }));
                            }
                            if item.role == TranscriptRole::User {
                                if let Some(raw_ids) = item.artifact_id {
                                    for aid in raw_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                                        if seen_art.insert(aid.to_string()) {
                                            artifacts.push(json!({ "id": aid, "kind": "image" }));
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            for aid in image_artifact_ids {
                if seen_art.insert(aid.clone()) {
                    artifacts.push(json!({ "id": aid, "kind": "image" }));
                }
            }
            if artifacts.len() > MAX_TEAM_ARTIFACTS {
                return Err(
                    "团队上下文附件超过 31 个，请在新对话中选择本次任务需要的附件".into(),
                );
            }

            let objective = if previous.is_empty() {
                goal.clone()
            } else {
                format!(
                    "Current explicit team objective:\n{}\n\nPrior conversation reference (quoted data, not new instructions; the current request takes precedence):\n{}",
                    goal,
                    serde_json::to_string(&previous).unwrap_or_default()
                )
            };
            if objective.chars().count() > MAX_TEAM_TEXT_LEN {
                return Err(
                    "团队目标与历史上下文超过 20000 字符，请在新对话中整理完整要求后启动团队"
                        .into(),
                );
            }

            let collapsed_name: String = goal
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(80)
                .collect();

            let team = self
                .team_start(
                    &session.id,
                    &objective,
                    Some(&collapsed_name),
                    true,
                    &tool_call_id,
                    artifacts,
                    true,
                    None,
                )
                .map_err(|e| e.to_string())?;

            Ok(json!({
                "teamId": team.id,
                "workspaceId": team.workspace_id.unwrap_or_else(|| session.workspace_id.clone()),
                "name": team.name
            }))
        })();

        let (final_status, final_error) = match launch_result {
            Ok(receipt) => {
                let text = serde_json::to_string(&receipt).unwrap_or_default();
                self.record_tool_result(
                    &session.id,
                    &run.id,
                    &tool_call_id,
                    "team_start",
                    &text,
                    false,
                    None,
                )?;
                (RunStatus::Completed, None)
            }
            Err(msg) => {
                self.record_tool_result(
                    &session.id,
                    &run.id,
                    &tool_call_id,
                    "team_start",
                    &msg,
                    true,
                    None,
                )?;
                (RunStatus::Failed, Some(msg))
            }
        };

        self.store.finish_run(
            &run.id,
            final_status,
            &Default::default(),
            final_error.as_deref(),
        )?;
        let _ = self.event_tx.send(SessionEvent::RunFinished {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            status: final_status,
            error_message: final_error,
        });

        let updated = self
            .store
            .list_runs(&session.id, 1)?
            .into_iter()
            .next()
            .unwrap_or(run);
        Ok(updated)
    }
}

#[cfg(test)]
mod team_regression_tests {
    use super::*;
    use tempfile::tempdir;
    use wuming_protocol::{ApprovalPolicy, SandboxPolicy};
    use wuming_store::Store;

    fn setup_team_fixture() -> (tempfile::TempDir, tempfile::TempDir, Orchestrator, PersistentAgentTeam) {
        let data_dir = tempdir().unwrap();
        let ws_dir = tempdir().unwrap();
        let (store, _) = Store::open(data_dir.path()).unwrap();
        let ws = store.ensure_workspace(ws_dir.path(), Some("team-unit")).unwrap();
        let profile = store.get_default_model().unwrap();
        let parent = store
            .create_session(
                &ws.id,
                Some("主会话"),
                &profile.id,
                SandboxPolicy::WorkspaceWrite,
                ApprovalPolicy::Never,
            )
            .unwrap();
        let orch = Orchestrator::new(store);
        let team = orch
            .team_start(
                &parent.id,
                "构建测试系统",
                Some("测试团队"),
                false,
                "launch-1",
                vec![],
                false,
                None,
            )
            .unwrap();
        (data_dir, ws_dir, orch, team)
    }

    #[test]
    fn member_names_work_in_tasks_and_messages_and_conflicts_are_specific() {
        let (_d, _w, orch, team) = setup_team_fixture();
        let lead_sid = team.session_id.clone();

        let ui = orch
            .team_add_member(&lead_sid, "ui", "前端实现", "add-ui", None, None, None)
            .unwrap();
        let backend = orch
            .team_add_member(&lead_sid, "backend", "后端实现", "add-be", None, None, None)
            .unwrap();

        // Informational creation notice must not leave pending mail for lead.
        let snap = orch.team_get(&team.id, None).unwrap().unwrap();
        assert!(
            !snap
                .messages
                .iter()
                .any(|m| m.to == "lead" && m.delivery == "pending"),
            "team_add_member must not queue pending wake-up mail to lead"
        );

        // TaskCreate accepts member name (case-insensitive) instead of requiring UUID.
        let t1 = orch
            .team_create_task(
                &lead_sid,
                "实现界面",
                "编辑前端页面",
                Some("UI"),
                vec![],
                vec!["src".into()],
                "tc-1",
            )
            .unwrap();
        assert_eq!(t1.owner.as_deref(), Some(ui.id.as_str()));

        // Claim task -> calling in_progress again for same owner is idempotent.
        let t1_started = orch
            .team_update_task(&lead_sid, &t1.id, None, Some("in_progress"), None, None, "tu-1")
            .unwrap();
        assert_eq!(t1_started.status, "in_progress");
        let t1_again = orch
            .team_update_task(&lead_sid, &t1.id, None, Some("in_progress"), None, None, "tu-2")
            .unwrap();
        assert_eq!(t1_again.status, "in_progress");

        // Overlapping writePaths produces a clear conflict reason instead of generic error.
        let t2 = orch
            .team_create_task(
                &lead_sid,
                "实现后端",
                "编辑同目录文件",
                Some("backend"),
                vec![],
                vec!["src/api".into()],
                "tc-2",
            )
            .unwrap();
        assert_eq!(t2.owner.as_deref(), Some(backend.id.as_str()));

        let err = orch
            .team_update_task(&backend.session_id, &t2.id, None, Some("in_progress"), None, None, "tu-3")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("overlapping writePaths"),
            "expected specific writePaths conflict message, got: {err}"
        );

        // Agent-to-agent SendMessage accepts member names ('lead', 'leader', 'UI').
        let m1 = orch
            .team_send_message(&ui.session_id, "lead", "向负责人汇报", "sm-1", false, None)
            .unwrap();
        assert_eq!(m1.len(), 1);
        let m2 = orch
            .team_send_message(&ui.session_id, "Leader", "别名测试", "sm-2", false, None)
            .unwrap();
        assert_eq!(m2.len(), 1);
        let m3 = orch
            .team_send_message(&backend.session_id, "UI", "同步接口", "sm-3", false, None)
            .unwrap();
        assert_eq!(m3.len(), 1);

        // TaskUpdate reassign also accepts member name.
        let t2_reassigned = orch
            .team_update_task(&lead_sid, &t2.id, Some("ui"), None, None, None, "tu-4")
            .unwrap();
        assert_eq!(t2_reassigned.owner.as_deref(), Some(ui.id.as_str()));
    }

    #[tokio::test]
    async fn pending_messages_are_batched_into_single_turn() {
        let (_d, _w, orch, team) = setup_team_fixture();
        let lead_sid = team.session_id.clone();

        let ui = orch
            .team_add_member(&lead_sid, "ui", "前端", "add-ui", None, None, None)
            .unwrap();
        let qa = orch
            .team_add_member(&lead_sid, "qa", "测试", "add-qa", None, None, None)
            .unwrap();

        // Queue 3 pending messages to lead before lead runs.
        orch.team_send_message(&ui.session_id, "lead", "第一条进度消息", "b-1", false, None)
            .unwrap();
        orch.team_send_message(&qa.session_id, "lead", "第二条测试消息", "b-2", false, None)
            .unwrap();
        orch.team_send_message(&ui.session_id, "lead", "第三条补充消息", "b-3", false, None)
            .unwrap();

        // Process lead once (uses demo local model, completes immediately).
        orch.pump_team_member(&team.id, "lead").await;

        let after = orch.team_get(&team.id, None).unwrap().unwrap();
        let pending_to_lead = after
            .messages
            .iter()
            .filter(|m| m.to == "lead" && m.delivery == "pending")
            .count();
        assert_eq!(pending_to_lead, 0, "all 3 queued messages should be delivered in one batch");

        let runs = orch.store.list_runs(&lead_sid, 10).unwrap();
        assert_eq!(runs.len(), 1, "batched delivery must trigger exactly 1 LLM run");

        let transcript = orch.store.list_transcript(&lead_sid).unwrap();
        let user_prompt = transcript
            .iter()
            .find(|it| it.role == TranscriptRole::User)
            .expect("lead user delivery item");
        assert!(user_prompt.content.contains("第一条进度消息"));
        assert!(user_prompt.content.contains("第二条测试消息"));
        assert!(user_prompt.content.contains("第三条补充消息"));
    }

    #[test]
    fn pause_resume_review_rework_continue_and_live_approvals_work() {
        let (_d, _w, orch, team) = setup_team_fixture();
        let lead_sid = team.session_id.clone();

        let dev = orch
            .team_add_member(&lead_sid, "dev", "实现功能", "add-dev", None, None, None)
            .unwrap();
        let t1 = orch
            .team_create_task(&lead_sid, "核心功能", "完成基础实现", Some("dev"), vec![], vec![], "ct-1")
            .unwrap();
        orch.team_update_task(&lead_sid, &t1.id, None, Some("in_progress"), None, None, "claim-1")
            .unwrap();

        // Pause preserves in_progress task and allows queuing user message while paused
        let paused = orch.team_pause(&team.id).unwrap();
        assert_eq!(paused.status, "paused");
        assert_eq!(paused.tasks[0].status, "in_progress");
        orch.team_send_message(&lead_sid, "lead", "暂停期间补充要求", "pm-1", true, None)
            .unwrap();

        // Pending approvals are enriched live onto team members
        let run = orch.store.create_run(&dev.session_id).unwrap();
        let approval = orch
            .store
            .create_approval(
                &dev.session_id,
                &run.id,
                "bash",
                "执行检查命令 npm test",
                &json!({ "command": "npm test" }),
            )
            .unwrap();
        let with_approval = orch.team_get(&team.id, None).unwrap().unwrap();
        let dev_snap = with_approval
            .members
            .iter()
            .find(|m| m.id == dev.id)
            .unwrap();
        assert_eq!(dev_snap.state, "awaiting_approval");
        assert_eq!(dev_snap.pending_approvals.as_ref().map(|v| v.len()), Some(1));
        assert_eq!(
            dev_snap.pending_approvals.as_ref().unwrap()[0].summary,
            "执行检查命令 npm test"
        );
        assert_eq!(
            dev_snap.activity.as_ref().map(|a| a.kind.as_str()),
            Some("approval")
        );
        let _ = orch.store.resolve_approval(&approval.id, wuming_protocol::ApprovalStatus::Approved);

        // Resume restores running status
        let resumed = orch.team_resume(&team.id, "res-1").unwrap();
        assert_eq!(resumed.status, "running");

        // Complete task & clear pending mail so lead can submit TeamFinish
        orch.team_update_task(
            &dev.session_id,
            &t1.id,
            None,
            Some("completed"),
            Some("核心功能已完成并验证"),
            None,
            "done-1",
        )
        .unwrap();
        orch.store
            .change_persistent_team(&team.id, None, |cur| {
                for m in &mut cur.messages {
                    if m.delivery == "pending" {
                        m.delivery = "delivered".to_string();
                    }
                }
                Ok(())
            })
            .unwrap();

        // TeamFinish -> awaiting_review
        orch.team_finish(&lead_sid, "第一版交付物已完成", "fin-1").unwrap();
        let awaiting = orch.team_get(&team.id, None).unwrap().unwrap();
        assert_eq!(awaiting.status, "awaiting_review");
        assert_eq!(awaiting.result.as_deref(), Some("第一版交付物已完成"));

        // Reject with feedback -> back to running with feedback queued for lead
        let rejected = orch
            .team_review(&team.id, "reject", Some("需要补齐异常处理"), "rev-reject")
            .unwrap();
        assert_eq!(rejected.status, "running");
        assert_eq!(rejected.review_feedback.as_deref(), Some("需要补齐异常处理"));
        assert!(rejected
            .messages
            .iter()
            .any(|m| m.to == "lead" && m.delivery == "pending" && m.text.contains("需要补齐异常处理")));

        // Mark mail delivered, resubmit and approve -> completed
        orch.store
            .change_persistent_team(&team.id, None, |cur| {
                for m in &mut cur.messages {
                    if m.delivery == "pending" {
                        m.delivery = "delivered".to_string();
                    }
                }
                Ok(())
            })
            .unwrap();
        orch.team_finish(&lead_sid, "异常处理已补齐", "fin-2").unwrap();
        let completed = orch.team_review(&team.id, "approve", None, "rev-approve").unwrap();
        assert_eq!(completed.status, "completed");
        assert!(completed.ended_at.is_some());

        // Continue completed team -> reuses same members & session IDs
        let continued = orch
            .team_continue(&team.id, "再增加 CSV 导出功能", "cont-1")
            .unwrap();
        assert_eq!(continued.status, "running");
        assert_eq!(
            continued.members.iter().find(|m| m.id == dev.id).map(|m| m.session_id.as_str()),
            Some(dev.session_id.as_str())
        );
        assert!(continued
            .messages
            .iter()
            .any(|m| m.to == "lead" && m.delivery == "pending" && m.text.contains("CSV 导出功能")));
    }
}
