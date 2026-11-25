package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 流式模型组的配置契约测试（纯逻辑，JVM 可测，不碰 native/网络）。
 *
 * 锁住两件事：
 * 1. 两组模型（基础/高质量）的下载清单完整、哈希值非空；
 * 2. 档位切换的判据（tier 变化时必须重建识别器）——由 VoiceEngine 的
 *    `streamTier` 状态驱动，这里测配置层面的枚举与目录不冲突。
 */
class StreamModelDownloaderTest {

    @Test
    fun `基础版和高质量版 下载清单完整`() {
        for (tier in StreamModelDownloader.Tier.values()) {
            val files = StreamModelDownloader.files(tier)
            assertEquals("${tier.label} 应有模型和 tokens 两个文件", 2, files.size)
            assertTrue(files.any { it.local == "model.int8.onnx" })
            assertTrue(files.any { it.local == "tokens.txt" })
            for (f in files) {
                assertTrue("${tier.label}/${f.local} 大小必须为正", f.bytes > 0)
                assertEquals("${tier.label}/${f.local} sha256 必须是 64 位", 64, f.sha256.length)
            }
        }
    }

    @Test
    fun `基础版比高质量版小得多`() {
        val base = StreamModelDownloader.totalBytes(StreamModelDownloader.Tier.BASE)
        val hq = StreamModelDownloader.totalBytes(StreamModelDownloader.Tier.HQ)
        assertTrue("基础版应显著小于高质量版", base < hq / 4)
    }

    @Test
    fun `两组模型落盘目录不同可共存`() {
        val a = StreamModelDownloader.Tier.BASE.dirName
        val b = StreamModelDownloader.Tier.HQ.dirName
        assertTrue("两组目录必须不同，才能都保留可切换", a != b)
        assertTrue(a.contains("base"))
        assertTrue(b.contains("hq"))
    }

    @Test
    fun `档位枚举可稳定序列化`() {
        // UiPrefs 用 name() 存字符串，这里锁住枚举名字不变
        assertEquals("BASE", StreamModelDownloader.Tier.BASE.name)
        assertEquals("HQ", StreamModelDownloader.Tier.HQ.name)
    }
}
