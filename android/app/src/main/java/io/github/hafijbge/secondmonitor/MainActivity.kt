package io.github.hafijbge.secondmonitor

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.ArrowForward
import androidx.compose.material.icons.filled.Bolt
import androidx.compose.material.icons.filled.Clear
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.History
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Speed
import androidx.compose.material.icons.filled.Sync
import androidx.compose.material.icons.filled.TouchApp
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material.icons.filled.Usb
import androidx.compose.material.icons.filled.Wifi
import androidx.compose.material.icons.filled.ZoomIn
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CenterAlignedTopAppBar
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.ui.platform.LocalContext
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import io.github.hafijbge.secondmonitor.ui.Brand
import io.github.hafijbge.secondmonitor.ui.ExtendoTheme
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val settings = AppSettings(this)
        setContent {
            ExtendoTheme {
                var screen by remember { mutableStateOf(Screen.HOME) }
                BackHandler(enabled = screen != Screen.HOME) { screen = Screen.HOME }
                AnimatedContent(targetState = screen, transitionSpec = { fadeIn() togetherWith fadeOut() }, label = "screen") {
                    when (it) {
                        Screen.HOME -> HomeScreen(
                            settings,
                            onSettings = { screen = Screen.SETTINGS },
                            onConnect = ::connect,
                            onConnectSaved = ::connectSaved,
                        )
                        Screen.SETTINGS -> SettingsScreen(settings, onBack = { screen = Screen.HOME })
                    }
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        resumeTick.intValue++
        intent.getStringExtra(EXTRA_ERROR)?.let {
            Toast.makeText(this, getString(R.string.disconnected, it), Toast.LENGTH_LONG).show()
            intent.removeExtra(EXTRA_ERROR)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
    }

    private fun connect(host: String, port: Int, name: String, machine: SavedMachine? = null) {
        val settings = AppSettings(this)
        settings.apply {
            lastHost = host
            lastPort = port
            lastHostName = name
        }
        // v0.5.8: 点下去就记一笔（和 PC 客户端一样）。连不上的地址也留在列表里，
        // 用户返回主页能看见自己刚点过什么，而不是「点了没反应，列表空着」。
        // 从局域网发现点进来时，顺手把发现的电脑名带上——主机是老版本、不上报
        // 地址表的时候，这就是唯一能显示的名字。
        val discovered = if (machine == null) {
            name.trim().takeIf { it.isNotEmpty() && it != "USB" && it != "手动输入" && addressKind(it) == "name" }
        } else {
            null
        }
        settings.noteAttempt(host, port, discovered.orEmpty())
        // v0.5.7: a saved PC carries every address it was reached at. Dial
        // them in order - IPv4, IPv6, then the domain - instead of betting the
        // session on one. A typed address is a one-entry plan of its own.
        val plan = machine?.order()?.takeIf { it.isNotEmpty() }
            ?: listOf(HostAddress(addressKind(host), host.trim(), port))
        startActivity(Intent(this, StreamActivity::class.java).apply {
            putExtra(StreamActivity.EXTRA_HOST, host)
            putExtra(StreamActivity.EXTRA_PORT, port)
            putExtra(StreamActivity.EXTRA_NAME, name)
            putStringArrayListExtra(
                StreamActivity.EXTRA_PLAN,
                ArrayList(plan.map { "${it.kind}|${it.value}|${it.port}" }),
            )
            putExtra(
                StreamActivity.EXTRA_PLAN_KEY,
                machine?.key ?: settings.provisionalKey(host, port),
            )
        })
    }

    /** Tapping a row of 最近连接: dial that machine's own address list. */
    private fun connectSaved(machine: SavedMachine) {
        val first = machine.addresses.firstOrNull()
        connect(first?.value ?: return, first.port, machine.title(), machine)
    }

    companion object {
        const val EXTRA_ERROR = "error"
    }
}

private enum class Screen { HOME, SETTINGS }

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun HomeScreen(
    settings: AppSettings,
    onSettings: () -> Unit,
    onConnect: (String, Int, String) -> Unit,
    onConnectSaved: (SavedMachine) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val hosts = remember { mutableStateListOf<Host>() }
    var scanning by remember { mutableStateOf(false) }
    var manual by remember { mutableStateOf(settings.lastHost?.takeIf { it != "127.0.0.1" } ?: "") }

    fun scan() {
        if (scanning) return
        scanning = true
        scope.launch {
            val found = withContext(Dispatchers.IO) { runCatching { Discovery.scan(context) }.getOrDefault(emptyList()) }
            hosts.clear()
            hosts.addAll(found)
            scanning = false
        }
    }
    LaunchedEffect(Unit) { scan() }

    val scroll = TopAppBarDefaults.pinnedScrollBehavior()
    Scaffold(
        modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
        topBar = {
            CenterAlignedTopAppBar(
                title = { Text("Extendo") },
                actions = {
                    IconButton(onClick = onSettings) { Icon(Icons.Default.Settings, contentDescription = "设置") }
                },
                scrollBehavior = scroll,
            )
        },
    ) { padding ->
        Column(
            Modifier
                .padding(padding)
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Column(Modifier.widthIn(max = 720.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
                Hero()

                val last = settings.lastHost
                if (last != null) {
                    val name = settings.lastHostName ?: last
                    FilledTonalButton(
                        onClick = { onConnect(last, settings.lastPort, name) },
                        modifier = Modifier.fillMaxWidth().height(52.dp),
                    ) {
                        Icon(Icons.Default.Bolt, contentDescription = null)
                        Spacer(Modifier.size(8.dp))
                        Text("重新连接到 $name")
                    }
                }

                SectionCard(icon = Icons.Default.Usb, title = "USB 线缆", subtitle = "延迟最低。打开 USB 调试，插上线，然后在电脑上启动 Extendo。") {
                    Button(
                        onClick = { onConnect("127.0.0.1", Protocol.DEFAULT_PORT, "USB") },
                        modifier = Modifier.fillMaxWidth().height(52.dp),
                    ) { Text("通过 USB 连接") }
                }

                SectionCard(
                    icon = Icons.Default.Wifi,
                    title = "WiFi",
                    subtitle = "设备与电脑必须处于同一网络。",
                    action = {
                        IconButton(onClick = { scan() }, enabled = !scanning) {
                            Icon(Icons.Default.Refresh, contentDescription = "重新搜索")
                        }
                    },
                ) {
                    AnimatedVisibility(scanning) {
                        LinearProgressIndicator(Modifier.fillMaxWidth().padding(bottom = 8.dp))
                    }
                    if (!scanning && hosts.isEmpty()) {
                        Text(
                            "未找到电脑。请确认电脑上已打开 Extendo？检查其防火墙是否放行 TCP 52020 和 UDP 52021。",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    hosts.forEach { h ->
                        ListItem(
                            headlineContent = { Text(h.name) },
                            supportingContent = { Text(h.address) },
                            leadingContent = {
                                Box(
                                    Modifier.size(40.dp).clip(CircleShape).background(MaterialTheme.colorScheme.primaryContainer),
                                    contentAlignment = Alignment.Center,
                                ) { Icon(Icons.Default.Computer, contentDescription = null, tint = MaterialTheme.colorScheme.onPrimaryContainer) }
                            },
                            trailingContent = { Icon(Icons.AutoMirrored.Filled.ArrowForward, contentDescription = "连接") },
                            colors = ListItemDefaults.colors(containerColor = MaterialTheme.colorScheme.surfaceContainerHigh),
                            modifier = Modifier
                                .padding(vertical = 4.dp)
                                .clip(RoundedCornerShape(14.dp))
                                .clickable { onConnect(h.address, h.port, h.name) },
                        )
                    }
                    Spacer(Modifier.height(8.dp))
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        val context = LocalContext.current
                        OutlinedTextField(
                            value = manual,
                            onValueChange = { manual = it.trim() },
                            label = { Text("电脑地址") },
                            placeholder = { Text("192.168.1.20 / pc.example.com / [IPv6]:端口") },
                            supportingText = { Text("支持 IPv4、IPv6、域名；端口可省略，外网连接填公网 IPv6 或域名") },
                            singleLine = true,
                            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, imeAction = ImeAction.Go),
                            keyboardActions = KeyboardActions(onGo = {
                                if (manual.isNotEmpty()) connectManual(manual, context, onConnect)
                            }),
                            // v0.3.20: the clear control lives inside the field.
                            // A button next to "连接" stole ~64dp from the address
                            // itself, which is the one thing here that must stay
                            // wide (IPv6 is 40+ characters). An in-field icon
                            // costs nothing when the field is empty, because it
                            // only exists while there is text to clear.
                            trailingIcon = {
                                if (manual.isNotEmpty()) {
                                    IconButton(onClick = { manual = "" }) {
                                        Icon(Icons.Default.Clear, contentDescription = "清空地址")
                                    }
                                }
                            },
                            modifier = Modifier.weight(1f),
                        )
                        Spacer(Modifier.size(8.dp))
                        FilledTonalButton(onClick = { connectManual(manual, context, onConnect) }, enabled = manual.isNotEmpty(), modifier = Modifier.height(56.dp)) {
                            Text("连接")
                        }
                    }
                }

                // PCs connected to before (v0.3.17). Retyping an IP or a
                // domain on a tablet keyboard is the slowest part of starting a
                // session, so every connection is remembered. Hidden entirely
                // when there is nothing saved, which keeps the first run
                // looking exactly as it did before.
                //
                // v0.5.7: one row per machine, keyed by its certificate. The
                // PC reports the addresses it answers on, so the row carries
                // IPv4, IPv6 and the domain, and a changed address replaces the
                // stale one instead of piling up next to it.
                val tick = resumeTick.intValue
                var saved by remember(tick) { mutableStateOf(settings.machines) }
                // 正在改名 / 正要删除的那一行。null 表示没有对话框。
                var renaming by remember(tick) { mutableStateOf<SavedMachine?>(null) }
                var deleting by remember(tick) { mutableStateOf<SavedMachine?>(null) }
                if (saved.isNotEmpty()) {
                    SectionCard(
                        icon = Icons.Default.History,
                        title = "最近连接",
                        subtitle = "点一下直接连接：先试 IPv4，再试 IPv6，最后用域名。",
                    ) {
                        saved.forEach { m ->
                            // 按指纹给每一行一个稳定的位置：删掉中间一条时，
                            // 展开的菜单不会跟着挪到别人身上。
                            key(m.key) {
                            var menuOpen by remember { mutableStateOf(false) }
                            // v0.6.0：地址明细默认收起，点「▾」展开；
                            // 展开状态在进程内记住，不用每次都点一遍。
                            var addrOpen by remember { mutableStateOf(false) }
                            ListItem(
                                headlineContent = { Text(m.title()) },
                                supportingContent = if (addrOpen) {
                                    { Text(m.addressLine()) }
                                } else null,
                                leadingContent = {
                                    Box(
                                        Modifier.size(40.dp).clip(CircleShape).background(MaterialTheme.colorScheme.secondaryContainer),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Icon(
                                            Icons.Default.History,
                                            contentDescription = null,
                                            tint = MaterialTheme.colorScheme.onSecondaryContainer,
                                        )
                                    }
                                },
                                trailingContent = {
                                    Row {
                                        IconButton(onClick = { addrOpen = !addrOpen }) {
                                            Icon(
                                                if (addrOpen) Icons.Default.ExpandLess else Icons.Default.ExpandMore,
                                                contentDescription = if (addrOpen) "收起地址明细" else "展开地址明细",
                                            )
                                        }
                                        // v0.5.8: 换成「更多」菜单，和 PC 客户端一一对应。
                                        // 以前这里是个一点就删的 ✕，误触一次就丢整条地址表。
                                        Box {
                                            IconButton(onClick = { menuOpen = true }) {
                                                Icon(Icons.Default.MoreVert, contentDescription = "更多：${m.title()}")
                                            }
                                            DropdownMenu(expanded = menuOpen, onDismissRequest = { menuOpen = false }) {
                                                DropdownMenuItem(
                                                    text = { Text("改名") },
                                                    leadingIcon = { Icon(Icons.Default.Edit, contentDescription = null) },
                                                    onClick = {
                                                        menuOpen = false
                                                        renaming = m
                                                    },
                                                )
                                                DropdownMenuItem(
                                                    text = { Text("删除这台电脑") },
                                                    leadingIcon = { Icon(Icons.Default.Delete, contentDescription = null) },
                                                    onClick = {
                                                        menuOpen = false
                                                        deleting = m
                                                    },
                                                )
                                            }
                                        }
                                    }
                                },
                                colors = ListItemDefaults.colors(containerColor = MaterialTheme.colorScheme.surfaceContainerHigh),
                                modifier = Modifier
                                    .padding(vertical = 4.dp)
                                    .clip(RoundedCornerShape(14.dp))
                                    .clickable { onConnectSaved(m) },
                            )
                            }
                        }
                    }
                }

                renaming?.let { m ->
                    var text by remember(m.key) { mutableStateOf(m.name) }
                    AlertDialog(
                        onDismissRequest = { renaming = null },
                        title = { Text("给这台电脑起个名字") },
                        text = {
                            Column {
                                OutlinedTextField(
                                    value = text,
                                    onValueChange = { text = it },
                                    singleLine = true,
                                    label = { Text("名字") },
                                    placeholder = { Text("例如 客厅台式机") },
                                    supportingText = {
                                        Text(
                                            when {
                                                m.model.isNotBlank() -> "留空就显示电脑自己的名字：${m.model}"
                                                else -> "留空就显示地址"
                                            },
                                        )
                                    },
                                )
                                Text(
                                    "名字只存在这台手机上，电脑端不用改。",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        },
                        confirmButton = {
                            TextButton(onClick = {
                                settings.renameMachine(m.key, text)
                                saved = settings.machines
                                renaming = null
                            }) { Text("保存") }
                        },
                        dismissButton = {
                            TextButton(onClick = { renaming = null }) { Text("取消") }
                        },
                    )
                }

                deleting?.let { m ->
                    AlertDialog(
                        onDismissRequest = { deleting = null },
                        title = { Text("删除这台电脑？") },
                        text = {
                            Text(
                                "「${m.title()}」的地址记录会从这台手机上删掉，下次要重新输入地址。电脑本身不受影响。",
                            )
                        },
                        confirmButton = {
                            TextButton(onClick = {
                                settings.forgetMachine(m.key)
                                saved = settings.machines
                                deleting = null
                            }) { Text("删除") }
                        },
                        dismissButton = {
                            TextButton(onClick = { deleting = null }) { Text("取消") }
                        },
                    )
                }

                StorageCard()

                FeatureRow()
                Spacer(Modifier.height(24.dp))
            }
        }
    }
}

/**
 * What to show as the heading of a saved address.
 *
 * A discovered PC gives its own name ("DESKTOP-ABC"), which is worth showing.
 * A manually typed address has that text as its "name" too, and printing it
 * above itself would be noise - those fall back to the bare host.
 */
private fun SavedHost.title(): String {
    val typed = name.trim()
    val looksLikeTheAddress = typed.equals(host, ignoreCase = true) ||
        typed == "$host:$port" ||
        typed == "[$host]:$port"
    return if (looksLikeTheAddress) host else typed.ifEmpty { host }
}

/** The line under [title]: the port, plus what a domain resolved to.
 *
 *  A literal address is complete on its own, so it only shows the port; a
 *  domain gains the address it last resolved to, which is the only way to see
 *  that "pc.example.com" now points somewhere else (v0.3.18).
 */
private fun SavedHost.addressLine(): String {
    val resolved = ip.takeIf {
        it.isNotBlank() && !isAddressLiteral(host) && !it.equals(host, ignoreCase = true)
    }?.let { if (it.contains(':')) "[$it]" else it }
    if (title().equals(host, ignoreCase = true)) {
        // Heading already is the host, so the interesting line is where it
        // went, e.g. "192.168.1.10:52020".
        return resolved?.let { "$it:$port" } ?: "端口 $port"
    }
    val address = if (host.contains(':')) "[$host]:$port" else "$host:$port"
    return if (resolved != null) "$address · $resolved" else address
}

/** True when [host] is already an IPv4/IPv6 literal, so a resolved IP adds nothing. */
private fun isAddressLiteral(host: String): Boolean =
    host.contains(':') || host.matches(Regex("""^\d{1,3}(\.\d{1,3}){3}$"""))

/** Parses the manual-address field.
 *
 *  Accepts plain hosts (`192.168.1.20`, `pc.example.com`), `host:port`,
 *  bare IPv6 (`2001:db8::1`) and the bracketed `[2001:db8::1]:52020`.
 *  Returns null when a port was given but isn't a usable number.
 */
internal fun parseManual(text: String): Triple<String, Int, String>? {
    // txt:// 已随 v0.6.5 移除。有人按习惯敲进来时剥掉前缀，把域名当普通
    // 地址处理——不能走默认拆分，否则 "txt" 又会被当主机名问 DNS（0.6.0
    // 的老 bug）。域名本身走系统解析，行为自然。
    val t = text.trim().let { if (it.startsWith("txt://", true)) it.substring(6).trim() else it }
    if (t.isEmpty()) return null
    if (t.startsWith("[")) {
        val end = t.indexOf(']')
        if (end > 0) {
            val host = t.substring(1, end)
            val portPart = t.substring(end + 1)
            val port = if (portPart.startsWith(":") && portPart.length > 1) {
                portPart.substring(1).toIntOrNull()
            } else {
                Protocol.DEFAULT_PORT
            }
            if (port == null || port !in 1..65535) return null
            return Triple(host, port, t)
        }
    }
    return when (t.count { it == ':' }) {
        0 -> Triple(t, Protocol.DEFAULT_PORT, t)
        1 -> {
            val port = t.substringAfter(':').toIntOrNull()
            if (port != null && port !in 1..65535) {
                null
            } else {
                Triple(t.substringBefore(':'), port ?: Protocol.DEFAULT_PORT, t)
            }
        }
        // Bare IPv6 address (several colons, no brackets).
        else -> Triple(t, Protocol.DEFAULT_PORT, t)
    }
}

private fun connectManual(
    text: String,
    context: android.content.Context,
    onConnect: (String, Int, String) -> Unit,
) {
    val parsed = parseManual(text)
    if (parsed == null) {
        Toast.makeText(context, "端口无效：请填 1-65535，例如 [2001:db8::1]:52020", Toast.LENGTH_LONG).show()
        return
    }
    onConnect(parsed.first, parsed.second, parsed.third)
}

@Composable
private fun Hero() {
    Box(
        Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(28.dp))
            .background(Brand.gradient)
            .padding(24.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Image(
                painter = painterResource(R.drawable.ic_launcher_foreground),
                contentDescription = null,
                modifier = Modifier.size(84.dp),
            )
            Spacer(Modifier.size(12.dp))
            Column {
                Text(
                    "扩展或镜像你的 Windows 或 Linux 电脑。支持触控、鼠标、触控板、键盘、文件和剪贴板。",
                    style = MaterialTheme.typography.bodyMedium,
                    color = androidx.compose.ui.graphics.Color.White.copy(alpha = 0.85f),
                )
            }
        }
    }
}

@Composable
private fun FeatureRow() {
    val items = listOf(
        Icons.Default.TouchApp to "触控 / 触控板 / 鼠标",
        Icons.Default.ContentPaste to "共享剪贴板",
        Icons.Default.Sync to "文件传输",
        Icons.Default.Speed to "最高 120 fps",
    )
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        items.forEach { (icon, label) ->
            Column(
                Modifier
                    .weight(1f)
                    .clip(RoundedCornerShape(16.dp))
                    .background(MaterialTheme.colorScheme.surfaceContainerLow)
                    .padding(vertical = 14.dp, horizontal = 6.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.primary)
                Spacer(Modifier.height(6.dp))
                Text(label, style = MaterialTheme.typography.labelMedium, textAlign = TextAlign.Center)
            }
        }
    }
}

@Composable
internal fun SectionCard(
    icon: ImageVector,
    title: String,
    subtitle: String,
    action: @Composable () -> Unit = {},
    content: @Composable () -> Unit,
) {
    Card(
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow),
        shape = RoundedCornerShape(24.dp),
    ) {
        Column(Modifier.padding(20.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Box(
                    Modifier.size(44.dp).clip(RoundedCornerShape(14.dp)).background(MaterialTheme.colorScheme.primaryContainer),
                    contentAlignment = Alignment.Center,
                ) { Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.onPrimaryContainer) }
                Spacer(Modifier.size(14.dp))
                Column(Modifier.weight(1f)) {
                    Text(title, style = MaterialTheme.typography.titleMedium)
                    Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                action()
            }
            Spacer(Modifier.height(14.dp))
            content()
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SettingsScreen(settings: AppSettings, onBack: () -> Unit) {
    val context = LocalContext.current
    var resolution by remember { mutableStateOf(settings.resolution) }
    var scale by remember { mutableFloatStateOf(settings.scale) }
    var quality by remember { mutableStateOf(settings.quality) }
    var fps by remember { mutableIntStateOf(settings.customFps) }
    var bitrate by remember { mutableFloatStateOf(settings.customBitrateMbps.toFloat()) }
    var inputMode by remember { mutableStateOf(settings.inputMode) }
    var clipboard by remember { mutableStateOf(settings.clipboardSync) }
    var stats by remember { mutableStateOf(settings.showStats) }
    var reconnect by remember { mutableStateOf(settings.autoReconnect) }
    var localPointer by remember { mutableStateOf(settings.localPointer) }

    val scroll = TopAppBarDefaults.pinnedScrollBehavior()
    Scaffold(
        modifier = Modifier.nestedScroll(scroll.nestedScrollConnection),
        topBar = {
            CenterAlignedTopAppBar(
                title = { Text("设置") },
                navigationIcon = { IconButton(onClick = onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "返回") } },
                scrollBehavior = scroll,
            )
        },
    ) { padding ->
        Column(
            Modifier.padding(padding).fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Column(Modifier.widthIn(max = 720.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
                SectionCard(Icons.Default.ZoomIn, "分辨率与缩放", "分辨率越低越流畅；缩放越大界面元素越大。") {
                    Resolution.entries.forEach { r ->
                        Row(
                            Modifier.fillMaxWidth().clip(RoundedCornerShape(12.dp)).clickable {
                                resolution = r; settings.resolution = r
                            }.padding(vertical = 2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            RadioButton(selected = resolution == r, onClick = { resolution = r; settings.resolution = r })
                            Text(r.label)
                        }
                    }
                    HorizontalDivider(Modifier.padding(vertical = 10.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("缩放", Modifier.weight(1f), style = MaterialTheme.typography.titleSmall)
                        Text("${(scale * 100).toInt()}%", color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.titleSmall)
                    }
                    Slider(
                        value = scale,
                        onValueChange = { scale = (it * 4).toInt() / 4f },
                        onValueChangeFinished = { settings.scale = scale },
                        valueRange = 1f..2.5f,
                        steps = 5,
                    )
                }

                SectionCard(Icons.Default.Tune, "画质", "在清晰度和流畅度之间权衡。") {
                    Quality.entries.forEach { q ->
                        Row(
                            Modifier.fillMaxWidth().clip(RoundedCornerShape(12.dp)).clickable { quality = q; settings.quality = q }.padding(vertical = 2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            RadioButton(selected = quality == q, onClick = { quality = q; settings.quality = q })
                            Column {
                                Text(q.label)
                                Text(q.description, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            }
                        }
                    }
                    AnimatedVisibility(quality == Quality.CUSTOM) {
                        Column(Modifier.padding(top = 8.dp)) {
                            Text("帧率", style = MaterialTheme.typography.titleSmall)
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                listOf(30, 60, 90, 120).forEach { f ->
                                    FilterChip(selected = fps == f, onClick = { fps = f; settings.customFps = f }, label = { Text("$f fps") })
                                }
                            }
                            Spacer(Modifier.height(8.dp))
                            Row {
                                Text("码率", Modifier.weight(1f), style = MaterialTheme.typography.titleSmall)
                                Text("${bitrate.toInt()} Mbit/s", color = MaterialTheme.colorScheme.primary)
                            }
                            Slider(
                                value = bitrate,
                                onValueChange = { bitrate = it },
                                onValueChangeFinished = { settings.customBitrateMbps = bitrate.toInt() },
                                valueRange = 2f..60f,
                            )
                        }
                    }
                }

                SectionCard(Icons.Default.TouchApp, "输入", "手指如何控制电脑。手写笔或鼠标始终直接指向。") {
                    SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth()) {
                        InputMode.entries.forEachIndexed { i, m ->
                            SegmentedButton(
                                selected = inputMode == m,
                                onClick = { inputMode = m; settings.inputMode = m },
                                shape = SegmentedButtonDefaults.itemShape(i, InputMode.entries.size),
                            ) { Text(m.label) }
                        }
                    }
                    Spacer(Modifier.height(8.dp))
                    Text(
                        when (inputMode) {
                            InputMode.SCROLL ->
                                "单指滑动翻页（内容跟手，松手带惯性）· 轻点点击 · 双击放大 · 长按菜单。触摸时箭头仍会显示在手指落点，电脑上的鼠标也能照常用；要主动移动指针请用「鼠标」模式。"
                            InputMode.TOUCH ->
                                "直接触摸电脑屏幕：点在哪就点在哪。在 GNOME 上支持捏合和滑动手势。"
                            InputMode.TRACKPAD ->
                                "单指移动指针 · 轻点即单击 · 双指轻点 = 右键 · 双指滑动滚动 · 长按后拖动"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                SectionCard(Icons.Default.Settings, "功能", "连接时生效。") {
                    SwitchRow("同步剪贴板", "在一台设备上复制，在另一台上粘贴", clipboard) { clipboard = it; settings.clipboardSync = it }
                    SwitchRow("性能悬浮窗", "显示帧率和带宽", stats) { stats = it; settings.showStats = it }
                    SwitchRow("自动重连", "连接中断时自动重试", reconnect) { reconnect = it; settings.autoReconnect = it }
                    // 指针在哪一层画（v0.7.4）：关着是电脑把箭头画进画面（默认，
                    // 延迟最低）；开着改成设备自己画，只动鼠标时电脑一个视频字节
                    // 都不用编，指针刷新也比画面快。
                    SwitchRow(
                        "指针由本机绘制",
                        "省带宽、指针更跟手；外观是本机按电脑传来的真实光标位图绘制",
                        localPointer,
                    ) { localPointer = it; settings.localPointer = it }
                    // 看哪块屏（v0.6.0）：两个人各看一块屏时，一个选主屏、一个选副屏。
                    var screenChoice by remember { mutableIntStateOf(settings.screen) }
                    Spacer(Modifier.height(8.dp))
                    Text("看哪块屏")
                    Text(
                        "默认副屏：配合 Sunshine 使用，Sunshine 占主屏打游戏、Extendo 看副屏。电脑只接了一块屏时会自动建一块虚拟屏顶上。需要看主屏时才切「主屏」。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Spacer(Modifier.height(8.dp))
                    SingleChoiceSegmentedButtonRow(Modifier.fillMaxWidth()) {
                        listOf(
                            "自动" to Protocol.SCREEN_AUTO,
                            "主屏" to Protocol.SCREEN_PRIMARY,
                            "副屏" to Protocol.SCREEN_SECONDARY,
                        ).forEachIndexed { index, (label, value) ->
                            SegmentedButton(
                                selected = screenChoice == value,
                                onClick = { screenChoice = value; settings.screen = value },
                                shape = SegmentedButtonDefaults.itemShape(index = index, count = 3),
                            ) { Text(label) }
                        }
                    }
                }

                var trustedPcs by remember { mutableIntStateOf(TrustStore(context).count()) }
                SectionCard(Icons.Default.Lock, "安全", "连接经过加密。WiFi 上的新电脑需要通过验证码确认。") {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(
                            if (trustedPcs == 1) "1 台已信任的电脑" else "$trustedPcs 台已信任的电脑",
                            Modifier.weight(1f),
                        )
                        FilledTonalButton(
                            onClick = { TrustStore(context).forgetAll(); trustedPcs = 0 },
                            enabled = trustedPcs > 0,
                        ) { Text("全部清除") }
                    }
                    Text(
                        "清除后，每台电脑在下次通过 WiFi 连接时会重新显示验证码。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                SectionCard(Icons.Default.Info, "关于", "Extendo ${appVersion(context)}") {
                    Text("作者：Md Hafijur Rahman", style = MaterialTheme.typography.titleSmall)
                    Spacer(Modifier.height(4.dp))
                    Text(
                        "github.com/hanlin1987/extendo-zh",
                        color = MaterialTheme.colorScheme.primary,
                        modifier = Modifier.clickable {
                            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse("https://github.com/hanlin1987/extendo-zh")))
                        },
                    )
                }
                Spacer(Modifier.height(24.dp))
            }
        }
    }
}

@Composable
private fun SwitchRow(title: String, subtitle: String, checked: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().clip(RoundedCornerShape(12.dp)).clickable { onChange(!checked) }.padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(title)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Switch(checked = checked, onCheckedChange = onChange)
    }
}

private fun appVersion(context: android.content.Context): String =
    runCatching { context.packageManager.getPackageInfo(context.packageName, 0).versionName }.getOrNull() ?: ""
