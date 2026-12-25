package com.feihe.ime.voice

import android.content.Context
import android.content.res.AssetManager
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.util.Log
import com.feihe.ime.UiPrefs
import com.k2fsa.sherpa.onnx.OfflineModelConfig
import com.k2fsa.sherpa.onnx.OfflineParaformerModelConfig
import com.k2fsa.sherpa.onnx.OfflineRecognizer
import com.k2fsa.sherpa.onnx.OfflineRecognizerConfig
import com.k2fsa.sherpa.onnx.OfflineSenseVoiceModelConfig
import com.k2fsa.sherpa.onnx.FeatureConfig
import com.k2fsa.sherpa.onnx.OnlineModelConfig
import com.k2fsa.sherpa.onnx.OnlineRecognizer
import com.k2fsa.sherpa.onnx.OnlineRecognizerConfig
import com.k2fsa.sherpa.onnx.OnlineRecognizerResult
import com.k2fsa.sherpa.onnx.OnlineStream
import com.k2fsa.sherpa.onnx.OnlineZipformer2CtcModelConfig
import com.k2fsa.sherpa.onnx.SileroVadModelConfig
import com.k2fsa.sherpa.onnx.Vad
import com.k2fsa.sherpa.onnx.VadModelConfig

/**
 * 离线语音识别：sherpa-onnx + SenseVoiceSmall 中英微调 q8（默认）/ q4 / paraformer-zh-small + silero VAD。
 *
 * ## 模型从哪来（默认：App 内按需下载）
 *
 * 发布包的 assets 里**不带** ASR 模型——语音是可选功能，不用它的人不该替它背
 * 82~239 MB 的下载量。用户在「设置 → 语音」点下载，走 [SenseVoiceDownloader]（默认，
 * q8 239 MB / q4 130 MB，自带标点与数字规整）或 [ModelDownloader]（旧 paraformer，81 MB），
 * 从魔搭拉到 `filesDir/asr_sensevoice/` / `filesDir/asr_sensevoice_q4/` / `filesDir/asr/`
 * （断点续传 + 大小/sha256 双校验），加载时用 `OfflineRecognizer(assetManager = null, config)`，即 `newFromFile`。
 *
 * assets 内置路径仍保留（[Source] 的 ASSET 分支），只用于 `build-android.ps1 -WithAsr`
 * 打的「完全离线版」包和开发时的本机调试。两条路文件名相同，只有前缀不同。
 * `build.gradle.kts` 的 `noCompress` 里挂了 `onnx`，临时内置也不会被 deflate。
 *
 * ## 为什么懒加载 + 缓存
 *
 * 81 MB 模型在骁龙 665 上冷加载约 2.7s（实测，见 `docs/Android-方案.md`），228 MB 更久。
 * 放在按键回调里同步初始化 = 按住说话两秒没反应，用户会以为坏了。所以第一次用时在后台线程建
 * 一次，之后复用；**识别器不是线程安全的**，所有调用都走 [withEngine] 串行化。
 *
 * ## 声纹 / 热词 / 标点模型一律不要
 *
 * 项目方案 §4 明确砍掉声纹。默认 SenseVoice 自带标点与 ITN；切回旧 paraformer 时
 * 句末标点由 [VoicePunctuator] 补，不引 280 MB 的 CT-Transformer。
 */
object VoiceEngine {

    private const val TAG = "FeiheVoice"

    /** assets 里的路径。和 `tools/fetch_asr_model.py` 的落点一致。 */
    private const val ASR_MODEL = "asr/model.int8.onnx"
    private const val ASR_TOKENS = "asr/tokens.txt"
    private const val VAD_MODEL = "silero_vad.onnx"

    /** VAD 窗口。和 `SileroVadModelConfig.windowSize` 必须一致，否则端点判定会偏。 */
    const val VAD_WINDOW = 512
    const val SAMPLE_RATE = 16_000

    /**
     * 语音模型默认常驻内存，不再空闲释放。
     *
     * 旧策略空闲 5 分钟就 `release()`，用户隔一会儿再按识别又要冷加载 2.7s
     * （骁龙 665 实测），"按下到能用"卡好几秒。既然 IME 进程本来常驻，
     * 模型常驻是正确取舍：82MB 换每次识别零等待。
     *
     * 仍保留两级兜底，绝不让内存失控：
     *   1. [onTrimMemory] —— 系统级内存紧张时释放（见该方法注释）；
     *   2. [setIdleTimeoutForTest] —— 测试可临时开启空闲释放验证旧行为。
     */
    internal const val KEEP_MODEL_LOADED = true

    /**
     * 空闲多久后释放模型（毫秒）。
     *
     * [KEEP_MODEL_LOADED] = true 时该值不生效（touch 不安排释放任务）；
     * 仅当测试通过 [setIdleTimeoutForTest] 把常驻关掉后才使用。保留此常量
     * 是为了让"空闲释放"这条路径保持可测、可回退，不是默认行为。
     */
    private const val DEFAULT_IDLE_TIMEOUT_MS = 5 * 60 * 1000L

    @Volatile
    private var idleTimeoutMs: Long = DEFAULT_IDLE_TIMEOUT_MS

    /** 当前加载的离线识别器类型，null = 未加载。切换模型档位时据此重建。 */
    @Volatile
    private var offlineModel: UiPrefs.OfflineModel? = null

    @Volatile
    private var recognizer: OfflineRecognizer? = null

    @Volatile
    private var vad: Vad? = null

    @Volatile
    private var loadError: String? = null

    // ---- 声纹（说话人区分，按需加载：只有开了开关且下了模型才用得到）----
    @Volatile
    private var speakerExtractor: com.k2fsa.sherpa.onnx.SpeakerEmbeddingExtractor? = null

    @Volatile
    private var speakerLoadError: String? = null

    /** 声纹模型的 sha256 是否已经验过（验一次就够，别每次录音都算 28 MB 的哈希）。 */
    @Volatile
    private var speakerVerified = false

    // ---- 流式（在线）识别：与离线路径并存，各自独立加载/释放 ----
    @Volatile
    private var streamRecognizer: OnlineRecognizer? = null

    /** 当前加载的流式模型档位，null = 未加载。切换档位时据此判断要不要重建。 */
    @Volatile
    private var streamTier: StreamModelDownloader.Tier? = null

    @Volatile
    private var streamLoadError: String? = null

    // ---- 空闲释放：专用后台 looper，避免占用主线程 ----
    @Volatile
    private var idleThread: HandlerThread? = null

    @Volatile
    private var idleHandler: Handler? = null

    private val releaseIdleRunnable = Runnable { releaseIdle() }

    /**
     * 模型从哪来。
     *
     * 四条路：SenseVoice q8 下载（默认）、SenseVoice q4 下载、旧 paraformer 下载、老内置 assets。
     * **下载的优先**：用户既然下过一次，说明他想要语音功能，而下载的版本可以更新，
     * 内置的那份永远停在编译时。
     */
    private enum class Source { SENSE_VOICE_FILE, SENSE_VOICE_Q4_FILE, PARAFORMER_FILE, ASSET, NONE }

    private fun source(ctx: Context): Source {
        if (SenseVoiceDownloader.isComplete(ctx, SenseVoiceDownloader.Tier.Q4) &&
            UiPrefs.offlineModel(ctx) == UiPrefs.OfflineModel.SENSE_VOICE_Q4
        ) return Source.SENSE_VOICE_Q4_FILE
        if (SenseVoiceDownloader.isComplete(ctx, SenseVoiceDownloader.Tier.Q8)) return Source.SENSE_VOICE_FILE
        if (SenseVoiceDownloader.isComplete(ctx, SenseVoiceDownloader.Tier.Q4)) return Source.SENSE_VOICE_Q4_FILE
        if (ModelDownloader.isComplete(ctx)) return Source.PARAFORMER_FILE
        // 内置的：assets/asr 下有这两个文件
        val present = runCatching { ctx.assets.list("asr")?.toSet() }.getOrNull() ?: emptySet()
        return if ("model.int8.onnx" in present && "tokens.txt" in present) {
            Source.ASSET
        } else {
            Source.NONE
        }
    }

    /**
     * 模型文件齐不齐。设置页/状态条据此显示"模型未就绪"而不是点了没反应。
     *
     * **不再只看 assets**：新版本模型是下载的，assets 里是空的，
     * 老判据会让「明明下好了」也显示未就绪。
     */
    fun modelReady(ctx: Context): Boolean = source(ctx) != Source.NONE

    /** 模型是否来自下载（用户自己装的），设置页显示来源用。 */
    fun fromDownload(ctx: Context): Boolean = source(ctx) != Source.ASSET

    /** 指定档位是否已下好（含内置 assets 的旧 paraformer 兜底）。 */
    fun offlineModelReady(ctx: Context, model: UiPrefs.OfflineModel): Boolean {
        if (model == UiPrefs.OfflineModel.SENSE_VOICE)
            return SenseVoiceDownloader.isComplete(ctx, SenseVoiceDownloader.Tier.Q8)
        if (model == UiPrefs.OfflineModel.SENSE_VOICE_Q4)
            return SenseVoiceDownloader.isComplete(ctx, SenseVoiceDownloader.Tier.Q4)
        return ModelDownloader.isComplete(ctx) ||
            runCatching { ctx.assets.list("asr")?.toSet() }.getOrNull()
                ?.let { "model.int8.onnx" in it && "tokens.txt" in it } == true
    }

    /** 当前实际加载/就绪的离线模型类型（设置页展示用）。 */
    fun activeOfflineModel(ctx: Context): UiPrefs.OfflineModel = when (source(ctx)) {
        Source.SENSE_VOICE_FILE -> UiPrefs.OfflineModel.SENSE_VOICE
        Source.SENSE_VOICE_Q4_FILE -> UiPrefs.OfflineModel.SENSE_VOICE_Q4
        else -> UiPrefs.OfflineModel.PARAFORMER
    }

    /** 当前已加载进内存的识别器类型（录音路径据此决定要不要分段识别）。 */
    @Synchronized
    fun loadedOfflineModel(): UiPrefs.OfflineModel? = offlineModel

    /** 上一次加载失败的原因，`null` = 没试过或成功。只给诊断用。 */
    fun lastError(): String? = loadError

    /**
     * 加载前校验收到的模型文件（assets 内置的不校验——它跟 APK 一起被签名保护）。
     *
     * 返回 `null` = 全部通过；否则返回给用户的错误描述，并**删掉坏文件**让
     * `isComplete()` 变 false，这样设置页会显示「未就绪」引导重下，
     * 而不是每次点麦克风都加载一个损坏的模型再失败。
     *
     * 注意：算 228 MB 的 sha256 约 5 秒（实测），只在**真正要加载**时做，不放进
     * `modelReady()` 这种每次 UI 刷新都调的路径。
     */
    private fun verifyDownloaded(ctx: Context, sv: Boolean, svTier: SenseVoiceDownloader.Tier): String? {
        val dir = if (sv) SenseVoiceDownloader.dir(ctx, svTier) else ModelDownloader.dir(ctx)
        val files = if (sv) svTier.files else ModelDownloader.FILES
        for (f in files) {
            val p = java.io.File(dir, f.remote)
            if (!p.isFile) return "${f.remote} 缺失，请重新下载模型"
            if (p.length() != f.bytes) {
                p.delete()
                return "${f.remote} 大小不对（${p.length()}），已删除，请重新下载"
            }
            val actual = ModelDownloader.sha256Of(p)
            if (!actual.equals(f.sha256, ignoreCase = true)) {
                p.delete()
                return "${f.remote} 校验失败，已删除，请重新下载"
            }
        }
        return null
    }

    /**
     * 供 JVM 单测的纯决策：给定 (期望sha, 实际sha, 期望大小, 实际大小) 判断是否通过，
     * 以及失败时该显示哪类提示。native 无关。
     */
    enum class VerifyResult { OK, WRONG_SIZE, WRONG_HASH }
    internal fun classifyVerify(
        expectBytes: Long, actualBytes: Long,
        expectSha: String, actualSha: String,
    ): VerifyResult = when {
        actualBytes != expectBytes -> VerifyResult.WRONG_SIZE
        !actualSha.equals(expectSha, ignoreCase = true) -> VerifyResult.WRONG_HASH
        else -> VerifyResult.OK
    }

    /**
     * 同步初始化（**必须在后台线程调**）。幂等；失败后记下原因，下次还会重试。
     */
    @Synchronized
    private fun ensure(ctx: Context) {
        val desired = UiPrefs.offlineModel(ctx)
        // 用户切了档位：先释放旧识别器再按新档位加载
        if (recognizer != null && offlineModel != desired) {
            runCatching { recognizer?.release() }
            recognizer = null
            offlineModel = null
        }
        if (recognizer != null && vad != null) return
        val src = source(ctx)
        if (src == Source.NONE) {
            loadError = "模型未下载"
            return
        }
        // 用户选了 SenseVoice 但只下了旧 paraformer：明确提示，别偷偷用错模型
        if ((desired == UiPrefs.OfflineModel.SENSE_VOICE ||
             desired == UiPrefs.OfflineModel.SENSE_VOICE_Q4) &&
            src != Source.SENSE_VOICE_FILE && src != Source.SENSE_VOICE_Q4_FILE &&
            SenseVoiceDownloader.DIR_NAMES.any { d ->
                java.io.File(ctx.filesDir, d).listFiles()?.any { it.isFile } == true
            }
        ) {
            loadError = "SenseVoice 模型未下全，请重新下载或切回轻量模型"
            return
        }
        // 用户选了旧 paraformer 但只下了 SenseVoice：同样提示
        if (desired == UiPrefs.OfflineModel.PARAFORMER &&
            (src == Source.SENSE_VOICE_FILE || src == Source.SENSE_VOICE_Q4_FILE) &&
            ModelDownloader.FILES.any { ModelDownloader.target(ctx, it.remote).isFile }
        ) {
            loadError = "轻量模型未下全，请重新下载或切回 SenseVoice"
            return
        }
        val useSenseVoice = src == Source.SENSE_VOICE_FILE || src == Source.SENSE_VOICE_Q4_FILE
        val svTier = if (src == Source.SENSE_VOICE_Q4_FILE) SenseVoiceDownloader.Tier.Q4
                     else SenseVoiceDownloader.Tier.Q8
        // 下载来的模型加载前验一次哈希：文件被截断/篡改/换源时，大小检查可能
        // 依然通过（攻击者补齐长度就行），只有哈希能发现。assets 内置的跳过。
        if (src != Source.ASSET) {
            verifyDownloaded(ctx, useSenseVoice, svTier)?.let { reason ->
                loadError = reason
                recognizer = null
                vad = null
                Log.e(TAG, "模型校验失败：$reason")
                return
            }
        }
        try {
            // VAD 只有内置一份（629 KB，跟着 APK 走，不从网上下——单独为它拉一次
            // 请求不值得，而这个文件从来不变）
            if (vad == null) {
                vad = Vad(
                    assetManager = ctx.applicationContext.assets,
                    config = VadModelConfig(
                        sileroVadModelConfig = SileroVadModelConfig(
                            model = VAD_MODEL,
                            threshold = 0.5f,
                            minSilenceDuration = 0.25f,
                            minSpeechDuration = 0.25f,
                            windowSize = VAD_WINDOW,
                        ),
                        sampleRate = SAMPLE_RATE,
                        numThreads = 1,
                        provider = "cpu",
                        debug = false,
                    ),
                )
            }
            if (recognizer == null) {
                // 下载来的走**绝对路径**（assetManager = null → newFromFile），
                // 内置的走 assets。两条路给的文件名相同，只有前缀不同。
                val fileBase = when (src) {
                    Source.SENSE_VOICE_FILE -> SenseVoiceDownloader.dir(ctx, SenseVoiceDownloader.Tier.Q8).absolutePath
                    Source.SENSE_VOICE_Q4_FILE -> SenseVoiceDownloader.dir(ctx, SenseVoiceDownloader.Tier.Q4).absolutePath
                    Source.PARAFORMER_FILE -> ModelDownloader.dir(ctx).absolutePath
                    Source.ASSET -> "asr"
                    Source.NONE -> ""
                }
                fun p(name: String) = if (src == Source.ASSET) "asr/$name" else "$fileBase/$name"
                val svModel = if (svTier == SenseVoiceDownloader.Tier.Q4) "model_q4.onnx" else "model_q8.onnx"
                // 加载前把路径和实际文件大小打到日志：识别失败时最需要区分的是
                // 「文件没下全」和「模型本身不兼容」，而这两种在 UI 上都是同一句
                // 「语音识别失败」。用 `ls` 看不出来，只有这里能看到路径对不对。
                if (src != Source.ASSET) {
                    for (n in if (useSenseVoice) listOf(svModel, "tokens.txt")
                               else listOf("model.int8.onnx", "tokens.txt")) {
                        val f = java.io.File("$fileBase/$n")
                        Log.i(TAG, "加载 $n：存在=${f.exists()} 大小=${f.length()} 可读=${f.canRead()}")
                    }
                }
                val model = if (useSenseVoice) {
                    Log.i(TAG, "识别器配置：SenseVoice model=${p(svModel)} tokens=${p("tokens.txt")}")
                    OfflineModelConfig(
                        senseVoice = OfflineSenseVoiceModelConfig(
                            model = p(svModel),
                            language = "zh",
                            useInverseTextNormalization = true,
                        ),
                        tokens = p("tokens.txt"),
                        numThreads = 2,
                        debug = false,
                        provider = "cpu",
                    )
                } else {
                    Log.i(TAG, "识别器配置：paraformer model=${p("model.int8.onnx")} tokens=${p("tokens.txt")}")
                    OfflineModelConfig(
                        paraformer = OfflineParaformerModelConfig(model = p("model.int8.onnx")),
                        tokens = p("tokens.txt"),
                        modelType = "paraformer",
                        numThreads = 2,
                        debug = false,
                        provider = "cpu",
                    )
                }
                val config = OfflineRecognizerConfig(
                    featConfig = FeatureConfig(sampleRate = SAMPLE_RATE, featureDim = 80),
                    modelConfig = model,
                    decodingMethod = "greedy_search",
                )
                recognizer = if (src == Source.ASSET) {
                    OfflineRecognizer(assetManager = ctx.applicationContext.assets, config = config)
                } else {
                    OfflineRecognizer(assetManager = null, config = config)
                }
                offlineModel = when (src) {
                    Source.SENSE_VOICE_FILE -> UiPrefs.OfflineModel.SENSE_VOICE
                    Source.SENSE_VOICE_Q4_FILE -> UiPrefs.OfflineModel.SENSE_VOICE_Q4
                    else -> UiPrefs.OfflineModel.PARAFORMER
                }
            }
            loadError = null
            Log.i(TAG, "模型加载完成（来源：${if (src == Source.ASSET) "内置" else "下载"}，模型：$offlineModel）")
        } catch (e: Throwable) {
            // 原生层加载失败可能是 UnsatisfiedLinkError / RuntimeException，
            // 不能让它冒到按键回调里把输入法带崩。
            loadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "模型加载失败：${loadError}")
            // 加载失败要把半成品句柄丢掉，否则下次进来 `recognizer != null` 直接返回，
            // 永远好不了——用户只能杀进程
            runCatching { recognizer?.release() }
            recognizer = null
        }
    }

    /** 模型刚从「没有」变成「有」时调，让下次 `withEngine` 重新加载。 */
    @Synchronized
    fun invalidate() {
        idleHandler?.removeCallbacks(releaseIdleRunnable)
        runCatching { recognizer?.release() }
        recognizer = null
        offlineModel = null
        runCatching { vad?.release() }
        vad = null
        loadError = null
        // 模型变了（切档/重下/删除），声纹库那份也可能要重新校验
        releaseSpeaker()
    }

    /**
     * 在后台线程跑一段用到识别器的逻辑。
     *
     * 串行化是必须的：`OfflineRecognizer` / `Vad` 内部持有原生指针，两个按键同时长按
     * 会并发 decode，ptr 会被另一个线程 release 掉。
     */
    @Synchronized
    fun <T> withEngine(ctx: Context, block: (OfflineRecognizer, Vad) -> T): T? {
        // 用了模型就重置空闲计时（在 ensure 之前，这样加载失败也不会误触发释放）
        touch(ctx)
        ensure(ctx)
        val r = recognizer ?: return null
        val v = vad ?: return null
        return try {
            block(r, v)
        } catch (e: Throwable) {
            loadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "识别失败：${loadError}")
            null
        }
    }

    // ============ 声纹（说话人区分）：按需加载 ============

    /**
     * 声纹模型是否已下载（设置页/录音路径据此决定要不要走「只识别一个人」的路径）。
     *
     * 只是文件在不在，不加载。加载与哈希校验在 [ensureSpeaker] 里做一次。
     */
    fun speakerReady(ctx: Context): Boolean = SpeakerModelDownloader.isComplete(ctx)

    /** 声纹模型加载/校验失败的原因，null = 正常或没试过。诊断用。 */
    fun lastSpeakerError(): String? = speakerLoadError

    /**
     * 确保声纹提取器已加载（**后台线程调**）。幂等；失败记原因，下次还会重试。
     *
     * 哈希校验只在第一次加载前做一次（28 MB 约 0.5 秒）——被截断/换源的文件
     * 大小可能对得上，只有哈希能发现。
     */
    @Synchronized
    private fun ensureSpeaker(ctx: Context): Boolean {
        speakerExtractor?.let { return true }
        if (!SpeakerModelDownloader.isComplete(ctx)) {
            speakerLoadError = "声纹模型未下载"
            return false
        }
        if (!speakerVerified) {
            SpeakerModelDownloader.verify(ctx)?.let { reason ->
                speakerLoadError = reason
                Log.e(TAG, "声纹模型校验失败：$reason")
                return false
            }
            speakerVerified = true
        }
        return try {
            speakerExtractor = com.k2fsa.sherpa.onnx.SpeakerEmbeddingExtractor(
                assetManager = null,
                config = com.k2fsa.sherpa.onnx.SpeakerEmbeddingExtractorConfig(
                    model = SpeakerModelDownloader.target(ctx).absolutePath,
                    numThreads = 1,
                    debug = false,
                    provider = "cpu",
                ),
            )
            speakerLoadError = null
            Log.i(TAG, "声纹模型加载完成（dim=${speakerExtractor?.dim()}）")
            true
        } catch (e: Throwable) {
            speakerLoadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "声纹模型加载失败：$speakerLoadError")
            runCatching { speakerExtractor?.release() }
            speakerExtractor = null
            false
        }
    }

    /** 释放声纹提取器（切模型/内存紧张/设置里删了模型时）。 */
    @Synchronized
    fun releaseSpeaker() {
        runCatching { speakerExtractor?.release() }
        speakerExtractor = null
        speakerVerified = false
        speakerLoadError = null
    }

    /**
     * 取一段音频的声纹向量（CAM++ 192 维）。
     *
     * @return null = 模型没下/加载失败/这段太短取不出（[com.k2fsa.sherpa.onnx.SpeakerEmbeddingExtractor.isReady]
     *   为 false）。调用方对 null 要能降级，不能丢字。
     *
     * `@Synchronized` 和 [withEngine] 同一把锁：两者都持有原生指针，不许并发。
     */
    @Synchronized
    fun speakerEmbedding(ctx: Context, samples: FloatArray): FloatArray? {
        if (samples.isEmpty()) return null
        if (!ensureSpeaker(ctx)) return null
        val ex = speakerExtractor ?: return null
        val stream = try {
            ex.createStream()
        } catch (e: Throwable) {
            speakerLoadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "创建声纹 stream 失败：$speakerLoadError")
            return null
        }
        return try {
            stream.acceptWaveform(samples, SAMPLE_RATE)
            stream.inputFinished()
            if (!ex.isReady(stream)) null else ex.compute(stream)
        } catch (e: Throwable) {
            speakerLoadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "声纹提取失败：$speakerLoadError")
            null
        } finally {
            runCatching { stream.release() }
        }
    }

    // ============ 流式（在线）识别：边说边出字 ============

    /**
     * 构造流式识别配置。两组模型都是 zipformer2-ctc，区别只在模型文件。
     *
     * 路径用绝对路径（filesDir/asr_stream_*），因为模型是下载来的、不在 assets。
     * 端点检测（静音断句）用官方默认值：rule1 尾点 2.4s / rule2 1.4s / rule3 20s。
     */
    private fun streamConfig(ctx: Context, tier: StreamModelDownloader.Tier): OnlineRecognizerConfig {
        val base = StreamModelDownloader.dir(ctx, tier).absolutePath
        val model = OnlineModelConfig(
            zipformer2Ctc = OnlineZipformer2CtcModelConfig(model = "$base/model.int8.onnx"),
            tokens = "$base/tokens.txt",
            numThreads = 2,
            provider = "cpu",
        )
        return OnlineRecognizerConfig(
            modelConfig = model,
            featConfig = com.k2fsa.sherpa.onnx.FeatureConfig(sampleRate = SAMPLE_RATE),
            enableEndpoint = true,
            decodingMethod = "greedy_search",
        )
    }

    /** 确保流式识别器已加载指定档位（**后台线程调**）。切换档位会重建。 */
    @Synchronized
    private fun ensureStream(ctx: Context, tier: StreamModelDownloader.Tier) {
        if (streamRecognizer != null && streamTier == tier) return
        // 档位变了或之前加载失败：先干净地释放旧的
        runCatching { streamRecognizer?.release() }
        streamRecognizer = null
        streamTier = null
        // 加载前校验（流式模型和离线一样可能被截断/篡改）
        StreamModelDownloader.verify(ctx, tier)?.let { reason ->
            streamLoadError = reason
            Log.e(TAG, "流式模型校验失败：$reason")
            return
        }
        try {
            streamRecognizer = OnlineRecognizer(config = streamConfig(ctx, tier))
            streamTier = tier
            streamLoadError = null
            Log.i(TAG, "流式模型加载完成：${tier.label}")
        } catch (e: Throwable) {
            streamLoadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "流式模型加载失败：$streamLoadError")
        }
    }

    /**
     * 流式识别会话：回调里拿到 [OnlineRecognizer] 和新建的 [OnlineStream]，
     * 调用方按帧 `stream.acceptWaveform(pcm, SAMPLE_RATE)` → `recognizer.decode(stream)`
     * → `recognizer.getResult(stream).text` 拿**中间结果**边说边显示。
     *
     * 与 [withEngine] 一样用 `@Synchronized` 串行化，避免两个线程同时操作原生指针。
     * stream 用完后自动 release（use 块）。
     */
    @Synchronized
    fun <T> streamWithEngine(
        ctx: Context,
        tier: StreamModelDownloader.Tier,
        block: (OnlineRecognizer, OnlineStream) -> T,
    ): T? {
        touchStream(ctx, tier)
        ensureStream(ctx, tier)
        val r = streamRecognizer ?: return null
        // createStream 走 JNI，模型加载后分配原生 stream 时可能抛 OOM/UnsatisfiedLinkError。
        // 必须在 try 内——否则异常逃逸到录音线程顶层，Android 默认处理器直接杀进程。
        val stream = try {
            r.createStream()
        } catch (e: Throwable) {
            streamLoadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "创建流式 stream 失败：$streamLoadError")
            return null
        }
        return try {
            block(r, stream)
        } catch (e: Throwable) {
            streamLoadError = e.message ?: e.javaClass.simpleName
            Log.e(TAG, "流式识别失败：$streamLoadError")
            null
        } finally {
            runCatching { stream.release() }
        }
    }

    /** 取流式识别的当前文本（已解码的中间结果）。 */
    fun streamText(r: OnlineRecognizer, s: OnlineStream): String =
        runCatching { r.getResult(s).text }.getOrDefault("")

    /** 是否到达端点（静音断句，可以把这句定稿上屏了）。 */
    fun streamIsEndpoint(r: OnlineRecognizer, s: OnlineStream): Boolean =
        runCatching { r.isEndpoint(s) }.getOrDefault(false)

    /** 流式识别最后失败原因，null = 正常。 */
    fun lastStreamError(): String? = streamLoadError

    /** 流式模型是否已就绪（指定档位）。 */
    fun streamReady(ctx: Context, tier: StreamModelDownloader.Tier): Boolean =
        StreamModelDownloader.isComplete(ctx, tier)

    /** 释放流式识别器（切档/空闲/退出时）。 */
    @Synchronized
    fun releaseStream() {
        runCatching { streamRecognizer?.release() }
        streamRecognizer = null
        streamTier = null
        streamLoadError = null
    }

    /** 流式也在 touch 时重置空闲计时；切档先释放旧识别器。 */
    private fun touchStream(ctx: Context, tier: StreamModelDownloader.Tier) {
        if (streamTier != null && streamTier != tier) releaseStream()
        if (KEEP_MODEL_LOADED) {
            idleHandler?.removeCallbacks(releaseIdleRunnable)
            return
        }
        val h = ensureIdleHandler()
        h.removeCallbacks(releaseIdleRunnable)
        h.postDelayed(releaseIdleRunnable, idleTimeoutMs)
    }

    /**
     * 重置空闲计时器：取消上一次的释放任务，重新倒计时。
     *
     * 常驻模式（[KEEP_MODEL_LOADED]）下**不安排任何释放任务**——模型加载后一直留着，
     * 下次按键零等待。只有测试显式关掉常驻时才走空闲释放路径。
     *
     * 必须在**后台 looper** 上操作 Handler（主线程也可以 post，但我们不想占用主线程
     * 的消息队列）。HandlerThread 懒创建，第一次语音才起，不用语音时零开销。
     */
    private fun touch(ctx: Context) {
        if (KEEP_MODEL_LOADED) {
            // 常驻：连空闲线程都不用起，彻底去掉 5 分钟定时释放
            idleHandler?.removeCallbacks(releaseIdleRunnable)
            return
        }
        val app = ctx.applicationContext
        val h = ensureIdleHandler()
        h.removeCallbacks(releaseIdleRunnable)
        // 用 applicationContext，避免持有 Activity 造成泄漏
        h.postDelayed(releaseIdleRunnable, idleTimeoutMs)
    }

    private fun ensureIdleHandler(): Handler {
        idleHandler?.let { return it }
        synchronized(this) {
            idleHandler?.let { return it }
            val t = HandlerThread("FeiheVoiceIdle").apply { start() }
            idleThread = t
            return Handler(t.looper).also { idleHandler = it }
        }
    }

    /**
     * 空闲到点：释放模型占的内存。
     *
     * 走 `@Synchronized` 和 withEngine 串行化——如果此刻正在识别，会等识别结束才释放，
     * 不会把正在用的原生指针释放掉。
     */
    @Synchronized
    private fun releaseIdle() {
        if (recognizer == null && vad == null && streamRecognizer == null && speakerExtractor == null) return
        Log.i(TAG, "空闲 ${idleTimeoutMs / 1000}s，释放语音模型（离线+流式）")
        runCatching { recognizer?.release() }
        recognizer = null
        offlineModel = null
        // Vad 也持有原生指针，一起释放
        runCatching { vad?.release() }
        vad = null
        loadError = null
        // 流式识别器也一起释放（两边都是常驻内存的负担）
        runCatching { streamRecognizer?.release() }
        streamRecognizer = null
        streamTier = null
        streamLoadError = null
        // 声纹提取器（28 MB 模型）同样常驻，内存紧张时一起让出
        releaseSpeaker()
    }

    /** 纯判断：哪些 trim level 需要让出模型。抽出来供 JVM 单测锁契约。 */
    internal fun shouldReleaseOnTrim(level: Int): Boolean = level >= TRIM_RELEASE_THRESHOLD

    /**
     * 释放阈值，对齐 Android `ComponentCallbacks2.TRIM_MEMORY_BACKGROUND = 40`。
     * 不直接引用 android 类，是为了让这段判断能在纯 JVM 单测里跑（无需 Robolectric）。
     *
     * 为什么是 40 而不是 10（2026-12-14 抬高）：
     * 原先 10（RUNNING_LOW）太敏感——系统只要轻微紧张（后台有 App 活动、键盘收起、
     * 隔夜被系统整理内存）就会触发，模型被让出后第二天第一次按语音又要冷加载 2.7s，
     * 「默认常驻」名存实亡。RUNNING_LOW(10)/CRITICAL(15)/UI_HIDDEN(20) 现在**都不释放**，
     * 只在进程真进后台 LRU(40) 或更危险(60/80)时才让出——那时用户没在打字，让出正合适。
     * 轻度等级不释放省下的常驻收益，大于多占 82MB 带来的被杀概率（IME 进程 adj 高，
     * 真到系统要杀时 60/80 这两级还会给一次主动让出的机会）。
     */
    internal const val TRIM_RELEASE_THRESHOLD = 40

    /**
     * 系统内存紧张时的兜底释放。
     *
     * 模型默认常驻（[KEEP_MODEL_LOADED]），但 Android 内存紧张时会按 level 回收进程；
     * 与其被整个杀掉（输入法全部状态丢失、下次冷启动更慢），不如主动让出这 82MB。
     * 释放阈值见 [shouldReleaseOnTrim]；由 [FeiheIme.onTrimMemory] 转发调用。
     */
    @Synchronized
    fun onTrimMemory(level: Int) {
        if (shouldReleaseOnTrim(level)) {
            if (recognizer != null || vad != null || streamRecognizer != null || speakerExtractor != null) {
                Log.i(TAG, "系统内存紧张(level=$level)，让出语音模型内存")
                releaseIdle()
            }
        }
    }

    /** 测试用：设置空闲超时（毫秒），立即生效于下一次 touch。 */
    internal fun setIdleTimeoutForTest(ms: Long) { idleTimeoutMs = ms }

    /** 测试用：直接触发一次空闲释放，返回是否真的释放了东西。 */
    @Synchronized
    internal fun forceReleaseIdleForTest(): Boolean {
        val had = recognizer != null || vad != null
        releaseIdle()
        return had
    }

    /**
     * 把一段 PCM16 转成 [-1,1] 的浮点样本。
     *
     * 纯函数，单独出来是为了能跑 JVM 单测——`AudioRecord` 给的是 Short，
     * 除错一个数（32768 vs 32767、忘了归一化）在真机上的表现是"识别全是噪声"，
     * 而这类错误只靠听根本定位不到。
     */
    fun pcm16ToFloat(pcm: ShortArray): FloatArray =
        FloatArray(pcm.size) { i -> pcm[i] / 32768.0f }
}
