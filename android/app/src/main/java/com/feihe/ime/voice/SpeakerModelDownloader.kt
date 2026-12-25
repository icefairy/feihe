package com.feihe.ime.voice

import android.content.Context
import android.util.Log
import java.io.File

/**
 * 说话人区分（声纹）模型的下载源 + 落盘规则。
 *
 * ## 模型
 *
 * `3dspeaker_speech_campplus_sv_zh-cn_16k-common.onnx`（CAM++ 中文说话人，28 MB，
 * 192 维 embedding）。和 `xingyu` 项目用的是同一份（sha256 逐字节一致），不绑具体
 * 声纹模板——每次录音现场比较、当场选出「说得最多的那个人」，录完即忘。
 *
 * ## 源
 *
 * ModelScope `icefair2026/speaker-embedding-models`（2026-12-25 上传，实测 302 → 直连、
 * 支持 Range/206）。大小与 sha256 已钉死，换源必须同步改这两个值。
 *
 * ## 落盘
 *
 * `filesDir/speaker/`，和 ASR 模型分目录，互不覆盖。下载逻辑复用
 * [ModelDownloader.downloadOne]（Range 续传 + `.part` + 大小校验），不复制一遍。
 */
object SpeakerModelDownloader {

    private const val TAG = "FeiheSpeakerDl"

    private const val REPO = "icefair2026/speaker-embedding-models"
    private const val REVISION = "master"
    private const val BASE = "https://modelscope.cn/models/$REPO/resolve/$REVISION"

    /** 单个模型文件（28 MB，没有 tokens/配置）。 */
    val FILE = ModelDownloader.ModelFile(
        remote = "3dspeaker_speech_campplus_sv_zh-cn_16k-common.onnx",
        bytes = 28_281_138L,
        sha256 = "f682b514c05d947ee3fa91cd6ec6c5c7543479a128373fa29b1faedccd21fd11",
    )

    /** 目录名（filesDir 下）。 */
    const val DIR = "speaker"

    fun dir(ctx: Context): File = File(ctx.filesDir, DIR).apply { mkdirs() }

    fun target(ctx: Context): File = File(dir(ctx), FILE.remote)

    fun url(): String = "$BASE/${FILE.remote}"

    /** 已完整下好（只校验大小；哈希在下载结束时和加载前各验一次）。 */
    fun isComplete(ctx: Context): Boolean =
        target(ctx).let { it.isFile && it.length() == FILE.bytes }

    /** 总字节数（下载进度按它算百分比，UI 显示 MB 用）。 */
    val totalBytes: Long get() = FILE.bytes

    /**
     * 加载前校验哈希（**后台线程调**，28 MB 约 0.5 秒）。
     *
     * @return null = 通过；否则是给用户看的原因，并且坏文件已删除
     */
    fun verify(ctx: Context): String? {
        val p = target(ctx)
        if (!p.isFile) return "声纹模型缺失，请重新下载"
        if (p.length() != FILE.bytes) {
            p.delete()
            return "声纹模型大小不对（${p.length()}），已删除，请重新下载"
        }
        val actual = ModelDownloader.sha256Of(p)
        if (!actual.equals(FILE.sha256, ignoreCase = true)) {
            p.delete()
            return "声纹模型校验失败，已删除，请重新下载"
        }
        return null
    }

    /**
     * 下载（**必须在后台线程调**）。已下好的直接返回 null。
     *
     * @return null = 成功；非 null = 失败原因（给 UI 显示）
     */
    fun downloadAll(
        ctx: Context,
        onProgress: ModelDownloader.Progress,
        isCancelled: () -> Boolean = { false },
    ): String? {
        val dest = target(ctx)
        val already = if (dest.isFile && dest.length() == FILE.bytes) FILE.bytes else 0L
        onProgress.onProgress(already, totalBytes, FILE.remote)
        if (already == FILE.bytes) return null

        val err = ModelDownloader.downloadOne(FILE, dest, base = BASE) { got ->
            onProgress.onProgress(got.coerceAtMost(FILE.bytes), totalBytes, FILE.remote)
        }
        if (err != null) {
            Log.w(TAG, "声纹模型下载失败：$err")
            return err
        }
        val actual = ModelDownloader.sha256Of(dest)
        if (!actual.equals(FILE.sha256, ignoreCase = true)) {
            dest.delete()
            return "声纹模型校验失败（sha256 $actual），已删除，请重试"
        }
        onProgress.onProgress(FILE.bytes, totalBytes, FILE.remote)
        return null
    }
}
