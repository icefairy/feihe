package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 逐帧音量 → 停顿检测的行为锁。
 *
 * [VoiceWave.detectPauses] 不碰 Android API，能在 JVM 单测里跑。
 * 一帧的语义由调用方保证（录音循环里每 VAD_WINDOW 一帧），这里只认「帧序号」。
 */
class VoiceWaveTest {

    private val speech = 0.6f
    private val silence = 0.05f

    private fun levels(vararg parts: Pair<Int, Float>): FloatArray =
        parts.flatMap { (n, v) -> List(n) { v } }.toFloatArray()

    @Test
    fun `全语音没有停顿`() {
        val pauses = VoiceWave.detectPauses(levels(60 to speech))
        assertEquals(0, pauses.size)
    }

    @Test
    fun `句中一段静音被检测为一个停顿`() {
        // 20 帧语音 + 15 帧静音 + 20 帧语音
        val pauses = VoiceWave.detectPauses(levels(20 to speech, 15 to silence, 20 to speech))
        assertEquals(1, pauses.size)
        assertEquals(20, pauses[0].startFrame)
        assertEquals(35, pauses[0].endFrame)
    }

    @Test
    fun `开头静音不算停顿`() {
        // 静音在前、后面只有一段语音 → 低音量段后面没有语音，不是句中停顿
        val pauses = VoiceWave.detectPauses(levels(15 to silence, 30 to speech))
        assertEquals(0, pauses.size)
    }

    @Test
    fun `结尾静音不算停顿`() {
        // 语音在前、静音收尾 → 低音量段前面是语音但后面没有，不算
        val pauses = VoiceWave.detectPauses(levels(30 to speech, 15 to silence))
        assertEquals(0, pauses.size)
    }

    @Test
    fun `太短的静音不算停顿`() {
        // 只有 5 帧静音，低于默认 minSilenceFrames
        val pauses = VoiceWave.detectPauses(levels(20 to speech, 5 to silence, 20 to speech))
        assertEquals(0, pauses.size)
    }

    @Test
    fun `多处停顿都被检出`() {
        val pauses = VoiceWave.detectPauses(
            levels(15 to speech, 14 to silence, 15 to speech, 16 to silence, 15 to speech),
        )
        assertEquals(2, pauses.size)
        assertEquals(15, pauses[0].startFrame)
        assertEquals(29, pauses[0].endFrame)
        assertEquals(44, pauses[1].startFrame)
        assertEquals(60, pauses[1].endFrame)
    }

    @Test
    fun `自适应底噪 安静段整体抬高仍能检测`() {
        // 麦克风底噪 level 约 0.35，语音 0.9：固定阈值会失效，自适应阈值要能挡住底噪
        val noise = 0.35f
        val loud = 0.9f
        val pauses = VoiceWave.detectPauses(levels(20 to loud, 15 to noise, 20 to loud))
        assertEquals(1, pauses.size)
        assertEquals(20, pauses[0].startFrame)
    }

    @Test
    fun `空输入和极短输入返回空`() {
        assertEquals(0, VoiceWave.detectPauses(floatArrayOf()).size)
        assertEquals(0, VoiceWave.detectPauses(levels(5 to speech)).size)
    }
}
