use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::io::{self, BufRead, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use wuming_gateway::{generate_auth_token, GatewayState};
use wuming_orchestrator::Orchestrator;
use wuming_protocol::{ApprovalPolicy, ProviderKind, SandboxPolicy, SessionEvent};
use wuming_store::{Store, UpsertModelInput};

#[derive(Parser)]
#[command(
    name = "wuming",
    version,
    about = "Pi-Wm 纯 Rust 本地优先 AI 编程工作台"
)]
struct Cli {
    /// 独立数据目录（默认 ~/.wuming-rust，与老版本完全隔离）
    #[arg(long, env = "WUMING_RUST_DATA_DIR")]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 查看纯 Rust 版状态、已保存模型和历史会话
    Status,

    /// 管理大模型配置（密钥加密存放在本地）
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },

    /// 启动交互式终端编程对话
    Chat {
        /// 目标项目文件夹路径（默认当前目录）
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        /// 指定模型名称或 ID（不填则使用默认模型）
        #[arg(short, long)]
        model: Option<String>,
        /// 继续已有会话 ID
        #[arg(long)]
        session: Option<String>,
        /// 沙盒权限：read-only | workspace-write | unrestricted
        #[arg(long, default_value = "workspace-write")]
        sandbox: String,
        /// 审批策略：on-risk | always | never
        #[arg(long, default_value = "on-risk")]
        approval: String,
    },

    /// 单次执行一条编程任务并输出结果
    Run {
        /// 要发给 AI 的指令
        prompt: String,
        /// 目标项目文件夹路径（默认当前目录）
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        /// 指定模型名称或 ID
        #[arg(short, long)]
        model: Option<String>,
        /// 沙盒权限：read-only | workspace-write | unrestricted
        #[arg(long, default_value = "workspace-write")]
        sandbox: String,
        /// 审批策略：on-risk | always | never
        #[arg(long, default_value = "on-risk")]
        approval: String,
    },

    /// 启动纯 Rust 本地 HTTP + WebSocket 网关服务
    Serve {
        /// 监听端口（仅绑定本机 127.0.0.1）
        #[arg(short, long, default_value_t = 18790)]
        port: u16,
        /// 自定义访问令牌（不填则自动随机生成）
        #[arg(long, env = "WUMING_RUST_TOKEN")]
        token: Option<String>,
    },

    /// 查看目标目录 Git 状态或差异
    Git {
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        /// 显示详细 diff 改动内容
        #[arg(long, default_value_t = false)]
        diff: bool,
        /// 查看已暂存（staged）差异
        #[arg(long, default_value_t = false)]
        staged: bool,
    },

    /// 列出已发现的 Skills 技能包
    Skills {
        #[arg(short, long)]
        workspace: Option<PathBuf>,
    },

    /// 列出已配置的 MCP 外部服务与信任状态
    Mcp {
        #[arg(short, long)]
        workspace: Option<PathBuf>,
    },

    /// 对已完成的运行记录做轨迹校验并生成 Ed25519 签名证明
    Eval {
        session_id: String,
        run_id: String,
    },

    /// 用纯 Rust CDP 浏览器直连检查指定网页（无需 Node/Playwright）
    Browser {
        url: String,
    },

    /// Pi-Dive 语音+看屏桌面代理（Windows/macOS 纯 Rust 原生，1:1 复刻 Freefall）
    PiDive {
        #[command(subcommand)]
        action: PiDiveAction,
    },

    /// 直接拉起纯 Rust 原生桌面客户端（wuming-desktop）
    Desktop,
}

#[derive(Subcommand)]
enum PiDiveAction {
    /// 查看 Pi-Dive 状态、运行模式与系统平台信息
    Status,
    /// 检查当前系统（Windows / macOS）屏幕捕获、无障碍权限与热键就绪状态
    Doctor,
    /// 离线免密钥试跑演示（Dry-run，不点任何按钮、数据不出本机）
    Demo {
        /// 演示指令，默认 "scroll down"
        #[arg(default_value = "scroll down")]
        text: String,
        /// 模式：dry-run | guide
        #[arg(long, default_value = "dry-run")]
        mode: String,
    },
    /// 执行一条 Pi-Dive 桌面任务或毫秒级本地口令
    Run {
        /// 自然语言指令或本地口令
        text: String,
        /// 运行模式：dry-run | background | drive | guide（默认 dry-run）
        #[arg(long, default_value = "dry-run")]
        mode: String,
        /// 可选模型覆盖（如 gemini:gemini-2.5-flash / ollama:qwen2.5vl / fake:demo）
        #[arg(long)]
        provider: Option<String>,
        /// 隐私单应用模式：仅捕获指定应用窗口，其余区域涂黑
        #[arg(long)]
        private: Option<String>,
        /// 允许驾驶模式（Drive）控制真实鼠标和键盘
        #[arg(long, default_value_t = false)]
        allow_drive: bool,
    },
    /// 启动标准 Pi-Dive MCP Server（stdio，可供 Claude Code / Codex / Cursor 接入）
    Mcp,
    /// 管理按软件生效的操作习惯备注（App Notes）
    Notes {
        #[command(subcommand)]
        op: PiDiveNotesOp,
    },
    /// 查看或删除已保存的常用便携流程（Saved Routines）
    Routines {
        /// 删除指定名称的流程
        #[arg(long)]
        remove: Option<String>,
    },
    /// 查看最近一次运行的六大计时器延迟明细表
    Replay,
    /// 立刻紧急停止所有正在执行的 Pi-Dive 任务并释放按键
    Stop,
}

#[derive(Subcommand)]
enum PiDiveNotesOp {
    /// 列出所有应用备注
    List,
    /// 为某个应用添加一条备注（最多 10 个应用，每个 5 条）
    Add { app: String, note: String },
    /// 移除某个应用的全部备注
    Remove { app: String },
    /// 清空全部应用备注
    Clear,
}

#[derive(Subcommand)]
enum ModelAction {
    /// 列出所有已配置模型
    List,
    /// 新增或更新一个模型配置
    Add {
        /// 给这个配置起个好记的名字（如 deepseek / claude）
        #[arg(long)]
        name: String,
        /// 接口类型：openai-compatible | anthropic | demo
        #[arg(long, default_value = "openai-compatible")]
        provider: String,
        /// 接口地址（如 https://api.deepseek.com/v1）
        #[arg(long)]
        base_url: String,
        /// 模型标识（如 deepseek-chat / claude-sonnet-4-5）
        #[arg(long)]
        model: String,
        /// 模型 API 密钥（将加密写入本地数据库）
        #[arg(long)]
        api_key: Option<String>,
        /// 上下文窗口大小
        #[arg(long, default_value_t = 128_000)]
        context_window: u32,
        /// 单次最大输出 Token 数
        #[arg(long, default_value_t = 4_096)]
        max_output_tokens: u32,
        /// 设为默认模型
        #[arg(long, default_value_t = true)]
        default: bool,
    },
    /// 切换默认模型
    Default { name: String },
    /// 删除模型配置
    Remove { name: String },
    /// 实测模型接口连通性与延迟
    Test { name: String },
}

fn resolve_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        return PathBuf::from(home).join(".wuming-rust");
    }
    PathBuf::from(".wuming-rust-data")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();
    let data_dir = resolve_data_dir(cli.data_dir);
    let (store, recovery) = Store::open(&data_dir)?;

    if recovery.interrupted_runs > 0 || recovery.cancelled_approvals > 0 {
        eprintln!(
            "[恢复提示] 检测到上次未正常结束的任务：已自动中断 {} 个任务、取消 {} 个待审批请求。",
            recovery.interrupted_runs, recovery.cancelled_approvals
        );
    }

    match cli.command {
        Commands::Status => cmd_status(&store),
        Commands::Model { action } => cmd_model(store, action).await,
        Commands::Run {
            prompt,
            workspace,
            model,
            sandbox,
            approval,
        } => cmd_run(store, prompt, workspace, model, sandbox, approval).await,
        Commands::Chat {
            workspace,
            model,
            session,
            sandbox,
            approval,
        } => cmd_chat(store, workspace, model, session, sandbox, approval).await,
        Commands::Serve { port, token } => cmd_serve(store, port, token).await,
        Commands::Git {
            workspace,
            diff,
            staged,
        } => {
            let dir = workspace.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            if diff {
                let d = wuming_sandbox::git::git_diff(&dir, staged, None).await?;
                println!("{}", if d.trim().is_empty() { "(无改动)" } else { &d });
            } else {
                let st = wuming_sandbox::git::git_status(&dir).await?;
                println!("{}", serde_json::to_string_pretty(&st)?);
            }
            Ok(())
        }
        Commands::Skills { workspace } => {
            let orch = Orchestrator::new(store);
            let dir = workspace.or_else(|| std::env::current_dir().ok());
            for s in orch.skills().discover(dir.as_deref()) {
                let tag = match (s.source.as_str(), s.scope.as_str()) {
                    ("builtin", _) => "系统内置",
                    (_, "global") => "用户全局",
                    _ => "当前项目",
                };
                println!(
                    "[{}] {:<18} ({}) {}",
                    tag,
                    s.id,
                    if s.enabled { "启用" } else { "禁用" },
                    s.description
                );
            }
            Ok(())
        }
        Commands::Mcp { workspace } => {
            let orch = Orchestrator::new(store);
            let dir = workspace.or_else(|| std::env::current_dir().ok());
            for srv in orch.mcp().list_servers(dir.as_deref()) {
                println!(
                    "[{}] {:<16} {:<6} 状态:{:<10} 摘要:{}...",
                    srv.scope,
                    srv.id,
                    srv.transport,
                    srv.discovery_status,
                    &srv.config_digest[..12]
                );
            }
            Ok(())
        }
        Commands::Eval { session_id, run_id } => {
            let orch = Orchestrator::new(store);
            let (rep, att) = orch.evaluate_run(
                &session_id,
                &run_id,
                &[
                    wuming_eval::GraderSpec::TrajectoryIntegrity,
                    wuming_eval::GraderSpec::MinStructuralScore { min_score: 0.7 },
                ],
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "report": rep,
                    "attestation": att,
                    "verified": wuming_eval::verify_attestation(&att)
                }))?
            );
            Ok(())
        }
        Commands::Browser { url } => {
            let snap = wuming_sandbox::browser::inspect_page_cdp(&url, false).await?;
            println!("URL  : {}\n标题 : {}\n\n{}", snap.url, snap.title, snap.text_preview);
            Ok(())
        }
        Commands::PiDive { action } => cmd_pi_dive(store, action).await,
        Commands::Desktop => {
            let exe = std::env::current_exe()?;
            let sibling = exe.with_file_name(if cfg!(windows) {
                "wuming-desktop.exe"
            } else {
                "wuming-desktop"
            });
            if sibling.exists() {
                std::process::Command::new(&sibling).spawn()?;
                println!("已启动纯 Rust 原生桌面客户端：{}", sibling.display());
                Ok(())
            } else {
                Err(anyhow!(
                    "未找到 {}，请先在 wuming-rust 目录执行 cargo build --workspace",
                    sibling.display()
                ))
            }
        }
    }
}

fn cmd_status(store: &Store) -> Result<()> {
    let models = store.list_models()?;
    let workspaces = store.list_workspaces()?;
    let sessions = store.list_sessions(None, false)?;

    println!("=== Wuming Rust 状态 ===");
    println!("数据目录 : {}", store.data_dir().display());
    println!("引擎版本 : wuming-rust/{}", env!("CARGO_PKG_VERSION"));
    println!("已配模型 : {} 个", models.len());
    for m in &models {
        println!(
            "  {} {} [{}] -> {} ({})",
            if m.is_default { "*" } else { " " },
            m.name,
            m.provider.as_str(),
            m.model_id,
            if m.has_api_key { "已配置密钥" } else { "无密钥" }
        );
    }
    println!("工作区数 : {} 个", workspaces.len());
    println!("活跃会话 : {} 个", sessions.len());
    Ok(())
}

async fn cmd_model(store: Store, action: ModelAction) -> Result<()> {
    match action {
        ModelAction::List => {
            for m in store.list_models()? {
                println!(
                    "{} {:<16} {:<18} {:<24} {} ({})",
                    if m.is_default { "*" } else { " " },
                    m.name,
                    m.provider.as_str(),
                    m.model_id,
                    m.base_url,
                    if m.has_api_key { "密钥已加密保存" } else { "无密钥" }
                );
            }
        }
        ModelAction::Add {
            name,
            provider,
            base_url,
            model,
            api_key,
            context_window,
            max_output_tokens,
            default,
        } => {
            let kind = ProviderKind::parse(&provider)
                .ok_or_else(|| anyhow!("不支持的 provider: {provider}（可选 openai-compatible / anthropic / demo）"))?;
            let saved = store.upsert_model(UpsertModelInput {
                name,
                provider: kind,
                base_url,
                model_id: model,
                api_key,
                context_window,
                max_output_tokens,
                set_default: default,
            })?;
            println!(
                "已保存模型配置：{}（{} / {}）{}",
                saved.name,
                saved.provider.as_str(),
                saved.model_id,
                if saved.is_default { " [默认]" } else { "" }
            );
        }
        ModelAction::Default { name } => {
            let m = store.set_default_model(&name)?;
            println!("已将默认模型切换为：{}（{}）", m.name, m.model_id);
        }
        ModelAction::Remove { name } => {
            store.delete_model(&name)?;
            println!("已删除模型配置：{name}");
        }
        ModelAction::Test { name } => {
            let orch = Orchestrator::new(store);
            let (ms, preview) = orch.test_model_connection(&name).await?;
            println!("连接成功：{name} | 耗时 {ms} ms | 回复：{preview}");
        }
    }
    Ok(())
}

async fn cmd_run(
    store: Store,
    prompt: String,
    workspace: Option<PathBuf>,
    model_name: Option<String>,
    sandbox_str: String,
    approval_str: String,
) -> Result<()> {
    let ws_path = match workspace {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    let sandbox = SandboxPolicy::parse(&sandbox_str)
        .ok_or_else(|| anyhow!("无效的 sandbox 策略: {sandbox_str}"))?;
    let approval = ApprovalPolicy::parse(&approval_str)
        .ok_or_else(|| anyhow!("无效的 approval 策略: {approval_str}"))?;

    let ws = store.ensure_workspace(&ws_path, None)?;
    let model = match model_name {
        Some(ref n) => store.get_model(n)?,
        None => store.get_default_model()?,
    };
    let session = store.create_session(&ws.id, Some("单次任务"), &model.id, sandbox, approval)?;
    let orch = Orchestrator::new(store);

    run_turn_with_terminal_ui(&orch, &session.id, &prompt).await?;
    Ok(())
}

async fn cmd_chat(
    store: Store,
    workspace: Option<PathBuf>,
    model_name: Option<String>,
    session_id: Option<String>,
    sandbox_str: String,
    approval_str: String,
) -> Result<()> {
    let ws_path = match workspace {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    let sandbox = SandboxPolicy::parse(&sandbox_str)
        .ok_or_else(|| anyhow!("无效的 sandbox 策略: {sandbox_str}"))?;
    let approval = ApprovalPolicy::parse(&approval_str)
        .ok_or_else(|| anyhow!("无效的 approval 策略: {approval_str}"))?;

    let ws = store.ensure_workspace(&ws_path, None)?;
    let mut current_session = if let Some(sid) = session_id {
        store.get_session(&sid)?
    } else {
        let model = match model_name {
            Some(ref n) => store.get_model(n)?,
            None => store.get_default_model()?,
        };
        store.create_session(&ws.id, Some("终端对话"), &model.id, sandbox, approval)?
    };

    let orch = Orchestrator::new(store.clone());
    let model = store.get_model(&current_session.model_profile_id)?;

    println!("==========================================");
    println!("  Pi-Wm 纯 Rust 工作台（独立内核 v{}）", env!("CARGO_PKG_VERSION"));
    println!("  工作区 : {}", ws.root_path);
    println!("  模型   : {} ({})", model.name, model.model_id);
    println!(
        "  策略   : 沙盒={} | 审批={}",
        current_session.sandbox_policy.as_str(),
        current_session.approval_policy.as_str()
    );
    println!("  会话ID : {}", current_session.id);
    println!("  输入 /help 查看命令，输入 /exit 退出");
    println!("==========================================\n");

    let stdin = io::stdin();
    loop {
        print!("你 > ");
        io::stdout().flush()?;

        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        if let Some(cmd) = input.strip_prefix('/') {
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            match parts.first().copied().unwrap_or("") {
                "exit" | "quit" => break,
                "help" => {
                    println!("可用命令：");
                    println!("  /models                          列出已配置模型");
                    println!("  /use <模型名>                    切换当前会话使用的模型");
                    println!("  /sandbox <read-only|workspace-write|unrestricted>  切换文件/命令权限");
                    println!("  /approval <on-risk|always|never> 切换操作审批方式");
                    println!("  /history                         查看当前会话历史消息");
                    println!("  /sessions                        查看本工作区的所有会话");
                    println!("  /new [标题]                      新建一段对话");
                    println!("  /exit                            退出");
                }
                "models" => {
                    for m in store.list_models()? {
                        println!(
                            "  {} {} [{}] -> {}",
                            if m.id == current_session.model_profile_id {
                                ">"
                            } else {
                                " "
                            },
                            m.name,
                            m.provider.as_str(),
                            m.model_id
                        );
                    }
                }
                "use" => {
                    if let Some(name) = parts.get(1) {
                        match store.get_model(name) {
                            Ok(m) => {
                                current_session =
                                    store.update_session_model(&current_session.id, &m.id)?;
                                println!("已切换当前会话模型为：{} ({})", m.name, m.model_id);
                            }
                            Err(e) => println!("切换失败：{e}"),
                        }
                    } else {
                        println!("用法：/use <模型名>");
                    }
                }
                "sandbox" => {
                    if let Some(p) = parts.get(1).and_then(|s| SandboxPolicy::parse(s)) {
                        current_session = store.update_session_policies(
                            &current_session.id,
                            p,
                            current_session.approval_policy,
                        )?;
                        println!("沙盒权限已更新为：{}", p.as_str());
                    } else {
                        println!("可选值：read-only | workspace-write | unrestricted");
                    }
                }
                "approval" => {
                    if let Some(p) = parts.get(1).and_then(|s| ApprovalPolicy::parse(s)) {
                        current_session = store.update_session_policies(
                            &current_session.id,
                            current_session.sandbox_policy,
                            p,
                        )?;
                        println!("审批策略已更新为：{}", p.as_str());
                    } else {
                        println!("可选值：on-risk | always | never");
                    }
                }
                "history" => {
                    for item in store.list_transcript(&current_session.id)? {
                        println!(
                            "[#{:02} {:?}] {}",
                            item.seq,
                            item.role,
                            item.content.chars().take(200).collect::<String>()
                        );
                    }
                }
                "sessions" => {
                    for s in store.list_sessions(Some(&ws.id), false)? {
                        println!(
                            "  {} {}  {} (版本:{}, Token:{}/{})",
                            if s.id == current_session.id { ">" } else { " " },
                            s.id,
                            s.title,
                            s.revision,
                            s.total_input_tokens,
                            s.total_output_tokens
                        );
                    }
                }
                "new" => {
                    let title = if parts.len() > 1 {
                        Some(parts[1..].join(" "))
                    } else {
                        None
                    };
                    current_session = store.create_session(
                        &ws.id,
                        title.as_deref(),
                        &current_session.model_profile_id,
                        current_session.sandbox_policy,
                        current_session.approval_policy,
                    )?;
                    println!("已新建会话：{} ({})", current_session.id, current_session.title);
                }
                other => println!("未知命令 /{other}，输入 /help 查看说明"),
            }
            continue;
        }

        run_turn_with_terminal_ui(&orch, &current_session.id, input).await?;
    }

    println!("已退出，所有会话记录均已保存。");
    Ok(())
}

async fn run_turn_with_terminal_ui(
    orch: &Orchestrator,
    session_id: &str,
    prompt: &str,
) -> Result<()> {
    let mut events = orch.subscribe();
    let orch_for_ui = orch.clone();
    let sid_filter = session_id.to_string();

    let ui_task = tokio::spawn(async move {
        let mut printed_reasoning_header = false;
        let mut printed_text_header = false;

        loop {
            let evt = match events.recv().await {
                Ok(e) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match evt {
                SessionEvent::ReasoningDelta {
                    session_id, delta, ..
                } if session_id == sid_filter => {
                    if !printed_reasoning_header {
                        print!("\n[思考] ");
                        printed_reasoning_header = true;
                    }
                    print!("{delta}");
                    let _ = io::stdout().flush();
                }
                SessionEvent::TextDelta {
                    session_id, delta, ..
                } if session_id == sid_filter => {
                    if !printed_text_header {
                        if printed_reasoning_header {
                            println!();
                        }
                        print!("\nAI > ");
                        printed_text_header = true;
                    }
                    print!("{delta}");
                    let _ = io::stdout().flush();
                }
                SessionEvent::Retrying {
                    session_id,
                    next_attempt,
                    max_attempts,
                    delay_ms,
                    error,
                    ..
                } if session_id == sid_filter => {
                    println!(
                        "\n[自动重试 {next_attempt}/{max_attempts}] 临时连接波动（{delay_ms}ms 后重试）：{error}"
                    );
                    printed_reasoning_header = false;
                    printed_text_header = false;
                }
                SessionEvent::ToolCallStarted {
                    session_id,
                    tool_name,
                    arguments,
                    ..
                } if session_id == sid_filter => {
                    println!("\n[工具开始] {tool_name} {}", arguments);
                    printed_reasoning_header = false;
                    printed_text_header = false;
                }
                SessionEvent::ToolCallFinished {
                    session_id,
                    tool_name,
                    is_error,
                    artifact_id,
                    ..
                } if session_id == sid_filter => {
                    let state = if is_error { "失败" } else { "完成" };
                    match artifact_id {
                        Some(art) => println!("[工具{state}] {tool_name}（完整输出已存附件 {art}）"),
                        None => println!("[工具{state}] {tool_name}"),
                    }
                }
                SessionEvent::WaitingForSubagents {
                    session_id,
                    active_count,
                    subagents,
                    ..
                } if session_id == sid_filter && active_count > 0 => {
                    let names = subagents
                        .iter()
                        .map(|s| s.name.as_str())
                        .collect::<Vec<_>>()
                        .join("、");
                    println!("\n[后台子助手] 正在等待 {active_count} 个后台子助手完成（{names}）...");
                    printed_reasoning_header = false;
                    printed_text_header = false;
                }
                SessionEvent::ApprovalRequested { approval }
                    if approval.session_id == sid_filter
                        || orch_for_ui.is_descendant_of(&approval.session_id, &sid_filter) =>
                {
                    let summary = if approval.session_id == sid_filter {
                        approval.summary.clone()
                    } else {
                        let child_title = orch_for_ui
                            .store()
                            .get_session(&approval.session_id)
                            .map(|s| s.title)
                            .unwrap_or_else(|_| approval.session_id.clone());
                        format!("[子助手: {child_title}] {}", approval.summary)
                    };
                    let args = approval.arguments.clone();
                    let approved = tokio::task::spawn_blocking(move || {
                        println!("\n[需要你确认] {summary}");
                        println!("  参数: {args}");
                        print!("  是否允许执行？(y/N): ");
                        let _ = io::stdout().flush();
                        let mut answer = String::new();
                        let _ = io::stdin().read_line(&mut answer);
                        let normalized = answer.trim().to_ascii_lowercase();
                        matches!(normalized.as_str(), "y" | "yes")
                    })
                    .await
                    .unwrap_or(false);
                    let _ = orch_for_ui.resolve_approval(&approval.id, approved);
                }
                SessionEvent::CompactionProgress {
                    session_id,
                    status,
                } if session_id == sid_filter => {
                    let msg = match status.as_str() {
                        "running" => "正在自动压缩较早上下文...",
                        "complete" => "上下文压缩完成，继续执行。",
                        "cancelled" => "上下文压缩已取消。",
                        _ => "上下文压缩未完成。",
                    };
                    println!("\n[上下文压缩] {msg}");
                    printed_reasoning_header = false;
                    printed_text_header = false;
                }
                SessionEvent::RunFinished {
                    session_id,
                    status,
                    error_message,
                    ..
                } if session_id == sid_filter => {
                    println!();
                    if let Some(err) = error_message {
                        println!("[结束: {}] 原因: {}", status.as_str(), err);
                    }
                    break;
                }
                _ => {}
            }
        }
    });

    let run = orch.run_turn(session_id, prompt).await?;
    let _ = ui_task.await;
    println!(
        "[本次统计] 状态:{} | 输入 Token:{} | 输出 Token:{}\n",
        run.status.as_str(),
        run.usage.input_tokens,
        run.usage.output_tokens
    );
    Ok(())
}

async fn cmd_serve(store: Store, port: u16, token: Option<String>) -> Result<()> {
    let auth_token = token.unwrap_or_else(generate_auth_token);
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let orch = Orchestrator::new(store);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let _poller = orch.spawn_automation_poller(std::time::Duration::from_secs(15), shutdown.clone());
    let _team_scheduler = orch.spawn_team_scheduler(shutdown.clone());
    let state = GatewayState::new(orch, auth_token.clone(), port);

    println!("=== Wuming Rust 本地网关与工作台已启动 ===");
    println!("网页工作台 : http://{addr}/?token={auth_token}");
    println!("手机端入口 : http://{addr}/phone");
    println!("WebSocket  : ws://{addr}/ws?token={auth_token}");
    println!("访问令牌   : {auth_token}");
    println!("按 Ctrl+C 停止服务。");

    wuming_gateway::serve(addr, state).await?;
    shutdown.cancel();
    Ok(())
}

async fn cmd_pi_dive(store: Store, action: PiDiveAction) -> Result<()> {
    let orch = Orchestrator::new(store);
    let pi = orch.pi_dive().clone();

    match action {
        PiDiveAction::Status => {
            println!("{}", serde_json::to_string_pretty(&pi.status_json())?);
            Ok(())
        }
        PiDiveAction::Doctor => {
            let diag = pi.diagnose();
            println!("=== Pi-Dive 系统自检 ({}) ===", diag.platform);
            println!("原生支持 : {}", if diag.native_supported { "是" } else { "否" });
            println!("视觉浮层 : {}", if diag.overlay_supported { "支持" } else { "不支持" });
            println!("显示器数 : {}", diag.displays.len());
            if let Some(front) = &diag.frontmost_app {
                println!("前台应用 : {front}");
            }
            for p in &diag.permissions {
                println!(
                    "  [{}] {} — {}",
                    if p.granted { "OK" } else { "缺失" },
                    p.name,
                    p.required_for
                );
                if !p.granted && !p.fix_hint.is_empty() {
                    println!("       修复方式: {}", p.fix_hint);
                }
            }
            if diag.problems.is_empty() {
                println!("状态结论 : 全部就绪，可以直接使用 Pi-Dive！");
            } else {
                println!("待处理项 : {}", diag.problems.join("; "));
            }
            Ok(())
        }
        PiDiveAction::Demo { text, mode } => {
            let parsed_mode = wuming_pi_dive::Mode::parse(&mode)
                .ok_or_else(|| anyhow!("无效模式 '{mode}'，可选 dry-run 或 guide"))?;
            let fake = std::sync::Arc::new(wuming_pi_dive::FakeDesktopBackend::new());
            let demo_rt = wuming_pi_dive::PiDiveRuntime::with_backend(
                orch.store().data_dir(),
                orch.ai().clone(),
                fake,
            );
            let task = demo_rt
                .start_task(text, Some(parsed_mode), Some("fake:demo".into()), None)
                .await
                .map_err(|e| anyhow!(e))?;
            for _ in 0..80 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if let Some(t) = demo_rt.get_task(task.id) {
                    if t.state != "running" && t.state != "waiting_confirm" {
                        println!("=== Pi-Dive 离线演示完成 [{}] ===", t.mode.as_str());
                        for step in &t.steps {
                            println!("  • {step}");
                        }
                        if let Some(ans) = t.answer {
                            println!("\n[屏幕回答卡片]\n{ans}");
                        }
                        if let Some(sum) = t.summary {
                            println!("\n结论: {sum}");
                        }
                        break;
                    }
                }
            }
            Ok(())
        }
        PiDiveAction::Run {
            text,
            mode,
            provider,
            private,
            allow_drive,
        } => {
            let parsed_mode = wuming_pi_dive::Mode::parse(&mode)
                .ok_or_else(|| anyhow!("无效模式 '{mode}'"))?;
            if parsed_mode != wuming_pi_dive::Mode::DryRun && parsed_mode != wuming_pi_dive::Mode::Guide {
                let _ = pi.set_enabled(true, None);
            }
            let mut patch = serde_json::Map::new();
            if allow_drive {
                patch.insert("allowDriveMode".into(), serde_json::json!(true));
            }
            if let Some(priv_app) = private {
                patch.insert("privateApp".into(), serde_json::json!(priv_app));
            }
            if !patch.is_empty() {
                let _ = pi.update_settings(serde_json::Value::Object(patch));
            }
            let mut rx = pi.subscribe();
            let model_ctx = orch.resolve_pi_dive_model().await.ok();
            let task = pi
                .start_task(text, Some(parsed_mode), provider, model_ctx)
                .await
                .map_err(|e| anyhow!(e))?;
            println!(
                "已启动 Pi-Dive 任务 #{} [模式: {}]（连按两次 Esc 可随时急停）",
                task.id,
                task.mode.as_str()
            );

            let mut printed_steps = 0usize;
            loop {
                match rx.recv().await {
                    Ok(wuming_pi_dive::PiDiveEvent::Say { text }) => {
                        println!("[Pi-Dive] {text}");
                    }
                    Ok(wuming_pi_dive::PiDiveEvent::ConfirmRequested { request }) => {
                        print!(
                            "\n[高危确认 {}s] {} ({})\n输入 y 同意执行，其他任意键拒绝: ",
                            request.timeout_s, request.line, request.reason
                        );
                        io::stdout().flush()?;
                        let mut ans = String::new();
                        io::stdin().lock().read_line(&mut ans)?;
                        let approved = matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                        let _ = pi.resolve_confirmation(&request.confirm_id, approved);
                    }
                    Ok(wuming_pi_dive::PiDiveEvent::TaskUpdated { task: t }) if t.id == task.id => {
                        for step in t.steps.iter().skip(printed_steps) {
                            println!("  → {step}");
                        }
                        printed_steps = t.steps.len();
                        if t.state != "running" && t.state != "waiting_confirm" {
                            println!(
                                "\n[任务结束: {}] {}",
                                t.state,
                                t.summary.unwrap_or_default()
                            );
                            break;
                        }
                    }
                    Ok(wuming_pi_dive::PiDiveEvent::Killed { reason }) => {
                        println!("\n[紧急急停] {reason}");
                        break;
                    }
                    Err(_) => break,
                    _ => {}
                }
            }
            Ok(())
        }
        PiDiveAction::Mcp => {
            wuming_pi_dive::serve_mcp_stdio(pi)
                .await
                .map_err(|e| anyhow!(e))
        }
        PiDiveAction::Notes { op } => {
            match op {
                PiDiveNotesOp::List => {
                    let store = pi.list_app_notes();
                    println!("{}", serde_json::to_string_pretty(&store)?);
                }
                PiDiveNotesOp::Add { app, note } => {
                    let store = pi.add_app_note(&app, &note).map_err(|e| anyhow!(e))?;
                    println!("已添加应用备注，当前列表：\n{}", serde_json::to_string_pretty(&store)?);
                }
                PiDiveNotesOp::Remove { app } => {
                    let store = pi.remove_app_note(&app).map_err(|e| anyhow!(e))?;
                    println!("已删除 '{app}' 的备注，剩余 {} 个应用。", store.apps.len());
                }
                PiDiveNotesOp::Clear => {
                    let _ = pi.clear_app_notes().map_err(|e| anyhow!(e))?;
                    println!("已清空全部应用备注。");
                }
            }
            Ok(())
        }
        PiDiveAction::Routines { remove } => {
            if let Some(name) = remove {
                let list = pi.remove_routine(&name).map_err(|e| anyhow!(e))?;
                println!("已删除流程 '{name}'，剩余 {} 个流程。", list.len());
            } else {
                let list = pi.list_routines();
                println!("{}", serde_json::to_string_pretty(&list)?);
            }
            Ok(())
        }
        PiDiveAction::Replay => {
            match wuming_pi_dive::ClockRecorder::replay_latest(pi.data_dir()) {
                Ok((_, table)) => println!("{table}"),
                Err(msg) => println!("{msg}"),
            }
            Ok(())
        }
        PiDiveAction::Stop => {
            let res = pi.stop_all("CLI pi-dive stop");
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
    }
}
