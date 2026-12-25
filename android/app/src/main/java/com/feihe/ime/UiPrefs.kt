package com.feihe.ime

import android.content.Context

/**
 * 纯 Android 侧的界面开关。
 *
 * ## 为什么不进 `config.ini`
 *
 * 引擎配置（`core::config`）是 **Windows 和 Android 共用**的：方案、输入方式、繁体、
 * 联想、学习。往里加一个 `qwerty_digits_row` 字段，桌面端就要跟着解析一个自己永远用不到、
 * 也永远不显示的键。而这个开关描述的只是"手机键盘顶上要不要多一排数字键"，
 * 是壳的呈现方式，不是引擎的行为。
 *
 * 所以边界划在这里：**引擎决定"能打出什么"，壳决定"怎么摆给人看"**。
 * 代价是这些开关不会随 `config.ini` 备份走——可接受，它们不是用户数据，
 * 换台机器重新勾一次即可。
 */
object UiPrefs {
    private const val FILE = "feihe_ui"
    private const val KEY_QWERTY_DIGITS_ROW = "qwerty_digits_row"
    private const val KEY_VOICE = "voice"
    private const val KEY_SMS_OTP = "sms_otp"
    private const val KEY_VOICE_CORRECT = "voice_correct"
    private const val KEY_SPEAKER_FILTER = "speaker_filter"
    private const val KEY_DEBUG_BIG_KEYS = "debug_big_keys"
    private const val KEY_VOICE_MODE = "voice_mode"
    private const val KEY_STREAM_TIER = "stream_tier"
    private const val KEY_AI_CORRECT = "ai_correct"
    private const val KEY_AI_KEY = "ai_correct_key"
    private const val KEY_AI_MODEL = "ai_correct_model"
    private const val KEY_AI_BASE_URL = "ai_correct_base_url"
    private const val KEY_OFFLINE_MODEL = "offline_model"

    /** 离线 ASR 模型档位（都不进 APK，用户按需下载）。 */
    enum class OfflineModel { SENSE_VOICE, SENSE_VOICE_Q4, PARAFORMER }

    /** 语音识别模式。流式=边说边出字；离线=说完一句整段识别。 */
    enum class VoiceMode { OFFLINE, STREAM }

    /**
     * 流式（边说边出字）**当前停用**。
     *
     * 流式那条路还有没排查完的问题（边说边出字时首句容易丢、实时文字面板和波形面板
     * 抢同一个槽位），暂时没空调试，所以先把入口整个封住：设置页不显示模式/档位/
     * 流式模型下载，[voiceMode] 一律返回 [VoiceMode.OFFLINE]——老用户 SharedPreferences
     * 里存着 STREAM 也不会走到那条路。
     *
     * 代码都留着（`voice/VoiceLiveText.kt`、`StreamModelDownloader`、
     * `VoiceEngine.streamRecognizer`），调好了把这里改回 `true`，UI 和引擎会自动恢复。
     */
    const val STREAM_ENABLED = false

    /** 流式模型的档位。两个模型都留在手机上，可随时切换。 */
    enum class StreamTier { BASE, HQ }

    private fun prefs(ctx: Context) =
        ctx.getSharedPreferences(FILE, Context.MODE_PRIVATE)

    /**
     * 字母页顶排数字行（1-0 直按输入）是否显示。**默认关**——
     * 2026-12-11 严格对齐豆包 26 键：豆包没有顶排数字行（4 行结构），
     * 数字靠 QWERTY 行1 上滑 1-0 + 123 页承担。想要实体数字排的用户可在此打开。
     *
     * 候选条下方那排独立的「数字选词行」已删除（点候选选词即可，见 docs/后续待办.md A2），
     * 所以本开关打开时这排数字键也兼作数字选词入口；关闭时数字输入/选词走
     * QWERTY 行1 上滑 1-0 或 123 页（对齐豆包的行为）。
     */
    /** 离线识别模型。**默认 SenseVoiceSmall q8**（中英混合微调，自带标点）；q4 省流量、paraformer 轻量可切回。 */
    fun offlineModel(ctx: Context): OfflineModel = runCatching {
        OfflineModel.valueOf(prefs(ctx).getString(KEY_OFFLINE_MODEL, "SENSE_VOICE") ?: "SENSE_VOICE")
    }.getOrDefault(OfflineModel.SENSE_VOICE)

    fun setOfflineModel(ctx: Context, model: OfflineModel) =
        prefs(ctx).edit().putString(KEY_OFFLINE_MODEL, model.name).apply()

    fun showQwertyDigitsRow(ctx: Context): Boolean =
        prefs(ctx).getBoolean(KEY_QWERTY_DIGITS_ROW, false)

    fun setShowQwertyDigitsRow(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_QWERTY_DIGITS_ROW, on).apply()

    /**
     * 语音面板开关。默认开；没模型/没授权时面板自己会降级为不可用。
     */
    fun voiceEnabled(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_VOICE, true)

    fun setVoiceEnabled(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_VOICE, on).apply()

    /**
     * 语音识别结果 × 自造词库 的本地纠错。**默认关。**
     *
     * 这个功能会**改写用户说的话**——属于「宁可没有也不能错」的那一类。
     * 不主动打开就不该有任何一次识别结果被替换。判据见
     * [com.feihe.ime.voice.VoiceCorrect]：拼音完全吻合才替换、长度必须一致、可撤销。
     */
    fun voiceCorrect(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_VOICE_CORRECT, false)

    fun setVoiceCorrect(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_VOICE_CORRECT, on).apply()

    /**
     * 说话人区分（「只识别一个人说的话」）。**默认关。**
     *
     * 开了之后：一次录音里按 VAD 段分别取声纹，按相似度归成若干人，**只留说得最多的
     * 那个人**（按识别出的字数算），旁人的话丢掉——解决「旁边有人插话，识别结果穿插在
     * 一起很乱」。不绑具体声纹、不需要注册，每次录音现场判定。
     *
     * 需要额外下一个 28 MB 的声纹模型（[com.feihe.ime.voice.SpeakerModelDownloader]）；
     * 没下模型时该开关不起作用（识别照旧，不会丢字）。
     */
    fun speakerFilter(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_SPEAKER_FILTER, false)

    fun setSpeakerFilter(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_SPEAKER_FILTER, on).apply()

    // ── AI 纠错（直连硅基流动等 OpenAI 兼容接口，用户自带 key）──────────
    //
    // 默认关，且只在**用户主动打开 + 填了 key 和模型**后才发任何一个网络请求。
    // key 存在应用私有 SharedPreferences（MODE_PRIVATE），不进 config.ini、不进备份。

    /** AI 纠错开关，默认关。 */
    fun aiCorrect(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_AI_CORRECT, false)

    fun setAiCorrect(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_AI_CORRECT, on).apply()

    /** 用户填的 API Key（存在应用私有 SharedPreferences，设置页用密码框显示）。 */
    fun aiKey(ctx: Context): String = prefs(ctx).getString(KEY_AI_KEY, "") ?: ""

    fun setAiKey(ctx: Context, key: String) =
        prefs(ctx).edit().putString(KEY_AI_KEY, key.trim()).apply()

    /**
     * 模型名称。默认给硅基流动上真实可用的免费小模型 `Qwen/Qwen2.5-7B-Instruct`
     * （璇玑网关 request_log 里有 200 的成功记录）。
     */
    fun aiModel(ctx: Context): String =
        prefs(ctx).getString(KEY_AI_MODEL, "Qwen/Qwen2.5-7B-Instruct") ?: "Qwen/Qwen2.5-7B-Instruct"

    fun setAiModel(ctx: Context, model: String) =
        prefs(ctx).edit().putString(KEY_AI_MODEL, model.trim()).apply()

    /** OpenAI 兼容接口根地址，默认硅基流动。 */
    fun aiBaseUrl(ctx: Context): String =
        prefs(ctx).getString(KEY_AI_BASE_URL, com.feihe.ime.voice.AiCorrectClient.DEFAULT_BASE_URL)
            ?: com.feihe.ime.voice.AiCorrectClient.DEFAULT_BASE_URL

    fun setAiBaseUrl(ctx: Context, url: String) =
        prefs(ctx).edit().putString(KEY_AI_BASE_URL, url.trim()).apply()

    /**
     * 从短信读取验证码。**默认关**。
     *
     * 这是整个输入法里唯一会碰「别人发给你的内容」的功能，读的还是短信——权限本身
     * 就是敏感权限。所以默认值必须是 false：用户没主动打开，就不该有任何一条短信
     * 被读。打开后还有两道闸（系统授权 + 当前是验证码框），见 [com.feihe.ime.clip.SmsOtp]。
     */
    fun smsOtp(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_SMS_OTP, false)

    fun setSmsOtp(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_SMS_OTP, on).apply()

    /**
     * **调试用大键盘**。默认关。
     *
     * 打开后键高从 46dp 放大到 120dp、字号同比放大，用来排查「点击落错键」
     * 「命中区与视觉键帽不一致」这类纯几何问题——正常尺寸下偏差被压缩，肉眼看不出来。
     *
     * 为什么做成运行时开关而不是编译期分支：切布局要重新打包的那几轮，光打包就
     * 浪费十几分钟，还容易把调试分支忘在正式包里。开关是同一个包内即时生效。
     */
    fun debugBigKeys(ctx: Context): Boolean = prefs(ctx).getBoolean(KEY_DEBUG_BIG_KEYS, false)

    fun setDebugBigKeys(ctx: Context, on: Boolean) =
        prefs(ctx).edit().putBoolean(KEY_DEBUG_BIG_KEYS, on).apply()

    /** 调试放大倍数：正常 1f，大键盘 2.6f（46dp → 120dp）。 */
    fun keyScale(ctx: Context): Float = if (debugBigKeys(ctx)) 2.6f else 1f

    /**
     * 当前语音识别模式。默认离线（现有行为不变，流式模型需要单独下载）。
     * 只有流式模型下好且用户手动切到 STREAM 才走边说边出字。
     *
     * [STREAM_ENABLED] 为 false 时**永远返回离线**：停用期间哪怕 SharedPreferences
     * 里还留着 STREAM 也按离线跑，绝不把用户丢进那条已知有问题的路径。
     */
    fun voiceMode(ctx: Context): VoiceMode {
        if (!STREAM_ENABLED) return VoiceMode.OFFLINE
        return runCatching {
            VoiceMode.valueOf(prefs(ctx).getString(KEY_VOICE_MODE, "OFFLINE") ?: "OFFLINE")
        }.getOrDefault(VoiceMode.OFFLINE)
    }

    fun setVoiceMode(ctx: Context, mode: VoiceMode) =
        prefs(ctx).edit().putString(KEY_VOICE_MODE, mode.name).apply()

    /** 流式模型档位，默认基础版（26MB，低端机也能跑）。 */
    fun streamTier(ctx: Context): StreamTier = runCatching {
        StreamTier.valueOf(prefs(ctx).getString(KEY_STREAM_TIER, "BASE") ?: "BASE")
    }.getOrDefault(StreamTier.BASE)

    fun setStreamTier(ctx: Context, tier: StreamTier) =
        prefs(ctx).edit().putString(KEY_STREAM_TIER, tier.name).apply()
}

