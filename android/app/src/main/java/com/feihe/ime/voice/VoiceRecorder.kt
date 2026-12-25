package com.feihe.ime.voice

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import android.os.Handler
import android.os.Looper
import android.util.Log
import com.feihe.ime.UiPrefs
import com.k2fsa.sherpa.onnx.OnlineRecognizer
import com.k2fsa.sherpa.onnx.OnlineStream
import com.k2fsa.sherpa.onnx.Vad

/**
 * 按住说话：录音 + VAD 端点检测 + 离线识别 + 上屏。
 *
 * ## 手势决定
 *
 * **按住麦克风 = 录音，松手 = 识别上屏**。不做"点一下开始、再点一下停"：
 * 那种两态按钮用户不知道现在是录还是没录，而输入法窗口没有状态栏可以放红灯。
 * 也不要自动断句上屏多段——一句话说完松手就行，多段上屏会让用户来不及看。
 *
 * VAD 只负责**裁掉首尾静音**（`front().samples` 取语音段），不决定"什么时候结束"：
 * 结束由松手决定。固定时长截断是方案 §4 明令禁止的，这里不设最大时长，
 * 只设一个宽松的 [MAX_SAMPLES] 防止忘了松手把内存吃光。
 *
 * ## 线程
 *
 * AudioRecord 的读循环在后台线程；结果通过主线程 Handler 回调 [onResult]。
 * `withEngine` 内部串行化，重复长按不会并发 decode。
 */
class VoiceRecorder(
    private val ctx: Context,
    private val onState: (State) -> Unit,
    private val onResult: (String) -> Unit,
    /** 每帧 PCM 的音量（0f..1f），给波形用。在后台线程回调，实现里要自己切主线程。 */
    private val onLevel: (Float) -> Unit = {},
    /**
     * 流式识别的中间结果（边说边出字）。**在后台线程回调**，实现里要自己切主线程。
     * 只在 STREAM 模式触发；OFFLINE 模式不会调用。
     */
    private val onPartial: (String) -> Unit = {},
) {
    enum class State { IDLE, LOADING, RECORDING, RECOGNIZING, NO_PERMISSION, NO_MODEL, FAILED, EMPTY }

    private val main = Handler(Looper.getMainLooper())
    private var thread: Thread? = null

    /** 上一次上报音量的时刻（毫秒）。用来把回调节流到 [LEVEL_INTERVAL_MS]。 */
    private var lastLevelAt = 0L

    @Volatile
    private var recording = false

    /** 16kHz 单声道约 60 秒。只是防呆上限，不是"固定时长截断"。 */
    private val maxSamples = VoiceEngine.SAMPLE_RATE * 60

    fun hasPermission(): Boolean =
        ctx.checkSelfPermission(Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED

    /** 当前模式/档位（开始时读一次，录音期间不变）。 */
    private val mode: UiPrefs.VoiceMode get() = UiPrefs.voiceMode(ctx)
    private val tier: StreamModelDownloader.Tier get() =
        when (UiPrefs.streamTier(ctx)) {
            UiPrefs.StreamTier.BASE -> StreamModelDownloader.Tier.BASE
            UiPrefs.StreamTier.HQ -> StreamModelDownloader.Tier.HQ
        }

    /** 按住：开始录。电源/模型没就绪时直接给状态，不启动线程。 */
    fun start() {
        if (thread?.isAlive == true) return
        if (!hasPermission()) {
            onState(State.NO_PERMISSION)
            return
        }
        val ready = if (mode == UiPrefs.VoiceMode.STREAM)
            VoiceEngine.streamReady(ctx, tier)
        else
            VoiceEngine.modelReady(ctx)
        if (!ready) {
            onState(State.NO_MODEL)
            return
        }
        recording = true
        // 兜底：runStream/run 里任何遗漏的 Throwable（含原生加载抛出的 OOM/LinkageError）
        // 若逃逸到线程顶层，Android 默认处理器会杀掉整个输入法进程。这里全部接住转成 FAILED 状态。
        thread = Thread {
            try {
                if (mode == UiPrefs.VoiceMode.STREAM) runStream() else run()
            } catch (e: Throwable) {
                Log.e("VoiceRecorder", "语音线程未捕获异常：${e.javaClass.simpleName}: ${e.message}", e)
                main.post { onState(State.FAILED) }
            }
        }.also {
            it.name = "feihe-voice"
            it.start()
        }
    }

    /** 松手：停止录音，剩下的交给识别。 */
    fun stop() {
        recording = false
    }

    /**
     * 流式识别路径：边说边出字。
     *
     * 与 [run] 的离线路径不同：每帧 PCM 直接喂给 OnlineStream，decode 后立刻把
     * 中间结果回调 [onPartial] 给 UI 显示；松手后 inputFinished 拿最终结果上屏。
     * 结束仍由松手决定（不做自动断句上屏多段），但中间结果让用户能看到进展。
     */
    private fun runStream() {
        main.post { onState(State.LOADING) }
        // 确保流式识别器加载好（26MB/162MB 冷加载几秒）
        VoiceEngine.streamWithEngine(ctx, tier) { _, _ -> Unit } ?: run {
            main.post { onState(State.FAILED) }
            return
        }

        val bufferSize = AudioRecord.getMinBufferSize(
            VoiceEngine.SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        ).let { maxOf(it, VoiceEngine.VAD_WINDOW * 2) }

        val record = try {
            AudioRecord(
                MediaRecorder.AudioSource.MIC,
                VoiceEngine.SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                bufferSize,
            )
        } catch (e: SecurityException) {
            main.post { onState(State.NO_PERMISSION) }
            return
        }
        if (record.state != AudioRecord.STATE_INITIALIZED) {
            record.release()
            main.post { onState(State.FAILED) }
            return
        }

        var gotFrames = 0
        var lastPartial = ""
        try {
            record.startRecording()
            main.post { onState(State.RECORDING) }
            // 整个录音期间持有一个 stream，逐帧喂。streamWithEngine 会把 block
            // 放在 @Synchronized 里、stream 用完自动 release。
            VoiceEngine.streamWithEngine(ctx, tier) { recognizer, stream ->
                val pcm = ShortArray(VoiceEngine.VAD_WINDOW)
                while (recording && gotFrames < maxSamples) {
                    val n = record.read(pcm, 0, pcm.size)
                    if (n <= 0) continue
                    gotFrames += n
                    val now = System.currentTimeMillis()
                    if (now - lastLevelAt >= LEVEL_INTERVAL_MS) {
                        lastLevelAt = now
                        onLevel(VoiceWave.levelOf(pcm, n))
                    }
                    // 增量喂给流式识别器
                    stream.acceptWaveform(VoiceEngine.pcm16ToFloat(pcm.copyOf(n)), VoiceEngine.SAMPLE_RATE)
                    recognizer.decode(stream)
                    // 中间结果只在变化时上报，避免同样的字刷屏
                    val partial = VoiceEngine.streamText(recognizer, stream)
                    if (partial.isNotBlank() && partial != lastPartial) {
                        lastPartial = partial
                        onPartial(partial)
                    }
                }
                // 松手：告诉识别器输入结束，再 decode 一次拿最终结果
                stream.inputFinished()
                recognizer.decode(stream)
                finalStreamText = VoiceEngine.streamText(recognizer, stream)
            }
            record.stop()
        } catch (e: Throwable) {
            Log.e(TAG, "流式录音异常：${e.message}")
            main.post { onState(State.FAILED) }
            return
        } finally {
            record.release()
        }

        val raw = finalStreamText.orEmpty()
        main.post {
            if (raw.isBlank()) {
                onState(if (VoiceEngine.lastStreamError() != null) State.FAILED else State.EMPTY)
            } else {
                onResult(VoicePunctuator.punctuate(raw.trim()))
                onState(State.IDLE)
            }
        }
    }

    /** runStream 的最终结果（在识别线程写、主线程读，@Volatile 保证可见）。 */
    @Volatile
    private var finalStreamText: String? = null

    /**
     * 「只识别一个人说话」的分段识别（**后台线程调**）。
     *
     * 每个 VAD 段独立识别 + 独立取声纹，然后交给 [SpeakerFilter.pickDominant] 挑出
     * 说得最多的那个人。为什么按 VAD 段而不是整段：声纹必须一段一取，整段混着说
     * 取出来的向量是「两个声音的平均」，谁都认不出来。
     *
     * 段太短取不出声纹（`isReady` false）时 embedding 为 null，[SpeakerFilter] 会把它
     * 挂到主角名下——丢「嗯」「对」这种短词比混进旁人一句话更糟。
     */
    private fun recognizeBySpeaker(segments: List<FloatArray>): List<String> {
        val segs = ArrayList<SpeakerFilter.Segment>()
        for (samples in segments) {
            if (samples.isEmpty()) continue
            val text = VoiceEngine.withEngine(ctx) { recognizer, _ ->
                val stream = recognizer.createStream()
                try {
                    stream.acceptWaveform(samples, VoiceEngine.SAMPLE_RATE)
                    recognizer.decode(stream)
                    recognizer.getResult(stream).text
                } finally {
                    stream.release()
                }
            }.orEmpty()
            // 这段没识别出字（静音/噪声）：不参与聚类，也不占字数
            if (text.isBlank()) continue
            segs.add(SpeakerFilter.Segment(text, VoiceEngine.speakerEmbedding(ctx, samples)))
        }
        return SpeakerFilter.pickDominant(segs)
    }

    private fun run() {
        main.post { onState(State.LOADING) }
        // 先确保模型加载完（81MB 冷加载几秒），LOADING 状态就是给这几秒看的。
        VoiceEngine.withEngine(ctx) { _, _ -> Unit } ?: run {
            main.post { onState(State.FAILED) }
            return
        }

        val bufferSize = AudioRecord.getMinBufferSize(
            VoiceEngine.SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        ).let { maxOf(it, VoiceEngine.VAD_WINDOW * 2) }

        val record = try {
            AudioRecord(
                MediaRecorder.AudioSource.MIC,
                VoiceEngine.SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                bufferSize,
            )
        } catch (e: SecurityException) {
            main.post { onState(State.NO_PERMISSION) }
            return
        }
        if (record.state != AudioRecord.STATE_INITIALIZED) {
            record.release()
            main.post { onState(State.FAILED) }
            return
        }

        // VAD 是全局复用的，每次录音前 reset，否则上一段的端点状态会带进来。
        val speech = ArrayList<Float>()
        // 每个 VAD 段的**原始样本**（不拼在一起）。只有「只识别一个人说话」那条路要用：
        // 声纹必须按段取，拼成一整段就没法分清谁在说了。平时这里只是零拷贝的引用，
        // 内存开销可以忽略。
        val vadSegments = ArrayList<FloatArray>()
        // 按停顿断句要的是**原始时间轴**上的音频和音量：VAD 会把长停顿切成多段
        // 并丢掉中间静音，speech 里已经没有停顿了。所以每帧的原始 PCM 全留下
        // （rawPcm），音量也逐帧记（levels）。切点落在静音中点，切开各段独立识别，
        // 静音里没有字，切了不丢字。
        val levels = ArrayList<Float>()
        val rawPcm = ArrayList<Float>()
        val pcm = ShortArray(VoiceEngine.VAD_WINDOW)
        try {
            record.startRecording()
            main.post { onState(State.RECORDING) }
            while (recording && speech.size < maxSamples) {
                val n = record.read(pcm, 0, pcm.size)
                if (n <= 0) continue
                val level = VoiceWave.levelOf(pcm, n)
                levels.add(level)
                // 音量给波形。**节流到约 30ms 一次**：AudioRecord 一帧 512 点只有
                // 16ms，每帧都 post 到主线程等于每秒 60 次跨线程唤醒 + 一次重绘，
                // 录音期间把 UI 拖卡不值得，30ms 已经看不出顿。
                val now = System.currentTimeMillis()
                if (now - lastLevelAt >= LEVEL_INTERVAL_MS) {
                    lastLevelAt = now
                    onLevel(level)
                }
                val frame = VoiceEngine.pcm16ToFloat(pcm.copyOf(n))
                rawPcm.addAll(frame.asList())
                VoiceEngine.withEngine(ctx) { _, vad ->
                    vad.acceptWaveform(frame)
                    while (!vad.empty()) {
                        val seg = vad.front()
                        speech.addAll(seg.samples.asList())
                        vadSegments.add(seg.samples)
                        vad.pop()
                    }
                } ?: break
            }
            record.stop()
            // 松手后把 VAD 尾部剩余的一段吐出来，否则最后一个字常被吃掉。
            VoiceEngine.withEngine(ctx) { _, vad ->
                vad.flush()
                while (!vad.empty()) {
                    speech.addAll(vad.front().samples.asList())
                    vadSegments.add(vad.front().samples)
                    vad.pop()
                }
                vad.reset()
            }
        } catch (e: Throwable) {
            Log.e(TAG, "录音异常：${e.message}")
            main.post { onState(State.FAILED) }
            return
        } finally {
            record.release()
        }

        if (speech.isEmpty()) {
            main.post { onState(State.IDLE) }
            return
        }

        main.post { onState(State.RECOGNIZING) }
        // 「只识别一个人说话」：开了开关且声纹模型已下载时，按 VAD 段分别识别 + 每段取声纹，
        // 归簇后只留说得最多的那个人（判定逻辑在 [SpeakerFilter]，纯函数可单测）。
        // 模型没下/开关没开时走原来的路，一个字都不会少。
        val speakerFiltered = UiPrefs.speakerFilter(ctx) && VoiceEngine.speakerReady(ctx)
        // 识别器实际加载的就是 SenseVoice 时，整段一次识别（自带标点与数字规整）；
        // 旧 paraformer 无标点，仍按静音中点切原始 PCM 分段识别拼逗号。
        val isSenseVoice = VoiceEngine.loadedOfflineModel().let {
            it == UiPrefs.OfflineModel.SENSE_VOICE || it == UiPrefs.OfflineModel.SENSE_VOICE_Q4
        }
        // SenseVoice 自带标点与数字规整，整段一次识别即可，不需要按静音中点切分；
        // 旧 paraformer 无标点，仍需切原始 PCM 分段识别拼逗号。
        val texts: List<String> = if (speakerFiltered) {
            recognizeBySpeaker(vadSegments)
        } else if (isSenseVoice) {
            VoiceEngine.withEngine(ctx) { recognizer, _ ->
                val stream = recognizer.createStream()
                try {
                    stream.acceptWaveform(rawPcm.toFloatArray(), VoiceEngine.SAMPLE_RATE)
                    recognizer.decode(stream)
                    listOf(recognizer.getResult(stream).text)
                } finally {
                    stream.release()
                }
            }.orEmpty()
        } else {
            // 在长静音中点切开原始 PCM，各段独立识别。无切点时退化为整段一次。
            val cuts = VoiceWave.findSplitPoints(levels.toFloatArray(), VoiceEngine.VAD_WINDOW)
            val boundaries = listOf(0) + cuts + listOf(rawPcm.size)
            val segments = ArrayList<FloatArray>()
            for (i in 1 until boundaries.size) {
                val from = boundaries[i - 1]
                val to = boundaries[i]
                if (to > from) segments.add(rawPcm.slice(from until to).toFloatArray())
            }
            VoiceEngine.withEngine(ctx) { recognizer, _ ->
                segments.map { seg ->
                    val stream = recognizer.createStream()
                    try {
                        stream.acceptWaveform(seg, VoiceEngine.SAMPLE_RATE)
                        recognizer.decode(stream)
                        recognizer.getResult(stream).text
                    } finally {
                        stream.release()
                    }
                }
            }.orEmpty()
        }
        main.post {
            val result = VoicePunctuator.punctuateSegments(texts)
            if (result.isBlank()) {
                // 区分「确实是引擎报错」和「识别出来是空的」：
                // 前者要给出原因（用户能照做），后者多半是没说话/麦克风没收到声音。
                val err = VoiceEngine.lastError()
                onState(if (err != null) State.FAILED else State.EMPTY)
            } else {
                onResult(result)
                onState(State.IDLE)
            }
        }
    }

    private companion object {
        const val TAG = "FeiheVoice"

        /**
         * 音量上报间隔（毫秒）。
         *
         * AudioRecord 一帧 512 点只有 16ms；每帧都跨线程 post 一次，等于每秒 60 次
         * 主线程唤醒 + 一次重绘，录音期间白白拖慢 UI。30ms 约等于 33fps，
         * 波形看着依然连续，但开销降到一半。
         */
        const val LEVEL_INTERVAL_MS = 30L
    }
}
