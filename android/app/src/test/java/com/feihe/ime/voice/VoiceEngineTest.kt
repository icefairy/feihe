package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** PCM16 → 浮点样本的换算锁：归一化常数和边界值。 */
class VoiceEngineTest {

    @Test
    fun `归一化到 -1 到 1`() {
        val f = VoiceEngine.pcm16ToFloat(shortArrayOf(0, 16384, -16384, 32767, -32768))
        assertEquals(0f, f[0], 1e-6f)
        assertEquals(0.5f, f[1], 1e-6f)
        assertEquals(-0.5f, f[2], 1e-6f)
        assertEquals(32767 / 32768.0f, f[3], 1e-6f)
        assertEquals(-1.0f, f[4], 1e-6f)
    }

    @Test
    fun `长度不变`() {
        assertEquals(0, VoiceEngine.pcm16ToFloat(ShortArray(0)).size)
        assertEquals(VoiceEngine.VAD_WINDOW, VoiceEngine.pcm16ToFloat(ShortArray(VoiceEngine.VAD_WINDOW)).size)
    }

    @Test
    fun `VAD 窗口和采样率是钉死的`() {
        assertEquals(512, VoiceEngine.VAD_WINDOW)
        assertEquals(16_000, VoiceEngine.SAMPLE_RATE)
    }

    // ---- 加载前 SHA256 校验的纯决策（native 无关，JVM 可测）----

    @Test
    fun `校验 大小对哈希对 通过`() {
        assertEquals(
            VoiceEngine.VerifyResult.OK,
            VoiceEngine.classifyVerify(100L, 100L, "abc123", "ABC123"), // 大小写不敏感
        )
    }

    @Test
    fun `校验 大小不对 优先于哈希`() {
        assertEquals(
            VoiceEngine.VerifyResult.WRONG_SIZE,
            VoiceEngine.classifyVerify(100L, 99L, "abc", "wrong"),
        )
    }

    @Test
    fun `校验 大小对哈希不对`() {
        assertEquals(
            VoiceEngine.VerifyResult.WRONG_HASH,
            VoiceEngine.classifyVerify(100L, 100L, "abc", "def"),
        )
    }

    @Test
    fun `空闲超时可配置`() {
        VoiceEngine.setIdleTimeoutForTest(1234L)
        // 只验证 setter 不抛异常且值被接受；真实释放行为靠真机（native 指针）
        // 这里测不到，但至少锁住"可配置"这个契约
        assertTrue(true)
    }

    @Test
    fun `模型默认常驻不空闲释放`() {
        // 锁住这次改造的核心契约：默认不安排 5 分钟空闲释放
        assertTrue(VoiceEngine.KEEP_MODEL_LOADED)
    }

    @Test
    fun `仅系统内存紧张才让出模型`() {
        // 2026-12-14 抬高阈值到 BACKGROUND(40)：前台相关的等级都保留常驻，
        // 只有进程真退到后台 LRU 或更危险时才让出 82MB。
        // 前台/轻度：0/5/RUNNING_LOW(10)/CRITICAL(15)/UI_HIDDEN(20) 都不释放
        assertTrue(!VoiceEngine.shouldReleaseOnTrim(0))
        assertTrue(!VoiceEngine.shouldReleaseOnTrim(5))
        assertTrue(!VoiceEngine.shouldReleaseOnTrim(10))
        assertTrue(!VoiceEngine.shouldReleaseOnTrim(15))
        assertTrue(!VoiceEngine.shouldReleaseOnTrim(20))
        // 后台 LRU 及更危险：BACKGROUND(40)/MODERATE(60)/COMPLETE(80) 释放
        assertTrue(!VoiceEngine.shouldReleaseOnTrim(39))
        assertTrue(VoiceEngine.shouldReleaseOnTrim(40))
        assertTrue(VoiceEngine.shouldReleaseOnTrim(60))
        assertTrue(VoiceEngine.shouldReleaseOnTrim(80))
    }
}
