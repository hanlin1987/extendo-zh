package io.github.hafijbge.secondmonitor

import android.content.Context
import android.util.Log
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * In-app log ring buffer.
 *
 * Android lets an app read only its own logcat output, and some vendors
 * block even that. Diagnostics therefore live here as well: the exported
 * diagnostic file always contains them, whatever logcat does.
 */
object DiagLog {
    private const val MAX_LINES = 6000
    private val lines = ArrayDeque<String>(MAX_LINES)
    private val fmt = SimpleDateFormat("MM-dd HH:mm:ss.SSS", Locale.US)

    private fun add(level: String, tag: String, msg: String) {
        val line = "${fmt.format(Date())} $level/$tag: $msg"
        synchronized(lines) {
            if (lines.size >= MAX_LINES) lines.removeFirst()
            lines.addLast(line)
        }
    }

    /**
     * `[Class: message @File.kt:123]` — the throwing frame matters: a bare
     * "NullPointerException: null" in the exported log says nothing about
     * which line threw, and chasing one blind cost a whole release cycle.
     */
    private fun brief(t: Throwable?): String {
        if (t == null) return ""
        val top = t.stackTrace.firstOrNull()
        val where = if (top != null && top.fileName != null) " @${top.fileName}:${top.lineNumber}" else ""
        return " [${t.javaClass.simpleName}: ${t.message}$where]"
    }

    fun i(tag: String, msg: String) {
        Log.i(tag, msg)
        add("I", tag, msg)
    }

    fun d(tag: String, msg: String, t: Throwable? = null) {
        Log.d(tag, msg, t)
        add("D", tag, msg + brief(t))
    }

    fun w(tag: String, msg: String, t: Throwable? = null) {
        Log.w(tag, msg, t)
        add("W", tag, msg + brief(t))
    }

    fun e(tag: String, msg: String, t: Throwable? = null) {
        Log.e(tag, msg, t)
        add("E", tag, msg + brief(t))
    }

    /** Snapshot of everything buffered so far. */
    fun dump(): String = synchronized(lines) { lines.joinToString("\n") }

    /**
     * Writes any uncaught exception (with the buffered diagnostics) to a
     * file under the app's external files dir *before* the normal crash
     * handling kills the process — the in-memory ring would be lost with it.
     */
    fun installCrashNet(context: Context) {
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { t, e ->
            runCatching {
                val stamp = SimpleDateFormat("MMdd-HHmmss", Locale.US).format(Date())
                val file = File(context.getExternalFilesDir(null), "extendo-crash-$stamp.log")
                file.writeText(
                    "thread: ${t.name}\n" +
                        Log.getStackTraceString(e) + "\n" +
                        "--- diag log ---\n" + dump() + "\n",
                )
            }
            previous?.uncaughtException(t, e)
        }
    }
}
