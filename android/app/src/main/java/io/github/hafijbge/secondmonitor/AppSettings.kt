package io.github.hafijbge.secondmonitor

import android.content.Context
import android.content.SharedPreferences
import org.json.JSONArray
import org.json.JSONObject

enum class Resolution(val label: String, val maxWidth: Int) {
    AUTO("本设备最佳", Int.MAX_VALUE),
    HIGH("高（1920 宽）", 1920),
    MEDIUM("中（1600 宽）", 1600),
    LOW("低（1280 宽）", 1280),
}

enum class Quality(val label: String, val description: String, val fps: Int, val bitrateMbps: Int) {
    AUTO("自动", "使用电脑的设置", 0, 0),
    SMOOTH("流畅", "60 fps，清晰度均衡", 60, 12),
    LOW_LATENCY("低延迟", "60 fps，帧更小，适合较慢的 WiFi", 60, 6),
    SHARP("清晰", "30 fps，最适合文字和图片", 30, 30),
    CUSTOM("自定义", "自选帧率和码率", 60, 12),
}

/**
 * 手指如何控制电脑（v0.6.10）：
 * - [SCROLL]「触控」：滚轮模拟，手指落下先把指针跟到触点，单指滑动翻页、
 *   轻点点击、双击放大、长按菜单；触摸时隐藏箭头，物理鼠标一动自动显示。
 * - [TOUCH]「触控板」：原生触摸注入，手指直接落到电脑屏幕上。
 * - [TRACKPAD]「鼠标」：单指移指针、轻点单击、双指滚动，长按后拖动——像用鼠标。
 */
enum class InputMode(val label: String) {
    SCROLL("触控"),
    TOUCH("触控板"),
    TRACKPAD("鼠标");

    companion object {
        /** 新装机 / 无历史偏好时的默认模式：触控（v0.6.7，单一来源，可单测）。 */
        val DEFAULT: InputMode = SCROLL
    }
}

/** 侧边栏按钮点一下切到的下一个模式：触控 → 触控板 → 鼠标 → 触控（v0.6.6）。 */
val InputMode.next: InputMode
    get() = when (this) {
        InputMode.SCROLL -> InputMode.TOUCH
        InputMode.TOUCH -> InputMode.TRACKPAD
        InputMode.TRACKPAD -> InputMode.SCROLL
    }

/**
 * An address the user has connected to before, so a plain IP or domain does
 * not have to be retyped every time. Newest first in [AppSettings.savedHosts].
 */
data class SavedHost(
    val host: String,
    val port: Int,
    /** Display name: the PC's name when it was discovered, otherwise the text typed. */
    val name: String,
    val usedAt: Long,
    /**
     * The address [host] resolved to the last time it was reached, e.g.
     * `192.168.1.10` for a domain (v0.3.18). Empty for entries saved before
     * this existed, and for hosts that already are a literal address.
     */
    val ip: String = "",
)

/**
 * One address of a saved PC. [kind] is "v4", "v6" or "name": that is the order
 * a connection is attempted in, and the slot a host report overwrites.
 */
data class HostAddress(
    val kind: String,
    val value: String,
    val port: Int,
    /** Last time this exact address carried a session. */
    val lastOk: Long = 0L,
    /** Last time dialling it failed; pushed behind the untried ones. */
    val lastFail: Long = 0L,
)

/**
 * One saved PC (v0.5.7), keyed by the certificate fingerprint.
 *
 * The list used to be keyed by "host:port", so one machine reached over IPv4
 * and later over IPv6 left two rows behind. The fingerprint is the identity -
 * a MAC does not survive a router or a public IPv6 path, and a domain hides
 * the machine behind DNS - so every way in collapses into a single row.
 */
data class SavedMachine(
    val key: String,
    /** Display name: what the user typed, else what the PC calls itself. */
    val name: String,
    /** The PC's own name, as reported by MSG_HOST_ADDRS. */
    val model: String,
    val addresses: List<HostAddress>,
    val usedAt: Long,
) {
    fun title(): String = name.ifBlank { model.ifBlank { addresses.firstOrNull()?.value.orEmpty() } }

    /** "192.168.1.10 · 2001:db8:...::61 · pc.example.com" */
    fun addressLine(): String = addresses
        .sortedWith(compareBy({ KIND_RANK[it.kind] ?: 3 }, { it.value }))
        .joinToString(" · ") { it.value }

    /**
     * Order to dial in: the one that worked last, then IPv4, IPv6 and finally
     * the domain. Addresses that just failed go last, so a dead IP costs one
     * timeout and never jumps the queue again.
     */
    fun order(): List<HostAddress> = addresses.sortedWith(
        compareBy<HostAddress> {
            when {
                it.lastOk > 0 && it.lastOk >= it.lastFail -> 0
                it.lastFail > it.lastOk -> 2
                else -> 1
            }
        }.thenBy { KIND_RANK[it.kind] ?: 3 },
    )

    companion object {
        // txt（v0.6.5 已移除）不再参与排序；读到时会被清掉。
        val KIND_RANK = mapOf("v4" to 0, "v6" to 1, "name" to 2)
    }
}

/** What kind of address [text] is: an IPv6 literal carries a colon. */
fun addressKind(text: String): String {
    val t = text.trim()
    return when {
        t.contains(':') -> "v6"
        t.contains(Regex("[A-Za-z]")) -> "name"
        else -> "v4"
    }
}

/** 临时记录的前缀：还没有证书指纹的行，键由地址拼出来。 */
internal const val TEMP_PREFIX = "text:"

/**
 * 旧版本残留的地址，读出来时清掉（v0.6.5）：
 * - kind=txt：txt:// 功能已移除，入口不再使用。
 * - kind=name 且值是 "txt"：0.6.0 的手输 bug 把 "txt://" 拆了一半存成的
 *   主机名，永远拨不通。单标签的 "txt" 不可能是真域名。
 */
internal fun isRemovedAddress(a: HostAddress): Boolean =
    a.kind == "txt" || (a.kind == "name" && a.value.trim().equals("txt", true))

/** 最多记多少台电脑（和 PC 客户端一样是 20）。 */
internal const val MAX_MACHINES = 20

/**
 * 这个名字是不是只是地址本身。
 *
 * 0.5.0 那会儿直接拿地址当名字存，迁到「一台机一条」时如果不洗掉，标题就永远
 * 是 `192.168.1.5`，主机自报的电脑名反而看不见了。带端口、带方括号的老写法
 * 也算地址。
 */
internal fun nameIsJustAddress(name: String, addresses: List<HostAddress>): Boolean {
    val n = name.trim()
    if (n.isEmpty()) return true
    for (a in addresses) {
        if (n.equals(a.value, true)) return true
        // 只有字面量地址的「地址:端口」才算地址本身；域名带端口是用户自己起的名。
        if (a.kind != "name" && n.equals("${a.value}:${a.port}", true)) return true
        if (a.kind != "name" && n.equals("[${a.value}]:${a.port}", true)) return true
    }
    // 端口被改过的老写法：「192.168.1.5:9000」。域名带端口要留着，
    // 那可能是用户自己起的名。
    val bare = if (n.startsWith("[")) n.substringAfter('[').substringBefore(']') else n.substringBeforeLast(':', n)
    return bare != n && bare.isNotEmpty() && addressKind(bare) != "name"
}

/**
 * 把一条记录已有的地址表和这次要试的计划合起来。
 *
 * 规则和 PC 客户端一致：同一个地址只留一条，成功/失败时间取较新的；
 * 这次实际到达的那条记一次成功。用户在输入框里敲的地址不会冲掉已经学到的
 * IPv6 和域名——那正是「一台机一条」的意义。
 */
internal fun mergeAddressTable(
    existing: List<HostAddress>,
    plan: List<HostAddress>,
    arrived: String,
    now: Long,
    arrivedPort: Int = Protocol.DEFAULT_PORT,
): List<HostAddress> {
    val merged = LinkedHashMap<String, HostAddress>()
    for (a in existing + plan) {
        if (a.value.isBlank()) continue
        if (a.kind == "txt") continue // txt:// 已移除（v0.6.5），残留入口不再参与记账
        // 实际到达的那个地址把端口也换成真实拨通的：域名入口的 5556 这类
        // 非常规端口不能被顶层端口冲掉。
        val hit = a.copy(
            port = if (a.value.equals(arrived, true)) arrivedPort else a.port,
            lastOk = if (a.value.equals(arrived, true)) now else a.lastOk,
        )
        val prev = merged[hit.value.lowercase()]
        merged[hit.value.lowercase()] = if (prev == null) {
            hit
        } else {
            prev.copy(lastOk = maxOf(prev.lastOk, hit.lastOk), lastFail = maxOf(prev.lastFail, hit.lastFail))
        }
    }
    if (arrived.isNotBlank()) {
        merged.getOrPut(arrived.lowercase()) {
            HostAddress(addressKind(arrived), arrived, arrivedPort, lastOk = now)
        }
    }
    return merged.values.toList()
}

/**
 * 点「连接」的那一刻：这台机已经有记录就把它挪到最前，没有就建一条临时记录。
 *
 * PC 客户端也是这么干的——连不上的地址也留一行，用户返回主页能看见自己刚点过
 * 什么，而不是「点了没反应，列表里什么都没有」。名字留空，等连上之后由主机
 * 自报的电脑名补上；[model] 是局域网里发现时带过来的电脑名，老版本主机不上报
 * 地址表时，它就是唯一能显示的名字。
 *
 * USB（127.0.0.1）不记：那是根线，不是个地方。
 */
internal fun upsertAttempt(
    list: List<SavedMachine>,
    host: String,
    port: Int,
    now: Long,
    model: String = "",
): List<SavedMachine> {
    val value = host.trim()
    if (value.isEmpty() || value == "127.0.0.1" || value == "::1" || value.equals("localhost", true)) return list
    val reported = model.trim()
    val owner = list.firstOrNull { m -> m.addresses.any { it.value.equals(value, true) && it.port == port } }
        ?: list.firstOrNull { m -> m.addresses.any { it.value.equals(value, true) } }
    if (owner != null) {
        val named = if (owner.model.isBlank() && reported.isNotBlank()) owner.copy(model = reported) else owner
        return (listOf(named.copy(usedAt = now)) + list.filterNot { it.key == owner.key }).take(MAX_MACHINES)
    }
    val fresh = SavedMachine(
        key = TEMP_PREFIX + value.lowercase() + ":" + port,
        name = "",
        model = reported,
        addresses = listOf(HostAddress(addressKind(value), value, port)),
        usedAt = now,
    )
    return (listOf(fresh) + list).take(MAX_MACHINES)
}

/** User settings, stored in SharedPreferences. */
class AppSettings(context: Context) {
    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences("settings", Context.MODE_PRIVATE)

    var resolution: Resolution
        get() = enumPref("resolution", Resolution.AUTO)
        set(v) = prefs.edit().putString("resolution", v.name).apply()

    /** Divides the resolution: 1.5 makes text 1.5x bigger. */
    var scale: Float
        get() = prefs.getFloat("scale", 1f)
        set(v) = prefs.edit().putFloat("scale", v).apply()

    var quality: Quality
        get() = enumPref("quality", Quality.AUTO)
        set(v) = prefs.edit().putString("quality", v.name).apply()

    var customFps: Int
        get() = prefs.getInt("custom_fps", 60)
        set(v) = prefs.edit().putInt("custom_fps", v).apply()

    var customBitrateMbps: Int
        get() = prefs.getInt("custom_bitrate", 12)
        set(v) = prefs.edit().putInt("custom_bitrate", v).apply()

    /** 默认「触控」模式（v0.6.6）：新装机即得像客户端一样滑动翻页。 */
    var inputMode: InputMode
        get() = enumPref("input_mode", InputMode.DEFAULT)
        set(v) = prefs.edit().putString("input_mode", v.name).apply()

    /**
     * 剪贴板同步，默认关闭（v0.3.38）。
     *
     * 以前默认开着：一连上，主机剪贴板（可能正好是密码管理器复制的口令、
     * 短信验证码、一段私聊）就会被推到这台设备上，反过来也是。同步应该是
     * 用户明确要了才开的东西。
     *
     * 老安装在 prefs 里并没有这个键（旧的 getBoolean 默认值不落盘），所以
     * 这里改默认值会直接对老用户生效；手动开过的会被保留。
     */
    var clipboardSync: Boolean
        get() = prefs.getBoolean("clipboard", false)
        set(v) = prefs.edit().putBoolean("clipboard", v).apply()

    var showStats: Boolean
        get() = prefs.getBoolean("stats", false)
        set(v) = prefs.edit().putBoolean("stats", v).apply()

    /**
     * 指针由这台设备自己画（v0.7.4），默认关闭。
     *
     * 关闭时主机把箭头烘焙进视频帧：延迟最低（Sunshine 也是这么做的），代价是
     * 指针刷新率等于视频帧率，而且鼠标一动主机就要重编一整幅画面。
     *
     * 打开后握手改走 FLAG_CURSOR_CHANNEL：主机不再烘焙，真实光标位图与位置
     * 走 MSG_CURSOR 单独送来。桌面静止时一个视频字节都不用发，指针也能跑到
     * 比视频更高的刷新率；代价是主机侧采样 + 本机重绘的两三帧延迟。
     */
    var localPointer: Boolean
        get() = prefs.getBoolean("local_pointer", false)
        set(v) = prefs.edit().putBoolean("local_pointer", v).apply()

    var autoReconnect: Boolean
        get() = prefs.getBoolean("auto_reconnect", true)
        set(v) = prefs.edit().putBoolean("auto_reconnect", v).apply()

    /**
     * 看哪一块屏（v0.6.0）：主屏 / 副屏 / 自动。
     *
     * 一台电脑接两块屏时，笔记本选主屏、客户端选副屏，两边各看一块。
     * 选了副屏但电脑只接了一块屏时，PC 会明确拒绝而不是悄悄给主屏——
     * 两个人各看一块屏的时候，分错屏比连不上更难发现。
     */
    var screen: Int
        get() = prefs.getInt("screen", Protocol.SCREEN_AUTO)
        set(v) = prefs.edit().putInt("screen", v).apply()

    var lastHost: String?
        get() = prefs.getString("last_host", null)
        set(v) = prefs.edit().putString("last_host", v).apply()

    var lastHostName: String?
        get() = prefs.getString("last_host_name", null)
        set(v) = prefs.edit().putString("last_host_name", v).apply()

    var lastPort: Int
        get() = prefs.getInt("last_port", Protocol.DEFAULT_PORT)
        set(v) = prefs.edit().putInt("last_port", v).apply()

    /**
     * Addresses connected to before, newest first.
     *
     * Kept as JSON in the same preferences file as everything else: the list
     * is capped at [MAX_SAVED_HOSTS], so it never grows into something that
     * would need a database. A malformed entry is skipped rather than
     * throwing - a corrupt list must not lock the user out of connecting.
     */
    val savedHosts: List<SavedHost>
        get() {
            val raw = prefs.getString(KEY_SAVED_HOSTS, null) ?: return emptyList()
            return runCatching {
                val arr = JSONArray(raw)
                (0 until arr.length()).mapNotNull { i ->
                    val o = arr.optJSONObject(i) ?: return@mapNotNull null
                    val host = o.optString("host", "").trim()
                    if (host.isEmpty()) return@mapNotNull null
                    SavedHost(
                        host = host,
                        port = o.optInt("port", Protocol.DEFAULT_PORT),
                        name = o.optString("name", "").ifBlank { host },
                        usedAt = o.optLong("usedAt", 0L),
                        ip = o.optString("ip", "").trim(),
                    )
                }
            }.getOrDefault(emptyList())
        }

    /**
     * Moves [host] to the front of the saved list, dropping the oldest beyond
     * [MAX_SAVED_HOSTS].
     *
     * Loopback is deliberately skipped: USB is a cable, not a place, and a
     * "127.0.0.1" entry would just be noise.
     */
    fun rememberHost(host: String, port: Int, name: String) {
        val h = host.trim()
        if (h.isEmpty() || h == "127.0.0.1" || h == "localhost" || h == "::1") return
        // Keep what a previous session learned about this name: typing it
        // again must not blank the resolved address that is shown under it.
        val known = savedHosts.firstOrNull { it.host.equals(h, ignoreCase = true) && it.port == port }
        val rest = savedHosts.filterNot { it.host.equals(h, ignoreCase = true) && it.port == port }
        val entry = SavedHost(
            h,
            port,
            name.trim().ifEmpty { h },
            System.currentTimeMillis(),
            known?.ip.orEmpty(),
        )
        writeSavedHosts((listOf(entry) + rest).take(MAX_SAVED_HOSTS))
    }

    /**
     * Stores the address [host] actually resolved to during the last session
     * (v0.3.18). Purely informational: connecting still uses the name typed,
     * so a DNS change needs no maintenance here - the next session overwrites
     * it. The entry keeps its position, because opening a session has already
     * moved it to the front.
     */
    fun noteResolved(host: String, port: Int, ip: String) {
        // Link-local IPv6 comes back as "fe80::1%wlan0"; the zone is local to
        // this device and would only confuse the list.
        val addr = ip.trim().substringBefore('%')
        if (addr.isEmpty()) return
        val list = savedHosts
        val at = list.indexOfFirst { it.host.equals(host.trim(), ignoreCase = true) && it.port == port }
        if (at < 0 || list[at].ip.equals(addr, ignoreCase = true)) return
        writeSavedHosts(list.toMutableList().also { it[at] = it[at].copy(ip = addr) })
    }

    /** Removes one address; everything else about it is left untouched. */
    fun forgetHost(host: String, port: Int) {
        writeSavedHosts(savedHosts.filterNot { it.host.equals(host, ignoreCase = true) && it.port == port })
    }

    private fun writeSavedHosts(list: List<SavedHost>) {
        val arr = JSONArray()
        list.forEach {
            arr.put(
                JSONObject()
                    .put("host", it.host)
                    .put("port", it.port)
                    .put("name", it.name)
                    .put("usedAt", it.usedAt)
                    .put("ip", it.ip),
            )
        }
        prefs.edit().putString(KEY_SAVED_HOSTS, arr.toString()).apply()
    }

    /**
     * PCs saved since 0.5.7: one row per machine, newest first.
     *
     * The older list was keyed by "host:port" and is migrated on first read.
     * Migrated rows are provisional (TEMP_PREFIX + address); they collapse into
     * one row the first time that machine is actually reached, because only
     * then is its certificate fingerprint known.
     */
    val machines: List<SavedMachine>
        get() {
            prefs.getString(KEY_SAVED_MACHINES, null)?.let { raw ->
                return runCatching {
                    val arr = JSONArray(raw)
                    (0 until arr.length()).mapNotNull { i -> parseMachine(arr.optJSONObject(i)) }
                }.getOrDefault(emptyList())
            }
            val legacy = savedHosts
            if (legacy.isEmpty()) return emptyList()
            // 老记录的名字可能就是地址（那时候拿地址当名字显示）。洗掉它，
            // 标题才会让位给主机自报的电脑名——和 PC 客户端迁移后一样。
            val migrated = legacy.map { h ->
                val addrs = listOf(HostAddress(addressKind(h.host), h.host, h.port, lastOk = h.usedAt))
                SavedMachine(
                    key = TEMP_PREFIX + h.host.lowercase() + ":" + h.port,
                    name = h.name.takeUnless { nameIsJustAddress(it, addrs) }.orEmpty(),
                    model = "",
                    addresses = addrs,
                    usedAt = h.usedAt,
                )
            }
            writeMachines(migrated)
            return migrated
        }

    /**
     * Records a session that came up.
     *
     * [planKey] is the row the user tapped (provisional when the address was
     * typed or discovered). Once [fingerprint] is known that row merges into
     * the machine's own row and disappears - that is what keeps one machine at
     * one row however many ways it was reached.
     */
    fun recordSession(
        planKey: String,
        fingerprint: String,
        model: String,
        plan: List<HostAddress>,
        resolved: String,
        resolvedPort: Int = Protocol.DEFAULT_PORT,
    ) {
        val addr = resolved.trim().substringBefore('%')
        val key = fingerprint.ifBlank { planKey }
        if (key.isBlank() || addr.isEmpty()) return
        val now = System.currentTimeMillis()
        val list = machines
        val source = list.firstOrNull { it.key == planKey }
        // 这台机子已经有一条指纹记录的话，它原来的 IPv6 / 域名必须留下来：
        // 手输地址连回来的场景里 source 是空，只按 plan 写会把它们冲掉。
        val target = list.firstOrNull { it.key == key }
        val merged = mergeAddressTable(
            existing = target?.addresses.orEmpty() + source?.addresses.orEmpty(),
            plan = plan,
            arrived = addr,
            now = now,
            arrivedPort = resolvedPort,
        )

        // 手输的 IP 不该盖掉电脑自报的名字：只有当这条记录的名字不是地址本身
        // 时才留着它（发现出来的电脑名、或者用户自己改的名字）。
        val typed = (source ?: target)?.name.orEmpty()
        val name = typed.takeUnless { nameIsJustAddress(it, merged) }.orEmpty()
        val entry = SavedMachine(
            key = key,
            name = name,
            model = model.trim().ifBlank { (source ?: target)?.model.orEmpty() },
            addresses = merged,
            usedAt = now,
        )
        val absorbed = list.filter {
            it.key != key && it.key.startsWith(TEMP_PREFIX) &&
                it.addresses.any { a -> merged.any { m -> m.value.equals(a.value, true) } }
        }
        val rest = list.filterNot { it.key == key || absorbed.any { a -> a.key == it.key } }
        // 并进来的临时记录如果带着用户改过的名字，别把它丢了。
        val inherited = absorbed.firstNotNullOfOrNull { it.name.takeIf { n -> n.isNotBlank() } }
        val final = if (entry.name.isBlank() && inherited != null) entry.copy(name = inherited) else entry
        writeMachines((listOf(final) + rest).take(MAX_MACHINES))
    }

    /**
     * 点「连接」那一刻先记一笔：这台机有记录就挪到最前，没有就建一条临时的。
     * 和 PC 客户端 `note_attempt` 同一套行为。
     */
    fun noteAttempt(host: String, port: Int, model: String = "") {
        val list = machines
        val next = upsertAttempt(list, host, port, System.currentTimeMillis(), model)
        if (next !== list) writeMachines(next)
    }

    /** 改这台电脑的名字。空串 = 恢复默认（显示主机自报的电脑名）。 */
    fun renameMachine(key: String, name: String) {
        val list = machines
        val at = list.indexOfFirst { it.key == key }
        if (at < 0) return
        val updated = list[at].copy(name = name.trim())
        writeMachines(list.toMutableList().also { it[at] = updated })
    }

    /**
     * Applies the PC's own address table: a family it reports *replaces* the
     * address stored for that family, which is how a stale IPv4 (new DHCP
     * lease, moved to another network) leaves the list instead of being retried
     * forever. Domain entries are user-chosen ways in and are never replaced.
     */
    fun applyHostReport(fingerprint: String, model: String, reported: List<Pair<Int, String>>) {
        if (fingerprint.isBlank() || reported.isEmpty()) return
        val list = machines
        val at = list.indexOfFirst { it.key == fingerprint }
        if (at < 0) return
        val old = list[at]
        val kept = old.addresses.filter { it.kind == "name" }.toMutableList()
        for ((family, value) in reported) {
            val text = value.trim().substringBefore('%')
            if (text.isEmpty()) continue
            val kind = if (family == Protocol.ADDR_V6) "v6" else "v4"
            val previous = old.addresses.firstOrNull { it.kind == kind }
            // 地址没变就保留原来的成功/失败记录，变了才当成新地址重新试。
            kept.add(
                if (previous != null && previous.value.equals(text, true)) previous
                else HostAddress(kind, text, previous?.port ?: Protocol.DEFAULT_PORT),
            )
        }
        val deduped = LinkedHashMap<String, HostAddress>()
        for (a in kept) if (!deduped.containsKey(a.value.lowercase())) deduped[a.value.lowercase()] = a
        val updated = old.copy(
            model = model.trim().ifBlank { old.model },
            addresses = deduped.values.toList(),
        )
        writeMachines(list.toMutableList().also { it[at] = updated })
    }

    /** Marks addresses that just failed, so they are tried after the rest. */
    fun noteFailures(key: String, failed: List<String>) {
        if (key.isBlank() || failed.isEmpty()) return
        val list = machines
        val at = list.indexOfFirst { it.key == key }
        if (at < 0) return
        val now = System.currentTimeMillis()
        val names = failed.map { it.lowercase() }.toSet()
        val addrs = list[at].addresses.map {
            if (it.value.lowercase() in names) it.copy(lastFail = now) else it
        }
        writeMachines(list.toMutableList().also { it[at] = list[at].copy(addresses = addrs) })
    }

    /** Provisional row key for an address that has no fingerprint yet. */
    fun provisionalKey(host: String, port: Int): String =
        TEMP_PREFIX + host.trim().lowercase() + ":" + port

    fun forgetMachine(key: String) {
        writeMachines(machines.filterNot { it.key == key })
    }

    private fun parseMachine(o: JSONObject?): SavedMachine? {
        if (o == null) return null
        val key = o.optString("key", "").trim()
        if (key.isEmpty()) return null
        val arr = o.optJSONArray("addresses") ?: JSONArray()
        val addrs = (0 until arr.length()).mapNotNull { i ->
            val a = arr.optJSONObject(i) ?: return@mapNotNull null
            val value = a.optString("value", "").trim()
            if (value.isEmpty()) return@mapNotNull null
            HostAddress(
                kind = a.optString("kind", addressKind(value)),
                value = value,
                port = a.optInt("port", Protocol.DEFAULT_PORT),
                lastOk = a.optLong("lastOk", 0L),
                lastFail = a.optLong("lastFail", 0L),
            )
        }
        if (addrs.isEmpty() && o.optString("model", "").isBlank()) return null
        val clean = addrs.filterNot { isRemovedAddress(it) }
        if (clean.isEmpty() && o.optString("model", "").isBlank()) return null
        return SavedMachine(
            key = key,
            name = o.optString("name", ""),
            model = o.optString("model", ""),
            addresses = clean,
            usedAt = o.optLong("usedAt", 0L),
        )
    }

    private fun writeMachines(list: List<SavedMachine>) {
        val arr = JSONArray()
        list.forEach { m ->
            val addrs = JSONArray()
            m.addresses.forEach { a ->
                addrs.put(
                    JSONObject()
                        .put("kind", a.kind)
                        .put("value", a.value)
                        .put("port", a.port)
                        .put("lastOk", a.lastOk)
                        .put("lastFail", a.lastFail),
                )
            }
            arr.put(
                JSONObject()
                    .put("key", m.key)
                    .put("name", m.name)
                    .put("model", m.model)
                    .put("addresses", addrs)
                    .put("usedAt", m.usedAt),
            )
        }
        prefs.edit().putString(KEY_SAVED_MACHINES, arr.toString()).apply()
    }

    val fps: Int get() = if (quality == Quality.CUSTOM) customFps else quality.fps
    val bitrateMbps: Int get() = if (quality == Quality.CUSTOM) customBitrateMbps else quality.bitrateMbps

    /**
     * Size to ask the PC for: the decoder's best size, capped by the chosen
     * resolution, then divided by the scale. Keeps the screen's shape.
     */
    fun requestSize(decoderWidth: Int, decoderHeight: Int): Pair<Int, Int> {
        var w = decoderWidth.toFloat()
        var h = decoderHeight.toFloat()
        val cap = resolution.maxWidth
        if (w > cap) {
            h = h * cap / w
            w = cap.toFloat()
        }
        val s = scale.coerceIn(1f, 3f)
        w /= s
        h /= s
        return (w.toInt() and 1.inv()).coerceAtLeast(320) to (h.toInt() and 1.inv()).coerceAtLeast(240)
    }

    private inline fun <reified T : Enum<T>> enumPref(key: String, default: T): T =
        prefs.getString(key, null)?.let { name -> enumValues<T>().firstOrNull { it.name == name } } ?: default

    private companion object {
        const val KEY_SAVED_HOSTS = "saved_hosts"
        const val KEY_SAVED_MACHINES = "saved_machines"
        /** Enough for a home PC, a laptop, a phone hotspot and a few public addresses. */
        const val MAX_SAVED_HOSTS = 8
    }
}
