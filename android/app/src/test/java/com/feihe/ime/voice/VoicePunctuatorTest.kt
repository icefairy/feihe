package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 句末标点 + 分段拼接的行为锁。这些断言就是规格——改 [VoicePunctuator] 之前先看它们。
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

    // ===== 按停顿分段拼接（2026-12-14，替代失效的占比定位方案） =====
    // paraformer 不产出时间戳，且识别字数≠说话字数，按时间占比定位必然错位。
    // 正解：在静音中点切开原始音频，各段独立识别，段间直接拼逗号。
    // VoiceRecorder 把每段的识别文本按顺序列成 List 传进来。

    @Test
    fun `单段只补句末标点`() {
        assertEquals(
            "今天天气不错。",
            VoicePunctuator.punctuateSegments(listOf("今天天气不错")),
        )
    }

    @Test
    fun `两段之间拼逗号 句末补句号`() {
        assertEquals(
            "测试一下语音输入，能不能自动加标点符号。",
            VoicePunctuator.punctuateSegments(listOf("测试一下语音输入", "能不能自动加标点符号")),
        )
    }

    @Test
    fun `多段按顺序拼逗号`() {
        assertEquals(
            "今天天气不错，然后我们吃饭，都挺好。",
            VoicePunctuator.punctuateSegments(listOf("今天天气不错", "然后我们吃饭", "都挺好")),
        )
    }

    @Test
    fun `末段是问句用问号`() {
        assertEquals(
            "你好，你吃饭了吗？",
            VoicePunctuator.punctuateSegments(listOf("你好", "你吃饭了吗")),
        )
    }

    @Test
    fun `空段被过滤掉`() {
        // 静音段可能识别成空串，拼之前丢掉，不能留下「，」空位
        assertEquals(
            "今天天气不错，然后我们吃饭。",
            VoicePunctuator.punctuateSegments(listOf("今天天气不错", "", "然后我们吃饭", "  ")),
        )
    }

    @Test
    fun `全空段返回空串`() {
        assertEquals("", VoicePunctuator.punctuateSegments(listOf("", "  ")))
        assertEquals("", VoicePunctuator.punctuateSegments(emptyList()))
    }

    @Test
    fun `单段已有标点时不重复加工`() {
        assertEquals("你好。", VoicePunctuator.punctuateSegments(listOf("你好。")))
    }

    @Test
    fun `段内已有标点时不额外插逗号`() {
        // 某段自己带标点（模型偶尔出），拼逗号时不再重复插，只在句末补一次
        assertEquals(
            "你好，今天天气不错。",
            VoicePunctuator.punctuateSegments(listOf("你好", "今天天气不错。")),
        )
    }

    @Test
    fun `幂等 拼好的结果再处理一次不变`() {
        val once = VoicePunctuator.punctuateSegments(listOf("今天天气不错", "然后我们吃饭"))
        assertEquals(once, VoicePunctuator.punctuateSegments(listOf(once)))
    }
}
