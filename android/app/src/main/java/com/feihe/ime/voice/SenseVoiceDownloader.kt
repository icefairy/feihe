package com.feihe.ime.voice

import android.content.Context
import android.util.Log
import java.io.File
import java.io.RandomAccessFile
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

/**
 * SenseVoiceSmall q8 离线语音模型的下载源 + 落盘规则。
 *
 * 与旧的 [ModelDownloader]（paraformer-zh-small，81MB）并存：SenseVoiceSmall q8
 * 自带标点与数字规整，实测口语错字更少，代价是 228MB。默认用它，老 paraformer
 * 仍保留在设置里作小体积备选。
 *
 * 源：ModelScope `xiaowangge/sherpa-onnx-sense-voice-small`，直连可用，支持 Range。
 * 大小与 sha256 于 2026-12-22 实拉钉死，换源必须同步改这两个值。
 */
object SenseVoiceDownloader {

    private const val TAG = "FeiheSenseVoiceDl"
    private const val REPO = "xiaowangge/sherpa-onnx-sense-voice-small"
    private const val REVISION = "master"
    private const val BASE = "https://modelscope.cn/models/$REPO/resolve/$REVISION"

    val FILES: List<ModelDownloader.ModelFile> = listOf(
        ModelDownloader.ModelFile(
            remote = "model_q8.onnx",
            bytes = 239_234_116L,
            sha256 = "6887cdd6fc94c3e4cb5aea8b62dead45229643708d20b8ec8a4a736dfb45f6af",
        ),
        ModelDownloader.ModelFile(
            remote = "tokens.txt",
            bytes = 315_894L,
            sha256 = "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc",
        ),
    )

    /** 与旧模型分目录，互不覆盖。 */
    fun dir(ctx: Context): File = File(ctx.filesDir, "asr_sensevoice").apply { mkdirs() }
    fun target(ctx: Context, remote: String): File = File(dir(ctx), remote)
    fun url(remote: String): String = "$BASE/$remote"
    val totalBytes: Long get() = FILES.sumOf { it.bytes }

    fun presentFiles(ctx: Context): List<ModelDownloader.ModelFile> =
        FILES.filter { f ->
            val p = target(ctx, f.remote)
            p.isFile && p.length() == f.bytes
        }

    fun isComplete(ctx: Context): Boolean = presentFiles(ctx).size == FILES.size

    fun brokenFiles(ctx: Context): List<String> =
        FILES.filter { f ->
            val p = target(ctx, f.remote)
            p.isFile && p.length() != f.bytes
        }.map { it.remote }

    /** 下载全部缺失文件，行为与 [ModelDownloader.downloadAll] 一致（断点续传 + 哈希校验）。 */
    fun downloadAll(
        ctx: Context,
        onProgress: ModelDownloader.Progress,
        isCancelled: () -> Boolean = { false },
    ): String? {
        val doneBefore = presentFiles(ctx).sumOf { it.bytes }
        var done = doneBefore
        onProgress.onProgress(done, totalBytes, "")
        for (f in FILES) {
            if (isCancelled()) return "已取消"
            val dest = target(ctx, f.remote)
            if (dest.isFile && dest.length() == f.bytes) continue
            val err = downloadOne(f, dest) { got ->
                onProgress.onProgress(doneBefore.coerceAtMost(done) + got, totalBytes, f.remote)
            }
            if (err != null) return err
            val actual = ModelDownloader.sha256Of(dest)
            if (!actual.equals(f.sha256, ignoreCase = true)) {
                dest.delete()
                return "${f.remote} 校验失败（sha256 $actual），已删除，请重试"
            }
            done = presentFiles(ctx).sumOf { it.bytes }
        }
        return null
    }

    private fun downloadOne(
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
            Log.i(TAG, "下载完成 ${f.remote}")
            return null
        } catch (e: Exception) {
            Log.w(TAG, "下载中断 ${f.remote}：${e.message}")
            return "下载中断：${e.message}（已保留进度，可重试续传）"
        } finally {
            conn.disconnect()
        }
    }
}
