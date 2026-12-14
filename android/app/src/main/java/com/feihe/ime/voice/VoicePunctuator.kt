package com.feihe.ime.voice

/**
 * 语音识别结果的「句末补标点」。
 *
 * ## 为什么需要它
 *
 * 第一版内置的是 `paraformer-zh-small`（79 MB，见 `docs/Android-方案.md` §4.1）。
 * 那个模型的输出是**连续无标点字符串**——官方示例：
 *
 * ```
 * 对我做了介绍啊那么我想说的是呢大家如果对我的研究感兴趣呢
 * ```
 *
 * 语音上屏进输入框之后，用户面对的是一整串没有断句的汉字，还得自己回去补标点。
 * 这一步就是把「至少句末有个句号」补上，让结果能直接发出去。
 *
 * ## 设计原则：宁可不加，也不要加错
 *
 * 标点错了比没有标点更烦人——用户会开始怀疑输入法在乱改自己的话。所以这里的
 * 规则**非常保守**：
 *
 * - 只加**句末**一个字符，中间一个逗号都不猜（猜逗号要理解语义，做不到）。
 * - 已经有标点就一个字都不动（幂等，重复调用安全）。
 * - 只有「吗」判疑问句，用「？」。**「呢」不判**——"我在家呢" 是陈述句，
 *   判成问号是错的；"你呢" 判成句号只是不够好，不是错。两害相权取其轻。
 * - 单字不加（"好" → "好。" 很奇怪）。
 *
 * ## 以后能不能换成小模型
 *
 * 能做，但现成的都不小：sherpa-onnx 唯一的中文标点模型是 CT-Transformer，
 * fp32 **280.7 MB**，int8 版本在 ModelScope 上没有。想用小模型只能自己训一个
 * 字符级的（1–3 MB 量级），这需要标点语料，本机网络下不动。见方案文档 §4.6。
 */
object VoicePunctuator {

    /**
     * 「已经算有标点」的字符。命中就整个跳过。
     *
     * 放进来的是**句末可能出现**的那些：句号问号叹号省略号分号冒号顿号逗号，
     * 以及各种收尾的括号引号。收尾引号尤其重要——`他问：“你好”` 不能再补句号。
     */
    private const val ENDINGS = "。！？!?.…；;：:、，,）)】》」』\"'”’～~"

    /** 有没有汉字。有汉字走中文标点，纯 ASCII 走英文标点。 */
    private val CJK = Regex("[\\u3400-\\u4dbf\\u4e00-\\u9fff]")

    // ===== 基于语音停顿的句中断句（2026-12-14） =====
    // paraformer 的识别结果除了 text 还带 tokens + timestamps（每个 token 的结束时刻，秒）。
    // 真人说话时句读处会有明显停顿，这个停顿是比「猜语义」可靠得多的断句信号：
    // 相邻 token 结束时刻的间隔远大于平常语速 → 那里大概率是个逗号或句号。
    // 没有时间戳（或长度对不上）时安全回退到 punctuate()，只补句末。

    /** 间隔超过这个值（秒）算「中等停顿」→ 逗号。正常说话每字约 0.15~0.25s。 */
    private const val GAP_COMMA = 0.35f

    /** 间隔超过这个值（秒）算「长停顿」→ 句号。 */
    private const val GAP_PERIOD = 0.70f

    /** 一串话最多插几个标点，防止时间戳异常时把文本切碎。 */
    private const val MAX_INSERTIONS = 12

    /**
     * 按 token 间的时间停顿给识别结果加句读，最后照例补句末标点。
     *
     * 纯函数、不碰 Android API，能在 JVM 单测里跑。加错标点的后果比没标点更烦人，
     * 所以下面几条保守策略一个都不能省：
     * - 时间戳缺失 / 与 tokens 数量不符 → 回退 [punctuate]（只补句末）。
     * - 文本里已经有标点 → 回退 [punctuate]（模型自己出了标点，别重复加工）。
     * - 停顿点按 token 的字符占比映射到原文本位置，token 是词（多字）也能定位。
     * - 标点只插在两个 token 之间，绝不插到开头/末尾或已有标点旁边。
     *
     * @param raw 识别出的原文（通常是连续无标点的汉字串）
     * @param tokens sherpa `OfflineRecognizerResult.tokens`，与 timestamps 一一对应
     * @param timestamps 每个 token 的结束时刻（秒），与 tokens 等长
     */
    fun punctuateByPauses(raw: String, tokens: Array<String>, timestamps: FloatArray): String {
        val text = raw.trimEnd()
        if (text.isEmpty()) return text

        // 已有标点（包括句末）就不猜了——幂等，也避免模型自带标点时被切碎
        if (ENDINGS.any { it in text }) return punctuate(text)
        // 时间戳不可信，安全回退
        if (tokens.isEmpty() || timestamps.size != tokens.size) return punctuate(text)

        // 清洗 token：去掉 sherpa 的词首空格标记 ▁、特殊标签 <...>、BPE 后缀 @@，
        // 只数「真正会在文本里出现的字符」，用于把 token 序号映射到字符位置。
        val lengths = tokens.map { cleanTokenLength(it) }
        val totalChars = lengths.sum()
        if (totalChars <= 0) return punctuate(text)

        data class Insert(val pos: Int, val mark: String)

        val inserts = ArrayList<Insert>()
        var acc = 0
        // gap[i] = 第 i 个 token 结束 - 第 i-1 个 token 结束；停顿发生在第 i 个 token 之前
        for (i in 1 until timestamps.size) {
            acc += lengths[i - 1]
            val gap = timestamps[i] - timestamps[i - 1]
            val mark = when {
                gap >= GAP_PERIOD -> "。"
                gap >= GAP_COMMA -> "，"
                else -> null
            }
            if (mark != null) {
                // 按比例定位：前 i 个 token 占的字符数 / 总字符数 × 文本长度
                val pos = (acc.toFloat() / totalChars * text.length).toInt()
                    .coerceIn(1, text.length - 1)
                if (text[pos - 1] !in ENDINGS && text[pos] !in ENDINGS) {
                    inserts.add(Insert(pos, mark))
                }
            }
            if (inserts.size >= MAX_INSERTIONS) break
        }
        if (inserts.isEmpty()) return punctuate(text)

        // 从后往前插，前面的下标不会因插入而错位
        val sb = StringBuilder(text)
        for (ins in inserts.asReversed()) sb.insert(ins.pos, ins.mark)
        // 句中已经插过句号，句末照例由 punctuate 收尾（幂等、疑问句判问号）
        return punctuate(sb.toString())
    }

    /** token 里真正对应文本字符的个数（去掉 ▁ / <...> / @@ 等标记）。 */
    private fun cleanTokenLength(token: String): Int {
        var n = 0
        var i = 0
        while (i < token.length) {
            val c = token[i]
            when {
                c == '▁' || c.isWhitespace() -> { /* 空格标记，不计 */ }
                c == '<' -> {
                    // <unk> / <s> 之类的标签整体跳过
                    val end = token.indexOf('>', i)
                    i = if (end >= 0) end else token.length - 1
                }
                c == '@' && i + 1 < token.length && token[i + 1] == '@' -> i++ // @@ 后缀，跳过两个
                else -> n++
            }
            i++
        }
        return n
    }

    /**
     * 给一句话补句末标点。已经合规的原样返回。
     *
     * 纯函数：不碰任何 Android API，所以能在普通 JVM 单测里跑。
     */
    fun punctuate(raw: String): String {
        val text = raw.trimEnd()
        if (text.isEmpty()) return text

        // 已经有标点：一个字符都不动。这条让函数幂等，重复调用不会变成「。。」
        if (ENDINGS.indexOf(text.last()) >= 0) return text

        // 单字不加。「好」「嗯」后面跟句号在聊天里显得很怪。
        if (text.length == 1) return text

        val question = isQuestion(text)
        return text + when {
            CJK.containsMatchIn(text) -> if (question) "？" else "。"
            else -> if (question) "?" else "."
        }
    }

    /**
     * 是不是疑问句。
     *
     * 只认「吗」：它是疑问句最硬的标志，几乎不会出现在陈述句末。
     * 别的都太暧昧——「呢」在陈述句里很常见（"我在家呢"），「吧」是祈使
     * （"走吧"），疑问代词（什么/怎么）一般在句中不在句末。
     */
    private fun isQuestion(text: String): Boolean = text.endsWith("吗")
}
