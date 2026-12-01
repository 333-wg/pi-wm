package com.wuming.piwm.data.local

import androidx.room.*
import kotlinx.coroutines.flow.Flow

/**
 * 离线消息实体
 */
@Entity(tableName = "offline_messages")
data class OfflineMessageEntity(
    @PrimaryKey(autoGenerate = true)
    val id: Long = 0,

    @ColumnInfo(name = "message_id")
    val messageId: String,

    @ColumnInfo(name = "conversation_id")
    val conversationId: String,

    @ColumnInfo(name = "content")
    val content: String,

    @ColumnInfo(name = "timestamp")
    val timestamp: Long,

    @ColumnInfo(name = "retry_count")
    val retryCount: Int = 0,

    @ColumnInfo(name = "status")
    val status: String, // PENDING, SENDING, FAILED

    @ColumnInfo(name = "created_at")
    val createdAt: Long = System.currentTimeMillis()
)

/**
 * 离线消息 DAO
 */
@Dao
interface OfflineMessageDao {

    @Query("SELECT * FROM offline_messages WHERE status = 'PENDING' ORDER BY timestamp ASC")
    fun getPendingMessages(): Flow<List<OfflineMessageEntity>>

    @Query("SELECT * FROM offline_messages WHERE conversation_id = :conversationId ORDER BY timestamp ASC")
    fun getMessagesByConversation(conversationId: String): Flow<List<OfflineMessageEntity>>

    @Query("SELECT COUNT(*) FROM offline_messages WHERE status = 'PENDING'")
    suspend fun getPendingCount(): Int

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun insert(message: OfflineMessageEntity): Long

    @Update
    suspend fun update(message: OfflineMessageEntity)

    @Query("UPDATE offline_messages SET status = :status WHERE message_id = :messageId")
    suspend fun updateStatus(messageId: String, status: String)

    @Query("UPDATE offline_messages SET retry_count = retry_count + 1 WHERE message_id = :messageId")
    suspend fun incrementRetryCount(messageId: String)

    @Query("DELETE FROM offline_messages WHERE message_id = :messageId")
    suspend fun delete(messageId: String)

    @Query("DELETE FROM offline_messages WHERE status = 'SENT'")
    suspend fun deleteSentMessages()

    @Query("DELETE FROM offline_messages WHERE created_at < :timestamp")
    suspend fun deleteOldMessages(timestamp: Long)
}

/**
 * 应用数据库
 */
@Database(
    entities = [OfflineMessageEntity::class],
    version = 1,
    exportSchema = false
)
abstract class AppDatabase : RoomDatabase() {
    abstract fun offlineMessageDao(): OfflineMessageDao

    companion object {
        @Volatile
        private var INSTANCE: AppDatabase? = null

        fun getDatabase(context: android.content.Context): AppDatabase {
            return INSTANCE ?: synchronized(this) {
                val instance = Room.databaseBuilder(
                    context.applicationContext,
                    AppDatabase::class.java,
                    "piwm_database"
                )
                    .fallbackToDestructiveMigration()
                    .build()
                INSTANCE = instance
                instance
            }
        }
    }
}
