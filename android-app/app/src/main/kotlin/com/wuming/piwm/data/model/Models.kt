package com.wuming.piwm.data.model

import kotlinx.serialization.Serializable

/**
 * 配对二维码数据
 */
@Serializable
data class PairingCode(
    val url: String,                // WebSocket URL: wss://192.168.1.100:5173
    val token: String,              // 一次性配对 Token
    val expire: Long,               // 过期时间戳（秒）
    val tunnelUrl: String? = null,  // Cloudflare Tunnel URL（可选）
    val serverName: String? = null  // 服务器名称（可选）
)

/**
 * 已保存的连接配置
 */
@Serializable
data class SavedConnection(
    val id: String,                 // 连接 ID
    val name: String,               // 显示名称
    val url: String,                // WebSocket URL
    val token: String,              // 认证 Token
    val tunnelUrl: String? = null,  // 备用 Tunnel URL
    val lastUsed: Long = 0,         // 最后使用时间
    val isActive: Boolean = false   // 当前是否活跃
)

/**
 * 连接状态
 */
enum class ConnectionState {
    DISCONNECTED,   // 未连接
    CONNECTING,     // 连接中
    CONNECTED,      // 已连接
    RECONNECTING,   // 重连中
    FAILED          // 连接失败
}

/**
 * WebSocket 消息基类
 */
@Serializable
sealed class GatewayMessage {
    abstract val type: String
}

/**
 * Hello 握手消息
 */
@Serializable
data class HelloMessage(
    override val type: String = "hello",
    val protocolVersion: Int = 1,
    val clientId: String,
    val capabilities: List<String>,
    val resumeCursor: String? = null
) : GatewayMessage()

/**
 * 聊天消息
 */
@Serializable
data class ChatMessage(
    val id: String,
    val conversationId: String,
    val role: String,              // "user" | "assistant"
    val content: String,
    val timestamp: Long,
    val status: MessageStatus = MessageStatus.SENT,
    val attachments: List<Attachment> = emptyList()
)

@Serializable
enum class MessageStatus {
    PENDING,    // 待发送（离线队列）
    SENDING,    // 发送中
    SENT,       // 已发送
    RECEIVED,   // 已接收
    FAILED      // 发送失败
}

/**
 * 附件
 */
@Serializable
data class Attachment(
    val id: String,
    val name: String,
    val type: String,      // "image" | "file" | "code"
    val size: Long,
    val url: String? = null
)

/**
 * 会话信息
 */
@Serializable
data class Conversation(
    val id: String,
    val title: String,
    val workspaceId: String?,
    val model: String?,
    val lastMessage: String?,
    val lastMessageTime: Long,
    val unreadCount: Int = 0,
    val isArchived: Boolean = false
)

/**
 * 工作区信息
 */
@Serializable
data class Workspace(
    val id: String,
    val name: String,
    val path: String,
    val branch: String? = null
)

/**
 * 文件信息
 */
@Serializable
data class FileInfo(
    val path: String,
    val name: String,
    val type: FileType,
    val size: Long? = null,
    val modifiedTime: Long? = null
)

@Serializable
enum class FileType {
    FILE,
    DIRECTORY
}

/**
 * Agent Team 信息
 */
@Serializable
data class AgentTeam(
    val id: String,
    val name: String,
    val members: List<TeamMember>,
    val status: TeamStatus,
    val progress: Float = 0f
)

@Serializable
data class TeamMember(
    val id: String,
    val name: String,
    val role: String,
    val status: MemberStatus,
    val avatar: String? = null
)

@Serializable
enum class TeamStatus {
    IDLE,
    WORKING,
    PAUSED,
    COMPLETED,
    FAILED
}

@Serializable
enum class MemberStatus {
    IDLE,
    WORKING,
    WAITING,
    COMPLETED
}
