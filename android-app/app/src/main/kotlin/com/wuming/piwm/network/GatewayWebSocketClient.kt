package com.wuming.piwm.network

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.withTimeout
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import okhttp3.*
import okio.ByteString
import java.util.concurrent.TimeUnit
import android.util.Log
import com.wuming.piwm.data.model.*
import kotlinx.coroutines.*
import java.util.UUID

/**
 * WebSocket 客户端，负责与 Pi-Wm Gateway 通信
 *
 * 参考 cc-haha 的设计：
 * - 自定义帧协议（JSON header + payload）
 * - 心跳机制（5 秒 ping/pong）
 * - 自动重连（指数退避）
 * - 消息队列（离线支持）
 */
class GatewayWebSocketClient(
    private val url: String,
    private val token: String
) {
    private val TAG = "GatewayWS"

    // OkHttp 客户端配置
    private val client = OkHttpClient.Builder()
        .readTimeout(0, TimeUnit.MILLISECONDS)  // 长连接，不超时
        .pingInterval(5, TimeUnit.SECONDS)       // 心跳间隔
        .retryOnConnectionFailure(true)
        .build()

    private var webSocket: WebSocket? = null
    private val json = Json { ignoreUnknownKeys = true }

    // 连接状态
    private val _connectionState = MutableStateFlow(ConnectionState.DISCONNECTED)
    val connectionState: StateFlow<ConnectionState> = _connectionState

    // 消息接收通道
    private val _messageChannel = Channel<JsonObject>(Channel.UNLIMITED)
    val messageChannel: Flow<JsonObject> = _messageChannel.receiveAsFlow()

    private var ready = CompletableDeferred<Unit>()
    private var closedByUser = false

    // 重连配置
    private var reconnectAttempts = 0
    private val maxReconnectAttempts = 5
    private val baseDelayMs = 1000L

    private val coroutineScope = CoroutineScope(Dispatchers.IO + SupervisorJob())

    /**
     * 建立连接
     */
    fun connect() {
        if (_connectionState.value == ConnectionState.CONNECTING ||
            _connectionState.value == ConnectionState.CONNECTED) {
            Log.w(TAG, "Already connecting or connected")
            return
        }

        closedByUser = false
        ready = CompletableDeferred()
        _connectionState.value = ConnectionState.CONNECTING

        val request = Request.Builder()
            .url(gatewayWebSocketUrl(url))
            .addHeader("Sec-WebSocket-Protocol", "wuming.v1, ${bearerProtocol(token)}")
            .build()

        webSocket = client.newWebSocket(request, object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                Log.i(TAG, "WebSocket connected: $url")
                reconnectAttempts = 0

                // 发送 hello 握手
                sendHello()
            }

            override fun onMessage(webSocket: WebSocket, text: String) {
                Log.d(TAG, "Received text: ${text.take(100)}...")
                handleTextMessage(text)
            }

            override fun onMessage(webSocket: WebSocket, bytes: ByteString) {
                Log.d(TAG, "Received bytes: ${bytes.size} bytes")
                // 如果需要支持二进制帧，在这里处理
            }

            override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                Log.i(TAG, "WebSocket closing: $code - $reason")
                webSocket.close(1000, null)
            }

            override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
                Log.i(TAG, "WebSocket closed: $code - $reason")
                _connectionState.value = ConnectionState.DISCONNECTED
                if (!ready.isCompleted) ready.completeExceptionally(Exception("Gateway closed connection ($code)"))
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                Log.e(TAG, "WebSocket error: ${t.message}", t)
                _connectionState.value = ConnectionState.FAILED
                if (!ready.isCompleted) ready.completeExceptionally(t)

                // 自动重连
                if (!closedByUser) scheduleReconnect()
            }
        })
    }

    /**
     * 发送 hello 握手消息
     */
    private fun sendHello() {
        val hello = buildJsonObject {
            put("type", "hello")
            put("protocolVersion", 1)
            put("clientId", "android-${UUID.randomUUID()}")
            put("capabilities", buildJsonArray {
                add("session.resume")
                add("turn.follow_up")
                add("approval")
                add("artifact")
            })
        }
        sendJson(hello)
    }

    /**
     * 处理文本消息
     */
    private fun handleTextMessage(text: String) {
        try {
            val message = json.parseToJsonElement(text).jsonObject
            when (message["type"]?.toString()?.trim('"')) {
                "hello" -> {
                    _connectionState.value = ConnectionState.CONNECTED
                    if (!ready.isCompleted) ready.complete(Unit)
                }
                "hello_error" -> {
                    val error = message["error"]?.toString() ?: "Gateway hello failed"
                    _connectionState.value = ConnectionState.FAILED
                    if (!ready.isCompleted) ready.completeExceptionally(Exception(error))
                }
            }
            _messageChannel.trySend(message)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to parse message: ${e.message}", e)
        }
    }

    /** Wait until the Gateway accepts the protocol hello. */
    suspend fun awaitReady(timeoutMs: Long = 10_000) {
        withTimeout(timeoutMs) { ready.await() }
    }

    /**
     * 发送消息
     */
    fun sendMessage(message: GatewayMessage) {
        try {
            val encoded = json.encodeToString(
                GatewayMessage.serializer(),
                message
            )
            sendJson(json.parseToJsonElement(encoded).jsonObject)
        } catch (e: Exception) {
            Log.e(TAG, "Failed to serialize message: ${e.message}", e)
        }
    }

    private fun sendJson(message: JsonObject): Boolean {
        val socket = webSocket
        if (socket == null || socketStateIsClosed()) {
            Log.w(TAG, "WebSocket not connected, cannot send message")
            return false
        }
        val sent = socket.send(json.encodeToString(JsonObject.serializer(), message))
        if (!sent) Log.e(TAG, "Failed to send message (queue full)")
        return sent
    }

    /**
     * 发送文本消息（用于聊天）
     */
    fun sendText(text: String) {
        Log.w(TAG, "sendText(text) is unsupported without a session id")
    }

    /** Send a real Gateway turn.prompt request for an existing session. */
    fun sendText(sessionId: String, text: String): Boolean {
        if (_connectionState.value != ConnectionState.CONNECTED || sessionId == "new") {
            Log.w(TAG, "WebSocket not connected")
            return false
        }

        val content = buildJsonArray {
            add(buildJsonObject {
                put("type", "text")
                put("text", text)
            })
        }
        val command = buildJsonObject {
            put("type", "turn.prompt")
            put("sessionId", sessionId)
            put("content", content)
        }
        val envelope = buildJsonObject {
            put("type", "request")
            put("requestId", UUID.randomUUID().toString())
            put("idempotencyKey", UUID.randomUUID().toString())
            put("command", command)
        }
        return sendJson(envelope)
    }

    /**
     * 断开连接
     */
    fun disconnect() {
        closedByUser = true
        reconnectAttempts = maxReconnectAttempts  // 阻止自动重连
        webSocket?.close(1000, "Client disconnect")
        webSocket = null
        _connectionState.value = ConnectionState.DISCONNECTED
        if (!ready.isCompleted) ready.completeExceptionally(Exception("Client disconnected"))
    }

    /**
     * 调度重连（指数退避）
     */
    private fun scheduleReconnect() {
        if (reconnectAttempts >= maxReconnectAttempts) {
            Log.w(TAG, "Max reconnect attempts reached")
            return
        }

        reconnectAttempts++
        val delay = baseDelayMs * (1 shl (reconnectAttempts - 1))  // 2^n 退避

        Log.i(TAG, "Scheduling reconnect attempt $reconnectAttempts in ${delay}ms")
        _connectionState.value = ConnectionState.RECONNECTING

        coroutineScope.launch {
            delay(delay)
            connect()
        }
    }

    /**
     * 清理资源
     */
    fun close() {
        disconnect()
        coroutineScope.cancel()
        client.dispatcher.executorService.shutdown()
    }

    private fun gatewayWebSocketUrl(rawUrl: String): String {
        val normalized = rawUrl.trimEnd('/')
        return if (normalized.endsWith("/api/ws")) normalized else "$normalized/api/ws"
    }

    private fun bearerProtocol(value: String): String {
        return "wuming.bearer." +
            android.util.Base64.encodeToString(
                value.toByteArray(Charsets.UTF_8),
                android.util.Base64.URL_SAFE or android.util.Base64.NO_WRAP or android.util.Base64.NO_PADDING
            )
    }

    private fun socketStateIsClosed(): Boolean {
        return _connectionState.value == ConnectionState.DISCONNECTED ||
            _connectionState.value == ConnectionState.FAILED
    }
}
