# 🚀 快速开始指南

## 第一步：查看项目结构

你的 Android 项目已经创建在：
```
/Users/wuming/项目/pi-wuming/android-app/
```

项目包含：
- ✅ 完整的 Kotlin + Compose 代码
- ✅ WebSocket 网络层
- ✅ 5 个功能界面
- ✅ Material Design 3 主题
- ✅ 2000+ 行核心代码

## 第二步：在 Android Studio 中打开

1. **启动 Android Studio**
2. **File → Open**
3. **选择目录**: `/Users/wuming/项目/pi-wuming/android-app`
4. **等待 Gradle 同步**（首次可能需要 5-10 分钟下载依赖）

## 第三步：准备设备

### 选项 A: 使用真机（推荐）
1. 手机开启"开发者选项"
2. 启用"USB 调试"
3. 连接电脑
4. Android Studio 中选择你的设备

### 选项 B: 使用模拟器
1. Android Studio → Device Manager
2. Create Device → 选择 Pixel 5 或更高
3. 系统镜像选择 API 26-34 之间
4. 启动模拟器

## 第四步：运行应用

1. 点击工具栏的 **Run** 按钮 (▶️)
2. 等待编译和安装（首次约 2-3 分钟）
3. 应用自动启动

### 如果遇到编译错误

**错误 1: Gradle sync failed**
```bash
# 清理缓存
./gradlew clean
# 重新同步
File → Sync Project with Gradle Files
```

**错误 2: SDK 版本问题**
```bash
# Android Studio 中
Tools → SDK Manager → 安装 API 34
```

**错误 3: JDK 版本错误**
```bash
# 设置 JDK 17
File → Project Structure → SDK Location → JDK location
```

## 第五步：测试基础功能

### 1. 添加连接（手动）
- 点击右下角 "+" 按钮
- 输入测试数据：
  - **名称**: 测试服务器
  - **URL**: `wss://192.168.1.100:5173`
  - **Token**: `test-token-123`
- 点击"添加"

### 2. 查看连接列表
- 应该看到刚添加的连接卡片
- 点击卡片尝试连接（会失败，因为没有真实服务器）

### 3. 浏览其他界面
- 底部导航切换 Tab
- 设置界面查看配置

## 第六步：连接真实的 Pi-Wm Gateway

### 启动桌面端 Gateway
```bash
cd /Users/wuming/项目/pi-wuming
npm run desktop
```

### 获取连接信息
1. 桌面端：设置 → 手机访问
2. 记录显示的 WebSocket URL 和 Token
3. 手机端：手动添加这些信息

### 测试连接
- 确保手机和电脑在同一 WiFi
- 点击连接卡片
- 观察连接状态变化

## 第七步：查看日志

### 方法 1: Android Studio Logcat
1. 底部 Logcat 面板
2. 过滤器输入: `GatewayWS`
3. 查看 WebSocket 日志

### 方法 2: 命令行
```bash
adb logcat | grep "GatewayWS\|PiWm"
```

## 第八步：开始开发

### 推荐开发顺序

1. **完善聊天功能** (优先级最高)
   - 文件: `ChatScreen.kt`
   - 任务: 实现消息收发逻辑
   - 预计: 2-3 天

2. **实现 QR 扫描**
   - 文件: `QRScannerScreen.kt`
   - 依赖: CameraX + ML Kit
   - 预计: 1-2 天

3. **添加离线队列**
   - 文件: 新建 `OfflineQueue.kt`
   - 依赖: Room 数据库
   - 预计: 2-3 天

### 代码示例：发送消息

```kotlin
// ChatScreen.kt 中添加
fun sendMessage(text: String) {
    val client = connectionManager.getCurrentClient()
    
    if (client != null) {
        // 在线发送
        client.sendText(text)
    } else {
        // 离线队列（待实现）
        offlineQueue.enqueue(text)
    }
}
```

## 常见问题

### Q: 应用闪退？
**A**: 查看 Logcat 中的错误堆栈，通常是权限或网络问题。

### Q: 无法连接到 Gateway？
**A**: 
1. 检查 URL 格式（必须是 `wss://` 开头）
2. 确认手机和电脑在同一网络
3. 查看防火墙设置

### Q: Gradle 同步很慢？
**A**:
1. 使用国内镜像（阿里云、腾讯云）
2. 关闭 VPN
3. 使用有线网络

### Q: 如何调试 WebSocket？
**A**:
```kotlin
// GatewayWebSocketClient.kt 中已有日志
// 查看 Logcat 过滤 "GatewayWS"
```

## 项目文档

详细文档请查看：
- **使用说明**: `README.md`
- **技术笔记**: `NOTES.md`
- **项目总结**: `PROJECT_SUMMARY.md`

## 下一步学习

推荐阅读：
1. [Jetpack Compose 基础](https://developer.android.com/jetpack/compose/tutorial)
2. [Kotlin Coroutines](https://kotlinlang.org/docs/coroutines-guide.html)
3. [Material Design 3](https://m3.material.io/)

## 获取帮助

遇到问题？
1. 查看 `NOTES.md` 中的技术债务部分
2. 搜索 Android 官方文档
3. 提交 Issue 到项目仓库

---

🎉 **祝开发顺利！**

有问题随时问我，我会帮你解决。
