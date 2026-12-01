package com.wuming.piwm.ui.screens

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import com.wuming.piwm.network.ConnectionManager
import com.wuming.piwm.data.model.SavedConnection
import com.wuming.piwm.data.model.PairingCode
import kotlinx.coroutines.launch
import kotlinx.serialization.json.Json

/**
 * 连接管理屏幕 - 完整实现
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ConnectionScreen(
    onConnectionSuccess: () -> Unit,
    onScanQRCode: () -> Unit,
    qrCodeData: String? = null,
    onQrCodeDataConsumed: () -> Unit = {}
) {
    val context = LocalContext.current
    val connectionManager = remember { ConnectionManager(context) }
    val savedConnections by connectionManager.getSavedConnections().collectAsState(initial = emptyList())
    val scope = rememberCoroutineScope()

    var showManualDialog by remember { mutableStateOf(false) }
    var isConnecting by remember { mutableStateOf(false) }
    var errorMessage by remember { mutableStateOf<String?>(null) }

    fun connect(connection: SavedConnection) {
        scope.launch {
            isConnecting = true
            try {
                connectionManager.connectTo(connection).awaitReady()
                isConnecting = false
                onConnectionSuccess()
            } catch (error: Exception) {
                isConnecting = false
                errorMessage = error.message ?: "连接失败"
            }
        }
    }

    // 处理 QR 扫描结果
    LaunchedEffect(qrCodeData) {
        qrCodeData?.let { data ->
            try {
                val json = Json { ignoreUnknownKeys = true }
                val pairingCode = json.decodeFromString<PairingCode>(data)

                isConnecting = true
                connectionManager.addConnectionFromQR(pairingCode)
                    .onSuccess { connection ->
                        connect(connection)
                    }
                    .onFailure { e ->
                        isConnecting = false
                        errorMessage = e.message
                    }
                onQrCodeDataConsumed()
            } catch (e: Exception) {
                errorMessage = "无效的配对码: ${e.message}"
                onQrCodeDataConsumed()
            }
        }
    }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("连接到 Pi-Wm") },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.surface
                )
            )
        },
        floatingActionButton = {
            Column(
                verticalArrangement = Arrangement.spacedBy(16.dp)
            ) {
                FloatingActionButton(
                    onClick = onScanQRCode,
                    containerColor = MaterialTheme.colorScheme.primaryContainer
                ) {
                    Icon(Icons.Default.QrCodeScanner, "扫描二维码")
                }

                FloatingActionButton(
                    onClick = { showManualDialog = true }
                ) {
                    Icon(Icons.Default.Add, "手动添加")
                }
            }
        }
    ) { padding ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
        ) {
            // 错误提示
            errorMessage?.let { error ->
                Snackbar(
                    modifier = Modifier
                        .align(Alignment.TopCenter)
                        .padding(16.dp),
                    action = {
                        TextButton(onClick = { errorMessage = null }) {
                            Text("关闭")
                        }
                    }
                ) {
                    Text(error)
                }
            }

            if (savedConnections.isEmpty()) {
                // 空状态
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(32.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.Center
                ) {
                    Icon(
                        Icons.Default.CloudOff,
                        contentDescription = null,
                        modifier = Modifier.size(64.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                    Spacer(modifier = Modifier.height(16.dp))
                    Text(
                        "还没有连接",
                        style = MaterialTheme.typography.titleLarge,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                    Spacer(modifier = Modifier.height(8.dp))
                    Text(
                        "扫描桌面端二维码或手动添加连接",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                }
            } else {
                // 连接列表
                LazyColumn(
                    modifier = Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(16.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    items(savedConnections) { connection ->
                        ConnectionCard(
                            connection = connection,
                            onConnect = {
                                connect(connection)
                            },
                            onDelete = {
                                scope.launch {
                                    connectionManager.deleteConnection(connection.id)
                                }
                            }
                        )
                    }
                }
            }

            // 连接中加载
            if (isConnecting) {
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(padding),
                    contentAlignment = Alignment.Center
                ) {
                    Card {
                        Column(
                            modifier = Modifier.padding(24.dp),
                            horizontalAlignment = Alignment.CenterHorizontally
                        ) {
                            CircularProgressIndicator()
                            Spacer(modifier = Modifier.height(16.dp))
                            Text("连接中...")
                        }
                    }
                }
            }
        }

        // 手动添加对话框
        if (showManualDialog) {
            ManualConnectionDialog(
                onDismiss = { showManualDialog = false },
                onConfirm = { name, url, token ->
                    scope.launch {
                        connectionManager.addConnectionManually(name, url, token)
                            .onSuccess {
                                showManualDialog = false
                                connect(it)
                            }
                            .onFailure { e ->
                                errorMessage = "添加失败: ${e.message}"
                            }
                    }
                }
            )
        }
    }
}

@Composable
fun ConnectionCard(
    connection: SavedConnection,
    onConnect: () -> Unit,
    onDelete: () -> Unit
) {
    Card(
        modifier = Modifier.fillMaxWidth(),
        onClick = onConnect
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(16.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = connection.name,
                    style = MaterialTheme.typography.titleMedium
                )
                Spacer(modifier = Modifier.height(4.dp))
                Text(
                    text = connection.url,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )

                // Tunnel URL 显示
                connection.tunnelUrl?.let { tunnel ->
                    Spacer(modifier = Modifier.height(2.dp))
                    Text(
                        text = "备用: $tunnel",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.tertiary
                    )
                }
            }

            Row {
                if (connection.isActive) {
                    Icon(
                        Icons.Default.CheckCircle,
                        contentDescription = "活跃",
                        tint = MaterialTheme.colorScheme.primary,
                        modifier = Modifier.padding(end = 8.dp)
                    )
                }

                IconButton(onClick = onDelete) {
                    Icon(Icons.Default.Delete, "删除")
                }
            }
        }
    }
}

@Composable
fun ManualConnectionDialog(
    onDismiss: () -> Unit,
    onConfirm: (name: String, url: String, token: String) -> Unit
) {
    var name by remember { mutableStateOf("") }
    var url by remember { mutableStateOf("") }
    var token by remember { mutableStateOf("") }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("手动添加连接") },
        text = {
            Column {
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it },
                    label = { Text("名称") },
                    placeholder = { Text("我的电脑") },
                    modifier = Modifier.fillMaxWidth()
                )
                Spacer(modifier = Modifier.height(8.dp))
                OutlinedTextField(
                    value = url,
                    onValueChange = { url = it },
                    label = { Text("WebSocket URL") },
                    placeholder = { Text("wss://192.168.1.100:5173") },
                    modifier = Modifier.fillMaxWidth()
                )
                Spacer(modifier = Modifier.height(8.dp))
                OutlinedTextField(
                    value = token,
                    onValueChange = { token = it },
                    label = { Text("访问令牌") },
                    modifier = Modifier.fillMaxWidth()
                )
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    if (name.isNotBlank() && url.isNotBlank() && token.isNotBlank()) {
                        onConfirm(name, url, token)
                    }
                },
                enabled = name.isNotBlank() && url.isNotBlank() && token.isNotBlank()
            ) {
                Text("添加")
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("取消")
            }
        }
    )
}
