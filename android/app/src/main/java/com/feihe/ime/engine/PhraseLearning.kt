package com.feihe.ime.engine

/**
 * 自造词学习的纯逻辑：把「整串码 + 用户选中的词」变成能落库的全拼。
 *
 * ## 为什么单独抽出来
 *
 * 手机版曾经有两条造词路：逐段选字那条（`rememberPhrase`）用整串码 decode 成
 * 全拼，是对的；普通选词那条（`rememberPhraseIfNew`）却逐字调
 * `encodePhrase(汉字)` 想拿单字码——那个函数只吃拼音字母，对汉字恒返回空，
 * 于是退化成拿汉字本身当码去反查，永远查不到 → 整词放弃。用户看到的就是
 * 「打过的词下次还是没有」，而且没有任何报错。
 *
 * 两条路的正解是同一件事：**整串码直接 decode**。把 decode 作为参数注入，
 * 这段判断就能脱离 .so / Android 上下文，在 JVM 上单测（见 PhraseLearningTest）。
 */
object PhraseLearning {

    /**
     * @return 规范化后的全拼（空格分隔音节）；返回 null 表示这次不学。
     *
     * 三道门，都是为了不往 phrases.txt 灌废话：
     * 1. 至少两个字（按 codePoint 数，emoji / 生僻字的代理对算一个字）
     * 2. 整串码能解出全拼（解不出说明码畸形或没打完）
     * 3. 音节数和字数对齐——对不上说明词和码错位，存进去下次也捞不出来
     */
    fun fullPinyinForNewPhrase(
        code: String,
        word: String,
        decode: (String) -> String,
    ): String? {
        if (code.isEmpty()) return null
        val charCount = word.codePointCount(0, word.length)
        if (charCount < 2) return null

        val full = decode(code).trim()
        if (full.isEmpty()) return null

        val syllableCount = full.split(Regex("\\s+")).count { it.isNotEmpty() }
        if (syllableCount != charCount) return null
        return full
    }
}
