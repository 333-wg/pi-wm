package com.wuming.piwm.viewmodel

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.wuming.piwm.data.model.*
import com.wuming.piwm.network.ConnectionManager
import com.wuming.piwm.network.GatewayWebSocketClient
import kotlinx.coroutines.flow.*
import kotlinx.coroutines.launch
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

/**
 * 聊天 ViewModel
 *
 * 负责：
 * - 消息收发
 * - 会话状态管理
 * - WebSocket 消息处理
 */
class ChatViewModel(
    private val conversationId: String,
    private val connectionManager: ConnectionManager
) : ViewModel() {

    private val _messages = MutableStateFlow<List<ChatMessage>>(emptyList())
    val messages: StateFlow<List<ChatMessage>> = _messages.asStateFlow()

    private val _inputText = MutableStateFlow("")
    val inputText: StateFlow<String> = _inputText.asStateFlow()

    private val _isConnected = MutableStateFlow(false)
    val isConnected: StateFlow<Boolean> = _isConnected.asStateFlow()

    private val _isSending = MutableStateFlow(false)
    val isSending: StateFlow<Boolean> = _isSending.asStateFlow()

    private var client: GatewayWebSocketClient? = null
    private var messageJob: kotlinx.coroutines.Job? = null

    init {
        observeConnection()
    }

    /**
     * 监听连接状态
     */
    private fun observeConnection() {
        viewModelScope.launch {
            connectionManager.getActiveConnection().collect { connection ->
                if (connection != null) {
                    val nextClient = connectionManager.getCurrentClient()
                    if (nextClient != null && nextClient !== client) {
                        client = nextClient
                        observeMessages(nextClient)
                        viewModelScope.launch {
                            nextClient.connectionState.collect { state ->
                                _isConnected.value = state == ConnectionState.CONNECTED
                            }
                        }
                    }
                } else {
                    _isConnected.value = false
                }
            }
        }
    }

    /**
     * 监听 WebSocket 消息
     */
    private fun observeMessages(nextClient: GatewayWebSocketClient) {
        messageJob?.cancel()
        messageJob = viewModelScope.launch {
            nextClient.messageChannel.collect { message ->
                handleServerMessage(message)
            }
        }
    }

    private fun handleServerMessage(message: JsonObject) {
        val type = message["type"]?.jsonPrimitive?.content ?: return
        val event = when (type) {
            "progress" -> message["event"]?.jsonObject
            "event" -> message["event"]?.jsonObject
            else -> null
        } ?: return
        if (event["sessionId"]?.jsonPrimitive?.content != conversationId) return
        if (event["type"]?.jsonPrimitive?.content == "assistant.delta") {
            val delta = event["delta"]?.jsonPrimitive?.content ?: return
            addReceivedMessage(delta)
        }
    }

    /**
     * 更新输入文本
     */
    fun updateInputText(text: String) {
        _inputText.value = text
    }

    /**
     * 发送消息
     */
    fun sendMessage() {
        val text = _inputText.value.trim()
        if (text.isEmpty()) return

        viewModelScope.launch {
            _isSending.value = true

            try {
                // 创建用户消息
                val userMessage = ChatMessage(
                    id = generateMessageId(),
                    conversationId = conversationId,
                    role = "user",
                    content = text,
                    timestamp = System.currentTimeMillis(),
                    status = MessageStatus.SENDING
                )

                // 添加到消息列表
                _messages.value = _messages.value + userMessage

                // 发送到服务器
                val sent = client?.sendText(conversationId, text) == true
                if (!sent) throw IllegalStateException("Gateway 尚未连接或会话无效")

                // 更新状态为已发送
                updateMessageStatus(userMessage.id, MessageStatus.SENT)

                // 清空输入框
                _inputText.value = ""

            } catch (e: Exception) {
                // 标记发送失败
                updateMessageStatus(
                    _messages.value.lastOrNull()?.id ?: "",
                    MessageStatus.FAILED
                )
            } finally {
                _isSending.value = false
            }
        }
    }

    /**
     * 添加接收到的消息
     */
    fun addReceivedMessage(content: String) {
        val message = ChatMessage(
            id = generateMessageId(),
            conversationId = conversationId,
            role = "assistant",
            content = content,
            timestamp = System.currentTimeMillis(),
            status = MessageStatus.RECEIVED
        )

        _messages.value = _messages.value + message
    }

    /**
     * 更新消息状态
     */
    private fun updateMessageStatus(messageId: String, status: MessageStatus) {
        _messages.value = _messages.value.map { msg ->
            if (msg.id == messageId) msg.copy(status = status) else msg
        }
    }

    /**
     * 生成消息 ID
     */
    private fun generateMessageId(): String {
        return "msg_${System.currentTimeMillis()}_${(0..9999).random()}"
    }

    /**
     * 重试发送失败的消息
     */
    fun retryMessage(messageId: String) {
        val message = _messages.value.find { it.id == messageId }
        if (message?.status == MessageStatus.FAILED) {
            viewModelScope.launch {
                updateMessageStatus(messageId, MessageStatus.SENDING)
                try {
                    val sent = client?.sendText(conversationId, message.content) == true
                    if (!sent) throw IllegalStateException("Gateway 尚未连接或会话无效")
                    updateMessageStatus(messageId, MessageStatus.SENT)
                } catch (e: Exception) {
                    updateMessageStatus(messageId, MessageStatus.FAILED)
                }
            }
        }
    }

    override fun onCleared() {
        super.onCleared()
        // ViewModel 销毁时不断开连接，连接由 ConnectionManager 管理
    }
}

/**
 * ViewModel Factory
 */
class ChatViewModelFactory(
    private val conversationId: String,
    private val connectionManager: ConnectionManager
) : androidx.lifecycle.ViewModelProvider.Factory {
    override fun <T : ViewModel> create(modelClass: Class<T>): T {
        if (modelClass.isAssignableFrom(ChatViewModel::class.java)) {
            @Suppress("UNCHECKED_CAST")
            return ChatViewModel(conversationId, connectionManager) as T
        }
        throw IllegalArgumentException("Unknown ViewModel class")
    }
}
