package com.wuming.piwm.network

import android.content.Context
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStore
import com.wuming.piwm.data.model.*
import kotlinx.coroutines.flow.*
import kotlinx.serialization.json.Json
import kotlinx.serialization.encodeToString
import kotlinx.serialization.decodeFromString

private val Context.dataStore by preferencesDataStore(name = "connections")

/**
 * 连接管理器
 *
 * 功能：
 * - 保存和加载连接配置
 * - 管理当前活跃连接
 * - QR Code 配对
 */
class ConnectionManager(private val context: Context) {

    private val json = Json {
        ignoreUnknownKeys = true
        prettyPrint = true
    }

    private val CONNECTIONS_KEY = stringPreferencesKey("saved_connections")
    private val ACTIVE_CONNECTION_KEY = stringPreferencesKey("active_connection_id")

    private var currentClient: GatewayWebSocketClient? = null

    /**
     * 获取所有已保存的连接
     */
    fun getSavedConnections(): Flow<List<SavedConnection>> {
        return context.dataStore.data.map { prefs ->
            val connectionsJson = prefs[CONNECTIONS_KEY] ?: "[]"
            json.decodeFromString<List<SavedConnection>>(connectionsJson)
        }
    }

    /**
     * 获取当前活跃连接
     */
    fun getActiveConnection(): Flow<SavedConnection?> {
        return context.dataStore.data.map { prefs ->
            val activeId = prefs[ACTIVE_CONNECTION_KEY] ?: return@map null
            val connectionsJson = prefs[CONNECTIONS_KEY] ?: "[]"
            val connections = json.decodeFromString<List<SavedConnection>>(connectionsJson)
            connections.find { it.id == activeId }
        }
    }

    /**
     * 从 QR Code 添加连接
     */
    suspend fun addConnectionFromQR(pairingCode: PairingCode): Result<SavedConnection> {
        return try {
            // 验证配对码是否过期
            val now = System.currentTimeMillis() / 1000
            if (pairingCode.expire < now) {
                return Result.failure(Exception("配对码已过期"))
            }

            // 创建新连接
            val connection = SavedConnection(
                id = java.util.UUID.randomUUID().toString(),
                name = pairingCode.serverName ?: "Pi-Wm Server",
                url = pairingCode.url,
                token = pairingCode.token,
                tunnelUrl = pairingCode.tunnelUrl,
                lastUsed = System.currentTimeMillis(),
                isActive = true
            )

            // 保存连接
            saveConnection(connection)

            Result.success(connection)
        } catch (e: Exception) {
            Result.failure(e)
        }
    }

    /**
     * 手动添加连接
     */
    suspend fun addConnectionManually(
        name: String,
        url: String,
        token: String
    ): Result<SavedConnection> {
        return try {
            val connection = SavedConnection(
                id = java.util.UUID.randomUUID().toString(),
                name = name,
                url = url,
                token = token,
                lastUsed = System.currentTimeMillis(),
                isActive = true
            )

            saveConnection(connection)
            Result.success(connection)
        } catch (e: Exception) {
            Result.failure(e)
        }
    }

    /**
     * 保存连接
     */
    private suspend fun saveConnection(connection: SavedConnection) {
        context.dataStore.edit { prefs ->
            val connectionsJson = prefs[CONNECTIONS_KEY] ?: "[]"
            val connections = json.decodeFromString<List<SavedConnection>>(connectionsJson).toMutableList()

            // 移除旧的同名连接
            connections.removeIf { it.id == connection.id }

            // 设置其他连接为非活跃
            val updatedConnections = connections.map { it.copy(isActive = false) } + connection

            prefs[CONNECTIONS_KEY] = json.encodeToString(updatedConnections)
            prefs[ACTIVE_CONNECTION_KEY] = connection.id
        }
    }

    /**
     * 连接到指定服务器
     */
    fun connectTo(connection: SavedConnection): GatewayWebSocketClient {
        // 断开现有连接
        currentClient?.disconnect()

        // 创建新连接
        val client = GatewayWebSocketClient(
            url = connection.url,
            token = connection.token
        )

        currentClient = client
        client.connect()

        return client
    }

    /**
     * 获取当前客户端
     */
    fun getCurrentClient(): GatewayWebSocketClient? = currentClient

    /**
     * 删除连接
     */
    suspend fun deleteConnection(connectionId: String) {
        context.dataStore.edit { prefs ->
            val connectionsJson = prefs[CONNECTIONS_KEY] ?: "[]"
            val connections = json.decodeFromString<List<SavedConnection>>(connectionsJson)
            val updatedConnections = connections.filter { it.id != connectionId }

            prefs[CONNECTIONS_KEY] = json.encodeToString(updatedConnections)

            // 如果删除的是活跃连接，清除活跃状态
            if (prefs[ACTIVE_CONNECTION_KEY] == connectionId) {
                prefs.remove(ACTIVE_CONNECTION_KEY)
            }
        }
    }

    /**
     * 断开当前连接
     */
    fun disconnect() {
        currentClient?.disconnect()
        currentClient = null
    }
}
