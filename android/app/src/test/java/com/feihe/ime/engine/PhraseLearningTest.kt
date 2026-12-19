package com.feihe.ime.engine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 自造词学习：把「整串双拼码 + 选中的词」转成可落库的全拼。
 *
 * ## 钉的是什么
 *
 * 手机版造词曾经有两条路，普通选词那条（`rememberPhraseIfNew`）是坏的：
 * 它逐字调 `encodePhrase(汉字)` 想拿单字码，但 encodePhrase 只吃拼音字母、
 * 对汉字恒返回空，于是退化成拿汉字本身当码去反查，永远查不到 → 整词放弃。
 * 用户看到的就是「打过的词下次还是没有」，而且没有任何报错。
 *
 * 正解和逐段造词那条路一样：**整串码直接 decode 成全拼**（`fwhe` → `fei he`），
 * 不逐字反查。这里把 decode 注入进来，纯函数就能在 JVM 上测，不依赖 .so。
 */
class PhraseLearningTest {

    /** 假 decode：只认这几个码，模拟 core 的 decode_pinyin。 */
    private val decode: (String) -> String = { code ->
        when (code) {
            "fwhe", "fw he" -> "fei he"
            "lqxbrj", "lq xb rj" -> "liu xin ran"
            "fei" -> "fei"
            "fei ai" -> "fei ai" // emoji 那条用：假想的第二个音节
            else -> ""
        }
    }

    @Test
    fun `整串双拼码解出全拼`() {
        assertEquals("fei he", PhraseLearning.fullPinyinForNewPhrase("fwhe", "飞鹤", decode))
    }

    @Test
    fun `带空格的分段码也能解`() {
        assertEquals("fei he", PhraseLearning.fullPinyinForNewPhrase("fw he", "飞鹤", decode))
    }

    @Test
    fun `三字词整串解`() {
        assertEquals("liu xin ran", PhraseLearning.fullPinyinForNewPhrase("lqxbrj", "刘欣然", decode))
    }

    @Test
    fun `单字不叫组词`() {
        assertNull(PhraseLearning.fullPinyinForNewPhrase("fei", "飞", decode))
    }

    @Test
    fun `空码放弃`() {
        assertNull(PhraseLearning.fullPinyinForNewPhrase("", "飞鹤", decode))
    }

    @Test
    fun `解不出全拼放弃`() {
        assertNull(PhraseLearning.fullPinyinForNewPhrase("zzzz", "飞鹤", decode))
    }

    @Test
    fun `音节数和字数对不上放弃——宁可不记也不写死数据`() {
        // "飞鹤" 是两个字，但码只解出一个音节 → 词和全拼错位，宁可放弃
        assertNull(PhraseLearning.fullPinyinForNewPhrase("fei", "飞鹤", decode))
    }

    @Test
    fun `字数按 codePoint 数——emoji 代理对算一个字`() {
        // "飞😀" 是两个 codePoint（😀 是代理对，length=3 但 codePointCount=2）
        // decode 出两个音节 → 对齐，应当收录
        assertEquals("fei ai", PhraseLearning.fullPinyinForNewPhrase("fei ai", "飞😀", decode))
    }
}
