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
     * 2026-12-22 收紧（用户反馈「有时错字很多、一小段完全不准」）：
     * 旧版要求「补回明显漏字」且允许「合理使用标点」，实际放出了删字、增字、
     * 整段改写的口子——实测出现过 24 字被改写成 20 字、丢失「项目/推广」
     * 关键信息。新版把权限压到最小：**只改同音错字 + 补标点**，严禁删增字。
     * 本地小模型认错的字，7B 模型仍可能纠不回来，但至少不会把对的内容改错。
     */
    const val SYSTEM_PROMPT =
        "你是中文语音输入纠错器。输入是离线小模型对中文口语的逐字识别，可能有同音错字，也可能没加标点。\n" +
            "只做两件事：\n" +
            "1. 把结合上下文能唯一确定的同音错字改成正确汉字；拿不准就照抄。\n" +
            "2. 在语义停顿处补逗号、句末补句号/问号/叹号。\n" +
            "严禁删字、增字（标点除外）、改数字、润色、改写句子、改专有名词。\n" +
            "输出时逐字对照输入，除改错字和补标点外每个字都必须留在原位。只输出文本本身。"

    /**
     * 用户消息：把原文序列化成 JSON 数组字符串（如 `["今天天气不错"]`）。
     *
     * 比 `<文本>` 标记更抗提示注入：原文里的引号、尖括号、换行都被转义成
     * 数据字面量，模型不会把识别内容误当成指令或结构边界。
     */
    fun userPrompt(text: String): String = "[\"${jsonEscape(text)}\"]"

    /** 构造 OpenAI 兼容的 chat/completions 请求体。temperature 钉 0，减少随机发挥。 */
    fun buildRequestJson(model: String, system: String, user: String): String =
        "{\"model\":\"${jsonEscape(model)}\"," +
            "\"messages\":[" +
            "{\"role\":\"system\",\"content\":\"${jsonEscape(system)}\"}," +
            "{\"role\":\"user\",\"content\":\"${jsonEscape(user)}\"}" +
            "]," +
            "\"stream\":false,\"temperature\":0.0,\"top_p\":1.0}"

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
     * 结果取舍 + 结构守卫：只允许「补标点」与「少量同音错字等长替换」，
     * 其它一律回落原文——AI 纠错失败必须静默，绝不能把对的句子改坏。
     *
     * 判据（去标点后的字序列）：长度必须完全一致（禁止任何删字/增字/补漏字），
     * 逐位不同的字数 ≤ max(2, 字数×10%)，新增标点 ≤ min(6, max(2, 字数/5))。
     * 大道至简：同音错字本来就是一字换一字，等长逐位比较顺带挡掉了
     * 「insert+delete 抵消」和「整段改写」。
     */
    fun decideResult(original: String, corrected: String?): VoiceCorrect.Result {
        val text = if (corrected.isNullOrBlank() || !isSafeCorrection(original, corrected)) {
            original
        } else {
            corrected
        }
        return VoiceCorrect.Result(original = original, text = text)
    }

    /** 去标点后逐位比较，判断这次纠错是否落在「只改错字+补标点」的安全边界内。 */
    fun isSafeCorrection(original: String, corrected: String): Boolean {
        val a = stripPunctuation(original)
        val b = stripPunctuation(corrected)
        if (a.isEmpty() || a.length != b.length) return false
        var replaced = 0
        for (i in a.indices) if (a[i] != b[i]) replaced++
        if (replaced > maxOf(2, a.length / 10)) return false
        val added = corrected.count { it in PUNCTUATION } - original.count { it in PUNCTUATION }
        return added in 0..minOf(6, maxOf(2, a.length / 5))
    }

    private fun stripPunctuation(s: String): String = buildString(s.length) {
        for (c in s) if (c !in PUNCTUATION) append(c)
    }

    private val PUNCTUATION = setOf(
        '，', '。', '！', '？', '、', '；', '：', '…', '～',
        ',', '.', '!', '?', ';', ':',
    )
}
