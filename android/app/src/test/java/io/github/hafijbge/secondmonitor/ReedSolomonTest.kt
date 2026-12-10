package io.github.hafijbge.secondmonitor

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Mirrors `reed_solomon.rs` tests: the host encodes, the viewer decodes. */
class ReedSolomonTest {
    /** One parity shard, computed with the same matrix the decoder uses. */
    private fun encodeParity(coder: ReedSolomon.Coder, p: Int, data: List<ByteArray>, len: Int): ByteArray {
        val out = ByteArray(len)
        for (i in data.indices) {
            ReedSolomon.xorMulForTest(out, data[i], ReedSolomon.parityCell(coder, p, i))
        }
        return out
    }

    private fun roundtrip(data: Int, parity: Int, shardLen: Int) {
        val coder = ReedSolomon.coder(data, parity)
        val shards = Array(data) { i ->
            ByteArray(shardLen) { k -> ((i * 7 + k * 13) % 251).toByte() }
        }.toMutableList()
        for (p in 0 until parity) shards.add(encodeParity(coder, p, shards.take(data), shardLen))
        val all = shards.map { it.clone() }.toTypedArray()
        val total = data + parity

        // Lossless
        val none: Array<ByteArray?> = all.map { it.clone() as ByteArray? }.toTypedArray()
        assertTrue(coder.decode(none))
        for (i in 0 until data) assertEquals(all[i].toList(), none[i]!!.toList())

        // Any `parity` losses anywhere are repaired.
        val holeSets = if (parity >= 2) {
            (0 until total).map { a -> listOf(a, (a + data / 2 + 1) % total) }
        } else {
            (0 until total).map { a -> listOf(a) }
        }
        for (holes in holeSets) {
            val damaged: Array<ByteArray?> = all.map { it.clone() as ByteArray? }.toTypedArray()
            for (h in holes) damaged[h] = null
            assertTrue("decode $data/$parity holes $holes", coder.decode(damaged))
            for (i in 0 until data) assertEquals(all[i].toList(), damaged[i]!!.toList())
        }

        // One loss too many is unrecoverable.
        if (total > parity + 1) {
            val broken: Array<ByteArray?> = all.map { it.clone() as ByteArray? }.toTypedArray()
            for (i in 0 until parity + 1) broken[i] = null
            assertFalse(coder.decode(broken))
        }
    }

    @Test
    fun gfArithmetic() {
        // The generator has order 255: 2^255 wraps back to 1.
        var x = 1
        var steps = 0
        do {
            x = ReedSolomon.mulForTest(x, 2)
            steps++
            assertTrue(steps < 256)
        } while (x != 1)
        assertEquals(255, steps)
        assertEquals(7, ReedSolomon.mulForTest(7, 1))
        assertEquals(0, ReedSolomon.mulForTest(0, 123))
        // Inverses cancel.
        for (a in 1..255) {
            assertEquals(1, ReedSolomon.mulForTest(a, ReedSolomon.invForTest(a)))
        }
    }

    @Test
    fun rsRoundtrip() {
        roundtrip(1, 1, 1400)
        roundtrip(4, 1, 1400)
        roundtrip(35, 9, 1400)
        roundtrip(128, 20, 1400)
        roundtrip(3, 2, 61) // odd shard length
        roundtrip(7, 4, 17)
    }
}
