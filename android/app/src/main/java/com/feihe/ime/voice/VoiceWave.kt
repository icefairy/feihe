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

    /** 一处语音停顿。帧区间供定位，at/seconds 供断句用。 */
    data class Pause(
        val startFrame: Int,
        val endFrame: Int,
        /** 停顿位置：其前面的语音帧数 / 整段语音帧数，0..1。paraformer 无时间戳，只能按占比映射文本。 */
        val at: Float,
        /** 停顿时长（秒）。 */
        val seconds: Float,
    )

    /**
     * 从逐帧音量序列里找出**句中停顿**。
     *
     * paraformer 不产出时间戳，语音里的停顿只能靠音量：连续低音量 = 静音，
     * 静音前后都有语音才算句中停顿（首尾静音不算）。阈值取 (min+max)/2 自适应，
     * 这样麦克风底噪整体抬高时也不会失效。纯函数，不碰 Android API。
     *
     * @param levels 逐帧音量（[levelOf] 的输出），一帧对应录音循环里一次 read
     * @param frameMs 一帧时长（毫秒），512 点 @16k = 32ms
     * @return 每处停顿的帧区间与文本位置占比、时长
     */
    fun detectPauses(levels: FloatArray, frameMs: Float = 32f): List<Pause> {
        if (levels.size < 3) return emptyList()
        var min = Float.MAX_VALUE
        var max = -Float.MAX_VALUE
        for (v in levels) {
            if (v < min) min = v
            if (v > max) max = v
        }
        // 自适应阈值：语音和静音通常分成两簇，取中点分开。底噪整体抬高也照样成立。
        val threshold = (min + max) / 2f
        val minSilenceFrames = 10 // 10 帧 ≈ 0.32s，短于这个的（换气）不算停顿
        val totalSpeech = levels.count { it >= threshold }
        if (totalSpeech == 0) return emptyList()

        val out = ArrayList<Pause>()
        var lowStart = -1
        for (i in levels.indices) {
            if (levels[i] < threshold) {
                if (lowStart < 0) lowStart = i
            } else if (lowStart >= 0) {
                val len = i - lowStart
                // 后面这帧是高音量 = 停顿后确有语音；再要求停顿前也有语音 → 首尾静音不算
                val before = (0 until lowStart).count { levels[it] >= threshold }
                if (len >= minSilenceFrames && before > 0) {
                    out.add(
                        Pause(
                            startFrame = lowStart,
                            endFrame = i,
                            at = before.toFloat() / totalSpeech,
                            seconds = len * frameMs / 1000f,
                        ),
                    )
                }
                lowStart = -1
            }
        }
        // 结尾的低音段（lowStart >= 0）不处理：后面没语音，不是句中停顿
        return out
    }
}
