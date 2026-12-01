package com.wuming.piwm.data.repository

import android.content.Context
import com.wuming.piwm.data.local.AppDatabase
import com.wuming.piwm.data.local.OfflineMessageEntity
import com.wuming.piwm.data.model.ChatMessage
import com.wuming.piwm.data.model.MessageStatus
import com.wuming.piwm.network.GatewayWebSocketClient
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.map

/**
 * 离线消息队列
 *
 * 功能：
 * - 离线时消息入队
 * - 在线时自动上传
 * - 失败重试机制
 * - 自动清理已发送消息
 */
class OfflineMessageQueue(context: Context) {

    private val database = AppDatabase.getDatabase(context)
    private val dao = database.offlineMessageDao()

    /**
     * 获取待发送消息流
     */
    fun getPendingMessages(): Flow<List<ChatMessage>> {
        return dao.getPendingMessages().map { entities ->
            entities.map { it.toChatMessage() }
        }
    }

    /**
     * 获取待发送消息数量
     */
    suspend fun getPendingCount(): Int {
        return dao.getPendingCount()
    }

    /**
     * 消息入队
     */
    suspend fun enqueue(message: ChatMessage) {
        val entity = OfflineMessageEntity(
            messageId = message.id,
            conversationId = message.conversationId,
            content = message.content,
            timestamp = message.timestamp,
            status = "PENDING"
        )
        dao.insert(entity)
    }

    /**
     * 处理队列 - 上传所有待发送消息
     */
    suspend fun processQueue(client: GatewayWebSocketClient?) {
        if (client == null) return

        val messages = dao.getPendingMessages()

        messages.collect { entities ->
            for (entity in entities) {
                try {
                    // 更新为发送中
                    dao.updateStatus(entity.messageId, "SENDING")

                    // 发送消息
                    val sent = client.sendText(entity.conversationId, entity.content)
                    if (!sent) throw IllegalStateException("Gateway 尚未连接或会话无效")

                    // 标记为已发送
                    dao.updateStatus(entity.messageId, "SENT")

                    // 删除已发送消息（可选）
                    dao.delete(entity.messageId)

                } catch (e: Exception) {
                    // 增加重试次数
                    dao.incrementRetryCount(entity.messageId)

                    // 超过最大重试次数则标记为失败
                    if (entity.retryCount >= MAX_RETRY_COUNT) {
                        dao.updateStatus(entity.messageId, "FAILED")
                    } else {
                        // 恢复为待发送
                        dao.updateStatus(entity.messageId, "PENDING")
                    }
                }
            }
        }
    }

    /**
     * 重试失败消息
     */
    suspend fun retryMessage(messageId: String, client: GatewayWebSocketClient?) {
        if (client == null) return

        // 查找消息
        // TODO: 添加按 ID 查询的方法

        // 重置状态为待发送
        dao.updateStatus(messageId, "PENDING")

        // 处理队列
        processQueue(client)
    }

    /**
     * 清理已发送消息
     */
    suspend fun cleanupSentMessages() {
        dao.deleteSentMessages()
    }

    /**
     * 清理过期消息（7 天前）
     */
    suspend fun cleanupOldMessages() {
        val sevenDaysAgo = System.currentTimeMillis() - 7 * 24 * 60 * 60 * 1000
        dao.deleteOldMessages(sevenDaysAgo)
    }

    companion object {
        private const val MAX_RETRY_COUNT = 3
    }
}

/**
 * 扩展函数：实体转消息
 */
private fun OfflineMessageEntity.toChatMessage(): ChatMessage {
    return ChatMessage(
        id = messageId,
        conversationId = conversationId,
        role = "user",
        content = content,
        timestamp = timestamp,
        status = when (status) {
            "PENDING" -> MessageStatus.PENDING
            "SENDING" -> MessageStatus.SENDING
            "SENT" -> MessageStatus.SENT
            "FAILED" -> MessageStatus.FAILED
            else -> MessageStatus.PENDING
        }
    )
}
