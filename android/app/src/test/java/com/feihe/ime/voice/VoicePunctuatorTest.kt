package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 句末标点的行为锁。这些断言就是规格——改 [VoicePunctuator] 之前先看它们。
 */
class VoicePunctuatorTest {

    @Test
    fun `空串保持空串`() {
        assertEquals("", VoicePunctuator.punctuate(""))
    }

    @Test
    fun `纯空白保持空串`() {
        assertEquals("", VoicePunctuator.punctuate("   \n "))
    }

    @Test
    fun `普通句子补句号`() {
        assertEquals("今天天气不错。", VoicePunctuator.punctuate("今天天气不错"))
    }

    @Test
    fun `幂等，重复调用不会变成两个句号`() {
        val once = VoicePunctuator.punctuate("今天天气不错")
        assertEquals(once, VoicePunctuator.punctuate(once))
        assertEquals("今天天气不错。", once)
    }

    @Test
    fun `已有的各种标点都不动`() {
        for (t in listOf("你好。", "走不走？", "太好了！", "等等……", "他说：“你好”", "（备注）", "五点半;")) {
            assertEquals("不该改动：$t", t, VoicePunctuator.punctuate(t))
        }
    }

    @Test
    fun `句中有逗号，只在末尾补`() {
        assertEquals("你好，今天天气不错。", VoicePunctuator.punctuate("你好，今天天气不错"))
    }

    @Test
    fun `吗结尾判问号`() {
        assertEquals("你去吗？", VoicePunctuator.punctuate("你去吗"))
    }

    @Test
    fun `呢结尾仍是句号，不当疑问句`() {
        // 「呢」在陈述句里太常见（我在家呢），判成问号是错的。
        // 判成句号只是不够好，不是错——两害相权。
        assertEquals("我在家呢。", VoicePunctuator.punctuate("我在家呢"))
    }

    @Test
    fun `单字不补标点`() {
        assertEquals("好", VoicePunctuator.punctuate("好"))
        assertEquals("嗯", VoicePunctuator.punctuate("嗯"))
    }

    @Test
    fun `两个汉字要补`() {
        assertEquals("你好。", VoicePunctuator.punctuate("你好"))
    }

    @Test
    fun `句尾空白先吃掉再加标点`() {
        assertEquals("你好。", VoicePunctuator.punctuate("你好   "))
    }

    @Test
    fun `纯英文用英文句号`() {
        assertEquals("hello world.", VoicePunctuator.punctuate("hello world"))
        assertEquals("are you ok?", VoicePunctuator.punctuate("are you ok?"))
    }

    @Test
    fun `中英混排用中文标点`() {
        assertEquals("我今天用 main 分支。", VoicePunctuator.punctuate("我今天用 main 分支"))
    }

    // ===== 基于时间戳的句中断句（2026-12-14） =====
    // tokens/timestamps 来自 sherpa 的 OfflineRecognizerResult，一一对应、单位秒。

    @Test
    fun `没有时间戳时回退到句末句号`() {
        assertEquals(
            "今天天气不错。",
            VoicePunctuator.punctuateByPauses("今天天气不错", emptyArray(), floatArrayOf()),
        )
    }

    @Test
    fun `tokens 与 timestamps 长度不符时回退`() {
        // 3 个 token 却只有 2 个时间戳 → 判定不可信，回退到只补句末
        assertEquals(
            "今天天气不错。",
            VoicePunctuator.punctuateByPauses(
                "今天天气不错", arrayOf("今", "天", "天"), floatArrayOf(0.1f, 0.2f),
            ),
        )
    }

    @Test
    fun `语速均匀没有停顿时只补句末句号`() {
        val tokens = arrayOf("今", "天", "天", "气", "不", "错")
        val ts = floatArrayOf(0.2f, 0.4f, 0.6f, 0.8f, 1.0f, 1.2f) // 每字间隔 0.2s，都 < 0.35
        assertEquals("今天天气不错。", VoicePunctuator.punctuateByPauses("今天天气不错", tokens, ts))
    }

    @Test
    fun `中等停顿插逗号`() {
        val tokens = arrayOf("今", "天", "天", "气", "不", "错")
        // gap[4] = 1.3 - 0.8 = 0.5s → 逗号；落在第 5 个字「不」之前（「今天天气」之后）
        val ts = floatArrayOf(0.2f, 0.4f, 0.6f, 0.8f, 1.3f, 1.5f)
        assertEquals("今天天气，不错。", VoicePunctuator.punctuateByPauses("今天天气不错", tokens, ts))
    }

    @Test
    fun `长停顿插句号`() {
        val tokens = arrayOf("今", "天", "天", "气", "不", "错")
        // gap[4] = 1.7 - 0.8 = 0.9s → 句号，同样落在「不」之前
        val ts = floatArrayOf(0.2f, 0.4f, 0.6f, 0.8f, 1.7f, 1.9f)
        assertEquals("今天天气。不错。", VoicePunctuator.punctuateByPauses("今天天气不错", tokens, ts))
    }

    @Test
    fun `token 是词不是字时按比例映射定位停顿点`() {
        // 3 个 token 对应 6 个字（每 token 2 字）。gap[2]=0.7s → 句号，插在第 3 个 token 之前
        val tokens = arrayOf("今天", "天气", "不错")
        val ts = floatArrayOf(0.4f, 0.5f, 1.2f)
        assertEquals("今天天气。不错。", VoicePunctuator.punctuateByPauses("今天天气不错", tokens, ts))
    }

    @Test
    fun `文本已有标点时不重复加工`() {
        val tokens = arrayOf("今", "天", "，", "天", "气", "不", "错")
        val ts = floatArrayOf(0.2f, 0.4f, 0.6f, 1.4f, 1.6f, 1.8f, 2.0f)
        // 已有一个逗号 → 回退到只补句末句号
        assertEquals(
            "今天，天气不错。",
            VoicePunctuator.punctuateByPauses("今天，天气不错", tokens, ts),
        )
    }

    @Test
    fun `疑问句末尾用问号`() {
        val tokens = arrayOf("你", "去", "吗")
        val ts = floatArrayOf(0.2f, 0.4f, 0.6f) // 无停顿
        assertEquals("你去吗？", VoicePunctuator.punctuateByPauses("你去吗", tokens, ts))
    }

    @Test
    fun `幂等 带标点的结果再处理一次不变`() {
        val tokens = arrayOf("今", "天", "天", "气", "不", "错")
        val ts = floatArrayOf(0.2f, 0.4f, 0.6f, 1.1f, 1.3f, 1.5f)
        val once = VoicePunctuator.punctuateByPauses("今天天气不错", tokens, ts)
        assertEquals(once, VoicePunctuator.punctuateByPauses(once, tokens, ts))
    }
}
