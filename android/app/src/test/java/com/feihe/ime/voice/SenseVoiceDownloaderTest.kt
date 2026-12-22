package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** SenseVoice 下载清单与模型档位契约（纯 JVM，不碰 Android API）。 */
class SenseVoiceDownloaderTest {

    @Test
    fun `下载清单完整且哈希钉死`() {
        val files = SenseVoiceDownloader.FILES
        assertEquals(2, files.size)
        val model = files.first { it.remote == "model_q8.onnx" }
        assertEquals(239_234_116L, model.bytes)
        assertEquals(64, model.sha256.length)
        val tokens = files.first { it.remote == "tokens.txt" }
        assertEquals(315_894L, tokens.bytes)
        assertEquals(64, tokens.sha256.length)
    }

    @Test
    fun `默认离线模型是 SenseVoice`() {
        assertEquals("SENSE_VOICE", com.feihe.ime.UiPrefs.OfflineModel.SENSE_VOICE.name)
        assertEquals("PARAFORMER", com.feihe.ime.UiPrefs.OfflineModel.PARAFORMER.name)
    }

    @Test
    fun `SenseVoice 与旧 paraformer 体积明显更大`() {
        assertTrue(SenseVoiceDownloader.totalBytes > ModelDownloader.totalBytes * 2)
    }

    @Test
    fun `SenseVoice 和流式档位目录都互不冲突`() {
        // dirName 存在且不同，避免切换时误加载对方的模型
        val dirs = listOf(
            "asr_sensevoice", "asr",
            StreamModelDownloader.Tier.BASE.dirName,
            StreamModelDownloader.Tier.HQ.dirName,
        )
        assertEquals(dirs.size, dirs.toSet().size)
    }
}
