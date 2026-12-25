package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 「只识别一个人说话」聚类逻辑单测（纯函数，不碰 Android / JNI）。
 *
 * 覆盖：谁说得最多留谁、时间顺序、声纹缺失时降级不丢字、平票取先说的、阈值边界。
 */
class SpeakerFilterTest {

    /** 二维向量够用了：同一人 = 同方向，不同人 = 正交。 */
    private fun v(x: Float, y: Float) = floatArrayOf(x, y)

    private val a1 = SpeakerFilter.Segment("今天下午三点开会", v(1f, 0f))
    private val a2 = SpeakerFilter.Segment("记得带上投影仪", v(0.99f, 0.01f))
    private val b1 = SpeakerFilter.Segment("嗯好", v(0f, 1f))

    @Test
    fun 两人说话_只留说得最多的那个人() {
        val out = SpeakerFilter.pickDominant(listOf(a1, b1, a2))
        assertEquals(listOf("今天下午三点开会", "记得带上投影仪"), out)
    }

    @Test
    fun 单人说话_全部保留() {
        val out = SpeakerFilter.pickDominant(listOf(a1, a2))
        assertEquals(listOf("今天下午三点开会", "记得带上投影仪"), out)
    }

    @Test
    fun 谁字数多谁赢_不是按段数() {
        // B 一段 12 字，A 两段共 8 字 → 留 B
        val a1 = SpeakerFilter.Segment("今天开会", v(1f, 0f))
        val a2 = SpeakerFilter.Segment("记得带笔", v(1f, 0f))
        val b = SpeakerFilter.Segment("这个方案我觉得不行", v(0f, 1f))
        assertEquals(listOf("这个方案我觉得不行"), SpeakerFilter.pickDominant(listOf(a1, b, a2)))
    }

    @Test
    fun 没人取到声纹时_降级为不过滤一个字都不丢() {
        val segs = listOf(
            SpeakerFilter.Segment("第一句", null),
            SpeakerFilter.Segment("第二句", null),
        )
        assertEquals(listOf("第一句", "第二句"), SpeakerFilter.pickDominant(segs))
    }

    @Test
    fun 太短取不出声纹的段_挂到主角名下而不是丢掉() {
        val short = SpeakerFilter.Segment("对", null)
        val out = SpeakerFilter.pickDominant(listOf(a1, short, b1, a2))
        assertEquals(listOf("今天下午三点开会", "对", "记得带上投影仪"), out)
    }

    @Test
    fun 字数相同_取先说话的那一簇() {
        val first = SpeakerFilter.Segment("你好呀", v(1f, 0f))
        val second = SpeakerFilter.Segment("你也好", v(0f, 1f))
        assertEquals(listOf("你好呀"), SpeakerFilter.pickDominant(listOf(first, second)))
    }

    @Test
    fun 空文本段被忽略且不占字数() {
        val blank = SpeakerFilter.Segment("   ", v(0f, 1f))
        val out = SpeakerFilter.pickDominant(listOf(a1, blank))
        assertEquals(listOf("今天下午三点开会"), out)
    }

    @Test
    fun 空输入返回空() {
        assertEquals(emptyList<String>(), SpeakerFilter.pickDominant(emptyList()))
    }

    @Test
    fun 相似度高于阈值并成一撮_低于阈值另起一簇() {
        // 与 (1,0) 余弦相似度 = c 的向量：把第二维配平成 sqrt(1-c^2)
        fun like(c: Float) = floatArrayOf(c, kotlin.math.sqrt(1f - c * c))
        // 0.55 > 阈值 0.5 → 并成一簇，两段都留
        assertEquals(
            listOf("今天下午三点开会", "第二句"),
            SpeakerFilter.pickDominant(
                listOf(a1, SpeakerFilter.Segment("第二句", like(0.55f))),
            ),
        )
        // 0.45 < 阈值 → 另起一簇；两边字数 8 vs 5，留字数多的 a1
        assertEquals(
            listOf("今天下午三点开会"),
            SpeakerFilter.pickDominant(
                listOf(a1, SpeakerFilter.Segment("第二句话呀", like(0.45f))),
            ),
        )
    }

    @Test
    fun cosine_同向为1_正交为0_空向量为0() {
        assertEquals(1f, SpeakerFilter.cosine(v(1f, 0f), v(2f, 0f)), 1e-6f)
        assertEquals(0f, SpeakerFilter.cosine(v(1f, 0f), v(0f, 1f)), 1e-6f)
        assertEquals(0f, SpeakerFilter.cosine(v(0f, 0f), v(1f, 0f)), 1e-6f)
        assertEquals(0f, SpeakerFilter.cosine(v(1f, 0f), floatArrayOf(1f, 0f, 0f)), 1e-6f)
    }

    @Test
    fun 阈值默认值钉死_0点5() {
        // 改这个值要连单测一起改：太松会把旁人并进来，太严会把主角自己拆成两簇
        assertTrue(SpeakerFilter.SIMILARITY_THRESHOLD == 0.5f)
    }
}
