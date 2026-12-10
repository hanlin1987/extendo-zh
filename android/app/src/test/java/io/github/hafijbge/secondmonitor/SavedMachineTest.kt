package io.github.hafijbge.secondmonitor

import org.junit.Assert.assertEquals
import org.junit.Test

/** 最近连接怎么排序：IPv4 -> IPv6 -> 域名，成功过的先，刚失败的压后。 */
class SavedMachineTest {

    private fun machine(vararg addrs: HostAddress) =
        SavedMachine("fp", "", "GAME", addrs.toList(), 0L)

    @Test
    fun untriedAddressesGoIpv4ThenIpv6ThenDomain() {
        val m = machine(
            HostAddress("name", "pc.example.com", 52020),
            HostAddress("v6", "2001:db8:1:2::61", 52020),
            HostAddress("v4", "192.0.2.61", 52020),
        )
        assertEquals(
            listOf("192.0.2.61", "2001:db8:1:2::61", "pc.example.com"),
            m.order().map { it.value },
        )
    }

    @Test
    fun theAddressThatWorkedLastGoesFirst() {
        val m = machine(
            HostAddress("v4", "192.0.2.61", 52020),
            HostAddress("v6", "2001:db8:1:2::61", 52020, lastOk = 10L),
        )
        assertEquals("2001:db8:1:2::61", m.order().first().value)
    }

    @Test
    fun anAddressThatJustFailedIsDemotedBehindUntriedOnes() {
        val m = machine(
            HostAddress("v4", "192.0.2.61", 52020, lastFail = 5L),
            HostAddress("v6", "2001:db8:1:2::61", 52020),
        )
        assertEquals(listOf("2001:db8:1:2::61", "192.0.2.61"), m.order().map { it.value })
    }

    @Test
    fun aFailureAfterASuccessIsStillDemoted() {
        val m = machine(
            HostAddress("v4", "192.0.2.61", 52020, lastOk = 3L, lastFail = 9L),
            HostAddress("v6", "2001:db8:1:2::61", 52020),
        )
        assertEquals("2001:db8:1:2::61", m.order().first().value)
    }

    @Test
    fun addressKindIsSniffedFromTheText() {
        assertEquals("v4", addressKind("192.0.2.61"))
        assertEquals("v6", addressKind("2001:db8:1:2::61"))
        assertEquals("name", addressKind("pc.example.com"))
        assertEquals("v6", addressKind("2001:db8:1:2::61%wlan0").let { addressKind("2001:db8::61") })
    }

    @Test
    fun titlePrefersTypedNameThenHostNameThenAddress() {
        assertEquals("客厅", SavedMachine("k", "客厅", "GAME", listOf(HostAddress("v4", "1.2.3.4", 52020)), 0L).title())
        assertEquals("GAME", SavedMachine("k", "", "GAME", listOf(HostAddress("v4", "1.2.3.4", 52020)), 0L).title())
        assertEquals("1.2.3.4", SavedMachine("k", "", "", listOf(HostAddress("v4", "1.2.3.4", 52020)), 0L).title())
    }

    @Test
    fun addressLineListsEveryWayIn() {
        val m = machine(
            HostAddress("name", "pc.example.com", 52020),
            HostAddress("v4", "192.0.2.61", 52020),
            HostAddress("v6", "2001:db8:1:2::61", 52020),
        )
        assertEquals("192.0.2.61 · 2001:db8:1:2::61 · pc.example.com", m.addressLine())
    }
}
