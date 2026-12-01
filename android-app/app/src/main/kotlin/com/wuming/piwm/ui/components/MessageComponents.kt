package com.wuming.piwm.ui.components

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import com.wuming.piwm.data.model.ChatMessage
import com.wuming.piwm.data.model.MessageStatus
import com.wuming.piwm.ui.theme.*

/**
 * 消息气泡组件
 */
@Composable
fun MessageBubble(
    message: ChatMessage,
    onRetry: () -> Unit = {},
    onCopy: (String) -> Unit = {}
) {
    val isUser = message.role == "user"

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 4.dp),
        horizontalArrangement = if (isUser) Arrangement.End else Arrangement.Start
    ) {
        if (!isUser) {
            // Assistant 头像
            AssistantAvatar()
            Spacer(modifier = Modifier.width(8.dp))
        }

        Column(
            modifier = Modifier.widthIn(max = 280.dp),
            horizontalAlignment = if (isUser) Alignment.End else Alignment.Start
        ) {
            // 消息气泡
            Surface(
                shape = RoundedCornerShape(
                    topStart = 16.dp,
                    topEnd = 16.dp,
                    bottomStart = if (isUser) 16.dp else 4.dp,
                    bottomEnd = if (isUser) 4.dp else 16.dp
                ),
                color = if (isUser) UserMessageBg else AssistantMessageBg,
                tonalElevation = if (isUser) 0.dp else 1.dp
            ) {
                Column(
                    modifier = Modifier.padding(12.dp)
                ) {
                    // 消息内容
                    MessageContent(
                        content = message.content,
                        isUser = isUser
                    )

                    // 状态指示
                    if (isUser) {
                        Spacer(modifier = Modifier.height(4.dp))
                        MessageStatusIndicator(
                            status = message.status,
                            onRetry = onRetry
                        )
                    }
                }
            }

            // 时间戳
            Text(
                text = formatTimestamp(message.timestamp),
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(top = 2.dp, start = 4.dp, end = 4.dp)
            )
        }

        if (isUser) {
            Spacer(modifier = Modifier.width(8.dp))
            // User 头像
            UserAvatar()
        }
    }
}

/**
 * 消息内容
 */
@Composable
fun MessageContent(
    content: String,
    isUser: Boolean
) {
    // 检测是否是代码块
    val isCodeBlock = content.startsWith("```") && content.endsWith("```")

    if (isCodeBlock) {
        CodeBlock(content = content.removeSurrounding("```"))
    } else {
        Text(
            text = content,
            style = MaterialTheme.typography.bodyLarge,
            color = if (isUser) {
                MaterialTheme.colorScheme.onPrimary
            } else {
                MaterialTheme.colorScheme.onSurface
            }
        )
    }
}

/**
 * 代码块
 */
@Composable
fun CodeBlock(content: String) {
    var showCopyButton by remember { mutableStateOf(false) }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(8.dp))
            .background(CodeBlockBg)
    ) {
        Column {
            // 代码内容
            Text(
                text = content.trim(),
                style = MaterialTheme.typography.bodyMedium.copy(
                    fontFamily = FontFamily.Monospace
                ),
                color = MaterialTheme.colorScheme.onSurface,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(12.dp)
            )
        }

        // 复制按钮
        IconButton(
            onClick = { /* TODO: 复制到剪贴板 */ },
            modifier = Modifier
                .align(Alignment.TopEnd)
                .size(32.dp)
        ) {
            Icon(
                Icons.Default.ContentCopy,
                contentDescription = "复制代码",
                modifier = Modifier.size(16.dp)
            )
        }
    }
}

/**
 * 消息状态指示器
 */
@Composable
fun MessageStatusIndicator(
    status: MessageStatus,
    onRetry: () -> Unit
) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.End,
        modifier = Modifier.fillMaxWidth()
    ) {
        when (status) {
            MessageStatus.PENDING -> {
                Icon(
                    Icons.Default.Schedule,
                    contentDescription = "待发送",
                    modifier = Modifier.size(14.dp),
                    tint = MaterialTheme.colorScheme.onPrimary.copy(alpha = 0.7f)
                )
            }
            MessageStatus.SENDING -> {
                CircularProgressIndicator(
                    modifier = Modifier.size(14.dp),
                    strokeWidth = 2.dp,
                    color = MaterialTheme.colorScheme.onPrimary
                )
            }
            MessageStatus.SENT -> {
                Icon(
                    Icons.Default.Check,
                    contentDescription = "已发送",
                    modifier = Modifier.size(14.dp),
                    tint = MaterialTheme.colorScheme.onPrimary.copy(alpha = 0.7f)
                )
            }
            MessageStatus.RECEIVED -> {
                Icon(
                    Icons.Default.DoneAll,
                    contentDescription = "已送达",
                    modifier = Modifier.size(14.dp),
                    tint = MaterialTheme.colorScheme.onPrimary.copy(alpha = 0.7f)
                )
            }
            MessageStatus.FAILED -> {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp)
                ) {
                    Icon(
                        Icons.Default.ErrorOutline,
                        contentDescription = "发送失败",
                        modifier = Modifier.size(14.dp),
                        tint = StatusError
                    )
                    TextButton(
                        onClick = onRetry,
                        modifier = Modifier.height(24.dp),
                        contentPadding = PaddingValues(horizontal = 8.dp)
                    ) {
                        Text(
                            "重试",
                            style = MaterialTheme.typography.labelSmall,
                            color = StatusError
                        )
                    }
                }
            }
        }
    }
}

/**
 * Assistant 头像
 */
@Composable
fun AssistantAvatar() {
    Surface(
        modifier = Modifier.size(32.dp),
        shape = RoundedCornerShape(16.dp),
        color = MaterialTheme.colorScheme.primaryContainer
    ) {
        Box(contentAlignment = Alignment.Center) {
            Icon(
                Icons.Default.SmartToy,
                contentDescription = "AI",
                modifier = Modifier.size(20.dp),
                tint = MaterialTheme.colorScheme.onPrimaryContainer
            )
        }
    }
}

/**
 * User 头像
 */
@Composable
fun UserAvatar() {
    Surface(
        modifier = Modifier.size(32.dp),
        shape = RoundedCornerShape(16.dp),
        color = MaterialTheme.colorScheme.tertiaryContainer
    ) {
        Box(contentAlignment = Alignment.Center) {
            Icon(
                Icons.Default.Person,
                contentDescription = "用户",
                modifier = Modifier.size(20.dp),
                tint = MaterialTheme.colorScheme.onTertiaryContainer
            )
        }
    }
}

/**
 * 格式化时间戳
 */
fun formatTimestamp(timestamp: Long): String {
    val now = System.currentTimeMillis()
    val diff = now - timestamp

    return when {
        diff < 60_000 -> "刚刚"
        diff < 3600_000 -> "${diff / 60_000} 分钟前"
        diff < 86400_000 -> "${diff / 3600_000} 小时前"
        else -> {
            val date = java.util.Date(timestamp)
            java.text.SimpleDateFormat("MM-dd HH:mm", java.util.Locale.CHINA).format(date)
        }
    }
}

/**
 * 输入框组件
 */
@Composable
fun ChatInputBar(
    text: String,
    onTextChange: (String) -> Unit,
    onSend: () -> Unit,
    enabled: Boolean = true,
    isSending: Boolean = false,
    modifier: Modifier = Modifier
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        tonalElevation = 3.dp,
        shadowElevation = 8.dp
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(8.dp),
            verticalAlignment = Alignment.Bottom,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            // 附件按钮
            IconButton(
                onClick = { /* TODO: 附件功能 */ },
                enabled = enabled
            ) {
                Icon(Icons.Default.AttachFile, "附件")
            }

            // 输入框
            OutlinedTextField(
                value = text,
                onValueChange = onTextChange,
                modifier = Modifier.weight(1f),
                placeholder = { Text("输入消息...") },
                maxLines = 4,
                enabled = enabled,
                shape = RoundedCornerShape(20.dp)
            )

            // 发送按钮
            FilledIconButton(
                onClick = onSend,
                enabled = enabled && text.isNotBlank() && !isSending,
                modifier = Modifier.size(48.dp)
            ) {
                if (isSending) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(24.dp),
                        strokeWidth = 2.dp,
                        color = MaterialTheme.colorScheme.onPrimary
                    )
                } else {
                    Icon(Icons.Default.Send, "发送")
                }
            }
        }
    }
}
