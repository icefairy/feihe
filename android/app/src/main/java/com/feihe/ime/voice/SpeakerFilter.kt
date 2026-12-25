package com.feihe.ime.voice

import kotlin.math.sqrt

/**
 * 「只识别一个人说的话」的判定逻辑（纯函数，不碰 Android API，可 JVM 单测）。
 *
 * ## 为什么这么做
 *
 * 一次录音里可能有旁人在说话（开会、家里、短视频外放）。整段送去识别，识别结果是
 * 「旁白 + 本人」穿插在一起的，用户还得手删。这里用声纹（[com.k2fsa.sherpa.onnx.SpeakerEmbeddingExtractor]
 * 的 CAM++ embedding）把每段归到某个人名下，**只留说得最多的那个人**的文本。
 *
 * 不绑具体声纹、不需要注册模板：每次录音现场比较、当场选出「主角」，录完即忘——
 * 因此不用管「谁是谁」，也不存在声纹数据落盘。
 *
 * ## 聚类规则
 *
 * - 每个 VAD 段一个 embedding；按时间顺序增量聚类：与已有簇质心的余弦相似度足够高
 *   （≥ [SIMILARITY_THRESHOLD]）就并入，否则新起一簇。
 * - 一段太短取不出可靠声纹（embedding = null）时不丢弃也不新建簇：最后挂到
 *   「主角」那一簇里（短促的「嗯」「对」多半就是主角自己，丢了更伤）。
 * - 「谁说的多」按**识别出的字数**算，不是按音频时长：用户要的是「以谁的内容为准」。
 * - 字数相同时取**先说话**的那一簇（稳定，不看浮点误差）。
 *
 * ## 阈值
 *
 * CAM++ 同一个人的余弦相似度一般在 0.6~0.9，不同人 0.1~0.4；0.5 是常用分界
 * （xingyu 项目实测 + sherpa-onnx 官方 demo 默认）。宁可把人分多（少留），
 * 也别把旁人并进来。
 */
object SpeakerFilter {

    /** 判定「同一个人」的余弦相似度阈值。 */
    const val SIMILARITY_THRESHOLD = 0.5f

    /**
     * 一个 VAD 段的识别结果 + 声纹。
     *
     * @param text 这段识别出的文字（空串会被忽略）
     * @param embedding 声纹向量；null = 这段太短取不出可靠声纹
     */
    data class Segment(val text: String, val embedding: FloatArray? = null) {
        override fun equals(other: Any?): Boolean =
            other is Segment && text == other.text && embedding.contentEquals(other.embedding)

        override fun hashCode(): Int = 31 * text.hashCode() + (embedding?.contentHashCode() ?: 0)
    }

    /**
     * 选出说得最多的那个人，返回他的话（按原时间顺序）。
     *
     * @return 各段文本（顺序同输入），交给 [VoicePunctuator.punctuateSegments] 拼接。
     *   **没有任何声纹时原样返回全部**（降级成不过滤，宁可乱也别丢字）。
     */
    fun pickDominant(
        segments: List<Segment>,
        threshold: Float = SIMILARITY_THRESHOLD,
    ): List<String> {
        val usable = segments.filter { it.text.isNotBlank() }
        if (usable.isEmpty()) return emptyList()

        // 簇：质心用**累加向量**（余弦与均值等价，省一次除法）+ 成员下标
        val sums = ArrayList<FloatArray>()
        val counts = ArrayList<Int>()
        val members = ArrayList<MutableList<Int>>()
        val unassigned = ArrayList<Int>()

        for (i in usable.indices) {
            val emb = usable[i].embedding
            if (emb == null || emb.isEmpty()) {
                unassigned.add(i)
                continue
            }
            var best = -1
            var bestSim = -1f
            for (c in sums.indices) {
                if (sums[c].size != emb.size) continue
                val sim = cosine(emb, sums[c])
                if (sim > bestSim) {
                    bestSim = sim
                    best = c
                }
            }
            if (best >= 0 && bestSim >= threshold) {
                addTo(sums, counts, members, best, emb, i)
            } else {
                sums.add(emb.copyOf())
                counts.add(1)
                members.add(mutableListOf(i))
            }
        }

        // 全都没取到声纹：降级为不过滤
        if (members.isEmpty()) return usable.map { it.text }

        // 说得最多的那一簇（按字数）
        var winner = 0
        var winnerChars = -1
        for (c in members.indices) {
            val chars = members[c].sumOf { usable[it].text.trim().length }
            if (chars > winnerChars) {
                winnerChars = chars
                winner = c
            }
        }

        val keep = members[winner].toMutableSet()
        keep.addAll(unassigned)
        return keep.sorted().map { usable[it].text }
    }

    /** 两段 embedding 的余弦相似度（0 表示不正交/长度不符时返回 0）。 */
    fun cosine(a: FloatArray, b: FloatArray): Float {
        if (a.size != b.size) return 0f
        var dot = 0f
        var na = 0f
        var nb = 0f
        for (i in a.indices) {
            dot += a[i] * b[i]
            na += a[i] * a[i]
            nb += b[i] * b[i]
        }
        val d = sqrt(na) * sqrt(nb)
        return if (d <= 1e-8f) 0f else dot / d
    }

    private fun addTo(
        sums: ArrayList<FloatArray>,
        counts: ArrayList<Int>,
        members: ArrayList<MutableList<Int>>,
        c: Int,
        emb: FloatArray,
        index: Int,
    ) {
        val s = sums[c]
        for (i in emb.indices) s[i] += emb[i]
        counts[c] = counts[c] + 1
        members[c].add(index)
    }
}
