package com.feihe.ime.voice

import kotlin.math.abs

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
 * - [punctuate] 只加**句末**一个字符；[punctuateByBreaks] 额外按语音停顿在句中
 *   加逗号（停顿是声学层的真实信号，不是猜语义）。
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

    // ===== 按语音停顿的句中断句（2026-12-14，替代失效的 timestamps 方案） =====
    // 实测：内置 paraformer 的 ONNX 只有 logits/token_num 两个输出，不产出时间戳，
    // OfflineRecognizerResult.timestamps 恒为空 → 基于 token 间隔的断句永远回退。
    // 改由逐帧音量检测句中停顿（VoiceWave.detectPauses），停顿位置按语音时间占比
    // 映射到文本字符位置——paraformer 无时间戳，这是唯一可得的定位信号。

    /** 停顿时长 ≥ 这个（秒）才算句中断点 → 插逗号。短于此的多半是换气。 */
    private const val GAP_COMMA = 0.5f

    /** 一串话最多插几个逗号，防止异常切碎。 */
    const val MAX_BREAKS = 10

    /** 语音停顿。at=句中位置占比 0..1，seconds=停顿时长。 */
    data class Pause(val at: Float, val seconds: Float)

    /**
     * 按语音停顿给识别结果加逗号，句末标点照例由 [punctuate] 补（句号/问号）。
     *
     * 长停顿和短停顿都只插逗号——用户要的就是「中间有逗号」，不在句中猜句号。
     * 纯函数、不碰 Android API，能在 JVM 单测里跑。保守策略：
     * - 停顿太短 → 忽略；已有标点 → 回退 [punctuate]，整段不再切碎。
     * - 位置按占比映射到字符，夹到 [1, length-1]，绝不插到开头或已有标点旁。
     * - 相邻太近的插入点去重，最多插 [MAX_BREAKS] 个。
     *
     * @param raw 识别出的原文（通常是连续无标点的汉字串）
     * @param pauses [VoiceWave.detectPauses] 检出的停顿
     */
    fun punctuateByBreaks(raw: String, pauses: List<Pause>): String {
        val text = raw.trimEnd()
        if (text.isEmpty()) return text
        if (ENDINGS.any { it in text }) return punctuate(text)
        if (text.length < 3) return punctuate(text)

        val positions = ArrayList<Int>()
        for (p in pauses) {
            if (p.seconds < GAP_COMMA) continue
            val pos = (p.at * text.length).toInt().coerceIn(1, text.length - 1)
            // 相邻位置去重：同一个停顿簇只插一个逗号
            if (positions.any { abs(it - pos) <= 1 }) continue
            positions.add(pos)
            if (positions.size >= MAX_BREAKS) break
        }
        if (positions.isEmpty()) return punctuate(text)

        val sb = StringBuilder(text)
        for (pos in positions.sortedDescending()) {
            if (sb[pos - 1] !in ENDINGS && sb[pos] !in ENDINGS) sb.insert(pos, '，')
        }
        return punctuate(sb.toString())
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
