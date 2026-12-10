package io.github.hafijbge.secondmonitor

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.Typeface

/**
 * The Windows standard cursors, drawn as vectors.
 *
 * The host used to ship a 32x32 bitmap per shape; enlarged to a comfortable
 * size on a high-density panel that bitmap turns into a blurry staircase, and
 * a monochrome cursor (the I-beam, every classic theme) had to be faked with
 * a white line and a black outline because its invert pixels need a backdrop
 * (v0.3.33). A vector has neither problem: it is rasterised at exactly the
 * size it is displayed at, so the edges stay crisp.
 *
 * Everything is laid out in a 32x32 unit box and scaled by the caller, which
 * also means the shape table is one number on the wire instead of a few
 * kilobytes of pixels (v0.3.34).
 *
 * Shapes follow the geometry Windows itself uses, so the pointer still reads
 * as "the Windows arrow" rather than an icon that merely points.
 */
object CursorVectors {

    private const val BOX = 32f
    private const val INK = 0xFF1A1A1A.toInt()

    class Rendered(val bitmap: Bitmap, val hotX: Float, val hotY: Float)

    fun render(shape: Int, heightPx: Int): Rendered? {
        if (heightPx <= 0) return null
        val bmp = Bitmap.createBitmap(heightPx, heightPx, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bmp)
        val k = heightPx / BOX
        canvas.scale(k, k)

        val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.FILL
            color = Color.WHITE
        }
        val edge = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            color = INK
            strokeJoin = Paint.Join.MITER
        }
        val hot = FloatArray(2) { BOX / 2 }

        // A filled shape: white body, dark outline - the classic Windows
        // pointer look, and legible on light and dark desktops alike.
        fun solid(path: Path, strokeUnits: Float = 1.5f) {
            edge.strokeWidth = strokeUnits
            canvas.drawPath(path, fill)
            canvas.drawPath(path, edge)
        }

        // A line shape: drawn twice, dark underneath and white on top, so it
        // keeps an outline without filling anything.
        fun stroked(path: Path, width: Float, cap: Paint.Cap = Paint.Cap.ROUND) {
            val back = Paint(edge).apply {
                style = Paint.Style.STROKE
                strokeWidth = width + 1.6f
                color = INK
                strokeCap = cap
                strokeJoin = Paint.Join.ROUND
            }
            val front = Paint(back).apply {
                strokeWidth = width
                color = Color.WHITE
            }
            canvas.drawPath(path, back)
            canvas.drawPath(path, front)
        }

        fun arrowPath(scale: Float = 1f, dx: Float = 0f, dy: Float = 0f): Path {
            val s = scale
            return Path().apply {
                moveTo(3f * s + dx, 2f * s + dy)
                lineTo(3f * s + dx, 26f * s + dy)
                lineTo(8.8f * s + dx, 19.8f * s + dy)
                lineTo(12.4f * s + dx, 28f * s + dy)
                lineTo(16.2f * s + dx, 26.3f * s + dy)
                lineTo(12.6f * s + dx, 18.2f * s + dy)
                lineTo(18.8f * s + dx, 18.2f * s + dy)
                close()
            }
        }

        // A horizontal double-headed arrow, used rotated for the diagonals.
        fun doubleArrowPath(): Path = Path().apply {
            moveTo(2.5f, 16f)
            lineTo(9f, 10.5f)
            lineTo(9f, 13.6f)
            lineTo(23f, 13.6f)
            lineTo(23f, 10.5f)
            lineTo(29.5f, 16f)
            lineTo(23f, 21.5f)
            lineTo(23f, 18.4f)
            lineTo(9f, 18.4f)
            lineTo(9f, 21.5f)
            close()
        }

        fun rotated(deg: Float, block: () -> Unit) {
            canvas.save()
            canvas.rotate(deg, 16f, 16f)
            block()
            canvas.restore()
        }

        when (shape) {
            Protocol.SHAPE_ARROW -> {
                solid(arrowPath(), 1.6f)
                hot[0] = 3f
                hot[1] = 2f
            }

            Protocol.SHAPE_IBEAM -> {
                // Flat ends: round caps turn the four serifs into dots and the
                // whole thing reads as a dumbbell instead of an I-beam.
                stroked(
                    Path().apply {
                        moveTo(11.8f, 7f); lineTo(20.2f, 7f)
                        moveTo(16f, 7f); lineTo(16f, 25f)
                        moveTo(11.8f, 25f); lineTo(20.2f, 25f)
                        moveTo(11.8f, 7f); lineTo(11.8f, 9.6f)
                        moveTo(20.2f, 7f); lineTo(20.2f, 9.6f)
                        moveTo(11.8f, 25f); lineTo(11.8f, 22.4f)
                        moveTo(20.2f, 25f); lineTo(20.2f, 22.4f)
                    },
                    2f,
                    Paint.Cap.BUTT,
                )
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_CROSS -> {
                stroked(
                    Path().apply {
                        moveTo(16f, 4f); lineTo(16f, 28f)
                        moveTo(4f, 16f); lineTo(28f, 16f)
                    },
                    2.2f,
                )
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_WAIT -> {
                val p = Path().apply {
                    moveTo(10f, 5f); lineTo(22f, 5f); lineTo(16f, 16f); close()
                    moveTo(10f, 27f); lineTo(22f, 27f); lineTo(16f, 16f); close()
                }
                solid(p, 1.4f)
                edge.strokeWidth = 1.5f
                canvas.drawLine(9f, 5f, 23f, 5f, edge)
                canvas.drawLine(9f, 27f, 23f, 27f, edge)
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_SIZEWE -> {
                solid(doubleArrowPath(), 1.4f)
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_SIZENS -> {
                rotated(90f) { solid(doubleArrowPath(), 1.4f) }
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_SIZENWSE -> {
                rotated(45f) { solid(doubleArrowPath(), 1.4f) }
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_SIZENESW -> {
                rotated(-45f) { solid(doubleArrowPath(), 1.4f) }
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_SIZEALL -> {
                val p = Path().apply {
                    moveTo(16f, 2f); lineTo(11.2f, 8f); lineTo(20.8f, 8f); close()
                    moveTo(16f, 30f); lineTo(11.2f, 24f); lineTo(20.8f, 24f); close()
                    moveTo(2f, 16f); lineTo(8f, 11.2f); lineTo(8f, 20.8f); close()
                    moveTo(30f, 16f); lineTo(24f, 11.2f); lineTo(24f, 20.8f); close()
                }
                solid(p, 1.3f)
                edge.strokeWidth = 1.4f
                canvas.drawLine(16f, 7f, 16f, 25f, edge)
                canvas.drawLine(7f, 16f, 25f, 16f, edge)
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_UPARROW -> {
                val p = Path().apply {
                    moveTo(16f, 2.5f)
                    lineTo(9.5f, 10f)
                    lineTo(13.4f, 10f)
                    lineTo(13.4f, 28f)
                    lineTo(18.6f, 28f)
                    lineTo(18.6f, 10f)
                    lineTo(22.5f, 10f)
                    close()
                }
                solid(p, 1.5f)
                hot[0] = 16f
                hot[1] = 2.5f
            }

            Protocol.SHAPE_NO -> {
                val ring = Paint(Paint.ANTI_ALIAS_FLAG).apply {
                    style = Paint.Style.STROKE
                    strokeWidth = 3.4f
                    color = 0xFFD32F2F.toInt()
                }
                canvas.drawCircle(16f, 16f, 11f, ring)
                canvas.drawLine(8.4f, 8.4f, 23.6f, 23.6f, ring)
                hot[0] = 16f
                hot[1] = 16f
            }

            Protocol.SHAPE_HAND -> {
                val p = Path().apply {
                    moveTo(12f, 19.5f)
                    lineTo(12f, 9.5f)
                    cubicTo(12f, 7.9f, 14.2f, 7.9f, 14.2f, 9.5f)
                    lineTo(14.2f, 17.5f)
                    lineTo(14.2f, 8.5f)
                    cubicTo(14.2f, 6.9f, 16.4f, 6.9f, 16.4f, 8.5f)
                    lineTo(16.4f, 16.5f)
                    lineTo(16.4f, 10.2f)
                    cubicTo(16.4f, 8.6f, 18.6f, 8.6f, 18.6f, 10.2f)
                    lineTo(18.6f, 17f)
                    lineTo(18.6f, 13f)
                    cubicTo(18.6f, 11.4f, 20.8f, 11.4f, 20.8f, 13f)
                    lineTo(20.8f, 21f)
                    cubicTo(20.8f, 25.5f, 18f, 28f, 13.6f, 28f)
                    lineTo(10.4f, 28f)
                    cubicTo(8.4f, 28f, 7f, 27f, 6f, 25.4f)
                    lineTo(3.6f, 21.4f)
                    cubicTo(2.8f, 20f, 4.6f, 18.8f, 5.6f, 20f)
                    lineTo(8.4f, 23f)
                    close()
                }
                solid(p, 1.4f)
                hot[0] = 12f
                hot[1] = 8f
            }

            Protocol.SHAPE_APPSTARTING -> {
                solid(arrowPath(0.82f, 0.5f, 0.5f), 1.5f)
                val p = Path().apply {
                    moveTo(21f, 17f); lineTo(29f, 17f); lineTo(25f, 24f); close()
                    moveTo(21f, 31f); lineTo(29f, 31f); lineTo(25f, 24f); close()
                }
                solid(p, 1.2f)
                hot[0] = 3f
                hot[1] = 2f
            }

            Protocol.SHAPE_HELP -> {
                solid(arrowPath(0.82f, 0.5f, 0.5f), 1.5f)
                val tp = Paint(Paint.ANTI_ALIAS_FLAG).apply {
                    color = INK
                    textSize = 13f
                    typeface = Typeface.DEFAULT_BOLD
                    textAlign = Paint.Align.CENTER
                }
                canvas.drawText("?", 25f, 30f, tp)
                hot[0] = 3f
                hot[1] = 2f
            }

            Protocol.SHAPE_PIN -> {
                val p = Path().apply {
                    moveTo(12f, 6f); lineTo(20f, 6f); lineTo(18.5f, 13f)
                    lineTo(22f, 16f); lineTo(10f, 16f); lineTo(13.5f, 13f)
                    close()
                }
                solid(p, 1.3f)
                edge.strokeWidth = 1.8f
                canvas.drawLine(16f, 16f, 16f, 27f, edge)
                hot[0] = 16f
                hot[1] = 22f
            }

            Protocol.SHAPE_PERSON -> {
                solid(Path().apply { addCircle(16f, 9f, 4.6f, Path.Direction.CW) }, 1.3f)
                val body = Path().apply {
                    moveTo(6f, 28f)
                    cubicTo(6f, 20f, 11f, 16.5f, 16f, 16.5f)
                    cubicTo(21f, 16.5f, 26f, 20f, 26f, 28f)
                    close()
                }
                solid(body, 1.3f)
                hot[0] = 16f
                hot[1] = 9f
            }

            else -> return null
        }

        val k2 = heightPx / BOX
        return Rendered(bmp, hot[0] * k2, hot[1] * k2)
    }
}
