package com.feihe.ime.voice

import kotlin.math.min
import kotlin.math.pow
import kotlin.math.sqrt

/**
 * PCM 音量计算。
 *
 * 抽成独立对象而不是塞在 View 里，是因为它要能被 JVM 单测直接调——
 * 「说话时波形该跳、静音时该贴底」这种判据必须可验证，不能靠肉眼看。
 */
object VoiceWave {

    /**
     * 一帧 PCM16 → 0f..1f 的音量。
     *
     * ## 为什么用 RMS 而不是峰值
     *
     * 峰值受单个爆音支配：关门声、手指碰麦、手机碰到桌子，都能瞬间顶到 1.0，
     * 而正常说话时峰值也在 0.5 上下——两者在视觉上分不开，波形就失去诊断意义了。
     * RMS 反映这一段的能量，更接近人耳对「响度」的感受。
     *
     * ## 为什么要做幂次压缩
     *
     * 正常说话的 RMS 只有 0.03~0.1，线性画出来几乎全贴着底。做 rms^(2/3) 压缩后：
     *
     * | 情况 | RMS | 输出 |
     * |---|---|---|
     * | 安静 | 0.015 | 0.12 |
     * | 正常说话 | 0.09 | 0.41 |
     * | 单点爆音（512 点里一个满幅） | 0.044 | 0.25 |
     * | 喊话 | 0.92 | 1.00 |
     *
     * 关键是**爆音（0.25）低于正常说话（0.41）**——用 sqrt 压缩时爆音会
     * 反而顶到 0.55 以上，看着像在正常讲话，那就骗人了。
     */
    fun levelOf(samples: ShortArray, count: Int): Float {
        if (count <= 0) return 0f
        val n = min(count, samples.size)
        if (n <= 0) return 0f
        var sum = 0.0
        for (i in 0 until n) {
            val v = samples[i] / 32768.0
            sum += v * v
        }
        if (sum <= 0.0) return 0f
        val rms = sqrt(sum / n)
        // rms^(2/3) 再乘 2.0
        return min(1f, (rms * rms).pow(1.0 / 3.0).toFloat() * 2f)
    }

    /**
     * 从逐帧音量序列里找出**音频切点**（长静音段的中点，采样下标）。
     *
     * 为什么是切点而不是「停顿位置占比」：paraformer 识别字数 ≠ 说话字数，
     * 按占比把停顿映射到文本字符必然错位（实测「语音输入|能不能」被插到
     * 「能不|能」后）。正解是**在静音中点切开原始音频，各段独立识别**——
     * 静音里没有字，切了不丢字，标点落点天然就是段边界。
     *
     * 阈值取 (min+max)/2 自适应，抗麦克风底噪；连续低音量 ≥10 帧（≈0.32s）
     * 才算切点，首尾静音不算。纯函数，不碰 Android API。
     *
     * @param levels 逐帧音量（[levelOf] 的输出），一帧对应录音循环里一次 read
     * @param windowSize 一帧的采样点数（VAD_WINDOW = 512 @16k）
     * @return 每个切点在原始 PCM 里的采样下标（升序）
     */
    fun findSplitPoints(levels: FloatArray, windowSize: Int = 512): List<Int> {
        if (levels.size < 3) return emptyList()
        var min = Float.MAX_VALUE
        var max = -Float.MAX_VALUE
        for (v in levels) {
            if (v < min) min = v
            if (v > max) max = v
        }
        val threshold = (min + max) / 2f
        val minSilenceFrames = 10 // 10 帧 ≈ 0.32s，短于此的多半是换气
        val out = ArrayList<Int>()
        var lowStart = -1
        for (i in levels.indices) {
            if (levels[i] < threshold) {
                if (lowStart < 0) lowStart = i
            } else if (lowStart >= 0) {
                val len = i - lowStart
                // 前后都有语音才算句中切点：开头按下麦到开口、结尾松手的静音都不切
                val before = lowStart > 0
                if (len >= minSilenceFrames && before) {
                    // 静音段中点 → 采样下标，落在静音中央，绝不切到字
                    out.add((lowStart + len / 2) * windowSize)
                }
                lowStart = -1
            }
        }
        // 结尾的低音段不处理：后面没语音，不是句中停顿
        return out
    }
}
