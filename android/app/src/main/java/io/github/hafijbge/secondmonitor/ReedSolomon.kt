package io.github.hafijbge.secondmonitor

/**
 * Reed-Solomon erasure decoding over GF(256) (poly 0x11d, generator 2) — the
 * same arithmetic the PC host implements in `reed_solomon.rs`. The systematic
 * generator matrix is a Vandermonde whose top block is normalized to the
 * identity, so shard index < dataCount is payload and the trailing
 * parityCount shards repair any parityCount losses in the block.
 *
 * Only the decode path runs on the phone (the host encodes); it is invoked
 * once per lossy block, so a straightforward Gauss-Jordan solve is plenty.
 */
object ReedSolomon {
    private val EXP = IntArray(512)
    private val LOG = IntArray(256)

    init {
        var x = 1
        for (i in 0 until 255) {
            EXP[i] = x
            LOG[x] = i
            x = x shl 1 // multiply by the generator 2
            if (x and 0x100 != 0) x = x xor 0x11d
        }
        for (i in 255 until 512) EXP[i] = EXP[i - 255]
    }

    private fun gfMul(a: Int, b: Int): Int =
        if (a == 0 || b == 0) 0 else EXP[LOG[a] + LOG[b]]

    // Test hooks: the PC host owns the encode path, the viewer only decodes.
    internal fun mulForTest(a: Int, b: Int): Int = gfMul(a, b)
    internal fun invForTest(a: Int): Int = gfInv(a)
    internal fun parityCell(coder: Coder, p: Int, col: Int): Int = coder.rows[p][col]
    internal fun xorMulForTest(dst: ByteArray, src: ByteArray, coef: Int) {
        if (coef == 0) return
        val base = LOG[coef]
        for (i in dst.indices) {
            val b = src[i].toInt() and 0xff
            if (b != 0) dst[i] = (dst[i].toInt() xor EXP[base + LOG[b]]).toByte()
        }
    }

    private fun gfInv(a: Int): Int = EXP[255 - LOG[a]]

    private fun invert(m: Array<IntArray>): Array<IntArray> {
        val n = m.size
        val a = Array(n) { i -> IntArray(n * 2).also { r -> m[i].copyInto(r); r[n + i] = 1 } }
        for (col in 0 until n) {
            var pivot = -1
            for (r in col until n) {
                if (a[r][col] != 0) {
                    pivot = r
                    break
                }
            }
            check(pivot >= 0) { "Vandermonde top block must be invertible" }
            if (pivot != col) {
                val t = a[pivot]; a[pivot] = a[col]; a[col] = t
            }
            val inv = gfInv(a[col][col])
            for (c in a[col].indices) a[col][c] = gfMul(a[col][c], inv)
            for (r in 0 until n) {
                if (r != col && a[r][col] != 0) {
                    val f = a[r][col]
                    for (c in col until a[r].size) a[r][c] = a[r][c] xor gfMul(f, a[col][c])
                }
            }
        }
        return Array(n) { i -> a[i].copyOfRange(n, n * 2) }
    }

    class Coder internal constructor(private val dataCount: Int, private val parityCount: Int) {
        // Parity rows of the systematic generator matrix (parity x data).
        internal val rows: Array<IntArray>

        init {
            val n = dataCount + parityCount
            val vm = Array(n) { i ->
                var alpha = 1 // 2^0
                repeat(i) { alpha = gfMul(alpha, 2) }
                var p = 1
                IntArray(dataCount) { c ->
                    val cell = p
                    p = gfMul(p, alpha)
                    cell
                }
            }
            val topInv = invert(vm.copyOfRange(0, dataCount))
            rows = Array(parityCount) { r ->
                IntArray(dataCount) { j ->
                    var acc = 0
                    for (k in 0 until dataCount) acc = acc xor gfMul(vm[dataCount + r][k], topInv[k][j])
                    acc
                }
            }
        }

        /**
         * Reconstructs missing data shards in place. [shards] holds every
         * shard slot of one block (data first, parity after); `null` marks a
         * loss. Returns false when fewer than [dataCount] shards survived.
         * All shards must be the same length.
         */
        fun decode(shards: Array<ByteArray?>): Boolean {
            val total = dataCount + parityCount
            val present = ArrayList<Int>(dataCount)
            for (i in 0 until total) if (shards[i] != null) present.add(i)
            if (present.size < dataCount) return false
            while (present.size > dataCount) present.removeAt(present.size - 1)
            val missing = (0 until dataCount).filter { shards[it] == null }
            if (missing.isEmpty()) return true
            val m = missing.size
            // One equation per present shard over the data vector: unit row
            // for a data shard, a parity-matrix row for a parity shard. The
            // known contribution is subtracted out and the rest solved with
            // Gauss-Jordan; each byte position is an independent equation.
            val aug = ArrayList<IntArray>(dataCount)
            val len = shards[present[0]]!!.size
            for (p in present) {
                val parityRow = if (p >= dataCount) rows[p - dataCount] else null
                fun coefOf(c: Int): Int =
                    if (parityRow == null) (if (p == c) 1 else 0) else parityRow[c]
                val row = IntArray(m) { k -> coefOf(missing[k]) }
                val rhs = IntArray(len) { shards[p]!![it].toInt() and 0xff }
                for (c in 0 until dataCount) {
                    val coef = coefOf(c)
                    if (coef == 0 || shards[c] == null) continue
                    val known = shards[c]!!
                    for (i in 0 until len) {
                        val b = known[i].toInt() and 0xff
                        if (b != 0) rhs[i] = rhs[i] xor gfMul(coef, b)
                    }
                }
                aug.add(row + rhs)
            }
            for (col in 0 until m) {
                var pivot = -1
                for (r in col until aug.size) {
                    if (aug[r][col] != 0) {
                        pivot = r
                        break
                    }
                }
                if (pivot < 0) return false
                if (pivot != col) {
                    val t = aug[pivot]; aug[pivot] = aug[col]; aug[col] = t
                }
                val inv = gfInv(aug[col][col])
                for (c in col until aug[col].size) aug[col][c] = gfMul(aug[col][c], inv)
                for (r in 0 until aug.size) {
                    if (r != col && aug[r][col] != 0) {
                        val f = aug[r][col]
                        for (c in col until aug[r].size) {
                            aug[r][c] = aug[r][c] xor gfMul(f, aug[col][c])
                        }
                    }
                }
            }
            for (k in 0 until m) {
                val s = ByteArray(aug[k].size - m)
                for (i in s.indices) s[i] = aug[k][m + i].toByte()
                shards[missing[k]] = s
            }
            return true
        }
    }

    private val coders = HashMap<Pair<Int, Int>, Coder>()

    /** Cached coder per shape — building one costs a GF matrix inversion. */
    fun coder(dataCount: Int, parityCount: Int): Coder =
        synchronized(coders) {
            coders.getOrPut(dataCount to parityCount) { Coder(dataCount, parityCount) }
        }
}
