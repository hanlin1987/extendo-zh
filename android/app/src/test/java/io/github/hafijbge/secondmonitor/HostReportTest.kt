package io.github.hafijbge.secondmonitor

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** MSG_HOST_ADDRS 的字节布局：和主机 write_host_addrs() 一字不差。 */
class HostReportTest {

    /** Byte-for-byte what the Rust side writes. */
    private fun payload(name: String, addrs: List<Pair<Int, String>>): ByteArray {
        val out = ArrayList<Byte>()
        val nameBytes = name.toByteArray(Charsets.UTF_8)
        out.add(nameBytes.size.toByte())
        nameBytes.forEach { out.add(it) }
        out.add(addrs.size.toByte())
        for ((family, value) in addrs) {
            val bytes = value.toByteArray(Charsets.UTF_8)
            out.add(family.toByte())
            out.add(bytes.size.toByte())
            bytes.forEach { out.add(it) }
        }
        return out.toByteArray()
    }

    @Test
    fun bothFamiliesComeBackWithTheirName() {
        val report = HostReport.parse(
            payload(
                "GAME",
                listOf(Protocol.ADDR_V4 to "192.0.2.61", Protocol.ADDR_V6 to "2001:db8:1:2::61"),
            ),
        )
        assertEquals("GAME", report?.name)
        assertEquals(
            listOf(Protocol.ADDR_V4 to "192.0.2.61", Protocol.ADDR_V6 to "2001:db8:1:2::61"),
            report?.addresses,
        )
    }

    @Test
    fun aNameWithNoAddressesIsStillAReport() {
        val report = HostReport.parse(payload("GAME", emptyList()))
        assertEquals("GAME", report?.name)
        assertEquals(0, report?.addresses?.size)
    }

    @Test
    fun aTruncatedEntryIsDroppedButTheRestSurvives() {
        val full = payload("GAME", listOf(Protocol.ADDR_V4 to "192.0.2.61", Protocol.ADDR_V6 to "2001:db8::61"))
        val cut = full.copyOf(full.size - 3)
        val report = HostReport.parse(cut)
        assertEquals("GAME", report?.name)
        assertEquals(listOf(Protocol.ADDR_V4 to "192.0.2.61"), report?.addresses)
    }

    @Test
    fun anEmptyPayloadIsNotAReport() {
        assertNull(HostReport.parse(ByteArray(0)))
    }

    @Test
    fun aNameLengthPastTheEndIsRejected() {
        assertNull(HostReport.parse(byteArrayOf(9, 'A'.code.toByte())))
    }
}
