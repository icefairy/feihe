package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** SenseVoice 下载清单与模型档位契约（纯 JVM，不碰 Android API）。 */
class SenseVoiceDownloaderTest {

    @Test
    fun `下载清单完整且哈希钉死`() {
        val q8 = SenseVoiceDownloader.Tier.Q8
        assertEquals(2, q8.files.size)
        val model = q8.files.first { it.remote == "model_q8.onnx" }
        assertEquals(239_234_164L, model.bytes)
        assertEquals("67e6526e1d936ae0007dedbba9985b15b3b30013a970eec058ffced15058a277", model.sha256)
        val tokens = q8.files.first { it.remote == "tokens.txt" }
        assertEquals(315_894L, tokens.bytes)
        assertEquals(64, tokens.sha256.length)

        val q4 = SenseVoiceDownloader.Tier.Q4
        assertEquals(2, q4.files.size)
        val q4Model = q4.files.first { it.remote == "model_q4.onnx" }
        assertEquals(130_088_746L, q4Model.bytes)
        assertEquals("8a1e2993485d176f5daa1cfc9e802dec62e01a16a7081760238d72fea8029e8a", q4Model.sha256)
        assertEquals(tokens, q4.files.first { it.remote == "tokens.txt" })
        assertTrue(q4.totalBytes < q8.totalBytes)
    }

    @Test
    fun `默认离线模型是 SenseVoice q8 且 q4 可选`() {
        assertEquals("SENSE_VOICE", com.feihe.ime.UiPrefs.OfflineModel.SENSE_VOICE.name)
        assertEquals("SENSE_VOICE_Q4", com.feihe.ime.UiPrefs.OfflineModel.SENSE_VOICE_Q4.name)
        assertEquals("PARAFORMER", com.feihe.ime.UiPrefs.OfflineModel.PARAFORMER.name)
        assertEquals(SenseVoiceDownloader.Tier.Q8, SenseVoiceDownloader.tierOf(com.feihe.ime.UiPrefs.OfflineModel.SENSE_VOICE))
        assertEquals(SenseVoiceDownloader.Tier.Q4, SenseVoiceDownloader.tierOf(com.feihe.ime.UiPrefs.OfflineModel.SENSE_VOICE_Q4))
    }

    @Test
    fun `SenseVoice 与旧 paraformer 体积明显更大`() {
        assertTrue(SenseVoiceDownloader.Tier.Q8.totalBytes > ModelDownloader.totalBytes * 2)
        assertTrue(SenseVoiceDownloader.Tier.Q4.totalBytes > ModelDownloader.totalBytes)
    }

    @Test
    fun `SenseVoice 各档位和流式档位目录都互不冲突`() {
        // dirName 存在且不同，避免切换时误加载对方的模型
        val dirs = listOf(
            *SenseVoiceDownloader.DIR_NAMES.toTypedArray(), "asr",
            StreamModelDownloader.Tier.BASE.dirName,
            StreamModelDownloader.Tier.HQ.dirName,
        )
        assertEquals(dirs.size, dirs.toSet().size)
    }
}
