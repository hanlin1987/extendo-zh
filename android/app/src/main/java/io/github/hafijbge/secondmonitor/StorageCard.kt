package io.github.hafijbge.secondmonitor

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat

/** Bumped by MainActivity.onResume so permission state is re-read. */
val resumeTick = mutableIntStateOf(0)

private fun hasFileAccess(context: Context): Boolean = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
    Environment.isExternalStorageManager()
} else {
    ContextCompat.checkSelfPermission(context, Manifest.permission.WRITE_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED
}

@Composable
fun StorageCard() {
    val context = LocalContext.current
    val tick = resumeTick.intValue
    val allowed = remember(tick) { hasFileAccess(context) }
    val running by StorageState.running
    val error by StorageState.error
    var password by remember { mutableStateOf(StorageState.password(context)) }
    var wifiAccess by remember { mutableStateOf(StorageState.wifiAccess(context)) }
    var autoStop by remember { mutableStateOf(StorageState.autoStop(context)) }

    fun restartIfRunning() {
        if (StorageState.running.value) {
            StorageService.stop(context)
            StorageService.start(context)
        }
    }
    var addresses by remember(running, tick) { mutableStateOf(StorageState.localAddresses()) }

    val legacyPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        resumeTick.intValue++
    }
    val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        StorageService.start(context)
    }

    fun askForAccess() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val intent = Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.parse("package:${context.packageName}"))
            runCatching { context.startActivity(intent) }
                .onFailure { context.startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION)) }
        } else {
            legacyPermission.launch(arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE, Manifest.permission.WRITE_EXTERNAL_STORAGE))
        }
    }

    fun start() {
        // The notification shows the address and the Stop button.
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            StorageService.start(context)
        }
    }

    SectionCard(
        icon = Icons.Default.Folder,
        title = "手机存储",
        subtitle = "在电脑上通过 WiFi 或 USB 访问这台手机的文件。",
        action = {
            Switch(
                checked = running,
                enabled = allowed,
                onCheckedChange = { on -> if (on) start() else StorageService.stop(context) },
            )
        },
    ) {
        if (!allowed) {
            Text(
                "Extendo 需要访问你的文件才能共享它们。",
                style = MaterialTheme.typography.bodyMedium,
            )
            Spacer(Modifier.height(10.dp))
            Button(onClick = ::askForAccess, modifier = Modifier.fillMaxWidth()) { Text("允许访问文件") }
            return@SectionCard
        }
        error?.let {
            Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
            Spacer(Modifier.height(8.dp))
        }
        StorageSwitch(
            "允许 WiFi 访问",
            if (wifiAccess) "关闭 = 仅限 USB 线缆（最安全）" else "仅限 USB 线缆：WiFi 端口已关闭",
            wifiAccess,
        ) {
            wifiAccess = it
            StorageState.setWifiAccess(context, it)
            restartIfRunning()
        }
        StorageSwitch("闲置时自动停止", "${StorageState.IDLE_MINUTES} 分钟未使用后关闭", autoStop) {
            autoStop = it
            StorageState.setAutoStop(context, it)
            restartIfRunning()
        }
        Spacer(Modifier.height(8.dp))
        if (!running) {
            Text(
                "开启后，在电脑上打开 Extendo → Storage。文件在 WiFi 上以明文传输，请只在可信的网络中使用。",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            return@SectionCard
        }
        Column(
            Modifier.fillMaxWidth().clip(RoundedCornerShape(16.dp)).background(MaterialTheme.colorScheme.surfaceContainerHigh).padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            val urls = if (!wifiAccess) {
                listOf("仅限 USB：在电脑上打开 Extendo → Storage → Open files")
            } else {
                addresses.map { "ftp://$it:${FtpServer.PORT}" }.ifEmpty { listOf("请连接 WiFi，或使用电脑端的 USB 方式") }
            }
            urls.forEach { CopyRow("地址", it) }
            CopyRow("用户", StorageState.USER)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) { CopyRow("密码", password) }
                IconButton(onClick = {
                    StorageService.stop(context)
                    password = StorageState.newPassword(context)
                    StorageService.start(context)
                }) { Icon(Icons.Default.Refresh, contentDescription = "更换密码") }
            }
        }
        Spacer(Modifier.height(10.dp))
        FilledTonalButton(onClick = { addresses = StorageState.localAddresses() }, modifier = Modifier.fillMaxWidth()) {
            Text("刷新地址")
        }
    }
}

@Composable
private fun StorageSwitch(title: String, subtitle: String, checked: Boolean, onChange: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Switch(checked = checked, onCheckedChange = onChange)
    }
}

@Composable
private fun CopyRow(label: String, value: String) {
    val context = LocalContext.current
    Row(verticalAlignment = Alignment.CenterVertically) {
        Text(label, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.padding(end = 10.dp))
        Text(value, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyLarge, modifier = Modifier.weight(1f))
        IconButton(onClick = {
            val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText(label, value))
        }, modifier = Modifier.size(36.dp)) {
            Icon(Icons.Default.ContentCopy, contentDescription = "复制", modifier = Modifier.size(18.dp))
        }
    }
}
