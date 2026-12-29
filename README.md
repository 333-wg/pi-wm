<div align="center">

<img src="assets/wuming-clover.png" alt="Pi-Wm Logo" width="96" />

<h1>Pi-Wm</h1>

<p><strong>100% 纯 Rust 原生打造的轻量级本地优先 AI 工作台</strong></p>

<p>安装包约 14 MB · 零 Electron / Node.js / Python · Windows &amp; macOS 原生双端</p>

<p>
  <a href="https://github.com/333-wg/pi-wm/releases/latest"><img src="https://img.shields.io/github/v/release/333-wg/pi-wm?style=flat-square&color=10b981&label=Release" alt="Latest Release" /></a>
  <img src="https://img.shields.io/badge/Rust-100%25%20Native-1f2937?style=flat-square&logo=rust&logoColor=white" alt="100% Rust" />
  <img src="https://img.shields.io/badge/Platform-Windows%20%7C%20macOS-059669?style=flat-square" alt="Windows and macOS" />
  <img src="https://img.shields.io/badge/Installer-~14%20MB%20%C2%B7%20Zero%20Electron-0f766e?style=flat-square" alt="Lightweight Installer" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-334155?style=flat-square" alt="MIT License" /></a>
</p>

<p>
  <a href="https://wuming-official.pages.dev/"><strong>产品官网</strong></a>
  &nbsp;·&nbsp;
  <a href="#立即下载"><strong>立即下载</strong></a>
  &nbsp;·&nbsp;
  <a href="#核心亮点">核心亮点</a>
  &nbsp;·&nbsp;
  <a href="#界面预览">界面预览</a>
  &nbsp;·&nbsp;
  <a href="#功能一览">功能一览</a>
  &nbsp;·&nbsp;
  <a href="#从源码构建">从源码构建</a>
  &nbsp;·&nbsp;
  <a href="#致谢与协议">致谢</a>
</p>

</div>

---

> [!TIP]
> **v0.2.0 全面进化为纯 Rust 原生内核**：彻底告别 Electron 与 Node.js / Python 运行时依赖，安装包缩小至约 **14 MB**，启动更快、内存更低。
> 新版数据独立保存在 `~/.wuming-rust`，与旧版完全隔离、不会清空原有记录；原 Electron 历史代码已归档在 [`legacy-electron`](https://github.com/333-wg/pi-wm/tree/legacy-electron) 分支。

> [!NOTE]
> **本地优先，不等于完全离线**：项目文件读写、终端执行、密钥加密与会话状态全部由本机服务掌管；接入远程大模型时，请求与相关上下文会发送至你自行配置的模型服务商。

---

## 核心亮点

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>⚡ 极致轻快，单文件开箱</h3>
      <p>100% 纯 Rust 从底层引擎到原生窗口（<code>tao</code> + <code>wry</code>）完整重写。无需预装 Node.js、Electron、Playwright 或 Python，安装包仅约 14 MB，双击秒开。</p>
    </td>
    <td width="50%" valign="top">
      <h3>🧩 一站式本地编程工作台</h3>
      <p>将多模型对话、项目文件树、Git 差异提交、原生终端（ConPTY / Zsh）、内置分屏预览浏览器、Skills 与 MCP 集中在同一界面内完成。</p>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>🤝 从单任务到 Agent Teams 协作</h3>
      <p>支持子任务三层嵌套委派、<strong>Agent Teams</strong> 泳道依赖画布与实时消息流、多步目标验收与定时计划任务，把复杂开发拆解并行推进。</p>
    </td>
    <td width="50%" valign="top">
      <h3>🎙️ Pi-Dive 语音与看屏桌面代理</h3>
      <p>Windows &amp; macOS 双端原生屏幕感知与操控，支持密码管理器自动涂黑、隐私单应用模式、双击 Esc 急停、本地语音朗读，并内置标准 MCP Server。</p>
    </td>
  </tr>
</table>

---

## 界面预览

<table>
  <tr>
    <td align="center" valign="top" width="50%">
      <a href="docs/images/workbench.png"><img src="docs/images/workbench.png" alt="Pi-Wm v0.2.0 主工作台" width="520" /></a>
      <br /><strong>主工作台</strong>
      <br /><sub>多模型对话、代码修改、运行诊断、用量趋势与思考控制一屏协同</sub>
    </td>
    <td align="center" valign="top" width="50%">
      <a href="docs/images/agent-teams.png"><img src="docs/images/agent-teams.png" alt="Agent Teams 协作画布" width="520" /></a>
      <br /><strong>Agent Teams 协作画布</strong>
      <br /><sub>负责人调度、分阶段任务依赖泳道、成员分工与实时动态</sub>
    </td>
  </tr>
  <tr>
    <td align="center" valign="top" width="50%">
      <a href="docs/images/pi-dive.png"><img src="docs/images/pi-dive.png" alt="Pi-Dive 语音与看屏桌面代理及贾维斯悬浮球" width="520" /></a>
      <br /><strong>Pi-Dive 语音看屏与贾维斯悬浮球</strong>
      <br /><sub>双端原生看屏操控、双击 Esc 急停护栏、真人语音与悬浮球随行</sub>
    </td>
    <td align="center" valign="top" width="50%">
      <a href="docs/images/appearance-settings.png"><img src="docs/images/appearance-settings.png" alt="主题、壁纸与外观偏好设置" width="520" /></a>
      <br /><strong>8 套深浅主题、壁纸与规则记忆</strong>
      <br /><sub>支持浅色 / 深色 / 跟随系统、自定义壁纸氛围与个人规则记忆</sub>
    </td>
  </tr>
</table>

<p align="center"><sub>点击任意截图查看原图。截图中的模型名称与任务内容仅作界面演示，不代表预置额度。</sub></p>

---

## 立即下载

前往 [**GitHub Releases**](https://github.com/333-wg/pi-wm/releases/latest) 下载对应系统的安装包（每次发布均附带 `.sha256` 校验文件）：

| 操作系统 | 推荐安装包 | 便携版 / 压缩包 | 说明 |
| --- | --- | --- | --- |
| **Windows (x64)** | `Pi-Wm-*-Setup-x64.exe` | `Pi-Wm-*-windows-x64-portable.zip` | 支持标准安装向导与免安装便携运行，需系统内置 WebView2（Win10/11 默认已带） |
| **macOS Apple Silicon** (M1–M4) | `Pi-Wm-*-mac-arm64.dmg` | `Pi-Wm-*-mac-arm64.zip` | 适用于 Apple 芯片 Mac，支持 macOS 12+ |
| **macOS Intel** (x64) | `Pi-Wm-*-mac-x64.dmg` | `Pi-Wm-*-mac-x64.zip` | 适用于 Intel 芯片 Mac，支持 macOS 12+ |

<details>
<summary><strong>首次打开提示与系统权限说明（未商业签名开源构建必看）</strong></summary>

- **Windows**：如遇 Microsoft Defender SmartScreen 拦截提示，点击 **「更多信息」→「仍要运行」** 即可；安装前可对照 `.sha256` 核对文件哈希。
- **macOS**：将 `Pi-Wm.app` 拖入「应用程序」后，如系统提示“无法验证开发者”或“已损坏”，在终端执行以下命令即可正常打开：
  ```bash
  xattr -cr /Applications/Pi-Wm.app
  ```
- **macOS Pi-Dive 权限**：如需使用语音和看屏桌面代理，请在 **系统设置 → 隐私与安全性** 中勾选 **屏幕与系统音频录制**、**辅助功能** 和 **麦克风**（macOS 默认按住说话热键为 `⌥Option + Space`，避免与系统 `Ctrl + Space` 切换输入法冲突）。

</details>

---

## 功能一览

### 核心工作流

- **多模型与高命中缓存**：原生支持 OpenAI 兼容（Chat Completions & Responses）与 Anthropic 流式输出、思考级别调节、Prompt Cache 命中诊断、前缀复用上下文压缩与免密钥演示模式。
- **本地开发与安全沙盒**：防越界文件读写 / 局部编辑 / 全项目检索、Git 状态差异与提交、原生 ConPTY / PTY 交互终端、防内网 SSRF 网页抓取、无 Node.js 的纯 Rust CDP 浏览器检查。
- **多 Agent 与自动化**：子任务级联取消、Agent Teams 多成员持久化协作与模板管理、目标多步 DAG 与独立审查轮次、定时任务后台调度。
- **Skills 与 MCP**：支持内置 / 用户全局 / 当前项目三级技能发现，内置 stdio 与 HTTP 双传输 MCP 客户端并带配置 SHA-256 信任校验。
- **手机远程接续**：默认关闭；显式开启后可通过扫码 + 电脑端确认配对手机，在手机浏览器中远程查看进度、发送指令与审批（权限隔离，不暴露终端与密钥管理），支持 `cloudflared` 临时隧道或自建 HTTPS 反代。
- **本地加密与审计**：SQLite WAL 持久化、API 密钥 AES-256-GCM 本地加密、重启崩溃自动恢复、SHA-256 哈希链运行轨迹与 Ed25519 离线验签评估。

### Windows / macOS 双端支持状态

| 能力 | Windows (x64) | macOS (arm64 / x64) |
| --- | :---: | :---: |
| 原生桌面端、主题、多模型对话与 Agent Teams | ✅ 完整支持 | ✅ 完整支持（含原生菜单栏） |
| 本地安全沙盒、Git 与交互终端 | ✅ ConPTY (`PowerShell` / `CMD`) | ✅ PTY (`Zsh` / `Bash` / `sh`) |
| 内置分屏预览浏览器 | ✅ 完整支持 | ✅ 支持（含前进后退 / 缩放 / 手机视图） |
| Pi-Dive 看屏、隐私涂黑、语音与操控 | ✅ 原生（DXGI/WGC + UIA） | ✅ 原生（CoreGraphics + AX） |
| Pi-Dive 屏幕画板指引浮层（画圈 / 箭头） | ✅ 原生支持 | 🚧 规划中（自检明确标识） |
| 应用内自动更新 | ✅ 原生支持（GitHub Releases + SHA-256 校验） | ✅ 原生支持（GitHub Releases + SHA-256 校验） |

---

## 从源码构建

确保本机已安装 [Rust 稳定版工具链](https://rustup.rs/)（无需安装 Node.js 或 Python）。

```bash
# 启动纯 Rust 原生桌面客户端
cargo run -p wuming-desktop

# 启动命令行交互编程工作台
cargo run -p wuming-cli -- chat --workspace /path/to/your/project

# 启动本地网关（同时提供内置网页工作台与手机入口）
cargo run -p wuming-cli -- serve --port 18790

# Pi-Dive 桌面代理自检 / 免密钥试跑 / MCP Server
cargo run -p wuming-cli -- pi-dive doctor
cargo run -p wuming-cli -- pi-dive demo "scroll down"
cargo run -p wuming-cli -- pi-dive mcp

# 运行全套测试
cargo test --workspace
```

<details>
<summary><strong>本地打包 Windows / macOS 安装包 &amp; 13 个 Rust Crate 架构</strong></summary>

### 打包命令

- **Windows (PowerShell)**：
  ```powershell
  cargo build --release -p wuming-desktop -p wuming-cli
  powershell -ExecutionPolicy Bypass -File .\scripts\package-release.ps1
  ```
- **macOS (Bash / Zsh)**：
  ```bash
  chmod +x scripts/package-macos.sh
  ./scripts/package-macos.sh
  ```
- **GitHub Actions 自动双端发版**：推送 `v*` 版本标签（或手动触发 `Release (Windows & macOS)` 工作流），云端会自动在 Windows x64、macOS arm64、macOS x64 上编译测试并发布完整安装包。

### 模块架构（13 个纯 Rust Crate）

| 模块 | 职责 |
| --- | --- |
| `wuming-desktop` | 基于 `tao` + `wry` 的原生桌面宿主、分屏预览浏览器、贾维斯悬浮球与系统菜单 |
| `wuming-cli` | 命令行交互对话、单次执行、模型管理、本地网关与 Pi-Dive 入口 |
| `wuming-gateway` | HTTP + WebSocket 网关、内嵌 Web 工作台、手机扫码配对与 `cloudflared` 隧道 |
| `wuming-orchestrator` | 会话串行锁、子助手嵌套、Agent Teams 调度、目标 DAG 与定时任务 |
| `wuming-ai` | OpenAI 兼容（Chat & Responses）与 Anthropic 流式引擎、思考控制与媒体生成 |
| `wuming-pi-dive` | Windows & macOS 原生看屏、无障碍操控、隐私涂黑、语音转文字/朗读与 MCP Server |
| `wuming-sandbox` | 防越界文件工具、Git、原生 ConPTY/PTY 终端、SSRF 防护抓取与纯 Rust CDP 浏览器 |
| `wuming-context` | Token 预算上下文组装、缓存前缀诊断、长对话压缩与中英文记忆检索 |
| `wuming-skills` / `wuming-mcp` | 三级技能加载器、MCP stdio/HTTP 客户端与 SHA-256 配置信任校验 |
| `wuming-eval` | SHA-256 哈希链运行轨迹与 Ed25519 离线可验签评估 |
| `wuming-store` / `wuming-protocol` | SQLite WAL 持久化、AES-256-GCM 密钥加密、重启崩溃恢复与统一协议 |

</details>

---

## 使用边界

- **本机命令以你的系统权限运行**：工作区路径限制与风险审批不等同于操作系统级容器隔离；需要更强隔离时请显式启用 Docker 沙盒。
- **妥善保管凭据**：模型 API Key 由本地服务加密保存；请勿把包含敏感密钥的 MCP 配置提交到公开仓库。
- **浏览器上下文独立**：内置预览浏览器与 Agent CDP 检查浏览器彼此独立，不会读取你个人日常 Chrome / Edge 的登录态。
- **费用由自选模型服务商结算**：多 Agent 协作、看屏视觉分析与媒体生成都会消耗你所配置模型服务的额度，请按需控制使用。

---

## 致谢与协议

- **[LINUX DO 社区](https://linux.do/)**：感谢社区佬友分享的开源项目、工程经验与界面灵感，欢迎交流使用体验与改进建议。
- **[Freefall](https://github.com/walidboulanouar/freefall)**：`wuming-pi-dive` 的协议设计、安全护栏、隐私涂黑与双平台桌面操控设计深受其启发（MIT License）。
- **[cc-haha](https://github.com/NanmiCoder/cc-haha)**：为多 Agent 协作视图与部分界面组织提供参考（MIT License）。
- **Pi** 及 Rust 开源生态（`tao`、`wry`、`axum`、`tokio`、`rusqlite` 等）。

本项目基于 [MIT License](LICENSE) 开源（`Copyright (c) 2026 333-wg`）；第三方开源致谢与许可证文本见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
