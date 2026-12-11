package io.github.hafijbge.secondmonitor

import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Mouse
import androidx.compose.material.icons.filled.TouchApp
import androidx.compose.ui.graphics.vector.ImageVector

/**
 * 每种输入模式在侧边栏/设置页里用的图标（v0.6.6，风格统一用 Material 填充图标）：
 * - 触控（单指滑动像客户端）→ 手指
 * - 触控板（手指即触摸点）→ 一支笔
 * - 鼠标（单指移指针）→ 鼠标
 */
val InputMode.icon: ImageVector
    get() = when (this) {
        InputMode.SCROLL -> Icons.Default.TouchApp
        InputMode.TOUCH -> Icons.Default.Edit
        InputMode.TRACKPAD -> Icons.Default.Mouse
    }
