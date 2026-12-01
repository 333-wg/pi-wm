package com.wuming.piwm.ui.navigation

import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.rememberNavController
import com.wuming.piwm.ui.screens.*

/**
 * 导航路由
 */
sealed class Screen(val route: String) {
    object Connection : Screen("connection")
    object Main : Screen("main")
    object Chat : Screen("chat/{conversationId}") {
        fun createRoute(conversationId: String) = "chat/$conversationId"
    }
    object Settings : Screen("settings")
    object QRScanner : Screen("qr_scanner")
}

/**
 * 主导航
 */
@Composable
fun PiWmNavigation() {
    val navController = rememberNavController()
    var scannedPairingCode by remember { mutableStateOf<String?>(null) }

    NavHost(
        navController = navController,
        startDestination = Screen.Connection.route
    ) {
        composable(Screen.Connection.route) {
            ConnectionScreen(
                onConnectionSuccess = {
                    navController.navigate(Screen.Main.route) {
                        popUpTo(Screen.Connection.route) { inclusive = true }
                    }
                },
                onScanQRCode = {
                    navController.navigate(Screen.QRScanner.route)
                },
                qrCodeData = scannedPairingCode,
                onQrCodeDataConsumed = { scannedPairingCode = null }
            )
        }

        composable(Screen.QRScanner.route) {
            QRScannerScreen(
                onQRScanned = { pairingCode ->
                    scannedPairingCode = pairingCode
                    navController.popBackStack()
                },
                onBack = {
                    navController.popBackStack()
                }
            )
        }

        composable(Screen.Main.route) {
            MainScreen(
                onNavigateToChat = { conversationId ->
                    navController.navigate(Screen.Chat.createRoute(conversationId))
                },
                onNavigateToSettings = {
                    navController.navigate(Screen.Settings.route)
                }
            )
        }

        composable(Screen.Chat.route) { backStackEntry ->
            val conversationId = backStackEntry.arguments?.getString("conversationId") ?: ""
            ChatScreen(
                conversationId = conversationId,
                onBack = {
                    navController.popBackStack()
                }
            )
        }

        composable(Screen.Settings.route) {
            SettingsScreen(
                onBack = {
                    navController.popBackStack()
                }
            )
        }
    }
}
