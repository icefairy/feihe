package com.feihe.ime.voice

/**
 * AI 纠错的**纯逻辑**：提示词、请求 JSON、响应解析、结果取舍。
 *
 * 这里刻意不碰 Android API、不碰网络、不碰 `org.json`（那玩意在 JVM 单测里是
 * android.jar 的 stub，一调就抛 "not mocked"）。网络层在 [AiCorrectClient]，
 * 本文件所有函数都能在普通 JVM 单测里直接跑。
 */
object AiCorrect {

    /**
     * 系统提示词。
     *
     * 要点：
     * - 明确输入来自本地 ASR，模型才知道该纠什么（同音误识别为主）。
     * - **只改错字和标点，不改原意、不扩写、不删减**——这是输入法场景的硬约束：
     *   用户说一句"明天下午三点开会"，模型要是"润色"成长篇，属于帮倒忙。
     * - **只输出文本本身**，不然 `choices[0].message.content` 里会带"纠错后："
     *   这种前缀，上屏就成了又一句废话（[extractContent] 再做一道兜底清理）。
     */
    const val SYSTEM_PROMPT =
        "你是一个中文语音输入纠错助手。下面<文本>里的内容来自本地语音识别（ASR）小模型，" +
            "它可能出现错别字、同音误识别、漏字、断句和标点缺失。" +
            "请在保持原意和原用词的前提下：\n" +
            "1. 只修正明显的错别字和同音误识别；\n" +
            "2. 合理使用逗号、句号、问号、感叹号等标点，让文本符合日常口语场景；\n" +
            "3. 不要改变人名、地名、专有名词和数字，不要改写句子结构，不要扩写或删减内容。\n" +
            "只输出纠错后的文本本身，不要输出任何解释、说明、引号、前后缀或额外文字。"

    /** 用户消息：把原文放进明确标记之间，避免模型把它当成指令。 */
    fun userPrompt(text: String): String = "<文本>\n$text\n</文本>"

    /** 构造 OpenAI 兼容的 chat/completions 请求体。 */
    fun buildRequestJson(model: String, system: String, user: String): String =
        "{\"model\":\"${jsonEscape(model)}\"," +
            "\"messages\":[" +
            "{\"role\":\"system\",\"content\":\"${jsonEscape(system)}\"}," +
            "{\"role\":\"user\",\"content\":\"${jsonEscape(user)}\"}" +
            "]," +
            "\"stream\":false}"

    /**
     * JSON 字符串转义。控制字符一律写成 `\uXXXX`，避免模型返回的文本里带
     * 裸换行把整个请求体撕成非法 JSON。
     */
    fun jsonEscape(s: String): String = buildString(s.length + 8) {
        for (ch in s) {
            when (ch) {
                '"' -> append("\\\"")
                '\\' -> append("\\\\")
                '\n' -> append("\\n")
                '\r' -> append("\\r")
                '\t' -> append("\\t")
                '\b' -> append("\\b")
                '\u000C' -> append("\\f")
                else -> if (ch.code < 0x20) {
                    append("\\u")
                    append(ch.code.toString(16).padStart(4, '0'))
                } else {
                    append(ch)
                }
            }
        }
    }

    /**
     * 从 chat/completions 响应里取出 `choices[0].message.content`。
     *
     * 不引 JSON 库（JVM 单测环境没有），用最小的字符串扫描：找到 `"content"` 键，
     * 取它后面第一个合法的 JSON 字符串字面量，再反转义。响应结构异常一律返回 null，
     * 由调用方回落原文——**AI 纠错失败必须静默**，绝不能把 JSON 片段上屏。
     */
    fun extractContent(json: String): String? {
        val key = "\"content\""
        var from = 0
        while (true) {
            val at = json.indexOf(key, from)
            if (at < 0) return null
            var p = at + key.length
            while (p < json.length && json[p].isWhitespace()) p++
            if (p < json.length && json[p] == ':') {
                p++
                while (p < json.length && json[p].isWhitespace()) p++
                if (p < json.length && json[p] == '"') {
                    val raw = readString(json, p) ?: return null
                    val text = unescape(raw).trim()
                    if (text.isEmpty()) return null
                    return clean(text)
                }
            }
            from = at + key.length
        }
    }

    /** 读从 [start]（指向开引号）开始的一个 JSON 字符串，返回含引号的原始片段。 */
    private fun readString(json: String, start: Int): String? {
        var i = start + 1
        var escaped = false
        while (i < json.length) {
            val c = json[i]
            if (escaped) {
                escaped = false
            } else if (c == '\\') {
                escaped = true
            } else if (c == '"') {
                return json.substring(start, i + 1)
            }
            i++
        }
        return null
    }

    /** JSON 字符串值反转义（够用即可：转义序列都在 [jsonEscape] 里产生）。 */
    private fun unescape(s: String): String {
        val inner = s.substring(1, s.length - 1)
        val out = StringBuilder(inner.length)
        var i = 0
        while (i < inner.length) {
            val c = inner[i]
            if (c != '\\' || i + 1 >= inner.length) {
                out.append(c)
                i++
                continue
            }
            when (val n = inner[i + 1]) {
                '"' -> out.append('"')
                '\\' -> out.append('\\')
                '/' -> out.append('/')
                'n' -> out.append('\n')
                'r' -> out.append('\r')
                't' -> out.append('\t')
                'b' -> out.append('\b')
                'f' -> out.append('\u000C')
                'u' -> {
                    if (i + 5 < inner.length) {
                        val hex = inner.substring(i + 2, i + 6)
                        val code = hex.toIntOrNull(16)
                        if (code != null) {
                            out.append(code.toChar())
                            i += 5
                        } else {
                            out.append(n)
                        }
                    } else {
                        out.append(n)
                    }
                }
                else -> out.append(n)
            }
            i += 2
        }
        return out.toString()
    }

    /** 兜底清掉模型爱加的"纠错后："和包裹引号。 */
    private fun clean(text: String): String {
        var s = text.trim()
        val prefixes = listOf("纠错后：", "纠错后:", "纠正后：", "纠正后:", "修正后：", "修正后:", "结果：", "结果:")
        var changed = true
        while (changed) {
            changed = false
            for (p in prefixes) {
                if (s.startsWith(p)) {
                    s = s.removePrefix(p).trim()
                    changed = true
                }
            }
        }
        if (s.length >= 2) {
            val a = s.first()
            val b = s.last()
            if ((a == '"' && b == '"') || (a == '「' && b == '」') || (a == '\'' && b == '\'')) {
                s = s.substring(1, s.length - 1).trim()
            }
        }
        return s
    }

    /**
     * 结果取舍：空结果 / 与原文字相同都视为"没改"，调用方据此**不留撤销入口**。
     * 失败一律回落原文，保证开启 AI 纠错也不会让语音输入变得不可用。
     */
    fun decideResult(original: String, corrected: String?): VoiceCorrect.Result {
        val text = if (corrected.isNullOrBlank()) original else corrected
        return VoiceCorrect.Result(original = original, text = text)
    }
}
