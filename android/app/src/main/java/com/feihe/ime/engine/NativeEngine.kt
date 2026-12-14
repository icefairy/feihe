package com.feihe.ime.engine

import android.util.Log

/**
 * Rust 引擎（`libfeihe_android.so`）的入口。
 *
 * 这一层的全部职责是**别让引擎的问题把输入法拖死**：`.so` 没打进包里、ABI 不对、
 * 符号名对不上，都会在第一次调用时抛 `UnsatisfiedLinkError`。如果直接在键盘的
 * 按键回调里调原生方法，那一刻就是整个输入法崩溃、用户正在写的字全丢。
 *
 * 所以：统一出口 + 一次尝试加载 + 失败后静默降级（返回空串，界面按「没有候选」
 * 处理）。日志里留一行，`adb logcat -s FeiheIme` 就能看见到底为什么降级。
 */
object NativeEngine {

    private const val TAG = "FeiheIme"

    /**
     * 辅助码筛选一次要多少个候选。
     *
     * 比普通候选（9 个）大得多：形码筛完通常只剩一两个，但「同形码不同字」偶尔会
     * 有十几个（小鹤只打 1 键时）。手机上候选条是横向滚动，多给几个不用翻页。
     */
    private const val ASSIST_LIMIT = 50

    /** 加载过一次就不再重试：失败是确定性的，每次按键都 try 一遍纯属浪费。 */
    private var state: LoadState = LoadState.NotTried

    private enum class LoadState { NotTried, Ok, Failed }

    /** 引擎是否可用。界面据此决定「中文态能不能真的出候选」。 */
    val available: Boolean
        get() = ensureLoaded()

    private fun ensureLoaded(): Boolean {
        if (state == LoadState.NotTried) {
            state = try {
                System.loadLibrary("feihe_android")
                LoadState.Ok
            } catch (e: UnsatisfiedLinkError) {
                Log.e(TAG, "加载 libfeihe_android.so 失败：${e.message}")
                LoadState.Failed
            }
        }
        return state == LoadState.Ok
    }

    /** 引擎版本 + 架构，例如 `0.3.12 (aarch64)`。加载失败返回 "未加载"。 */
    fun coreVersion(): String =
        if (ensureLoaded()) runCatching { coreVersionNative() }.getOrElse { "调用失败" } else "未加载"

    /**
     * 键盘上敲的一串全拼 → 小鹤双拼码。`nihao` → `nihc`、`zhongguo` → `vsgo`。
     *
     * 里面是按「最长音节优先」猜的切分，不用你自己加空格。
     * 失败返回空串：还没打完（`nih`）、或者拼了不存在的音节（`zzz`），
     * 对编码这件事来说结论一样——没有结果。
     */
    fun encodePhrase(pinyin: String): String =
        if (ensureLoaded()) runCatching { encodePhraseNative(pinyin) }.getOrElse { "" } else ""

    /** 是不是一个完整合法的拼音音节。引擎没加载时一律 false（保守：不当作音节）。 */
    fun isSyllable(text: String): Boolean =
        if (ensureLoaded()) runCatching { isSyllableNative(text) }.getOrElse { false } else false

    /**
     * 初始化引擎：数据目录 + 时区偏移。**必须在任何查询之前调一次**。
     *
     * 不调的话 core 那边数据目录为空，`paths::dir()` 会直接 panic（这是刻意的：
     * 宁可炸在入口，也不要静默把文件写到 `/` 下面）。
     *
     * `utcOffsetMinutes` 给自定义短语的 `{hour}` 之类变量用——Rust 侧拿不到时区。
     */
    /**
     * 引擎数据目录（`init` 传进来的那个绝对路径）。
     *
     * 给 [phrases] 这类需要**直接读文件**的场景用：自造词是低频小文件，
     * 整读一次几毫秒，不值得为它再加一个 JNI 序列化接口。
     */
    private var dataDir: String = ""

    fun init(dataDir: String) {
        // 记下来给 `phrases()` 这类直接读文件的场景用。**必须在 ensureLoaded()
        // 之前赋值**：那样即使引擎加载失败，这条路径也还有值。
        this.dataDir = dataDir
        if (!ensureLoaded()) return
        val offset = java.util.TimeZone.getDefault().getOffset(System.currentTimeMillis()) / 60_000
        runCatching { initNative(dataDir, offset) }
            .onFailure { Log.e(TAG, "initNative 失败：${it.message}") }
    }

    /**
     * 按键串 → （实际用的码, 候选）。
     *
     * 第一个值是**状态条要显示的那个码**：全拼模式下打 `nihao` 会得到 `nihc`
     * （不相等 → 显示 `nihao→nihc`），双拼模式下原样当码（相等 → 不显示箭头）。
     *
     * 「这串按键是双拼码还是全拼」的判定在 core 里（`dict::lookup_input`），
     * 这里只传 `pinyinMode`。**不要在 Kotlin 里再判一次**：那是第二份真值，
     * 两边一旦分歧，症状是「候选莫名其妙不对」，根本查不到这里。
     *
     * 返回 `("" to emptyList())` 就是「没有码也没有候选」，不是错误。
     */
    fun lookupInput(input: String, pinyinMode: Boolean, limit: Int = 9): Lookup {
        if (input.isEmpty() || !ensureLoaded()) return Lookup("", emptyList(), emptyList())
        val raw = runCatching { lookupInputNative(input, pinyinMode, limit) }
            .getOrElse { return Lookup("", emptyList(), emptyList()) }
        if (raw.isEmpty()) return Lookup("", emptyList(), emptyList())
        // 第一行是码，剩下的是候选；若有整句，末尾还有 `#seg` 标记行和分段数据
        // （每行 `段码\t候选…`）。分段由 core 在这次查询里顺手算好搭车回来，
        // 壳**不要**再调一次 JNI 重算——那等于同一段 DP 每次按键跑两遍。
        val lines = raw.split('\n')
        val segIdx = lines.indexOf(SEG_MARK)
        val words = if (segIdx >= 0) lines.subList(1, segIdx) else lines.drop(1)
        val segments = if (segIdx >= 0) {
            lines.subList(segIdx + 1, lines.size).mapNotNull { line ->
                val parts = line.split('\t')
                // 至少要有段码 + 一个候选；格式不对的行直接丢掉，别让半截数据进 UI
                if (parts.size < 2) null else SegmentChoice(parts[0], parts.drop(1))
            }
        } else {
            emptyList()
        }
        return Lookup(lines[0], words, segments)
    }

    /**
     * 带辅助码筛选的候选：**一个音节**（普通组合态）或**一个分段的码**（逐段选择时）。
     *
     * 和 [lookupInput] 只差一个 `assist`。形码怎么算、筛哪些字全在 core，和 Windows
     * 端同一张表——壳这边一条匹配规则都不写，否则两端迟早筛出不同的字。
     *
     * 返回空表 = 真筛空了（形码打错）。调用方要如实显示「没有候选」，**不能**回退成
     * 不筛，否则用户会以为形码没生效。
     */
    fun lookupAssist(
        input: String,
        pinyinMode: Boolean,
        assist: String,
        limit: Int = ASSIST_LIMIT,
    ): List<String> {
        if (input.isEmpty() || assist.isEmpty() || !ensureLoaded()) return emptyList()
        val raw = runCatching { lookupAssistNative(input, pinyinMode, assist, limit) }
            .getOrElse { return emptyList() }
        return if (raw.isEmpty()) emptyList() else raw.split('\n').filter { it.isNotEmpty() }
    }

    /**
     * 把当前剪贴板文本交给 Rust 侧，给 `/fc` 反查用。
     *
     * core 的 `fancha` 不收闭包（它不许碰系统 API），所以只能这样中转。传空串 =
     * 清空：读不到新内容时，绝不能让 `/fc` 拿旧文本反查。
     */
    fun setClipboard(text: String) {
        if (!ensureLoaded()) return
        runCatching { setClipboardNative(text) }
    }

    /** 置顶 / 取消置顶。`code` 用 [Lookup.code]（查词用的双拼码），不是原始按键。 */
    fun togglePin(code: String, word: String): Boolean {
        if (code.isEmpty() || word.isEmpty() || !ensureLoaded()) return false
        return runCatching { togglePinNative(code, word) }.getOrDefault(false)
    }

    /** 降权 / 取消降权。 */
    fun toggleDemote(code: String, word: String): Boolean {
        if (code.isEmpty() || word.isEmpty() || !ensureLoaded()) return false
        return runCatching { toggleDemoteNative(code, word) }.getOrDefault(false)
    }

    /**
     * 清空一类学习数据，返回清掉几条。
     *
     * `kind`：`freq` 动态词频 / `phrase` 自造词 / `pin` 置顶 / `demote` 降权。
     */
    fun clearData(kind: String): Int {
        if (!ensureLoaded()) return 0
        return runCatching { clearDataNative(kind) }.getOrDefault(0)
    }

    /** [lookupInput] 的返回值。`segments` 非空 = words[0] 是各段第一名拼成的整句。 */
    data class Lookup(
        val code: String,
        val words: List<String>,
        val segments: List<SegmentChoice>,
    )

    /** 一段的候选（逐段选择 A1）。`code` 只给诊断/状态条用，界面显示的是 [words]。 */
    data class SegmentChoice(val code: String, val words: List<String>)

    /** JNI 返回串里「候选结束、分段数据开始」的标记行。候选和码都不可能以 # 开头。 */
    private const val SEG_MARK = "#seg"

    /**
     * 上一个上屏词后面可能接的词。空列表 = 没有联想（这也意味着候选条不该为它留位置）。
     *
     * 顺序是「你自己打过的优先，内置表补位」，这个顺序在 core 里定死了，界面**不要**
     * 重排——用户自己打过一次的词，对他永远比词库统计更可信。
     */
    fun suggest(prev: String, limit: Int = 4): List<String> {
        if (prev.isEmpty() || !ensureLoaded()) return emptyList()
        val raw = runCatching { suggestNative(prev, limit) }.getOrElse { return emptyList() }
        return if (raw.isEmpty()) emptyList() else raw.split('\n')
    }

    /**
     * 记一对「上次上屏 → 这次上屏」。上屏时调，越频繁越好——写盘节流在 core 里，
     * 这里不用自己攒。
     *
     * `prev` 为空时直接返回：`next::record` 本来也会拒掉，但那要过一次 JNI，
     * 而「本次输入的第一个词」是最常见的情况（每次切窗口后的第一下）。
     */
    fun record(prev: String, next: String) {
        if (prev.isEmpty() || next.isEmpty() || !ensureLoaded()) return
        runCatching { recordNative(prev, next) }
    }

    /**
     * 用户从候选里选了这个词：按码记一次，下次同码它往前排。
     *
     * 这是「自组词」真正生效的地方。之前只有 [record]（记词对给联想用），
     * 选词本身从来没被记住，所以自造词永远排不上来。
     *
     * [code] 必须是**查词用的码**（`lookupInput` 返回的那个），不是用户敲的原始
     * 字母——全拼模式下两者不同，传错就等于记到了别的码上。
     */
    fun learn(code: String, word: String) {
        if (code.isEmpty() || word.isEmpty() || !ensureLoaded()) return
        runCatching { learnNative(code, word) }
    }

    /**
     * 把一个「用户逐段拼出来的词」记成自造词。
     *
     * 和 [learn] 的区别：那个只记「码 → 词」的次数，作用范围仅限**词库里已有的词**
     * ——排序能把它们往前挪，但造不出新词。用户打「飞鹤」这种词库里没有的组合时，
     * 无论选多少次，下次还是只能横滑着一个个找。
     *
     * [pinyin] 必须是**全拼**（`fei he`），空格分隔。`phrase` 模块按全拼建索引，
     * 传双拼码进去下次查不到，等于白记。
     */
    fun learnPhrase(word: String, pinyin: String) {
        if (word.isEmpty() || pinyin.isEmpty() || !ensureLoaded()) return
        val saved = runCatching { learnPhraseNative(word, pinyin) }.getOrDefault(false)
        if (!saved) {
            // 内存里已经记上了（本次输入立刻可用），但**磁盘没写成功**——
            // 重启后这个词就没了。这条日志是用户报「造的词过几天又不见了」时
            // 唯一能查到实情的线索，别删。
            Log.w(TAG, "自造词写盘失败：word=[$word] pinyin=[$pinyin]（本次可用，重启后丢失）")
        }
    }

    /**
     * 反查「码 + 词」对应的全拼。返回空串 = 词库里没有这条。
     *
     * 用来判断「这是不是个新词」：查得到说明词库本来就有，不该记成自造词
     * （会往表里灌重复数据，而且自动切分沿用的默认候选也会被误记）。
     */
    fun pinyinOf(code: String, word: String): String {
        if (code.isEmpty() || word.isEmpty() || !ensureLoaded()) return ""
        return runCatching { pinyinOfNative(code, word) }.getOrDefault("")
    }

    /**
     * 双拼码 → 全拼（`fwhe` → `fei he`）。空串 = 码畸形。
     *
     * 自造词落库要全拼，而逐段选词时手上只有段码。**不能用 [pinyinOf]**：
     * 那个函数只在词库已有该词时才给结果，用户刚造的新词恰恰不在词库里，
     * 永远返回空 —— 这就是「组过一次词，下次还是没有」的根因。
     */
    fun decodePinyin(code: String): String {
        if (code.isEmpty() || !ensureLoaded()) return ""
        return runCatching { decodePinyinNative(code) }.getOrDefault("")
    }

    /**
     * 这条候选上屏时**吃掉输入开头多少键**（Rime 的 `Candidate::end()`）。
     *
     * 现场：打 `xtxirfhenwrs`（学习任何内容）时候选轴是「学习任何内容 / 学习 / 学」，
     * 点「学」只该吃掉 2 键，剩下 `xirfhenwrs` 留在组合串里继续打。以前没有这个
     * 语义，点它就把整串码一起清了——用户说的「选了一个字，其他拼音全没了」。
     *
     * 返回值口径（全部来自 core，**不要在这里另算**）：
     * - `>= code.length`：普通候选 / 认不出来 → 整串上屏
     * - `0 < used < code.length`：真·前缀候选 → 只吃前缀
     * - `0`：输入为空
     *
     * 两端共用 `feihe_core::dict::consumed_len`。Kotlin 里再写一份「按字数×2 估算」
     * 必然和 Windows 漂——`search` 是前缀匹配，更长的词会混进短前缀档。
     */
    fun consumedLen(code: String, word: String): Int {
        if (code.isEmpty() || word.isEmpty() || !ensureLoaded()) return code.length
        return runCatching { consumedLenNative(code, word) }.getOrDefault(code.length)
    }

    /**
     * 把一串码按需分段，返回每段 `(段码, 候选词)`。
     *
     * **退格进「逐字选词」必须走这里，不能用 `lookupInput` 带回来的 [Lookup.segments]**：
     * 引擎只在「整码查不到候选」时才顺手算分段。用户按退格要求拆词时，
     * 整码一定查得到（不然他压根没有词可拆），所以那条路上的 segments 恒为空，
     * 退格就会落到「删字母」，把用户的码吃掉一截。
     *
     * [bySyllable] 默认 true：**两个字母一个字**，退格逐字改字必须用这个。
     * 传 false 才是「最长可对齐词段」——`lqxbrj` 会被切成 `[留心][然]`，
     * 中间的字没有入口可换。
     *
     * 返回空表 = 这串码分不开（单音节，或某段查不到字）。
     */
    fun segments(
        code: String,
        limit: Int = 9,
        bySyllable: Boolean = true,
    ): List<Pair<String, List<String>>> {
        if (code.isEmpty() || limit <= 0 || !ensureLoaded()) return emptyList()
        val raw = runCatching { segmentNative(code, limit, bySyllable) }.getOrDefault("")
        if (raw.isEmpty()) return emptyList()
        return raw.split('\n').mapNotNull { line ->
            val parts = line.split('\t')
            if (parts.isEmpty() || parts[0].isEmpty()) return@mapNotNull null
            val segCode = parts[0]
            val words = parts.drop(1).filter { it.isNotEmpty() }
            if (words.isEmpty()) null else segCode to words
        }
    }

    /**
     * 读自造词库，返回 (词面, 全拼, 使用次数)。
     *
     * 文件格式：`词<TAB>全拼<TAB>次数`，全拼音节用空格分隔（`退格\ttui ge\t3`）。
     * 次数列可能不存在（老版本的文件只有两列）或为空/非法，一律按 1 处理
     * ——和 core/src/phrase.rs 的 parse() 口径一致（缺省 1）。
     *
     * 为什么直接读文件而不是加一个 JNI 列接口：自造词是**低频小文件**
     * （一个人一天造不了几个词），整读一次几毫秒；而 JNI 每加一个接口就要
     * 在 Rust/Kotlin 两侧各写一份序列化，为这点收益不值得。
     * 用户真正需要的是「纠错时能用上这些词」，不是「有个 API」。
     *
     * 第三列「次数」是语音纠错按用户频率优先的依据（用户 2026-11-14 反馈）：
     * 同音同长的两个候选，用户打得多的那个更该被选中。
     */
    fun phrases(): List<Triple<String, String, Long>> {
        if (!ensureLoaded()) return emptyList()
        val f = runCatching { java.io.File(filesDirPath(), "phrases.txt") }.getOrNull() ?: return emptyList()
        if (!f.isFile) return emptyList()
        return runCatching {
            f.readLines(Charsets.UTF_8).mapNotNull { line ->
                val parts = line.split('\t')
                if (parts.size < 2) return@mapNotNull null
                val word = parts[0].trim()
                val pinyin = parts[1].trim()
                // 次数缺省/坏值都当 1，和 core 端 parse() 一致；负数也归 1
                val freq = parts.getOrNull(2)?.trim()?.toLongOrNull()?.takeIf { it > 0 } ?: 1L
                // 全拼必须是「音节 空格 音节」的形式，空或带制表符的都算坏数据
                if (word.isEmpty() || pinyin.isEmpty() || pinyin.contains('\t')) null
                else Triple(word, pinyin, freq)
            }
        }.getOrDefault(emptyList())
    }

    /** 引擎数据目录（`NativeEngine.init` 传进来的那个）。 */
    private fun filesDirPath(): String = dataDir

    /**
     * 查某个全拼读音下的高频词（常用词语音纠错的候选来源）。
     *
     * 复用已有 encodePhrase（全拼→双拼码）+ lookupInput（按码查词，core 侧按词频
     * 排好序），不新增 JNI：省一次 Rust/Kotlin 序列化。引擎没加载/读音不合法 →
     * 空表（宁可不纠，也不拿错读音改用户的话）。
     */
    fun homophones(pinyin: String, limit: Int = 6): List<String> {
        if (pinyin.isEmpty() || !ensureLoaded()) return emptyList()
        val code = encodePhrase(pinyin)
        if (code.isEmpty()) return emptyList()
        return runCatching { lookupInput(code, false, limit).words }.getOrDefault(emptyList())
    }


    /**
     * 一批单字 → 各自的全拼读音（`退` → `tui`）。
     *
     * **不能走 `pinyinOf(code, word)`**：那个要先用拼音编出码才能反查，
     * 想要拼音得先知道拼音，是个死循环。`readings_for` 直接按字扫词库索引。
     *
     * 返回 `字 → 读音列表`（多音字多条）。查不到的字不出现在表里，
     * 纠错器据此跳过该字——宁可这次不纠，也不能拿猜的拼音去比对。
     */
    fun readings(text: String): Map<String, List<String>> {
        if (text.isEmpty() || !ensureLoaded()) return emptyMap()
        val raw = runCatching { readingsNative(text) }.getOrDefault("")
        if (raw.isEmpty()) return emptyMap()
        val out = LinkedHashMap<String, List<String>>()
        for (line in raw.split('\n')) {
            if (line.isEmpty()) continue
            val parts = line.split('\t')
            val ch = parts[0]
            if (ch.isEmpty()) continue
            val rs = parts.drop(1).filter { it.isNotEmpty() }
            if (rs.isNotEmpty()) out[ch] = rs
        }
        return out
    }

    /**
     * 把一段待上屏的文字按「输出繁体」开关转换。
     *
     * 开关判断在 JNI 侧 core 的 `zhconv::apply` 里（关着就原样返回、纯 ASCII
     * 走快路径），这里只做「引擎没加载 / JNI 抛异常 → 原样返回」的兜底：
     * **绝不能因为转换把用户要打的字吞掉**。
     *
     * 学习/记录仍用未转换的简体原文（词库按简体索引），所以只在上屏那一刻
     * 调用，别把转换后的字回灌进 learn/record。
     */
    fun convert(text: String): String {
        if (text.isEmpty() || !ensureLoaded()) return text
        return runCatching { convertTextNative(text) }.getOrDefault(text)
    }

    /**
     * 设置页的开关快照。`null` = 引擎没加载，设置页据此显示「引擎未就绪」而不是
     * 一排点了没反应的开关。
     */
    data class Settings(
        /** `xiaohe` 或 `ms`。 */
        val scheme: String,
        /** true = 全拼模式（不按双拼解释按键）。 */
        val pinyin: Boolean,
        val traditional: Boolean,
        val suggest: Boolean,
        val learn: Boolean,
        /** 辅助码方案：off / ziranma / xiaohe。和 Windows 端同一份配置。 */
        val assistMode: String,
        /** 模糊音规则，逗号分隔（`z_zh,n_l`），全关是空串。和 Windows 端同一份配置。 */
        val fuzzy: String,
    )

    fun settings(): Settings? {
        if (!ensureLoaded()) return null
        val raw = runCatching { configNative() }.getOrElse { return null }
        // 格式是 `key=value;key=value`，解析出错时按默认值兜底而不是抛异常：
        // 设置页拿不到值只需要显示默认，没必要崩。
        val map = raw.split(';')
            .mapNotNull { kv ->
                val i = kv.indexOf('=')
                if (i <= 0) null else kv.substring(0, i) to kv.substring(i + 1)
            }
            .toMap()
        return Settings(
            scheme = map["scheme"] ?: "xiaohe",
            pinyin = map["pinyin"] == "1",
            traditional = map["traditional"] == "1",
            suggest = map["suggest"] == "1",
            learn = map["learn"] == "1",
            assistMode = map["assist_mode"] ?: "xiaohe",
            fuzzy = map["fuzzy"] ?: "",
        )
    }

    /** 改一项设置。key 是白名单里的那几个（见 `android/jni/src/lib.rs`）。 */
    fun setSetting(key: String, value: String) {
        if (!ensureLoaded()) return
        runCatching { setConfigNative(key, value) }
    }

    // ── 数据备份 ────────────────────────────────────────────────────────
    //
    // 打包/解包在 Kotlin（`java.util.zip`），这里只问「哪些文件算用户数据」和
    // 「导入之后怎么让它生效」。**清单必须来自引擎**：写在 Kotlin 里就是第二份真值，
    // 引擎新增一个数据文件时备份会静默漏掉它。

    /** 允许备份/导入的数据文件名。导入端拿它当白名单（挡路径穿越和任意大文件）。 */
    fun dataFiles(): List<String> {
        if (!ensureLoaded()) return emptyList()
        val raw = runCatching { dataFilesNative() }.getOrElse { return emptyList() }
        return if (raw.isEmpty()) emptyList() else raw.split('\n').filter { it.isNotEmpty() }
    }

    /** 导出包里的 `MANIFEST.txt` 正文（版本 + 时间 + 每个文件的大小）。 */
    fun manifest(): String =
        if (ensureLoaded()) runCatching { manifestNative() }.getOrElse { "" } else ""

    /**
     * 导入之后调：把配置和所有内存表重读一遍。
     *
     * 不调的话「导入成功」是假的——第一次按键用的还是旧词频、旧设置。
     */
    fun reloadAll() {
        if (!ensureLoaded()) return
        runCatching { reloadAllNative() }
    }

    // ── 快捷输入（`/rq` `/sj` …） ───────────────────────────────────────
    //
    // 这一摊的逻辑全在 feihe-core 的 `quick` 模块里，Windows 端用的是同一份。
    // Kotlin 这里只做三件事：问引导符、按码取候选、问「这串码还合不合法」。

    /**
     * 快捷输入的引导符（目前是 `/`）。
     *
     * **不要自己写死**：引导符是引擎的语法，壳里再写一份，哪天引擎改了，
     * Android 就会静默地不再支持快捷输入。
     */
    fun quickPrefix(): String =
        if (ensureLoaded()) runCatching { quickPrefixNative() }.getOrElse { "" } else ""

    /**
     * `/` 后面的码 → 候选（按显示顺序）。`key` 不含引导符。
     *
     * `key` 为空 = 只打了 `/`，返回全部命令的当前值预览（「`/rq` 今天日期」）。
     */
    fun quickCandidates(key: String, limit: Int = 9): List<String> {
        if (!ensureLoaded()) return emptyList()
        val raw = runCatching { quickCandidatesNative(key, limit) }.getOrElse { return emptyList() }
        return if (raw.isEmpty()) emptyList() else raw.split('\n')
    }

    /**
     * 这串码是不是**至少还能往下打**。
     *
     * 必须支持中间态（`/uuid` 会经过 `u`、`uu`），否则用户看到的是「打一半字消失」。
     * 键盘用它决定这一下按键吃不吃进组合串。
     */
    fun quickCodeOk(key: String): Boolean =
        if (ensureLoaded()) runCatching { quickCodeOkNative(key) }.getOrElse { false } else false

    // ── 个人词库（导入 / 导出 / 编译） ──────────────────────────────────
    //
    // 格式两端同一份（`词<TAB>全拼`），所以「电脑上导出的词库」直接能导进手机。
    // 文件选择器给路径，这里只调引擎；返回串是 `"OK …"` 或 `"ERR …"`，
    // 由界面把后半截显示出来——出错时什么都不说是最让人抓狂的。

    /** 导出全部词库到 [path]。返回给用户看的一句话。 */
    fun dictExport(path: String): String =
        if (ensureLoaded()) runCatching { dictExportNative(path) }.getOrElse { "ERR 引擎未就绪" }
        else "ERR 引擎未就绪"

    /** 把 [path] 这份词库并进个人词库（追加，不覆盖）。 */
    fun dictImport(path: String): String =
        if (ensureLoaded()) runCatching { dictImportNative(path) }.getOrElse { "ERR 引擎未就绪" }
        else "ERR 引擎未就绪"

    /** 把 `user_dict.txt` 编译成 `user.bin`。 */
    fun dictCompile(): String =
        if (ensureLoaded()) runCatching { dictCompileNative() }.getOrElse { "ERR 引擎未就绪" }
        else "ERR 引擎未就绪"

    /** 个人词库当前实际生效的来源（`user.bin 已启用` / `文本回退` / `未导入`）。 */
    fun dictSource(): String =
        if (ensureLoaded()) runCatching { dictSourceNative() }.getOrElse { "" } else ""

    /**
     * 从搜狗词库文件导入（`.scel` 细胞词库 / `sgim_gd_usr*.bin` / 导出的 `.txt`）。
     *
     * 和 [dictImport] 的区别是**输入格式**：那边只要「词 + Tab + 全拼」的文本，
     * 这边认的是搜狗自己的二进制格式，词是解析出来之后再自动注音的（注音在
     * `feihe_core::sogou`，和 Windows 端共用同一份）。
     *
     * 返回 [SogouImport]：成功给一段多行摘要和新增条数，失败给原因。
     */
    fun sogouImport(path: String): SogouImport {
        val raw = if (ensureLoaded()) {
            runCatching { sogouImportNative(path) }.getOrElse { "ERR|引擎未就绪" }
        } else {
            "ERR|引擎未就绪"
        }
        // 引擎返回 `"OK|<多行摘要>|<新增条数>"` 或 `"ERR|<原因>"`。
        // 摘要里本来就有换行，所以只能用第一个 `|` 和最后一个 `|` 切。
        val parts = raw.split('|')
        return when (parts.firstOrNull()) {
            "OK" -> {
                // 末尾那个字段是新增条数；不是数字就当摘要本身（防止老 .so 少给字段）
                val added = parts.last().trim().toIntOrNull()
                val body = if (added == null) parts.drop(1) else parts.subList(1, parts.size - 1)
                SogouImport(true, body.joinToString("|"), added ?: 0)
            }
            "ERR" -> SogouImport(false, parts.drop(1).joinToString("|"), 0)
            // 引擎没按约定返回（老版本 .so）：原样显示，总比吞掉强
            else -> SogouImport(false, raw, 0)
        }
    }

    /** [sogouImport] 的结果。 */
    data class SogouImport(val ok: Boolean, val message: String, val added: Int)

    // ── 原生方法 ────────────────────────────────────────────────────────
    //
    // 方法名 + 包名 + 类名拼起来就是 .so 里的符号名：
    // Java_com_feihe_ime_engine_NativeEngine_<方法名>。
    // 改包名或类名必须同步改 android/jni/src/lib.rs，否则运行期 UnsatisfiedLinkError。

    private external fun initNative(dataDir: String, utcOffsetMinutes: Int)

    private external fun lookupInputNative(input: String, pinyinMode: Boolean, limit: Int): String

    private external fun setClipboardNative(text: String)

    private external fun togglePinNative(code: String, word: String): Boolean

    private external fun toggleDemoteNative(code: String, word: String): Boolean

    private external fun clearDataNative(kind: String): Int

    private external fun lookupAssistNative(
        input: String,
        pinyinMode: Boolean,
        assist: String,
        limit: Int,
    ): String


    private external fun suggestNative(prev: String, limit: Int): String

    private external fun recordNative(prev: String, next: String)

    private external fun learnNative(code: String, word: String)

    private external fun learnPhraseNative(word: String, pinyin: String): Boolean

    private external fun pinyinOfNative(code: String, word: String): String

    private external fun decodePinyinNative(code: String): String

    private external fun consumedLenNative(code: String, word: String): Int

    private external fun segmentNative(code: String, limit: Int, bySyllable: Boolean): String

    private external fun readingsNative(text: String): String

    private external fun configNative(): String

    /** 按「输出繁体」开关转换文字（JNI 侧调 core 的 zhconv::apply）。 */
    private external fun convertTextNative(text: String): String

    private external fun setConfigNative(key: String, value: String)

    private external fun dataFilesNative(): String

    private external fun manifestNative(): String

    private external fun reloadAllNative()

    private external fun coreVersionNative(): String

    private external fun encodePhraseNative(pinyin: String): String

    private external fun isSyllableNative(text: String): Boolean

    private external fun quickPrefixNative(): String

    private external fun quickCandidatesNative(key: String, limit: Int): String

    private external fun quickCodeOkNative(key: String): Boolean

    private external fun dictExportNative(path: String): String

    private external fun dictImportNative(path: String): String

    private external fun dictCompileNative(): String

    private external fun dictSourceNative(): String

    private external fun sogouImportNative(path: String): String
}
