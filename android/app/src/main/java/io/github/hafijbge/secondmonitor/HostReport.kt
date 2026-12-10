package io.github.hafijbge.secondmonitor

/**
 * The PC's address table (MSG_HOST_ADDRS, v0.5.6).
 *
 * Payload: u8 name length, name, u8 count, then count x (u8 family, u8
 * length, text). Kept apart from the client so the byte layout can be tested
 * without a socket - it is the one place where a silent off-by-one would cost
 * the tablet every route the PC knows about.
 */
object HostReport {

    data class Report(val name: String, val addresses: List<Pair<Int, String>>)

    /** null when the payload cannot even hold a name. */
    fun parse(payload: ByteArray): Report? {
        if (payload.isEmpty()) return null
        var i = 0
        val nameLen = payload[i].toInt() and 0xFF
        i++
        if (i + nameLen > payload.size) return null
        val name = String(payload, i, nameLen, Charsets.UTF_8).trim()
        i += nameLen
        val out = ArrayList<Pair<Int, String>>()
        if (i < payload.size) {
            val count = payload[i].toInt() and 0xFF
            i++
            // A truncated table is still better than no table: keep whatever
            // arrived whole and stop at the first entry that runs past the end.
            for (n in 0 until count) {
                if (i + 1 >= payload.size) break
                val family = payload[i].toInt() and 0xFF
                val len = payload[i + 1].toInt() and 0xFF
                i += 2
                if (i + len > payload.size) break
                val text = String(payload, i, len, Charsets.UTF_8).trim()
                i += len
                if (text.isNotEmpty()) out.add(family to text)
            }
        }
        return Report(name, out)
    }
}
