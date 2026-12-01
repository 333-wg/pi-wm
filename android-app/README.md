# Pi-Wm Android App

Pi-Wm 的 Android 原生客户端，用于远程连接和控制桌面端 Gateway。

## 功能特性

### Phase 1: MVP（当前版本 0.1.0）
- ✅ 连接管理（QR 扫描 + 手动输入）
- ✅ WebSocket 实时通信
- ✅ 基础 UI 框架（对话、文件、团队）
- ✅ 离线消息队列（架构已就绪）
- ✅ Material Design 3 主题
- 🔄 聊天界面（开发中）
- 🔄 文件预览（开发中）
- 🔄 Agent Teams 面板（开发中）

### Phase 2: 增强功能（计划中）
- [ ] 完整的聊天功能（流式消息、代码高亮）
- [ ] 文件上传与预览
- [ ] Git 差异查看
- [ ] 推送通知
- [ ] 语音输入
- [ ] 截图上传

### Phase 3: 高级功能
- [ ] 后台任务监控
- [ ] 深度链接支持
- [ ] 快捷指令集成

## 技术栈

- **语言**: Kotlin
- **UI 框架**: Jetpack Compose
- **网络**: OkHttp + WebSocket
- **存储**: DataStore (加密) + Room (未来)
- **架构**: MVVM + Repository Pattern
- **异步**: Kotlin Coroutines + Flow
- **依赖注入**: 手动（轻量级）

## 项目结构

```
app/src/main/kotlin/com/wuming/piwm/
├── MainActivity.kt                    # 入口 Activity
├── PiWmApplication.kt                # Application 类
├── data/
│   └── model/                        # 数据模型
│       └── Models.kt                 # 核心数据类
├── network/                          # 网络层
│   ├── GatewayWebSocketClient.kt    # WebSocket 客户端
│   └── ConnectionManager.kt          # 连接管理器
├── ui/
│   ├── theme/                        # 主题配置
│   │   ├── Color.kt
│   │   ├── Type.kt
│   │   └── Theme.kt
│   ├── navigation/                   # 导航
│   │   └── Navigation.kt
│   └── screens/                      # 界面
│       ├── ConnectionScreen.kt      # 连接管理
│       ├── MainScreen.kt            # 主界面（Tab）
│       ├── ChatScreen.kt            # 聊天界面
│       ├── QRScannerScreen.kt       # QR 扫描
│       └── SettingsScreen.kt        # 设置
└── viewmodel/                        # ViewModel (待添加)
```

## 开发环境

### 要求
- **Android Studio**: Hedgehog (2023.1.1) 或更高
- **JDK**: 17 或更高
- **Android SDK**: API 34 (Android 14)
- **最低支持**: API 26 (Android 8.0)

### 构建步骤

1. **克隆仓库**
   ```bash
   cd /Users/wuming/项目/pi-wuming/android-app
   ```

2. **使用 Android Studio 打开项目**
   - File → Open → 选择 `android-app` 目录
   - 等待 Gradle 同步完成

3. **连接设备或启动模拟器**
   - 真机: 启用开发者选项和 USB 调试
   - 模拟器: 创建 API 26+ 的设备

4. **运行应用**
   - 点击 Run 按钮 (▶️)
   - 或命令行: `./gradlew installDebug`

## 配置说明

### 连接到 Pi-Wm Gateway

#### 方式 1: QR Code 配对（推荐）
1. 桌面端: 设置 → 手机访问 → 生成配对码
2. 手机端: 点击扫描二维码
3. 自动保存连接配置

#### 方式 2: 手动输入
1. 点击 "+" 按钮
2. 输入以下信息:
   - **名称**: 自定义（如 "我的电脑"）
   - **WebSocket URL**: `wss://192.168.1.100:5173` (局域网)
   - **访问令牌**: 从桌面端获取
3. 点击 "添加"

### 网络配置

**局域网连接（推荐）**:
- 确保手机和电脑在同一 WiFi
- URL 格式: `wss://[局域网IP]:5173`
- 低延迟，无需公网

**远程连接（Cloudflare Tunnel）**:
- 桌面端启动 Cloudflare Tunnel
- URL 格式: `wss://your-tunnel.trycloudflare.com`
- 支持外网访问

## 设计参考

本项目设计参考了 cc-haha 的移动端架构，主要借鉴点：

### 从 cc-haha 学习的设计
1. **Remote Control 定位**: 手机端不独立运行 Agent，只作为控制器
2. **QR Code 配对**: 扫码快速建立信任连接
3. **自定义帧协议**: WebSocket + JSON header + payload
4. **心跳机制**: 5 秒 ping/pong 保持连接
5. **指数退避重连**: 网络中断后自动恢复

### 我们的改进
1. **纯原生实现**: Kotlin + Compose (vs React Native)
2. **更轻量**: ~15MB (vs ~40MB)
3. **更快启动**: 无 JS Bridge 开销
4. **离线队列增强**: 本地 SQLite + WorkManager
5. **Material Design 3**: 现代化设计语言

## API 设计

### WebSocket 消息格式

**客户端 → 服务器**:
```json
{
  "type": "hello",
  "protocolVersion": 1,
  "clientId": "android-device-id",
  "capabilities": ["session.resume", "turn.follow_up", "approval", "artifact"]
}
```

Token 通过 WebSocket 的 `Sec-WebSocket-Protocol` 头发送，格式为
`wuming.v1, wuming.bearer.<base64url-token>`；连接地址使用 Gateway 的 `/api/ws` 路径。

**服务器 → 客户端**:
```json
{
  "type": "message",
  "conversationId": "conv-123",
  "role": "assistant",
  "content": "Hello from Pi-Wm!"
}
```

详细协议请参考 [Pi-Wm Protocol](../../docs/protocol-v1.md)

## 调试

### 查看日志
```bash
adb logcat | grep "GatewayWS\|PiWm"
```

### 网络调试
```bash
# 查看 WebSocket 连接
adb logcat | grep "okhttp.OkHttpClient"
```

### 常见问题

**Q: 无法连接到 Gateway？**
- 检查网络: 手机和电脑是否在同一局域网
- 检查 URL: 确保格式正确（`wss://` 开头）
- 检查防火墙: Gateway 端口（默认 5173）是否开放

**Q: 连接后立即断开？**
- 检查 Token: 是否正确且未过期
- 查看日志: `adb logcat | grep "GatewayWS"`

**Q: QR 扫描功能不可用？**
- 当前版本 QR 扫描未实现，请使用手动添加

## 贡献指南

欢迎贡献代码！请确保：

1. 代码符合 Kotlin 官方风格指南
2. UI 遵循 Material Design 3 规范
3. 所有新功能添加对应的界面和测试
4. Commit 信息清晰（参考 [Conventional Commits](https://www.conventionalcommits.org/)）

## 许可证

MIT License - 与主项目保持一致

详见 [LICENSE](../../LICENSE)

## 相关链接

- [Pi-Wm 主项目](../../README.md)
- [桌面端文档](../../docs/desktop.md)
- [通信协议](../../docs/protocol-v1.md)
- [cc-haha 项目](https://github.com/NanmiCoder/cc-haha)
