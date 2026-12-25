package com.feihe.ime

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Bundle
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.core.view.doOnLayout
import com.feihe.ime.engine.NativeEngine
import com.feihe.ime.voice.ModelDownloadService
import com.feihe.ime.voice.ModelDownloader
import com.feihe.ime.voice.SenseVoiceDownloader
import com.feihe.ime.voice.SpeakerModelDownloader
import com.feihe.ime.voice.StreamModelDownloader
import com.feihe.ime.voice.VoiceEngine
import java.io.File

/**
 * 设置页。
 *
 * ## 三个入口，缺一个都会有人找不到
 *
 * 1. **键盘状态条右侧的齿轮** —— 打字时最顺手，用户第一次装完就在这儿；
 * 2. **系统设置 → 输入法 → 飞鹤 → 设置** —— 走 `service` 的
 *    `android:settingsActivity` 属性（见 `AndroidManifest.xml`），系统自己会读；
 * 3. **桌面图标** —— 装在「飞鹤输入法」名下，从应用列表也能进。
 *
 * 三者指向同一个 Activity。**只有一个入口是不够的**：输入法不像普通 App，
 * 用户装完不会去桌面找它，也不会想到「设置里还有一个输入法子菜单」。
 *
 * ## 为什么用代码搭 UI 而不是 XML
 *
 * 这一页只有「几行开关 + 两行单选」，XML 要三份文件（layout / 两个 selector），
 * 而且改一个间距要跳两个文件。和 `KeyboardView` 同一个理由：真值在代码里，
 * 少一份要同步的东西。
 *
 * ## 引擎没加载时
 *
 * 从桌面进入时输入法进程可能还没起，`NativeEngine.init` 会在这里补一次。
 * 如果 `.so` 本身加载失败，`settings()` 返回 `null`，页面照常显示但开关全部禁用，
 * 顶部给一句「引擎未就绪」——**不要假装能改**，改了写不进去比不给改更糟。
 */
class SettingsActivity : Activity() {

    private var cfg: NativeEngine.Settings? = null

    /**
     * 「语音模型」那一行的描述文字控件。
     *
     * 下载进度要频繁刷新它（每 256 KB 一次），只能定点改这一个 TextView——
     * 以前收到广播就 `setContentView(buildUi())` 整页重建，一次下载近百次重建，
     * 表现就是「设置窗口卡住」。
     */
    private var voiceModelDesc: TextView? = null

    /** 「声纹模型」那一行的描述文字控件。理由同上：下载进度只改这一个 TextView。 */
    private var speakerModelDesc: TextView? = null

    /**
     * 整页那个 ScrollView 的 id。
     *
     * `buildUi()` 每次都新建一棵视图树，重建后要拿滚动位置只能靠 id 去 `findViewById`
     * ——这是「点一下设置项，页面唰地回到顶部」的修法（见 [rebuildUi]）。
     */
    private val scrollViewId = View.generateViewId()
    /** 重建前记下的滚动位置。用字段而非局部变量，避免连续重建时后一次读到尚未布局好的新树（scrollY=0）。 */
    private var savedScrollY: Int = 0
    private var schemeBox: LinearLayout? = null
    private var inputBox: LinearLayout? = null
    private var assistBox: LinearLayout? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // 从桌面图标进来时输入法服务没起过，数据目录也还没注册。
        // `paths::init` 是 OnceLock，从输入法那边已经注册过的话这次是空操作。
        NativeEngine.init(filesDir.absolutePath)
        cfg = NativeEngine.settings()
        setContentView(buildUi())
    }

    /**
     * 重建整页（改完设置项要让选中态、描述文字立刻反映出来）。
     *
     * **必须把滚动位置带过去。** `setContentView` 换的是整棵树，新的 ScrollView
     * 从 scrollY=0 开始——以前点一下「语音模式」这种在中段的单选行，页面就「唰」地
     * 弹回顶部，用户得重新往下翻（他自己都会怀疑是不是列表被清空重填了）。
     * 现在：重建前记下 scrollY，等新树布局完再滚回去（内容变矮时夹到最大可滚距离）。
     */
    private fun rebuildUi() {
        // 只在旧树已经布局完时刷新存档：否则新树刚 setContentView、还没 layout，
        // 此时读 scrollY 恒为 0，会把上一次的位置冲掉（连续重建跳回顶部的原因）。
        findViewById<ScrollView>(scrollViewId)?.takeIf { it.isLaidOut }?.let {
            savedScrollY = it.scrollY
        }
        val prev = savedScrollY
        setContentView(buildUi())
        // 布局完成后 `scrollTo` 才会被夹到「内容高度 - 可视高度」以内，
        // 内容变矮（比如删掉几行）时不会滚出边界，所以这里不用自己算最大位移。
        findViewById<ScrollView>(scrollViewId)?.doOnLayout { sv -> sv.scrollTo(0, prev) }
    }

    /**
     * 下载进度广播。
     *
     * 注册在 [onStart]/[onStop] 而不是 onCreate：Activity 不可见时还在收广播
     * 是白耗电，而且重建 UI（`setContentView`）会让回调打到一个已经不在屏幕上的
     * 视图树里。
     *
     * 收到「完成」时要做三件事：`VoiceEngine.invalidate()` 让引擎重新加载（它可能
     * 因为刚启动时模型还不存在、把 `loadError` 缓存住了），重画 UI，弹一句提示。
     */
    private val downloadReceiver = object : android.content.BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
            val state = intent?.getStringExtra(ModelDownloadService.EXTRA_STATE)
            when (state) {
                // **进度只改一行文字，绝不整页重建。**
                //
                // 之前这里写的是 `rebuildUi()`：228 MB 每 256 KB 报一次进度，
                // 就是近千次整页重建（几十个 View + 每次重新查引擎状态），
                // 主线程全堵在这儿——用户看到的就是「设置窗口卡住」，其它按钮点不动。
                // 顺带把「滚动条跳回顶部」也修掉。
                ModelDownloadService.STATE_RUNNING -> {
                    val done = intent.getLongExtra(ModelDownloadService.EXTRA_DONE, 0)
                    val total = intent.getLongExtra(ModelDownloadService.EXTRA_TOTAL, 1)
                    val pct = if (total > 0) (done * 100 / total).toInt() else 0
                    val mb = done / 1024 / 1024
                    // 只改正在下的那一行（声纹模型 / 语音模型），别把另一行也写乱
                    val isSpeaker = intent.getStringExtra(ModelDownloadService.EXTRA_MODEL) ==
                        ModelDownloadService.MODEL_SPEAKER
                    (if (isSpeaker) speakerModelDesc else voiceModelDesc)
                        ?.text = "下载中 $pct%（$mb MB）"
                }
                // 结束态才重建一次：布局要变回「已就绪」或显示失败原因
                ModelDownloadService.STATE_OK -> {
                    VoiceEngine.invalidate()
                    toast("语音模型已就绪")
                    rebuildUi()
                }
                ModelDownloadService.STATE_FAIL -> {
                    val msg = intent.getStringExtra(ModelDownloadService.EXTRA_NAME) ?: "未知原因"
                    android.util.Log.w("FeiheSettings", "模型下载失败：$msg")
                    toast("下载失败：$msg")
                    rebuildUi()
                }
                ModelDownloadService.STATE_CANCELLED -> rebuildUi()
            }
        }
    }

    override fun onStart() {
        super.onStart()
        val f = android.content.IntentFilter(ModelDownloadService.ACTION_PROGRESS)
        if (android.os.Build.VERSION.SDK_INT >= 33) {
            registerReceiver(downloadReceiver, f, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(downloadReceiver, f)
        }
    }

    override fun onStop() {
        runCatching { unregisterReceiver(downloadReceiver) }
        super.onStop()
    }

    // ── 页面骨架 ────────────────────────────────────────────────────

    private fun buildUi(): View {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(BG)
        }

        root.addView(
            TextView(this).apply {
                text = "飞鹤输入法"
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 22f)
                setTextColor(TEXT)
                setPadding(dp(20f), dp(24f), dp(20f), dp(2f))
            },
        )
        root.addView(
            TextView(this).apply {
                text = if (cfg == null) {
                    "引擎未就绪，设置项暂时不可改"
                } else {
                    "引擎 ${NativeEngine.coreVersion()}　·　改动立即生效"
                }
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                setTextColor(if (cfg == null) DANGER else SUB)
                setPadding(dp(20f), 0, dp(20f), dp(12f))
            },
        )

        val list = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(12f), 0, dp(12f), dp(24f))
        }

        // 输入方式放在最上面：它解释的是「为什么我打 xian 出了西安」，比方案更常被问
        inputBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        list.addView(card("输入方式", inputBox!!))
        renderInputMode()

        // 输入方案（只有双拼模式用得上，但不隐藏：切了模式才发现选错了更糟）
        schemeBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        list.addView(card("双拼方案", schemeBox!!))
        renderScheme()

        // 辅助码：和 Windows 端同一份配置（`assist_mode`）。手机上候选条最左边有
        // 「形」按钮，点一下开始打形码——没有物理 Tab 键，所以入口做成了按钮。
        assistBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        list.addView(card("辅助码", assistBox!!))
        renderAssist()

        // 「候选个数」这一项已删除：候选条不再有数量上限，收起态横滑、展开态滚动，
        // 「一屏给几个」不再是一个需要用户设置的量。留着一个不起作用的选项比删掉更糟
        // ——用户会以为改了没用是 bug。

        list.addView(
            card(
                "输出",
                switchRow("输出繁体", "上屏时把简体转成繁体", cfg?.traditional == true) {
                    set("traditional", it)
                },
            ),
        )

        list.addView(
            card(
                "学习",
                switchRow("上屏后联想", "在候选条末尾给出下一个词", cfg?.suggest == true) {
                    set("suggest", it)
                },
                switchRow("记住常用词", "常打的词排到前面", cfg?.learn == true) {
                    set("learn", it)
                },
                // 玄学/易学词（干支、易经、奇门、六壬、六爻、神煞）不再单列开关：
                // 它们已经并进主词典，默认就能打出来（用户要求「不要开关」）。
            ),
        )

        // 模糊音：和 Windows 端同一份配置（`fuzzy`）。默认全关——普通话标准的人
        // 开了只会多出重码，只有真有口音才值得勾。
        list.addView(card("模糊音", fuzzyCard()))

        // 学习数据清理。以前这三样只能靠覆盖备份，手机上根本没有出口。
        list.addView(
            card(
                "学习数据",
                actionRow("清空动态词频", "忘掉「哪个词该排前面」的学习结果") { confirmClear("freq", "词频") },
                actionRow("清空自造词", "删掉逐段拼出来的词，下次要重新造") { confirmClear("phrase", "自造词") },
                actionRow("清空置顶", "取消所有手动置顶") { confirmClear("pin", "置顶") },
                actionRow("清空降权", "取消所有手动降权") { confirmClear("demote", "降权") },
            ),
        )

        // 键盘 / 语音：这两项是手机壳自己的呈现方式，开关存在 SharedPreferences
        // 而不是引擎的 config.ini（桌面端没有对应概念）。引擎没加载也能改，
        // 所以走 alwaysEnabled。
        list.addView(
            card(
                "键盘与语音",
                switchRow(
                    "顶排数字行",
                    "字母页最上面加一排 1-0 直按输数字（默认关，对齐豆包 4 行布局；数字走上滑或 123 页；开启后也兼数字选词）",
                    UiPrefs.showQwertyDigitsRow(this),
                    alwaysEnabled = true,
                ) { UiPrefs.setShowQwertyDigitsRow(this, it) },
                switchRow(
                    "语音输入",
                    "点状态条上的麦克风说一句、出一句；关闭后不申请录音权限",
                    UiPrefs.voiceEnabled(this),
                    alwaysEnabled = true,
                ) { on ->
                    UiPrefs.setVoiceEnabled(this, on)
                    // 权限只在这里申请：InputMethodService 不是 Activity，
                    // 从输入法进程弹系统授权框会被拒。打开设置页时顺手要一次。
                    if (on) requestMicPermissionIfNeeded()
                },
                switchRow(
                    "语音结果按自造词纠正",
                    "识别结果和自造词库拼音完全吻合才替换（默认关；长按麦克风可撤销）",
                    UiPrefs.voiceCorrect(this),
                    alwaysEnabled = true,
                ) { UiPrefs.setVoiceCorrect(this, it) },
                switchRow(
                    "只识别一个人说话（说话人区分）",
                    speakerFilterSummary(),
                    UiPrefs.speakerFilter(this),
                    alwaysEnabled = true,
                ) { on ->
                    UiPrefs.setSpeakerFilter(this, on)
                    // 没下声纹模型就打开：直接引到下载，否则开关开了没效果，用户会以为坏了
                    if (on && !VoiceEngine.speakerReady(this)) downloadSpeakerModel()
                    rebuildUi()
                },
                actionRow("声纹模型", speakerModelSummary()) { downloadSpeakerModel() },
                switchRow(
                    "AI 纠错（联网）",
                    aiCorrectSummary(),
                    UiPrefs.aiCorrect(this),
                    alwaysEnabled = true,
                ) { UiPrefs.setAiCorrect(this, it); rebuildUi() },
                actionRow("配置 AI 纠错 / 测试效果", "填 API Key 和模型名；提供测试按钮验证效果") {
                    showAiCorrectConfig()
                },
                actionRow("语音模型", voiceModelSummary()) { showVoiceInfo() },
                choiceRow(
                    "离线模型：SenseVoice q8（中英微调、自带标点，约 228 MB）",
                    UiPrefs.offlineModel(this) == UiPrefs.OfflineModel.SENSE_VOICE,
                    enabled = true,
                    desc = if (VoiceEngine.offlineModelReady(this, UiPrefs.OfflineModel.SENSE_VOICE)) "已下载" else "未下载，点下方下载",
                ) {
                    UiPrefs.setOfflineModel(this, UiPrefs.OfflineModel.SENSE_VOICE)
                    VoiceEngine.invalidate()
                    rebuildUi()
                },
                choiceRow(
                    "离线模型：SenseVoice q4（省流量，约 124 MB）",
                    UiPrefs.offlineModel(this) == UiPrefs.OfflineModel.SENSE_VOICE_Q4,
                    enabled = true,
                    desc = if (VoiceEngine.offlineModelReady(this, UiPrefs.OfflineModel.SENSE_VOICE_Q4)) "已下载" else "未下载，点下方下载",
                ) {
                    UiPrefs.setOfflineModel(this, UiPrefs.OfflineModel.SENSE_VOICE_Q4)
                    VoiceEngine.invalidate()
                    rebuildUi()
                },
                choiceRow(
                    "离线模型：轻量 paraformer（81 MB，旧版）",
                    UiPrefs.offlineModel(this) == UiPrefs.OfflineModel.PARAFORMER,
                    enabled = true,
                    desc = if (VoiceEngine.offlineModelReady(this, UiPrefs.OfflineModel.PARAFORMER)) "已下载" else "未下载，点下方下载",
                ) {
                    UiPrefs.setOfflineModel(this, UiPrefs.OfflineModel.PARAFORMER)
                    VoiceEngine.invalidate()
                    rebuildUi()
                },
                // 流式（边说边出字）暂时停用：入口整个收起来，见 UiPrefs.STREAM_ENABLED。
                // 留一份 patch 级的开关而不是删代码——调好了改回 true 这些行自动回来。
                *if (UiPrefs.STREAM_ENABLED) arrayOf<View>(
                    // 识别模式：离线=说完一句整段识别；流式=边说边出字。
                    choiceRow(
                        "语音模式：离线（说完整段识别）",
                        UiPrefs.voiceMode(this) == UiPrefs.VoiceMode.OFFLINE,
                        enabled = true,
                    ) {
                        UiPrefs.setVoiceMode(this, UiPrefs.VoiceMode.OFFLINE)
                        VoiceEngine.releaseStream()
                        rebuildUi()
                    },
                    choiceRow(
                        "语音模式：流式（边说边出字）",
                        UiPrefs.voiceMode(this) == UiPrefs.VoiceMode.STREAM,
                        enabled = true,
                    ) {
                        UiPrefs.setVoiceMode(this, UiPrefs.VoiceMode.STREAM)
                        rebuildUi()
                    },
                    // 流式档位：两个模型都保留在手机上，可随时切换。
                    choiceRow(
                        "流式模型：基础版（26 MB）",
                        UiPrefs.streamTier(this) == UiPrefs.StreamTier.BASE,
                        enabled = true,
                        desc = if (VoiceEngine.streamReady(this, StreamModelDownloader.Tier.BASE)) "已下载" else "点下方下载",
                    ) {
                        UiPrefs.setStreamTier(this, UiPrefs.StreamTier.BASE)
                        VoiceEngine.releaseStream()
                        rebuildUi()
                    },
                    choiceRow(
                        "流式模型：高质量版（162 MB）",
                        UiPrefs.streamTier(this) == UiPrefs.StreamTier.HQ,
                        enabled = true,
                        desc = if (VoiceEngine.streamReady(this, StreamModelDownloader.Tier.HQ)) "已下载" else "点下方下载",
                    ) {
                        UiPrefs.setStreamTier(this, UiPrefs.StreamTier.HQ)
                        VoiceEngine.releaseStream()
                        rebuildUi()
                    },
                    actionRow("下载当前流式模型", streamModelSummary()) { downloadCurrentStream() },
                ) else emptyArray(),
            ),
        )

        // 隐私：整个输入法里唯一会碰「别人发给你的内容」的开关，单独一张卡，**默认关**。
        // 和语音放一起容易让人以为是一类东西——语音是本地处理自己的声音，短信是读
        // 第三方发来的文字，敏感程度不一样。
        list.addView(
            card(
                "隐私",
                switchRow(
                    "从短信读取验证码",
                    "只在验证码输入框里读最近 10 分钟的短信，只取数字本身（默认关）",
                    UiPrefs.smsOtp(this),
                    alwaysEnabled = true,
                ) { on ->
                    if (!on) {
                        UiPrefs.setSmsOtp(this, false)
                        return@switchRow
                    }
                    // 先不落盘：授权是异步的，等 onRequestPermissionsResult 再决定。
                    // 否则用户拒绝了权限、开关却显示「已开启」，下次进来才发现没生效。
                    if (hasSmsPermission()) {
                        UiPrefs.setSmsOtp(this, true)
                    } else {
                        requestPermissions(arrayOf(Manifest.permission.READ_SMS), REQ_SMS)
                    }
                },
                actionRow("读什么、什么时候读", "短信权限的完整说明") { showSmsInfo() },
            ),
        )

        list.addView(
            card(
                "数据",
                actionRow("导出备份", "设置、个人词库、词频、自造词、联想打包成 ${Backup.suggestedName()}") {
                    exportBackup()
                },
                actionRow("导入备份", "用备份里的数据覆盖当前数据（导入前会再确认一次）") {
                    importBackup()
                },
            ),
        )

        // 个人词库单独一个卡片，不和整包备份混在一起：常来这一页的人有一半
        // 就是想「把搜狗词库导进来」或者「把手机上的词带走」，塞在备份里
        // 意味着他要先理解 zip 是什么。
        val dictBox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        dictBox.addView(
            TextView(this).apply {
                // 引擎没加载时给空串，而不是「未导入」——这两件事必须分清
                text = "当前：" + NativeEngine.dictSource()
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                setTextColor(SUB)
                setPadding(dp(14f), dp(2f), dp(14f), dp(6f))
            },
        )
        dictBox.addView(
            actionRow(
                "导入词库",
                "文本格式，每行「词 + Tab + 全拼」；搜狗导出和电脑端导出都是这个格式",
            ) { dictImport() },
        )
        dictBox.addView(
            actionRow("导出词库", "把全部词库导出成文本，可带回电脑端用") { dictExport() },
        )
        dictBox.addView(
            actionRow("从搜狗导入", "下载来的 .scel 细胞词库，或者搜狗导出的 .bin / .txt") {
                importSogouDict()
            },
        )
        dictBox.addView(
            actionRow(
                "编译个人词库",
                "把导入的文本编译成 user.bin，让查询走映射而不是文本回退",
            ) { runBusy { NativeEngine.dictCompile() } },
        )
        list.addView(card("个人词库", dictBox))

        val scroll = ScrollView(this).apply {
            id = scrollViewId
            addView(list)
        }
        root.addView(
            scroll,
            LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f),
        )
        return root
    }

    /**
     * 模糊音九条，一条一个开关。
     *
     * 写的是逗号分隔的规则名（`z_zh,n_l`），core 的 `Rules::from_key` 认这个格式；
     * **和 Windows 端同一份配置**，这边勾完回到电脑上也是同一套。
     */
    private fun fuzzyCard(): View {
        val box = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val on = (cfg?.fuzzy ?: "").split(',').filter { it.isNotEmpty() }.toMutableSet()
        FUZZY_RULES.forEach { (key, label, desc) ->
            box.addView(
                switchRow(label, desc, on.contains(key)) { checked ->
                    if (checked) on.add(key) else on.remove(key)
                    val v = on.joinToString(",")
                    set("fuzzy", v)
                    cfg = cfg?.copy(fuzzy = v)
                },
            )
        }
        return box
    }

    /** 清空一类学习数据，先确认一次——这几项都不可撤销。 */
    private fun confirmClear(kind: String, label: String) {
        AlertDialog.Builder(this)
            .setTitle("清空$label")
            .setMessage("不可撤销，确定吗？")
            .setPositiveButton("清空") { _, _ ->
                val n = NativeEngine.clearData(kind)
                toast(if (n > 0) "已清空 $n 条$label" else "本来就是空的")
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun card(title: String, vararg rows: View): View {
        val box = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            background = GradientDrawable().apply {
                cornerRadius = dp(10f).toFloat()
                setColor(CARD)
            }
            setPadding(0, dp(6f), 0, dp(6f))
        }
        box.addView(
            TextView(this).apply {
                text = title
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                setTextColor(SUB)
                setPadding(dp(14f), dp(6f), dp(14f), dp(2f))
            },
        )
        rows.forEach { box.addView(it) }
        // card 之间留白：紧贴着会看成一张大卡片
        box.layoutParams = LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT,
        ).apply { bottomMargin = dp(12f) }
        return box
    }

    private fun switchRow(
        label: String,
        desc: String,
        checked: Boolean,
        // 纯界面开关不依赖引擎：引擎没加载时用户也应该能关掉顶排数字行。
        alwaysEnabled: Boolean = false,
        onToggle: (Boolean) -> Unit,
    ): View {
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14f), dp(8f), dp(10f), dp(8f))
        }
        row.addView(
            textBlock(label, desc),
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
        )
        row.addView(
            Switch(this).apply {
                isChecked = checked
                isEnabled = cfg != null || alwaysEnabled
                // 先 setChecked 再挂监听：反过来的话上面那行会触发一次「刚改成这个值」，
                // 每次进设置页都白写一遍配置。
                setOnCheckedChangeListener { _, v -> onToggle(v) }
            },
        )
        return row
    }

    /**
     * 输入方式：双拼 / 全拼。
     *
     * 对应的就是 `config.ini` 的 `pinyin_mode`，**和 Windows 端同一个字段**——
     * 不另开一个 Android 专用键，那样两端的「我现在是哪种模式」就会各说一套。
     *
     * 两个文案都写清楚「打什么」，因为用户分不清「双拼模式」和「双拼方案」的区别：
     * 方式 = 你按的键是什么，方案 = 双拼码怎么排（小鹤 / 微软）。
     */
    private fun renderInputMode() {
        val box = inputBox ?: return
        box.removeAllViews()
        val pinyin = cfg?.pinyin == true
        val enabled = cfg != null
        box.addView(
            choiceRow(
                "双拼（默认）",
                !pinyin,
                enabled,
                "打 nihc 出「你好」。查不到时也认全拼（nihao 一样出「你好」）",
            ) {
                set("pinyin", "0")
                cfg = cfg?.copy(pinyin = false)
                renderInputMode()
            },
        )
        box.addView(
            choiceRow(
                "全拼",
                pinyin,
                enabled,
                "一律按全拼解释：xian 出「先」，不是「西安」",
            ) {
                set("pinyin", "1")
                cfg = cfg?.copy(pinyin = true)
                renderInputMode()
            },
        )
    }

    private fun renderScheme() {
        val box = schemeBox ?: return
        box.removeAllViews()
        val cur = cfg?.scheme ?: "xiaohe"
        listOf("xiaohe" to "小鹤双拼", "ms" to "微软双拼").forEach { (key, label) ->
            box.addView(
                choiceRow(label, cur == key, cfg != null) {
                    set("scheme", key)
                    cfg = cfg?.copy(scheme = key)
                    renderScheme()
                },
            )
        }
    }

    /**
     * 辅助码方案：关闭 / 自然码（1 键）/ 小鹤音形（2 键）。
     *
     * 写的是 `config.ini` 的 `assist_mode`，**和 Windows 端同一个字段**：手机上改成
     * 自然码，回到电脑上也是自然码。默认小鹤——双拼方案默认就是小鹤，配套的形码
     * 是官方码。
     */
    private fun renderAssist() {
        val box = assistBox ?: return
        box.removeAllViews()
        val cur = cfg?.assistMode ?: "xiaohe"
        val rows = listOf(
            Triple("off", "关闭", "不启用。候选条上不会出现「形」按钮"),
            Triple("ziranma", "自然码辅助码（1 键）", "打部首读音首字母：的 b、打 s、机 m"),
            Triple("xiaohe", "小鹤音形（2 键，默认）", "首末部件各一键：劫 tl、狱 qq、机 mj"),
        )
        rows.forEach { (key, label, desc) ->
            box.addView(
                choiceRow(label, cur == key, cfg != null, desc) {
                    set("assist_mode", key)
                    cfg = cfg?.copy(assistMode = key)
                    renderAssist()
                },
            )
        }
    }

    private fun choiceRow(
        label: String,
        selected: Boolean,
        enabled: Boolean,
        desc: String? = null,
        onClick: () -> Unit,
    ): View {
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14f), dp(10f), dp(14f), dp(10f))
            isEnabled = enabled
            setOnClickListener { if (enabled) onClick() }
        }
        val texts = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        texts.addView(
            TextView(this).apply {
                text = label
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                setTextColor(if (selected) ACCENT else TEXT)
            },
        )
        if (desc != null) {
            texts.addView(
                TextView(this).apply {
                    text = desc
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                    setTextColor(SUB)
                },
            )
        }
        row.addView(
            texts,
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
        )
        row.addView(
            TextView(this).apply {
                text = if (selected) "✓" else ""
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
                setTextColor(ACCENT)
                setPadding(dp(8f), 0, dp(4f), 0)
            },
        )
        return row
    }

    /**
     * 一行「点一下就有事发生」的条目（右侧一个 `›`）。
     *
     * 和 [choiceRow] 分开：那个是单选，右边是勾；这个是动作，右边是箭头。两者混用
     * 会让人以为「导出备份」是个选中状态。
     */
    private fun actionRow(label: String, desc: String, onClick: () -> Unit): View {
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14f), dp(10f), dp(14f), dp(10f))
            // 引擎没就绪时禁用：备份的清单来自引擎，点下去只会弹「引擎未就绪」
            isEnabled = cfg != null
            alpha = if (cfg != null) 1f else 0.4f
            setOnClickListener { if (cfg != null) onClick() }
        }
        val texts = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        texts.addView(
            TextView(this).apply {
                text = label
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                setTextColor(TEXT)
            },
        )
        val descView = TextView(this).apply {
            text = desc
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            setTextColor(SUB)
        }
        texts.addView(descView)
        // 「语音模型」那一行要把描述留个引用：下载进度每 256 KB 就发一次广播，
        // 只有它的文字会变，整页重建是灾难（见 downloadReceiver 的注释）。
        if (label == "语音模型") voiceModelDesc = descView
        if (label == "声纹模型") speakerModelDesc = descView
        row.addView(texts, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        row.addView(
            TextView(this).apply {
                text = "›"
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 18f)
                setTextColor(SUB)
                setPadding(dp(8f), 0, dp(2f), 0)
            },
        )
        return row
    }

    // ── 备份：导出 / 导入 ───────────────────────────────────────────────
    //
    // 走系统的文件选择器（SAF）而不是自己拼路径：不用申请存储权限，用户还能自己
    // 决定存到哪（下载目录、SD 卡、网盘 App 的同步目录都行）。代价是只能拿到一个
    // Uri，读写都通过 `contentResolver`——这也正是 [Backup] 那两个函数的签名。

    @Suppress("DEPRECATION")
    private fun exportBackup() {
        val i = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "application/zip"
            putExtra(Intent.EXTRA_TITLE, Backup.suggestedName())
        }
        runCatching { startActivityForResult(i, REQ_EXPORT) }
            .onFailure { toast("这台设备上没有能找到的文件管理器") }
    }

    @Suppress("DEPRECATION")
    private fun importBackup() {
        val i = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            // 有的文件管理器把 zip 报成 octet-stream，只写 application/zip 会让备份包
            // 在选择器里变灰选不中——所以放开 MIME，用扩展名和内容自己判。
            type = "*/*"
            putExtra(
                Intent.EXTRA_MIME_TYPES,
                arrayOf("application/zip", "application/x-zip-compressed", "application/octet-stream"),
            )
        }
        runCatching { startActivityForResult(i, REQ_IMPORT) }
            .onFailure { toast("这台设备上没有能打开文件的应用") }
    }

    // 个人词库：导入 / 导出
    //
    // 引擎那边只认文件路径（dict::export_to / import_from），但 SAF 给的是 Uri。
    // 所以这里负责「Uri 与临时文件」这一小段：先落到 cacheDir 里的一个临时文件，
    // 把路径交给引擎，完事就删。为什么不像 [Backup] 那样直接把流递给引擎：
    // core 的依赖政策只有 tyme4rs，不接受「Java 回调的流」这种东西，而为了它
    // 多写一层 shim，比一次临时文件拷贝更没有把握。

    private fun dictExport() {
        val i = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            // 纯文本：导出来是能用记事本打开、能直接拷到电脑上用的东西，
            // 不是只有本 App 认识的二进制。
            type = "text/plain"
            putExtra(Intent.EXTRA_TITLE, "feihe-dict-" + Backup.stamp() + ".txt")
        }
        runCatching { startActivityForResult(i, REQ_DICT_EXPORT) }
            .onFailure { toast("这台设备上没有能找到的文件管理器") }
    }

    private fun dictImport() {
        val i = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            // 同样放开 MIME：txt 常被报成 octet-stream，写死 text/plain 会变灰
            type = "*/*"
            putExtra(Intent.EXTRA_MIME_TYPES, arrayOf("text/plain", "application/octet-stream"))
        }
        runCatching { startActivityForResult(i, REQ_DICT_IMPORT) }
            .onFailure { toast("这台设备上没有能打开文件的应用") }
    }

    /**
     * 从搜狗词库文件导入：`.scel` 细胞词库 / `.bin` / `.txt`。
     *
     * 和 [dictImport] 是两条路：那边只收「词 + Tab + 全拼」的文本，这边收的是
     * 搜狗自己的格式（词是二进制里抠出来的，拼音要现场注）。用户从搜狗词库网站
     * 下载下来的就是 `.scel`，所以这个入口必须单独存在。
     *
     * MIME 依然放开（不写死类型）：`.scel` 在文件管理器里普遍被报成
     * `application/octet-stream`，写死类型会让文件变灰选不中。
     */
    private fun importSogouDict() {
        val i = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(
                Intent.EXTRA_MIME_TYPES,
                arrayOf(
                    "application/octet-stream",
                    "application/x-sogou-scel",
                    "text/plain",
                ),
            )
        }
        runCatching { startActivityForResult(i, REQ_SOGOU_IMPORT) }
            .onFailure { toast("这台设备上没有能打开文件的应用") }
    }

    /**
     * 搜狗词库导入的 Uri → 临时文件 → 引擎。
     *
     * 结果**必须用对话框显示**，不能只弹 Toast：摘要有好几行（读入 N 个文件、
     * 解析 N 条、新增 N 条）。Toast 一长就被截断，用户看到的是半句话。
     * 这也是 2026-11-06 那个「导入后没有任何提示」的一半原因——提示走的是
     * 单行 Toast，且成功路径上没有摘要。
     */
    private fun sogouTransfer(uri: Uri) {
        // 扩展名要保住：引擎按扩展名选解析器（.scel / .bin / .txt），
        // 临时文件叫 dict-in.tmp 的话会被判成「不认识的扩展名」。
        val name = queryDisplayName(uri) ?: "dict.scel"
        val ext = name.substringAfterLast('.', "").lowercase()
        val tmp = File(cacheDir, "sogou-in" + if (ext.isEmpty()) "" else ".$ext")
        toast("导入中…")
        Thread {
            val result = runCatching {
                val input = contentResolver.openInputStream(uri)
                if (input == null) {
                    NativeEngine.SogouImport(false, "打不开这个文件", 0)
                } else {
                    input.use { src -> tmp.outputStream().use { src.copyTo(it) } }
                    NativeEngine.sogouImport(tmp.absolutePath)
                }
            }.getOrElse { NativeEngine.SogouImport(false, it.message ?: "导入失败", 0) }
            tmp.delete()
            runOnUiThread {
                AlertDialog.Builder(this)
                    .setTitle(if (result.ok) "导入完成" else "没能导入")
                    .setMessage(result.message)
                    .setPositiveButton("好", null)
                    .show()
                // 导入成功就要让「当前：…」那行小字和开关状态跟上
                if (result.ok) {
                    cfg = NativeEngine.settings()
                    rebuildUi()
                }
            }
        }.start()
    }

    /** 从 SAF 的 Uri 里问出文件名（带扩展名）。取不到就返回 null。 */
    private fun queryDisplayName(uri: Uri): String? = runCatching {
        contentResolver.query(uri, null, null, null, null)?.use { c ->
            val i = c.getColumnIndex(android.provider.OpenableColumns.DISPLAY_NAME)
            if (i >= 0 && c.moveToFirst()) c.getString(i) else null
        }
    }.getOrNull()

    /** Uri 与临时文件互转，然后交给引擎。返回给用户看的那句话由引擎给。 */
    private fun dictTransfer(uri: Uri, import: Boolean) {
        val tmp = File(cacheDir, if (import) "dict-in.txt" else "dict-out.txt")
        runBusy {
            try {
                if (import) {
                    // 只读、带缓冲：一份词库文本通常在几百 KB 到几 MB。
                    val input = contentResolver.openInputStream(uri)
                    if (input == null) {
                        "ERR 打不开这个文件"
                    } else {
                        input.use { src -> tmp.outputStream().use { src.copyTo(it) } }
                        NativeEngine.dictImport(tmp.absolutePath)
                    }
                } else {
                    val r = NativeEngine.dictExport(tmp.absolutePath)
                    // 引擎写完了才把内容搬到用户选的位置；导出失败就什么都不动，
                    // 免得在用户的下载目录里留下一个空文件。
                    if (r.startsWith("OK")) {
                        val out = contentResolver.openOutputStream(uri)
                        if (out == null) {
                            "ERR 写不进这个位置"
                        } else {
                            out.use { dst -> tmp.inputStream().use { it.copyTo(dst) } }
                            r
                        }
                    } else {
                        r
                    }
                }
            } finally {
                tmp.delete()
            }
        }
    }

    @Deprecated("SAF 的旧回调；没有 androidx.activity 就先用它，行为完全一样")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != RESULT_OK) return
        val uri = data?.data ?: return
        when (requestCode) {
            REQ_EXPORT -> runBusy { Backup.export(this, uri) }
            REQ_DICT_EXPORT -> dictTransfer(uri, import = false)
            REQ_DICT_IMPORT -> dictTransfer(uri, import = true)
            REQ_SOGOU_IMPORT -> sogouTransfer(uri)
            REQ_IMPORT -> {
                // 导入是**破坏性**的（先清后写），必须确认一次再动手。
                AlertDialog.Builder(this)
                    .setTitle("导入备份")
                    .setMessage(
                        "会用备份里的数据覆盖当前的设置、个人词库、词频、置顶、自造词、联想。\n\n" +
                            "当前数据不会保留。确定继续吗？",
                    )
                    .setPositiveButton("导入") { _, _ -> runBusy { Backup.import(this, uri) } }
                    .setNegativeButton("取消", null)
                    .show()
            }
        }
    }

    /**
     * 干活 + 汇报结果。
     *
     * **必须离开主线程**：导出要读几 MB，导入完还要重编译个人词库（百毫秒级），
     * 在主线程做就是一次肉眼可见的卡顿。线程里只碰 [Backup] 和引擎，UI 一律回主线程改。
     */
    private fun runBusy(block: () -> String) {
        toast("处理中…")
        Thread {
            val result = runCatching { block() }
            runOnUiThread {
                toast(result.getOrElse { it.message ?: "失败" })
                if (result.isSuccess) {
                    // 导入会换掉 config.ini，方案/输入方式可能变了，整页重建一次
                    cfg = NativeEngine.settings()
                    rebuildUi()
                }
            }
        }.start()
    }

    // ── AI 纠错（联网，默认关，用户自带 key）────────────────────────────

    /** 设置页那行的摘要：开没开、key/模型填没填，一眼看清。 */
    private fun aiCorrectSummary(): String {
        if (!UiPrefs.aiCorrect(this)) return "默认关。开启后语音识别结果会发给在线模型纠错"
        val model = UiPrefs.aiModel(this)
        val key = UiPrefs.aiKey(this)
        return when {
            key.isBlank() -> "已开启，但未填 API Key（点此配置）"
            model.isBlank() -> "已开启，但未填模型名称（点此配置）"
            else -> "已开启：$model（点此修改 / 测试）"
        }
    }

    /**
     * AI 纠错配置面板：API Key + 模型 + 接口地址 + 测试按钮。
     *
     * 输入框用代码构造 `EditText` 塞进 AlertDialog，和设置页 buildUi 同一个理由——
     * 不为三个输入框另开 XML 布局。**测试按钮**开一个线程真发一次请求，用固定的
     * 错别字样例看效果；不改任何上屏内容，纯粹验证 key/模型/网络通不通。
     */
    private fun showAiCorrectConfig() {
        val ctx = this
        val box = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val pad = dp(16f)
        box.setPadding(pad, dp(4f), pad, dp(4f))

        val keyInput = android.widget.EditText(this).apply {
            hint = "API Key（sk-…）"
            setText(UiPrefs.aiKey(ctx))
            inputType = android.text.InputType.TYPE_CLASS_TEXT or
                android.text.InputType.TYPE_TEXT_VARIATION_PASSWORD
        }
        val modelInput = android.widget.EditText(this).apply {
            hint = "模型名，如 Qwen/Qwen2.5-7B-Instruct"
            setText(UiPrefs.aiModel(ctx))
        }
        val baseInput = android.widget.EditText(this).apply {
            hint = "接口地址"
            setText(UiPrefs.aiBaseUrl(ctx))
        }
        val sample = "今天我去超市买了苹果，和同学约好明天一起聚餐"
        val status = TextView(this).apply {
            text = "测试样例：$sample"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            setTextColor(SUB)
            setPadding(0, dp(8f), 0, 0)
        }
        fun label(s: String) = TextView(this).apply { text = s }
        box.addView(label("API Key"))
        box.addView(keyInput)
        box.addView(label("模型名称"))
        box.addView(modelInput)
        box.addView(label("接口地址（OpenAI 兼容）"))
        box.addView(baseInput)
        box.addView(status)

        val dialog = AlertDialog.Builder(this)
            .setTitle("AI 纠错（联网）")
            .setView(box)
            .setPositiveButton("保存") { _, _ ->
                UiPrefs.setAiKey(this, keyInput.text.toString())
                UiPrefs.setAiModel(this, modelInput.text.toString())
                UiPrefs.setAiBaseUrl(this, baseInput.text.toString())
                toast("已保存")
                rebuildUi()
            }
            .setNegativeButton("取消", null)
            .setNeutralButton("测试效果", null) // 下面覆盖监听，避免点测试就关闭对话框
            .create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_NEUTRAL).setOnClickListener {
                val key = keyInput.text.toString().trim()
                val model = modelInput.text.toString().trim()
                val base = baseInput.text.toString().trim().ifEmpty {
                    com.feihe.ime.voice.AiCorrectClient.DEFAULT_BASE_URL
                }
                if (key.isEmpty() || model.isEmpty()) {
                    status.text = "请先填写 API Key 和模型名称"
                    return@setOnClickListener
                }
                status.text = "测试中…"
                Thread {
                    var msg: String
                    try {
                        val cfg = com.feihe.ime.voice.AiCorrectClient.Config(
                            enabled = true, apiKey = key, model = model, baseUrl = base,
                        )
                        val out = com.feihe.ime.voice.AiCorrectClient.correct(cfg, sample)
                        msg = "原文：$sample\n纠错：$out"
                    } catch (e: com.feihe.ime.voice.AiCorrectClient.AiCorrectException) {
                        msg = "测试失败（${e.kind}）：${e.message}"
                    } catch (e: Exception) {
                        msg = "测试失败：${e.message}"
                    }
                    runOnUiThread { status.text = msg }
                }.start()
            }
        }
        dialog.show()
    }

    private fun toast(text: String) {
        Toast.makeText(this, text, Toast.LENGTH_LONG).show()
    }

    /**
     * 语音模型状态 + 隐私说明。
     *
     * 隐私这条必须写在设置页里而不是只在 README：用户有权在授权麦克风之前就知道
     * "录音不出本机"。模型是离线 paraformer（见 `docs/Android-方案.md` §4），
     * 没有任何联网上传路径。
     */
    private fun hasSmsPermission(): Boolean =
        checkSelfPermission(Manifest.permission.READ_SMS) == PackageManager.PERMISSION_GRANTED

    /**
     * 短信权限的授权结果。
     *
     * **必须等这里再写开关**：`requestPermissions` 是异步的，在点击回调里直接写
     * 「已开启」会出现「权限被拒但开关是开的」——用户下次进来发现验证码不提示，
     * 也看不出是权限问题。拒绝时顺便说清楚退化成什么（只能从剪贴板识别）。
     */
    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != REQ_SMS) return
        val granted = grantResults.isNotEmpty() &&
            grantResults[0] == PackageManager.PERMISSION_GRANTED
        UiPrefs.setSmsOtp(this, granted)
        if (!granted) toast("没有短信权限，验证码只能从剪贴板识别")
        // 开关的真实状态取决于授权结果，整页重画一次最省事
        rebuildUi()
    }

    /**
     * 短信验证码的权限说明。
     *
     * 这段话的作用是让用户在**授权之前**就知道边界：读哪些、什么时候读、读完留下什么。
     * 和语音那条隐私说明同一个理由——不能等用户点了同意再解释。
     */
    private fun showSmsInfo() {
        AlertDialog.Builder(this)
            .setTitle("短信验证码")
            .setMessage(
                "默认关闭，打开后也只做这几件事：\n\n" +
                    "· 只在当前输入框是「验证码框」（数字框或提示里带验证码）时读，平时一个字都不读；\n" +
                    "· 只查最近 10 分钟内的几条短信，目的是找 4-8 位数字；\n" +
                    "· 短信正文不保存、不联网、不进剪贴板历史，用完只留下那串数字；\n" +
                    "· 键盘收起就停止监听。\n\n" +
                    "关掉这个开关后，本输入法不再读取短信。",
            )
            .setPositiveButton("知道了", null)
            .show()
    }

    private fun requestMicPermissionIfNeeded() {
        if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) return
        // 只在用户主动打开语音时申请一次；拒绝了也不反复弹，设置页有说明。
        requestPermissions(arrayOf(android.Manifest.permission.RECORD_AUDIO), 1)
    }

    /** 各档位大小（MB）。 */
    private fun offlineMb(model: UiPrefs.OfflineModel): Long = when (model) {
        UiPrefs.OfflineModel.SENSE_VOICE -> SenseVoiceDownloader.Tier.Q8.totalBytes
        UiPrefs.OfflineModel.SENSE_VOICE_Q4 -> SenseVoiceDownloader.Tier.Q4.totalBytes
        UiPrefs.OfflineModel.PARAFORMER -> ModelDownloader.totalBytes
    } / 1024 / 1024

    private fun offlineFiles(ctx: Context, model: UiPrefs.OfflineModel): List<String> = when (model) {
        UiPrefs.OfflineModel.SENSE_VOICE -> SenseVoiceDownloader.presentFiles(ctx, SenseVoiceDownloader.Tier.Q8)
        UiPrefs.OfflineModel.SENSE_VOICE_Q4 -> SenseVoiceDownloader.presentFiles(ctx, SenseVoiceDownloader.Tier.Q4)
        UiPrefs.OfflineModel.PARAFORMER -> ModelDownloader.presentFiles(ctx)
    }.map { it.remote }

    /** 当前 sensevoice 档位显示名。 */
    private fun offlineLabel(model: UiPrefs.OfflineModel): String = when (model) {
        UiPrefs.OfflineModel.SENSE_VOICE -> "SenseVoiceSmall q8（中英微调，自带标点）"
        UiPrefs.OfflineModel.SENSE_VOICE_Q4 -> "SenseVoiceSmall q4（中英微调，省流量）"
        UiPrefs.OfflineModel.PARAFORMER -> "paraformer-zh-small（轻量）"
    }

    /**
     * 「语音模型」那一行右侧的状态文字。
     *
     * 三种状态要能一眼分辨，否则用户点了没反应会怀疑坏了：
     * 未下载 / 下载中（带百分比）/ 已就绪。
     */
    private fun voiceModelSummary(): String {
        val mb = offlineMb(UiPrefs.offlineModel(this))
        if (ModelDownloadService.running) {
            val total = ModelDownloadService.lastTotal
            val pct = if (total > 0) (ModelDownloadService.lastDone * 100 / total).toInt() else 0
            return "下载中 $pct%（$mb MB）"
        }
        if (!VoiceEngine.offlineModelReady(this, UiPrefs.offlineModel(this))) {
            return "未下载，点此下载（约 $mb MB）"
        }
        return if (VoiceEngine.fromDownload(this)) "已就绪（已下载）" else "已就绪（内置）"
    }

    /**
     * 「说话人区分」开关的说明文字。
     *
     * 没下声纹模型时要**明说**还缺什么——否则开关打开了没效果，用户会以为坏了。
     */
    private fun speakerFilterSummary(): String = if (VoiceEngine.speakerReady(this)) {
        "按声纹只留说得最多的那个人，旁人的话丢掉（不绑声纹、不注册，每次现场判定）"
    } else {
        "需先下载声纹模型（约 28 MB）；开启后按声纹只留说得最多的那个人（默认关）"
    }

    /** 「声纹模型」那一行的状态文字。 */
    private fun speakerModelSummary(): String {
        val mb = SpeakerModelDownloader.totalBytes / 1024 / 1024
        if (ModelDownloadService.running) {
            val total = ModelDownloadService.lastTotal
            val pct = if (total > 0) (ModelDownloadService.lastDone * 100 / total).toInt() else 0
            return "下载中 $pct%（$mb MB）"
        }
        return if (VoiceEngine.speakerReady(this)) "已就绪" else "未下载，点此下载（约 $mb MB）"
    }

    /**
     * 下载声纹模型（说话人区分用，28 MB）。
     *
     * 和 ASR 模型一样走前台服务（通知栏看进度、可取消、断点续传），只是
     * `EXTRA_MODEL` 传 [ModelDownloadService.MODEL_SPEAKER]。
     */
    private fun downloadSpeakerModel() {
        if (VoiceEngine.speakerReady(this)) {
            AlertDialog.Builder(this)
                .setTitle("声纹模型")
                .setMessage(
                    "模型：CAM++ 中文说话人（3dspeaker campplus zh-cn，192 维）\n" +
                        "大小：约 28 MB\n来源：魔搭社区（ModelScope）icefair2026/speaker-embedding-models\n\n" +
                        "只用于「只识别一个人说话」：把每段话的声纹两两比较，留下说得最多的那个人。" +
                        "声纹不上传、不保存、不绑定任何人。\n\n" +
                        "删除：重新点这一行可以删掉模型（删除后该开关自动失效）。",
                )
                .setNeutralButton("删除模型") { _, _ ->
                    SpeakerModelDownloader.dir(this).deleteRecursively()
                    VoiceEngine.releaseSpeaker()
                    toast("已删除声纹模型")
                    rebuildUi()
                }
                .setPositiveButton("知道了", null)
                .show()
            return
        }
        val mb = SpeakerModelDownloader.totalBytes / 1024 / 1024
        AlertDialog.Builder(this)
            .setTitle("下载声纹模型")
            .setMessage(
                "模型：CAM++ 中文说话人（3dspeaker campplus zh-cn）\n" +
                    "大小：约 $mb MB\n来源：魔搭社区（ModelScope）icefair2026/speaker-embedding-models\n\n" +
                    "用途：语音输入时按声纹只保留说得最多的那个人的话，旁边有人插话也不会混进来。" +
                    "建议在 Wi-Fi 下进行。",
            )
            .setPositiveButton("开始下载") { _, _ ->
                ModelDownloadService.start(this, ModelDownloadService.MODEL_SPEAKER)
                speakerModelDesc?.text = "下载中 0%"
            }
            .setNegativeButton("取消", null)
            .show()
    }

    /** 当前流式档位的下载状态。 */
    private fun streamModelSummary(): String {
        val tier = when (UiPrefs.streamTier(this)) {
            UiPrefs.StreamTier.BASE -> StreamModelDownloader.Tier.BASE
            UiPrefs.StreamTier.HQ -> StreamModelDownloader.Tier.HQ
        }
        val size = StreamModelDownloader.totalBytes(tier) / (1024 * 1024)
        if (ModelDownloadService.running) return "下载中…（看通知栏）"
        if (VoiceEngine.streamReady(this, tier)) return "已就绪（${tier.label}）"
        return "未下载，点此下载（约 $size MB）"
    }

    /** 下载当前选中的流式档位（走前台服务，带进度/断点续传）。 */
    private fun downloadCurrentStream() {
        val tier = when (UiPrefs.streamTier(this)) {
            UiPrefs.StreamTier.BASE -> StreamModelDownloader.Tier.BASE
            UiPrefs.StreamTier.HQ -> StreamModelDownloader.Tier.HQ
        }
        if (ModelDownloadService.running) {
            toast("已有下载在进行中")
            return
        }
        ModelDownloadService.start(this, tier.name)
        toast("开始下载${tier.label}，可在通知栏看进度")
    }

    private fun showVoiceInfo() {
        val model = UiPrefs.offlineModel(this)
        if (!VoiceEngine.offlineModelReady(this, model)) {
            showModelDownload()
            return
        }
        val src = if (VoiceEngine.fromDownload(this)) "已下载（魔搭 ModelScope）" else "内置"
        val files = offlineFiles(this, model).joinToString(", ").ifEmpty { assets.list("asr")?.joinToString(", ") ?: "（缺失）" }
        AlertDialog.Builder(this)
            .setTitle("语音模型")
            .setMessage(
                "当前模型：${offlineLabel(model)}\n" +
                    "模型来源：$src\n文件：$files\n\n" +
                    "识别全程在本机离线完成，录音不会上传、不会保存，也不经过任何网络请求。" +
                    "关闭「语音输入」后本输入法不再申请录音权限。\n\n" +
                    "注意：如果开启了「AI 纠错（联网）」，识别出的**文字**会发给用户自己配置的" +
                    "在线模型做纠错（录音本身仍不上传）。关闭该功能则完全离线。\n\n" +
                    "标点：" + if (model == UiPrefs.OfflineModel.SENSE_VOICE || model == UiPrefs.OfflineModel.SENSE_VOICE_Q4)
                        "SenseVoice 自带标点与数字规整，直接整句识别。" else
                        "按说话停顿自动在句中加逗号，句末补句号/问号（说慢一点、停顿明显些断句更准）。"
            )
            .setPositiveButton("知道了", null)
            .setNeutralButton("下载/删除模型") { _, _ -> confirmDeleteModel() }
            .show()
    }

    /**
     * 下载语音模型。
     *
     * SenseVoice 约 228 MB / 轻量 paraformer 约 81 MB，都没打进 APK——所有人替
     * 「不用语音」的用户背这几百 MB 不合理。这里给一个国内能直连的源（魔搭），
     * 点了就进前台服务下载，通知栏看进度。
     *
     * **必须让用户看到「多大、从哪下、下到哪」**：大流量在移动网络下不是小事，
     * 静默下载是真会被骂的。
     */
    private fun showModelDownload() {
        val model = UiPrefs.offlineModel(this)
        val mb = offlineMb(model)
        val partial = offlineFiles(this, model).sumOf { name ->
            val f = when (model) {
                UiPrefs.OfflineModel.SENSE_VOICE -> SenseVoiceDownloader.target(this, name, SenseVoiceDownloader.Tier.Q8)
                UiPrefs.OfflineModel.SENSE_VOICE_Q4 -> SenseVoiceDownloader.target(this, name, SenseVoiceDownloader.Tier.Q4)
                UiPrefs.OfflineModel.PARAFORMER -> java.io.File(ModelDownloader.dir(this), name)
            }
            if (f.isFile) f.length() else 0L
        }
        val resumed = if (partial > 0) "\n\n已下载 ${partial / 1024 / 1024} MB，将继续续传。" else ""
        AlertDialog.Builder(this)
            .setTitle("下载语音模型")
            .setMessage(
                "模型：${offlineLabel(model)}\n" +
                    "大小：约 $mb MB\n来源：魔搭社区（ModelScope）\n" +
                    "仓库：${if (model == UiPrefs.OfflineModel.PARAFORMER) "pengzhendong/sherpa-onnx-paraformer-zh-small"
                             else "icefair2026/sensevoice-small-codeswitch-q8"}\n\n" +
                    "下载后可以离线语音输入，录音不出本机、不联网。" +
                    "建议在 Wi-Fi 下进行。$resumed"
            )
            .setPositiveButton("开始下载") { _, _ ->
                VoiceEngine.invalidate()
                ModelDownloadService.start(this, model.name)
                // 不整页重建：重建会瞬间让滚动条回到顶部（用户刚点完「下载」会一闪），
                // 下载进度由 downloadReceiver 定点改 voiceModelDesc，完成态才重建。
                voiceModelDesc?.text = "下载中 0%"
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun confirmDeleteModel() {
        val model = UiPrefs.offlineModel(this)
        val mb = offlineMb(model)
        AlertDialog.Builder(this)
            .setTitle("删除语音模型")
            .setMessage("删掉当前档位模型后语音输入会不可用，需要重新下载（约 $mb MB）。")
            .setPositiveButton("删除") { _, _ ->
                when (model) {
                    UiPrefs.OfflineModel.SENSE_VOICE ->
                        SenseVoiceDownloader.dir(this, SenseVoiceDownloader.Tier.Q8).deleteRecursively()
                    UiPrefs.OfflineModel.SENSE_VOICE_Q4 ->
                        SenseVoiceDownloader.dir(this, SenseVoiceDownloader.Tier.Q4).deleteRecursively()
                    UiPrefs.OfflineModel.PARAFORMER -> ModelDownloader.dir(this).deleteRecursively()
                }
                VoiceEngine.invalidate()
                toast("已删除")
                rebuildUi()
            }
            .setNegativeButton("取消", null)
            .show()
    }

    private fun textBlock(label: String, desc: String): View {
        val box = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        box.addView(
            TextView(this).apply {
                text = label
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                setTextColor(TEXT)
            },
        )
        box.addView(
            TextView(this).apply {
                text = desc
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                setTextColor(SUB)
            },
        )
        return box
    }

    /** 改一项设置。写失败（引擎没加载）时静默——页面上开关本来也是禁用的。 */
    private fun set(key: String, value: Boolean) = set(key, if (value) "1" else "0")

    private fun set(key: String, value: String) {
        NativeEngine.setSetting(key, value)
    }

    private fun dp(v: Float): Int = (v * resources.displayMetrics.density + 0.5f).toInt()

    /**
     * 配色。**从 [Palette] 取，不在本文件写字面量**——深浅两套由系统夜间模式决定，
     * 页面每次进入都会重建（onCreate -> buildUi），所以退到后台改了系统主题，
     * 回来时颜色是新的，不需要额外监听 onConfigurationChanged。
     */
    private val palette by lazy { Palette.of(this) }
    private val BG get() = palette.bg
    private val CARD get() = palette.card
    private val TEXT get() = palette.text
    private val SUB get() = palette.sub
    private val ACCENT get() = palette.accent
    private val DANGER get() = palette.danger

    private companion object {
        /** 模糊音规则（键、标题、说明）。顺序和 core 的 `fuzzy::NAMES` 一致。 */
        val FUZZY_RULES = listOf(
            Triple("z_zh", "z = zh", "打 z 也出 zh 的字（自己 / 志己）"),
            Triple("c_ch", "c = ch", "打 c 也出 ch 的字"),
            Triple("s_sh", "s = sh", "打 s 也出 sh 的字（四 / 是）"),
            Triple("n_l", "n = l", "南方口音：南 / 兰 不分"),
            Triple("f_h", "f = h", "福建口音：发 / 花 不分"),
            Triple("l_r", "l = r", "打 l 也出 r 的字"),
            Triple("an_ang", "an = ang", "前后鼻音：安 / 昂 不分"),
            Triple("en_eng", "en = eng", "前后鼻音：恩 / 鞥 不分"),
            Triple("in_ing", "in = ing", "前后鼻音：因 / 英 不分"),
        )

        /** 文件选择器的请求码。两个值够用就行，别和别的 startActivityForResult 撞。 */
        const val REQ_EXPORT = 1001
        const val REQ_IMPORT = 1002
        const val REQ_DICT_EXPORT = 1003
        const val REQ_DICT_IMPORT = 1004
        const val REQ_SOGOU_IMPORT = 1005

        /** 短信权限。和上面几个 startActivityForResult 的码分开，别撞。 */
        const val REQ_SMS = 1006
    }
}
