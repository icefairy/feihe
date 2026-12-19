package com.feihe.ime.engine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 连续前缀选单字 → 自动合成自造词的状态机测试。
 *
 * ## 钉的是什么
 *
 * 用户打 `djyc`，在候选里翻页分别点单字「丹」「药」上屏——旧机制只会给两个
 * 单字各加一次词频，从没合成「丹药」这个词。本状态机把同一次连续输入里
 * 挑出的单字攒起来，凑够两个就用码解出全拼、合成整词去学。
 *
 * 严格模式：只攒「同一次输入连续挑出的单字」，任何打断（打新字母/退格/
 * 标点/切窗）都由调用方 reset。这里把 decode / inDict 注入进来，纯逻辑跑 JVM。
 */
class PrefixPhraseAccumulatorTest {

    /** 假 decode：双拼码段 → 全拼音节，只认这几个码。 */
    private val decode: (String) -> String = { code ->
        when (code) {
            "dj" -> "dan"
            "yc" -> "yao"
            "wo" -> "wo"
            "men" -> "men"
            "zz" -> "" // 解不出
            else -> ""
        }
    }

    /** 假词库判重：只看词面，只认「我们」已在词库。 */
    private val inDict: (String, String) -> Boolean = { _, word -> word == "我们" }

    @Test
    fun `两字连续选出合成整词`() {
        val acc = PrefixPhraseAccumulator()
        assertNull(acc.onPick("丹", "dj", decode, inDict)) // 第一个字，还不够
        val got = acc.onPick("药", "yc", decode, inDict)
        assertEquals("丹药", got?.word)
        assertEquals("dan yao", got?.pinyin)
        assertEquals("djyc", got?.code) // 判重用的整串码也带出来
    }

    @Test
    fun `三字连续选出合成整词`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("我", "wo", decode, inDict)
        acc.onPick("们", "men", decode, inDict)
        val got = acc.onPick("药", "yc", decode, inDict)
        // 三字全拼拼起来；「我们药」词库没有，照样学
        assertEquals("我们药", got?.word)
        assertEquals("wo men yao", got?.pinyin)
    }

    @Test
    fun `只选一个字不合成`() {
        val acc = PrefixPhraseAccumulator()
        assertNull(acc.onPick("丹", "dj", decode, inDict))
    }

    @Test
    fun `选中多字词不算单字直接作废`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("丹", "dj", decode, inDict)
        // 第二个选了两字词 → 这不是逐字攒词，整段累积作废
        assertNull(acc.onPick("弹药", "djyc", decode, inDict))
        assertEquals(0, acc.size)
        // 作废后再攒两个字仍要重新从头算
        assertNull(acc.onPick("丹", "dj", decode, inDict))
        assertEquals("丹药", acc.onPick("药", "yc", decode, inDict)?.word)
    }

    @Test
    fun `词库里已有的整词不重复学`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("我", "wo", decode, inDict)
        assertNull(acc.onPick("们", "men", decode, inDict)) // 我们已在词库
    }

    @Test
    fun `码解不出全拼放弃`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("丹", "dj", decode, inDict)
        assertNull(acc.onPick("药", "zz", decode, inDict)) // zz 解不出
    }

    @Test
    fun `reset 清空后重新累积`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("丹", "dj", decode, inDict) // 被打断
        acc.reset()
        assertEquals(0, acc.size)
        assertNull(acc.onPick("丹", "dj", decode, inDict))
        assertEquals("丹药", acc.onPick("药", "yc", decode, inDict)?.word)
    }

    @Test
    fun `空码作废`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("丹", "dj", decode, inDict)
        assertNull(acc.onPick("药", "", decode, inDict))
        assertEquals(0, acc.size)
    }

    @Test
    fun `合成后累积不清空__继续选字能攒更长的词`() {
        val acc = PrefixPhraseAccumulator()
        acc.onPick("丹", "dj", decode, inDict)
        assertEquals("丹药", acc.onPick("药", "yc", decode, inDict)?.word)
        // 再选一个字：仍基于「丹药」继续攒，能合成三字词
        assertEquals("丹药药", acc.onPick("药", "yc", decode, inDict)?.word)
    }
}
