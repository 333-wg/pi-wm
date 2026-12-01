package com.wuming.piwm

import android.app.Application
import androidx.work.Configuration
import androidx.work.WorkManager

class PiWmApplication : Application() {

    override fun onCreate() {
        super.onCreate()

        // 初始化 WorkManager（用于离线消息队列）
        val workConfig = Configuration.Builder()
            .setMinimumLoggingLevel(android.util.Log.INFO)
            .build()
        WorkManager.initialize(this, workConfig)
    }
}
