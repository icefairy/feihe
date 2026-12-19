package com.feihe.ime.voice

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * AI 纠错纯逻辑单测（不碰 Android / 网络 / NativeEngine）。
 *
 * 覆盖：提示词约束、请求 JSON 转义、响应 content 提取、失败回落。
 */
class AiCorrectTest {

    // ── 提示词 ────────────────────────────────────────────────────────

    @Test
    fun systemPrompt_钉死只改错字和标点不改原意() {
        val p = AiCorrect.SYSTEM_PROMPT
        assertTrue("要说明输入来自本地 ASR", p.contains("语音识别"))
        assertTrue("要允许改错别字", p.contains("错别字"))
        assertTrue("要提标点", p.contains("标点"))
        assertTrue("必须约束只返回文本", p.contains("只输出") || p.contains("不要输出任何"))
        assertTrue("必须禁止解释", p.contains("解释") || p.contains("说明"))
    }

    @Test
    fun userPrompt_把原文放在明确标记之间() {
        val p = AiCorrect.userPrompt("今天天气不错")
        assertTrue(p.contains("今天天气不错"))
        assertTrue(p.contains("<文本>") && p.contains("</文本>"))
    }

    // ── 请求 JSON ─────────────────────────────────────────────────────

    @Test
    fun buildRequestJson_正确填写模型和消息() {
        val json = AiCorrect.buildRequestJson("Qwen/Qwen2.5-7B-Instruct", "sys", "usr")
        assertTrue(json.contains("\"model\":\"Qwen/Qwen2.5-7B-Instruct\""))
        assertTrue(json.contains("\"role\":\"system\""))
        assertTrue(json.contains("\"role\":\"user\""))
        assertTrue(json.contains("\"stream\":false"))
    }

    @Test
    fun jsonEscape_处理引号反斜杠换行和制表符() {
        assertEquals(
            "a\\\"b\\\\c\\nd\\te",
            AiCorrect.jsonEscape("a\"b\\c\nd\te"),
        )
    }

    @Test
    fun jsonEscape_转义控制字符() {
        assertEquals("a\\u0001b", AiCorrect.jsonEscape("a\u0001b"))
    }

    // ── 响应解析 ──────────────────────────────────────────────────────

    @Test
    fun extractContent_从choices第一条取content() {
        val json = """{"choices":[{"message":{"role":"assistant","content":"今天天气不错。"}}]}"""
        assertEquals("今天天气不错。", AiCorrect.extractContent(json))
    }

    @Test
    fun extractContent_去掉模型爱加的引号和首行标题() {
        val json = """{"choices":[{"message":{"content":"纠错后：今天天气不错。"}}]}"""
        assertEquals("今天天气不错。", AiCorrect.extractContent(json))
    }

    @Test
    fun extractContent_响应无choices时返回null() {
        assertEquals(null, AiCorrect.extractContent("""{"error":{"message":"no model"}}"""))
        assertEquals(null, AiCorrect.extractContent("not json"))
    }

    @Test
    fun extractContent_空content返回null() {
        val json = """{"choices":[{"message":{"content":"   "}}]}"""
        assertEquals(null, AiCorrect.extractContent(json))
    }

    // ── 失败回落（纯逻辑）──────────────────────────────────────────────

    @Test
    fun decideResult_空结果回落原文() {
        val r = AiCorrect.decideResult("原文", null)
        assertEquals("原文", r.text)
        assertEquals(false, r.changed)
    }

    @Test
    fun decideResult_结果等于原文不算改动() {
        val r = AiCorrect.decideResult("原文", "原文")
        assertEquals(false, r.changed)
    }

    @Test
    fun decideResult_有改动时记录原文和可撤销() {
        val r = AiCorrect.decideResult("原文", "原文。")
        assertEquals("原文。", r.text)
        assertEquals(true, r.changed)
        assertEquals("原文", r.original)
    }
}
