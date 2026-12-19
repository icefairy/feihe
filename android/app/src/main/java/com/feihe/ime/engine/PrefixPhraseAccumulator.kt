package com.feihe.ime.engine

/**
 * 连续前缀选单字 → 自动合成自造词的状态机。
 *
 * ## 为什么需要它
 *
 * 飞鹤的自造词是「一串码 → 一个整词」模型（`phrase::learn`），单字上屏只加词频，
 * 不会成词。用户打 `djyc`，在候选里翻页分别点单字「丹」（前缀候选，吃掉 `dj`）
 * 和「药」（余码 `yc` 整串上屏），两次都是单字，系统从没收到「造『丹药』这个词」
 * 这个动作——现象就是「分别选了单字，下次打 djyc 还是没有这个词」。
 *
 * 本状态机把**同一次连续输入里**挑出的单字攒起来（严格模式：任何打断由调用方
 * [reset]），凑够两个就把各段的码解成全拼（`dj`→dan、`yc`→yao），合成整词交给
 * `NativeEngine.learnPhrase` 落库。逻辑抽成纯 Kotlin，不依赖 .so / Android 上下文，
 * 可在 JVM 上单测。
 */
class PrefixPhraseAccumulator {

    /** 一段「选中的单字 + 它吃掉的那段码」。 */
    private data class Pick(val word: String, val code: String)

    /**
     * 合成结果：交给 learnPhrase 落库（word + 空格分隔的全拼）。
     *
     * [code] 是拼起来的双拼码，用来判重（`pinyinOf(code, word)` 有结果 = 词库已有）。
     */
    data class LearnedPhrase(val word: String, val pinyin: String, val code: String)

    private val picks = mutableListOf<Pick>()

    /** 当前攒了几个单字（测试 / 诊断用）。 */
    val size: Int get() = picks.size

    /**
     * 记一次选字，返回该合成的整词（够条件且值得学时）；否则 null。
     *
     * @param word 用户选中的词面
     * @param code 它吃掉的码段（双拼两键一段）
     * @param decode 码段 → 全拼音节，解不出返回空串
     * @param inDict 词库里是否已有「这个码 → 这个词」（判重，有了就不重复学）
     *
     * 判据（任一不满足就整段作废，宁可不攒也不攒错）：
     * - 必须是**单字**：选了多字词说明用户不是逐字攒词，语义不符
     * - 码段非空、能解出全拼
     * - 至少两个字
     * - 拼出的整词词库里还没有
     *
     * 合成后**不清空**：用户可能继续攒更长的词（丹药 → 丹药药）。
     */
    fun onPick(
        word: String,
        code: String,
        decode: (String) -> String,
        inDict: (code: String, word: String) -> Boolean,
    ): LearnedPhrase? {
        // 单字判定按 code point，别把 emoji / 生僻字的代理对当两个字
        if (word.codePointCount(0, word.length) != 1 || code.isEmpty()) {
            picks.clear()
            return null
        }
        picks.add(Pick(word, code))

        val syllables = picks.map { decode(it.code).trim() }
        if (syllables.any { it.isEmpty() }) {
            // 有一段解不出 → 词和码对不上，整段作废
            picks.clear()
            return null
        }
        if (picks.size < 2) return null

        val full = syllables.joinToString(" ")
        val sentence = picks.joinToString("") { it.word }
        val wholeCode = picks.joinToString("") { it.code }
        // 词库已有（例：我+们 = 我们）→ 不学，但保留累积：继续攒可以是新词
        if (inDict(wholeCode, sentence)) return null
        return LearnedPhrase(sentence, full, wholeCode)
    }

    /** 输入被打断（打新字母 / 退格 / 标点 / 空格 / 切窗口等）时清空。 */
    fun reset() {
        picks.clear()
    }
}
