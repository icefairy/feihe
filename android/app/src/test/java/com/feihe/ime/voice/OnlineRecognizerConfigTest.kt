package com.feihe.ime.voice

import com.k2fsa.sherpa.onnx.EndpointRule
import com.k2fsa.sherpa.onnx.OnlineModelConfig
import com.k2fsa.sherpa.onnx.OnlineRecognizerConfig
import com.k2fsa.sherpa.onnx.OnlineZipformer2CtcModelConfig
import com.k2fsa.sherpa.onnx.getModelConfig
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 流式识别配置的 ABI 契约测试。
 *
 * 这些 data class 的**字段名/顺序**被 JNI 层按名字反射读取（见 vendored
 * OnlineRecognizer.kt 头注释），写错一个字运行期就是 UnsatisfiedLinkError
 * 或读不到字段。JVM 单测不需要 native 库就能锁住这个契约。
 *
 * 同时验证官方工厂 [getModelConfig] 能给出完整的 zipformer2-ctc 配置——
 * 这是飞鹤流式方案要用的模型类型（轻量 int8，26MB 量级）。
 */
class OnlineRecognizerConfigTest {

    @Test
    fun `默认流式配置可构造且字段是 JNI 期望的名字`() {
        val c = OnlineRecognizerConfig()
        assertEquals("greedy_search", c.decodingMethod)
        assertTrue(c.enableEndpoint)
        assertEquals(4, c.maxActivePaths)
        assertNotNull(c.featConfig)
        assertNotNull(c.modelConfig)
        assertNotNull(c.endpointConfig)
        // 端点规则的三个字段（JNI 按名字读）
        assertEquals(2.4f, c.endpointConfig.rule1.minTrailingSilence)
        assertEquals(1.4f, c.endpointConfig.rule2.minTrailingSilence)
        assertEquals(20.0f, c.endpointConfig.rule3.minUtteranceLength)
    }

    @Test
    fun `zipformer2-ctc 轻量中文模型 配置完整`() {
        // type=15: sherpa-onnx-streaming-zipformer-small-ctc-zh-int8-2025-04-01
        val m: OnlineModelConfig? = getModelConfig(15)
        assertNotNull(m)
        assertTrue(m!!.zipformer2Ctc.model.endsWith("model.int8.onnx"))
        assertTrue(m.tokens.endsWith("tokens.txt"))
        assertEquals("", m.modelType) // CTC 模型不需要 modelType
    }

    @Test
    fun `更大的 zipformer2-ctc 中文模型 配置完整`() {
        // type=17: sherpa-onnx-streaming-zipformer-ctc-zh-int8-2025-06-30
        val m = getModelConfig(17)
        assertNotNull(m)
        assertTrue(m!!.zipformer2Ctc.model.contains("zipformer-ctc-zh-int8"))
        assertTrue(m.tokens.isNotEmpty())
    }

    @Test
    fun `飞鹤构造的流式 modelConfig 字段正确`() {
        // 模拟 VoiceEngine 将来的构造方式：只填 zipformer2Ctc + tokens
        val model = OnlineModelConfig(
            zipformer2Ctc = OnlineZipformer2CtcModelConfig(model = "asr/stream/model.int8.onnx"),
            tokens = "asr/stream/tokens.txt",
            numThreads = 2,
            provider = "cpu",
        )
        assertEquals("asr/stream/model.int8.onnx", model.zipformer2Ctc.model)
        assertEquals("asr/stream/tokens.txt", model.tokens)
        assertEquals(2, model.numThreads)
        assertEquals("cpu", model.provider)
        // transducer/paraformer 留空的默认配置不能误填
        assertEquals("", model.transducer.encoder)
        assertEquals("", model.paraformer.encoder)
    }

    @Test
    fun `端点规则构造`() {
        val r = EndpointRule(true, 1.0f, 2.0f)
        assertTrue(r.mustContainNonSilence)
        assertEquals(1.0f, r.minTrailingSilence)
        assertEquals(2.0f, r.minUtteranceLength)
    }
}
