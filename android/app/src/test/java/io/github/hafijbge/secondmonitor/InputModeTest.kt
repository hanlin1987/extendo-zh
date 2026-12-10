package io.github.hafijbge.secondmonitor

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 三种输入模式的名字、显示顺序、启动默认与侧边栏的循环切换（v0.6.9）。
 *
 * 命名按实际行为：
 * - 触控 = 单指滑动翻页（像平板，滚轮模拟 + 画面隐藏指针箭头）
 * - 触控板 = 手指直接触摸屏幕（点哪点哪，原生触摸注入）
 * - 鼠标 = 单指移动指针、双指滚动
 * 侧边栏按钮点一下按 SCROLL → TOUCH → TRACKPAD 循环。
 */
class InputModeTest {

    @Test
    fun labelsMatchTheBehaviour() {
        assertEquals("触控", InputMode.SCROLL.label)
        assertEquals("触控板", InputMode.TOUCH.label)
        assertEquals("鼠标", InputMode.TRACKPAD.label)
    }

    @Test
    fun settingPageShowsTouchThenTouchpadThenMouse() {
        // 设置页用 InputMode.entries 生成分段按钮，顺序即声明顺序。
        assertEquals(
            listOf("触控", "触控板", "鼠标"),
            InputMode.entries.map { it.label },
        )
    }

    @Test
    fun startupDefaultIsScrollAndTouchpadIsSecond() {
        // 软件启动默认「触控」；「触控板」排第二（v0.6.7）。
        assertEquals(InputMode.SCROLL, InputMode.DEFAULT)
        assertEquals(InputMode.SCROLL, InputMode.entries.first())
        assertEquals(InputMode.TOUCH, InputMode.entries[1])
        assertEquals(InputMode.TOUCH, InputMode.DEFAULT.next)
    }

    @Test
    fun sidebarButtonCyclesThroughAllThreeAndWraps() {
        var m = InputMode.SCROLL
        val seen = mutableListOf(m)
        repeat(3) {
            m = m.next
            seen.add(m)
        }
        assertEquals(
            listOf(
                InputMode.SCROLL,
                InputMode.TOUCH,
                InputMode.TRACKPAD,
                InputMode.SCROLL,
            ),
            seen,
        )
    }
}
