package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 逐帧音量 → 音频切点的行为锁。
 *
 * [VoiceWave.findSplitPoints] 不碰 Android API，能在 JVM 单测里跑。
 * 一帧的语义由调用方保证（录音循环里每 VAD_WINDOW 一帧），这里只认「帧序号」。
 */
class VoiceWaveTest {

    private val speech = 0.6f
    private val silence = 0.05f
    private val window = 512

    private fun levels(vararg parts: Pair<Int, Float>): FloatArray =
        parts.flatMap { (n, v) -> List(n) { v } }.toFloatArray()

    @Test
    fun `全语音没有切点`() {
        assertEquals(0, VoiceWave.findSplitPoints(levels(60 to speech), windowSize = window).size)
    }

    @Test
    fun `句中一段静音产生一个切点 落在静音中点`() {
        // 20 帧语音 + 14 帧静音 + 20 帧语音 → 静音帧 20..33，中点帧 27 → 采样 27*512
        val cuts = VoiceWave.findSplitPoints(levels(20 to speech, 14 to silence, 20 to speech), windowSize = window)
        assertEquals(1, cuts.size)
        assertEquals(27 * window, cuts[0])
    }

    @Test
    fun `开头静音不算切点`() {
        val cuts = VoiceWave.findSplitPoints(levels(15 to silence, 30 to speech), windowSize = window)
        assertEquals(0, cuts.size)
    }

    @Test
    fun `结尾静音不算切点`() {
        val cuts = VoiceWave.findSplitPoints(levels(30 to speech, 15 to silence), windowSize = window)
        assertEquals(0, cuts.size)
    }

    @Test
    fun `太短的静音不算切点`() {
        val cuts = VoiceWave.findSplitPoints(levels(20 to speech, 5 to silence, 20 to speech), windowSize = window)
        assertEquals(0, cuts.size)
    }

    @Test
    fun `多处停顿产生多个切点且有序`() {
        val cuts = VoiceWave.findSplitPoints(
            levels(15 to speech, 14 to silence, 15 to speech, 16 to silence, 15 to speech),
            windowSize = window,
        )
        assertEquals(2, cuts.size)
        // 第一段静音帧 15..28 → 中点 22；第二段静音帧 44..59 → 中点 52
        assertEquals(22 * window, cuts[0])
        assertEquals(52 * window, cuts[1])
    }

    @Test
    fun `自适应底噪 安静段整体抬高仍能找切点`() {
        val noise = 0.35f
        val loud = 0.9f
        val cuts = VoiceWave.findSplitPoints(levels(20 to loud, 14 to noise, 20 to loud), windowSize = window)
        assertEquals(1, cuts.size)
        assertEquals(27 * window, cuts[0])
    }

    @Test
    fun `空输入和极短输入返回空`() {
        assertEquals(0, VoiceWave.findSplitPoints(floatArrayOf(), windowSize = window).size)
        assertEquals(0, VoiceWave.findSplitPoints(levels(5 to speech), windowSize = window).size)
    }
}
