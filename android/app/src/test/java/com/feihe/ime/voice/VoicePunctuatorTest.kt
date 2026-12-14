package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 句末标点 + 按语音停顿断句的行为锁。这些断言就是规格——改 [VoicePunctuator] 之前先看它们。
 */
class VoicePunctuatorTest {

    // ===== 句末标点（不变）=====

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

    // ===== 按语音停顿断句（2026-12-14，替代失效的时间戳方案） =====
    // paraformer 不产出 timestamps，改由逐帧音量检测停顿；VoiceRecorder 把
    // 停顿在语音里的时间占比(Pause.at, 0..1)和时长(Pause.seconds)交给这里。

    private val sentence = "今天天气不错然后我们一起去吃饭" // 15 字

    @Test
    fun `没有停顿只补句末句号`() {
        assertEquals(
            "今天天气不错。",
            VoicePunctuator.punctuateByBreaks("今天天气不错", emptyList()),
        )
    }

    @Test
    fun `中等停顿插逗号`() {
        // at=6/15 → 落在「不错」之后；0.6s 属中等停顿 → 逗号
        val pauses = listOf(VoicePunctuator.Pause(6f / 15, 0.6f))
        assertEquals(
            "今天天气不错，然后我们一起去吃饭。",
            VoicePunctuator.punctuateByBreaks(sentence, pauses),
        )
    }

    @Test
    fun `长停顿也只插逗号 句末才是句号`() {
        val pauses = listOf(VoicePunctuator.Pause(6f / 15, 1.2f))
        assertEquals(
            "今天天气不错，然后我们一起去吃饭。",
            VoicePunctuator.punctuateByBreaks(sentence, pauses),
        )
    }

    @Test
    fun `多处停顿都插逗号`() {
        val pauses = listOf(
            VoicePunctuator.Pause(6f / 15, 0.6f),   // 「不错」后
            VoicePunctuator.Pause(10f / 15, 1.1f),  // 「我们」后
        )
        assertEquals(
            "今天天气不错，然后我们，一起去吃饭。",
            VoicePunctuator.punctuateByBreaks(sentence, pauses),
        )
    }

    @Test
    fun `太短的停顿忽略`() {
        val pauses = listOf(VoicePunctuator.Pause(6f / 15, 0.2f))
        assertEquals(sentence + "。", VoicePunctuator.punctuateByBreaks(sentence, pauses))
    }

    @Test
    fun `文本已有标点时不重复加工`() {
        // 已有逗号 → 回退到只补句末，整段不再按停顿切碎
        assertEquals(
            "今天，天气不错。",
            VoicePunctuator.punctuateByBreaks("今天，天气不错", listOf(VoicePunctuator.Pause(0.5f, 1f))),
        )
    }

    @Test
    fun `停顿位置在开头被夹到不越界`() {
        // at=0 → 夹到第 1 个字之后，绝不在文本最前面插标点
        val result = VoicePunctuator.punctuateByBreaks("今天天气不错", listOf(VoicePunctuator.Pause(0f, 0.6f)))
        assertEquals("今，天天气不错。", result)
    }

    @Test
    fun `疑问句末尾仍用问号`() {
        // at=3/7 → 「你今天」之后插逗号，句末「吗」由 punctuate 判问号
        val pauses = listOf(VoicePunctuator.Pause(3f / 7, 0.6f))
        assertEquals(
            "你今天，去吃饭吗？",
            VoicePunctuator.punctuateByBreaks("你今天去吃饭吗", pauses),
        )
    }

    @Test
    fun `句末停顿不会插出连续标点`() {
        // at 接近 1 → 夹到最后一个字前，不能出现「，，」或「，。」
        val result = VoicePunctuator.punctuateByBreaks("今天天气不错", listOf(VoicePunctuator.Pause(0.99f, 1.2f)))
        assert(!result.contains("，，") && !result.contains("，。")) { "出现连续标点：$result" }
    }

    @Test
    fun `幂等 带标点的结果再处理一次不变`() {
        val pauses = listOf(VoicePunctuator.Pause(6f / 15, 0.9f))
        val once = VoicePunctuator.punctuateByBreaks(sentence, pauses)
        assertEquals(once, VoicePunctuator.punctuateByBreaks(once, pauses))
    }

    @Test
    fun `最多插入标点数有上限，防异常切碎`() {
        // 大量停顿落在句中，插入数必须被 MAX_BREAKS 卡住（相邻位置还会去重）
        val pauses = (1..20).map { VoicePunctuator.Pause(it / 21f, 0.6f) }
        val result = VoicePunctuator.punctuateByBreaks(sentence, pauses)
        val inserted = result.length - sentence.length - 1 // 减去句末标点
        assert(inserted in 1..VoicePunctuator.MAX_BREAKS) { "插入数越界：$inserted" }
    }
}
