# Android App 开发笔记

## 技术选型理由

### 为什么选择 Kotlin + Compose？

**对比 React Native (cc-haha 的方案)**:

| 维度 | React Native | Kotlin + Compose | 选择理由 |
|------|--------------|------------------|----------|
| 性能 | JS Bridge 开销 | 纯原生 | ✅ 实时 WebSocket 需要低延迟 |
| 包体积 | ~40MB | ~15MB | ✅ 手机用户关心安装包大小 |
| 启动速度 | 慢（JS 引擎） | 快（原生） | ✅ 用户体验优先 |
| 维护成本 | 需维护 RN 层 | 单一技术栈 | ✅ 团队更熟悉 Kotlin |
| 跨平台 | iOS/Android | 仅 Android | ⚠️ 短期不需要 iOS |

**结论**: 对于 Android 优先策略，原生方案更合适。

## 架构设计

### 分层架构

```
┌─────────────────────────────────────┐
│  UI Layer (Compose)                 │
│  - Screens                          │
│  - ViewModels (待添加)              │
└──────────────┬──────────────────────┘
               │
┌──────────────▼──────────────────────┐
│  Domain Layer (可选)                │
│  - Use Cases                        │
│  - Business Logic                   │
└──────────────┬──────────────────────┘
               │
┌──────────────▼──────────────────────┐
│  Data Layer                         │
│  - Repository                       │
│  - Network (WebSocket)              │
│  - Local Storage (DataStore)        │
└─────────────────────────────────────┘
```

当前实现为简化的 **Repository Pattern**，未引入 Use Cases（YAGNI 原则）。

### 状态管理

使用 **Kotlin Flow + StateFlow**:
- `MutableStateFlow`: 内部可变状态
- `StateFlow`: 对外暴露只读流
- `collectAsState()`: Compose 集成

```kotlin
// ViewModel 中
private val _state = MutableStateFlow(UiState.Loading)
val state: StateFlow<UiState> = _state

// Composable 中
val state by viewModel.state.collectAsState()
```

## 网络层设计

### WebSocket 生命周期

```
connect() → CONNECTING
    ↓
onOpen() → CONNECTED
    ↓
sendHello() → 握手
    ↓
[正常通信]
    ↓
onFailure() → RECONNECTING
    ↓
scheduleReconnect() → 指数退避
    ↓
connect() → 重试
```

### 重连策略

```kotlin
delay = baseDelayMs * 2^(attempt - 1)

attempt 1: 1s
attempt 2: 2s
attempt 3: 4s
attempt 4: 8s
attempt 5: 16s (max)
```

最多重试 5 次，超过后需要用户手动重连。

### 消息队列（离线支持）

**设计思路**（参考 cc-haha）:
1. 发送消息时检查连接状态
2. 未连接 → 存入本地队列（Room 数据库）
3. 连接恢复 → 自动上传队列中的消息
4. 成功确认 → 从队列删除
5. 失败 → 标记为失败，等待重试

**实现状态**: 架构就绪，具体实现待 Phase 2。

## UI 设计规范

### Material Design 3

使用 **Material You** 动态主题:
- Android 12+ 自动提取壁纸颜色
- Android 11- 使用预定义配色

### 颜色系统

```kotlin
// Light Mode
Primary: #1C1C1E (接近黑)
Background: #F4F3F0 (暖灰)
Surface: #FFFFFF

// Dark Mode
Primary: #E8E7E3 (暖白)
Background: #1C1C1E
Surface: #2C2C2E
```

与 Pi-Wm 桌面端保持视觉一致性。

### 响应式布局

```kotlin
// 手机竖屏
if (width < 600.dp) {
    // 单栏布局
    Column { /* ... */ }
}

// 平板横屏
if (width >= 600.dp) {
    // 双栏布局
    Row {
        Column(Modifier.weight(1f)) { /* 对话 */ }
        Column(Modifier.weight(1f)) { /* 文件/设置 */ }
    }
}
```

## 性能优化

### Compose 优化

1. **稳定参数**: 使用 `@Stable` 和 `@Immutable`
2. **避免重组**: 合理使用 `remember` 和 `derivedStateOf`
3. **懒加载**: 使用 `LazyColumn` 而非 `Column + verticalScroll`
4. **按需渲染**: 只渲染可见区域（LazyColumn 自动处理）

### 网络优化

1. **连接池**: OkHttp 自动管理
2. **心跳**: 5 秒 ping/pong 保持连接
3. **压缩**: WebSocket 自动 deflate（如果服务器支持）
4. **批量发送**: 待实现（消息队列）

## 待办事项

### MVP 完成度
- [x] 项目结构搭建
- [x] 基础 UI 框架
- [x] WebSocket 连接
- [x] 连接管理（保存/加载）
- [ ] 聊天消息收发
- [ ] 流式消息显示
- [ ] 代码块高亮
- [ ] QR 扫描（CameraX + ML Kit）
- [ ] 离线消息队列
- [ ] 推送通知

### 技术债务
- [ ] 添加 ViewModel 层
- [ ] 错误处理完善
- [ ] 单元测试
- [ ] UI 测试
- [ ] 网络层测试

### 性能优化
- [ ] 首屏加载时间
- [ ] 消息列表滚动性能
- [ ] 内存占用监控
- [ ] 网络流量优化

## 测试计划

### 单元测试
- ConnectionManager 逻辑
- WebSocket 重连策略
- 消息队列状态机

### UI 测试
- 导航流程
- 连接添加/删除
- 聊天消息发送

### 集成测试
- 与真实 Gateway 通信
- 网络异常恢复
- 离线/在线切换

## 发布计划

### 内测版 (0.1.x)
- APK 直接分发
- 小范围用户测试
- 收集反馈

### 公测版 (0.2.x)
- Google Play 内测轨道
- 更多用户参与
- 稳定性验证

### 正式版 (1.0.0)
- Google Play 正式上架
- 完整功能验证
- 性能达标

## 参考资料

- [Jetpack Compose 官方文档](https://developer.android.com/jetpack/compose)
- [Material Design 3](https://m3.material.io/)
- [Kotlin Coroutines Guide](https://kotlinlang.org/docs/coroutines-guide.html)
- [OkHttp WebSocket](https://square.github.io/okhttp/features/websockets/)
- [cc-haha 移动端实现](https://github.com/NanmiCoder/cc-haha/tree/main/mobile)
