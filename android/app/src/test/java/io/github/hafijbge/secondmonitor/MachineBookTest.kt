package io.github.hafijbge.secondmonitor

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 「最近连接」的保存逻辑，和 PC 观看端对齐的三件事：
 * 名字不能是地址、点一下就记一笔、合并时不能把学到的地址冲掉。
 */
class MachineBookTest {

    private val port = 52020

    private fun addr(kind: String, value: String, ok: Long = 0L, fail: Long = 0L) =
        HostAddress(kind, value, port, lastOk = ok, lastFail = fail)

    private fun machine(key: String, vararg addrs: HostAddress, name: String = "", model: String = "GAME") =
        SavedMachine(key, name, model, addrs.toList(), 0L)

    // —— 名字 ——

    @Test
    fun removedTxtEntriesAreDropped() {
        // v0.6.5 移除了 txt:// 功能：旧记录里的 kind=txt 入口清掉。
        assertTrue(isRemovedAddress(HostAddress("txt", "txt://ok.smile666.top", port)))
        // 0.6.0 的手输 bug 把 "txt" 存成了一条 name 地址，也永远拨不通。
        assertTrue(isRemovedAddress(HostAddress("name", "txt", port)))
        assertTrue(isRemovedAddress(HostAddress("name", " TXT ", port)))
        // 真域名和其它类型不受影响。
        assertFalse(isRemovedAddress(HostAddress("name", "pc.example.com", port)))
        assertFalse(isRemovedAddress(HostAddress("v4", "192.168.1.5", port)))
    }

    @Test
    fun anAddressIsNotAName() {
        val addrs = listOf(addr("v4", "192.168.1.5"))
        assertTrue(nameIsJustAddress("192.168.1.5", addrs))
        assertTrue(nameIsJustAddress("192.168.1.5:52020", addrs))
        assertTrue(nameIsJustAddress("192.168.1.5:9000", addrs))
        assertTrue(nameIsJustAddress("", addrs))
    }

    @Test
    fun aRealNameSurvivesTheMigration() {
        val addrs = listOf(addr("v4", "192.168.1.5"))
        assertFalse(nameIsJustAddress("客厅台式机", addrs))
        assertFalse(nameIsJustAddress("GAME", addrs))
        // 域名带端口是用户自己起的名字，不能当地址洗掉。
        assertFalse(nameIsJustAddress("pc.example.com:52020", listOf(addr("name", "pc.example.com"))))
    }

    // —— 点一下就记一笔 ——

    @Test
    fun tappingAnUnknownAddressCreatesOneRow() {
        val out = upsertAttempt(emptyList(), "192.168.1.5", port, now = 100L)
        assertEquals(1, out.size)
        assertEquals("192.168.1.5", out[0].addresses[0].value)
        assertEquals(100L, out[0].usedAt)
        assertEquals("", out[0].name)
    }

    @Test
    fun tappingAKnownAddressDoesNotAddARow() {
        val list = listOf(
            machine("fp1", addr("v4", "192.168.1.5"), addr("v6", "2001:db8::1")),
            machine("fp2", addr("v4", "10.0.0.9")),
        )
        val out = upsertAttempt(list, "2001:db8::1", port, now = 100L)
        assertEquals(2, out.size)
        // 命中的那条挪到最前，地址表一个不少。
        assertEquals("fp1", out[0].key)
        assertEquals(2, out[0].addresses.size)
        assertEquals(100L, out[0].usedAt)
        assertEquals("fp2", out[1].key)
    }

    // —— 合并 ——

    @Test
    fun aTypedAddressDoesNotWipeTheKnownOnes() {
        val known = listOf(
            addr("v4", "192.168.1.5"),
            addr("v6", "2001:db8::61"),
            addr("name", "pc.example.com"),
        )
        val merged = mergeAddressTable(
            existing = known,
            plan = listOf(addr("v4", "192.0.2.61")),
            arrived = "192.0.2.61",
            now = 500L,
        )
        val values = merged.map { it.value }
        assertTrue(values.contains("2001:db8::61"))
        assertTrue(values.contains("pc.example.com"))
        assertTrue(values.contains("192.0.2.61"))
        assertEquals(500L, merged.first { it.value == "192.0.2.61" }.lastOk)
    }

    @Test
    fun theSameAddressIsStoredOnceWithTheNewerTimestamp() {
        val merged = mergeAddressTable(
            existing = listOf(addr("v4", "192.168.1.5", ok = 10L, fail = 20L)),
            plan = listOf(addr("v4", "192.168.1.5", ok = 30L)),
            arrived = "192.168.1.5",
            now = 30L,
        )
        assertEquals(1, merged.size)
        assertEquals(30L, merged[0].lastOk)
    }

    @Test
    fun anAddressWithAFailureRecordKeepsItWhenNothingSucceeds() {
        val merged = mergeAddressTable(
            existing = listOf(addr("v4", "192.168.1.5", fail = 20L)),
            plan = listOf(addr("v6", "2001:db8::1")),
            arrived = "2001:db8::1",
            now = 40L,
        )
        // 失败的记录要留着：下次它排到没试过的后面，而不是重新排队头。
        assertEquals(20L, merged.first { it.value == "192.168.1.5" }.lastFail)
        assertEquals(40L, merged.first { it.value == "2001:db8::1" }.lastOk)
    }

    // —— 主机名 ——

    @Test
    fun usbLoopbackIsNotRemembered() {
        assertTrue(upsertAttempt(emptyList(), "127.0.0.1", port, 1L).isEmpty())
        assertTrue(upsertAttempt(emptyList(), "::1", port, 1L).isEmpty())
    }

    @Test
    fun theDiscoveredNameFillsOnlyAnEmptyHostName() {
        val out = upsertAttempt(emptyList(), "192.168.1.5", port, 1L, model = "DESKTOP-ABC")
        assertEquals("DESKTOP-ABC", out[0].model)
        // 已经知道电脑名了，后面再发现别的字（用户改的名字之类）不许覆盖。
        val kept = upsertAttempt(out, "192.168.1.5", port, 2L, model = "客厅")
        assertEquals("DESKTOP-ABC", kept[0].model)
    }

    // —— 改名 ——
    @Test
    fun renamingChangesTheTitleAndBlankFallsBackToTheHostName() {
        val m = machine("fp1", addr("v4", "192.168.1.5"))
        assertEquals("GAME", m.title())
        assertEquals("客厅", m.copy(name = "客厅").title())
        assertEquals("GAME", m.copy(name = "   ").title())
    }

    // —— 排序（v0.6.5：v4 → v6 → 域名）——
    @Test
    fun kindsSortV4V6Name() {
        assertEquals("name", addressKind("ok.smile666.top"))
        val m = machine(
            "fp1",
            addr("name", "pc.example.com"),
            addr("v6", "2001:db8::1"),
            addr("v4", "192.168.1.5"),
        )
        assertEquals(
            listOf("192.168.1.5", "2001:db8::1", "pc.example.com"),
            m.order().map { it.value },
        )
    }

    @Test
    fun arrivedAddressKeepsItsRealPort() {
        // 域名解析出的 11.12.23.56 用 5556 拨通的，记账不能写成默认端口。
        val merged = mergeAddressTable(
            existing = listOf(addr("v4", "192.168.1.5")),
            plan = listOf(addr("name", "pc.example.com")),
            arrived = "11.12.23.56",
            now = 123L,
            arrivedPort = 5556,
        )
        val arrived = merged.first { it.value == "11.12.23.56" }
        assertEquals(5556, arrived.port)
        assertEquals(123L, arrived.lastOk)
        // LAN 的地址原样留着（端口没动、成功时间没动）
        val lan = merged.first { it.value == "192.168.1.5" }
        assertEquals(52020, lan.port)
        assertEquals(0L, lan.lastOk)
        // 旧记录里的 txt 入口不再参与记账
        val withTxt = mergeAddressTable(
            existing = listOf(addr("txt", "txt://ok.smile666.top")),
            plan = emptyList(),
            arrived = "11.12.23.56",
            now = 123L,
        )
        assertTrue(withTxt.none { it.kind == "txt" })
    }
}
