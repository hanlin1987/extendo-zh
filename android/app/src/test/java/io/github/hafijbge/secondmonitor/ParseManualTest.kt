package io.github.hafijbge.secondmonitor

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 手输地址的解析。规则和 PC 客户端 `split_address` 一致。
 * txt:// 已随 v0.6.5 移除，不再有专门分支。
 */
class ParseManualTest {

    private val def = Protocol.DEFAULT_PORT

    // —— 原有写法不受影响 ——

    @Test
    fun plainHostPortStillSplits() {
        assertEquals(Triple("192.168.1.20", 52020, "192.168.1.20:52020"),
            parseManual("192.168.1.20:52020"))
    }

    @Test
    fun bareIpv6StaysWhole() {
        assertEquals(Triple("2001:db8::61", def, "2001:db8::61"),
            parseManual("2001:db8::61"))
    }

    @Test
    fun bracketedIpv6WithPort() {
        assertEquals(Triple("2001:db8::61", 52020, "[2001:db8::61]:52020"),
            parseManual("[2001:db8::61]:52020"))
    }

    @Test
    fun invalidPortIsRejected() {
        assertNull(parseManual("192.168.1.20:70000"))
    }

    @Test
    fun plainDomainKeepsDefaultPort() {
        assertEquals(Triple("pc.example.com", def, "pc.example.com"),
            parseManual("pc.example.com"))
    }
}
