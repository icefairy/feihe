package com.feihe.ime.voice

import android.content.Context
import android.util.Log
import com.feihe.ime.UiPrefs
import java.io.File
import java.io.RandomAccessFile
import java.net.HttpURLConnection
import java.net.URL

/**
 * SenseVoiceSmall 中英混合微调离线模型的下载源 + 落盘规则。
 *
 * 与旧的 [ModelDownloader]（paraformer-zh-small，81MB）并存：SenseVoiceSmall
 * 自带标点与数字规整，实测口语错字更少；q8 与现行原版同精度、q4 省约 109MB
 * （中英混说的英文单词偶发错字，且无提速）。两者在设置里可选，老 paraformer
 * 仍保留作小体积备选。
 *
 * 源：ModelScope `icefair2026/sensevoice-small-codeswitch-q8`（由
 * `Yjx0404/sensevoice-small-codeswitch-ascend` 导出量化），直连可用，支持 Range。
 * 大小与 sha256 于 2026-12-22 实拉钉死，换源必须同步改这两个值。
 */
object SenseVoiceDownloader {

    private const val TAG = "FeiheSenseVoiceDl"
    private const val REPO = "icefair2026/sensevoice-small-codeswitch-q8"
    private const val REVISION = "master"
    private const val BASE = "https://modelscope.cn/models/$REPO/resolve/$REVISION"

    private val TOKENS = ModelDownloader.ModelFile(
        remote = "tokens.txt",
        bytes = 315_894L,
        sha256 = "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc",
    )

    /** 各档位文件名与哈希（q8 = QUInt8 推荐，q4 = MatMulNBits 4bit 省流量）。 */
    enum class Tier(val modelFile: String, val bytes: Long, val sha256: String) {
        Q8(
            modelFile = "model_q8.onnx",
            bytes = 239_234_164L,
            sha256 = "67e6526e1d936ae0007dedbba9985b15b3b30013a970eec058ffced15058a277",
        ),
        Q4(
            modelFile = "model_q4.onnx",
            bytes = 130_088_746L,
            sha256 = "8a1e2993485d176f5daa1cfc9e802dec62e01a16a7081760238d72fea8029e8a",
        );

        val files: List<ModelDownloader.ModelFile> = listOf(
            ModelDownloader.ModelFile(remote = modelFile, bytes = bytes, sha256 = sha256),
            TOKENS,
        )
        val totalBytes: Long get() = files.sumOf { it.bytes }
    }

    fun tierOf(model: UiPrefs.OfflineModel): Tier = when (model) {
        UiPrefs.OfflineModel.SENSE_VOICE -> Tier.Q8
        UiPrefs.OfflineModel.SENSE_VOICE_Q4 -> Tier.Q4
        UiPrefs.OfflineModel.PARAFORMER -> Tier.Q8 // 调用方不会用此值，仅满足 exhaustiveness
    }

    val FILES: List<ModelDownloader.ModelFile> get() = Tier.Q8.files
    val totalBytes: Long get() = Tier.Q8.totalBytes

    /** q8 与 q4 分目录，互不覆盖；q8 沿用旧目录名以兼容老用户已下好的文件（仅哈希不同会重下）。 */
    const val DIR_Q8 = "asr_sensevoice"
    const val DIR_Q4 = "asr_sensevoice_q4"
    val DIR_NAMES = listOf(DIR_Q8, DIR_Q4)

    /** 各档位分目录，互不覆盖。 */
    fun dir(ctx: Context, tier: Tier = Tier.Q8): File =
        File(ctx.filesDir, if (tier == Tier.Q4) DIR_Q4 else DIR_Q8).apply { mkdirs() }

    fun dir(ctx: Context, model: UiPrefs.OfflineModel): File = dir(ctx, tierOf(model))

    fun target(ctx: Context, remote: String, tier: Tier = Tier.Q8): File = File(dir(ctx, tier), remote)
    fun url(remote: String): String = "$BASE/$remote"

    fun presentFiles(ctx: Context, tier: Tier = Tier.Q8): List<ModelDownloader.ModelFile> =
        tier.files.filter { f ->
            val p = target(ctx, f.remote, tier)
            p.isFile && p.length() == f.bytes
        }

    fun isComplete(ctx: Context, tier: Tier = Tier.Q8): Boolean =
        presentFiles(ctx, tier).size == tier.files.size

    fun brokenFiles(ctx: Context, tier: Tier = Tier.Q8): List<String> =
        tier.files.filter { f ->
            val p = target(ctx, f.remote, tier)
            p.isFile && p.length() != f.bytes
        }.map { it.remote }

    /** 下载全部缺失文件，行为与 [ModelDownloader.downloadAll] 一致（断点续传 + 哈希校验）。 */
    fun downloadAll(
        ctx: Context,
        tier: Tier = Tier.Q8,
        onProgress: ModelDownloader.Progress,
        isCancelled: () -> Boolean = { false },
    ): String? {
        val doneBefore = presentFiles(ctx, tier).sumOf { it.bytes }
        onProgress.onProgress(doneBefore, tier.totalBytes, "")
        for (f in tier.files) {
            if (isCancelled()) return "已取消"
            val dest = target(ctx, f.remote, tier)
            if (dest.isFile && dest.length() == f.bytes) continue
            val err = downloadOne(tier, f, dest) { got ->
                onProgress.onProgress(doneBefore + got, tier.totalBytes, f.remote)
            }
            if (err != null) return err
            val actual = ModelDownloader.sha256Of(dest)
            if (!actual.equals(f.sha256, ignoreCase = true)) {
                dest.delete()
                return "${f.remote} 校验失败（sha256 $actual），已删除，请重试"
            }
        }
        return null
    }

    private fun downloadOne(
        tier: Tier,
        f: ModelDownloader.ModelFile,
        dest: File,
        onBytes: (Long) -> Unit,
    ): String? {
        val part = File(dest.parentFile, dest.name + ".part")
        var existing = if (part.isFile) part.length() else 0L
        if (existing > f.bytes) {
            part.delete()
            existing = 0
        }
        if (existing == f.bytes) {
            return if (part.renameTo(dest)) null else "改名失败"
        }
        val conn = try {
            (URL(url(f.remote)).openConnection() as HttpURLConnection).apply {
                connectTimeout = 20_000
                readTimeout = 20_000
                instanceFollowRedirects = true
                setRequestProperty("User-Agent", "feihe-ime/1")
                if (existing > 0) setRequestProperty("Range", "bytes=$existing-")
            }
        } catch (e: Exception) {
            return "连接失败：${e.message}"
        }
        try {
            val code = conn.responseCode
            if (code != 200 && code != 206) return "HTTP $code"
            if (code == 200) existing = 0
            val bodyOffset = existing
            RandomAccessFile(part, "rw").use { raf ->
                raf.seek(bodyOffset)
                conn.inputStream.use { ins ->
                    val buf = ByteArray(64 * 1024)
                    var got = 0L
                    var lastReport = 0L
                    while (true) {
                        val n = ins.read(buf)
                        if (n <= 0) break
                        raf.write(buf, 0, n)
                        got += n
                        if (got - lastReport >= 256 * 1024) {
                            lastReport = got
                            onBytes(bodyOffset + got)
                        }
                    }
                    onBytes(bodyOffset + got)
                }
            }
            if (part.length() != f.bytes) {
                return "${f.remote} 大小不符：期望 ${f.bytes}，实得 ${part.length()}"
            }
            if (!part.renameTo(dest)) return "改名失败：${f.remote}"
            Log.i(TAG, "下载完成 ${f.remote}（${tier.name}）")
            return null
        } catch (e: Exception) {
            Log.w(TAG, "下载中断 ${f.remote}：${e.message}")
            return "下载中断：${e.message}（已保留进度，可重试续传）"
        } finally {
            conn.disconnect()
        }
    }
}
