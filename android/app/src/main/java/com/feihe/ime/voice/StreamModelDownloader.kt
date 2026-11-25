package com.feihe.ime.voice

import android.content.Context
import android.util.Log
import java.io.File
import java.io.RandomAccessFile
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

/**
 * 流式（在线）语音模型的下载源 + 落盘规则。
 *
 * 两套模型**都保留在手机上、用户可切换**，互不干扰：
 * - [Tier.BASE]：26 MB，small-ctc-zh-int8，低端机/省空间
 * - [Tier.HQ]：162 MB，ctc-zh-int8，识别更准
 *
 * 两组都来自 sherpa-onnx 官方（csukuangfj），走 HuggingFace CDN。
 * 注意：ModelScope 上目前**没有**这两个 CTC 模型的镜像（只有 198 MB 的双语
 * transducer 版），所以这里默认 HF。下载源集中在 [baseOf]，将来魔搭有了镜像
 * 改这一个常量即可。离线 paraformer 的下载仍走 [ModelDownloader]（魔搭源）。
 *
 * 落盘：filesDir/asr_stream_base 和 filesDir/asr_stream_hq，各放 model.int8.onnx
 * + tokens.txt。文件名与离线路径一致，VoiceEngine 用同一套相对路径加载。
 */
object StreamModelDownloader {

    private const val TAG = "FeiheStreamDl"

    /** 两组流式模型。 */
    enum class Tier(val dirName: String, val label: String) {
        BASE("asr_stream_base", "基础版"),
        HQ("asr_stream_hq", "高质量版"),
    }

    /**
     * 下载源。
     *
     * 基础版走**魔搭**（modelscope）——用户找到的镜像 `liaowenbin/...` 与官方
     * 逐字节一致（26,342,340 / 68c9c943…），国内直连。
     *
     * 高质量版魔搭上只有 `zyaztec/...` 的 **tar.bz2 压缩包**（127MB），解压后哈希
     * 与官方一致，但手机端解 bz2 要额外依赖；所以直接走 HF 的**裸 onnx 文件**
     * （162MB，免解压）。两处模型内容完全相同，只是下载形态不同。
     * 将来魔搭有了裸文件镜像，改这里一行即可。
     */
    private const val MS = "https://www.modelscope.cn/models"
    private const val HF = "https://huggingface.co"
    private fun baseOf(tier: Tier) = when (tier) {
        Tier.BASE -> "$MS/liaowenbin/sherpa-onnx-streaming-zipformer-small-ctc-zh-int8/resolve/master"
        Tier.HQ -> "$HF/csukuangfj/sherpa-onnx-streaming-zipformer-ctc-zh-int8-2025-06-30/resolve/main"
    }

    /**
     * 每个文件：远端名 → (期望字节数, sha256)。
     * 值来自 2026-11-25 从官方仓库实拉后本地计算，逐字节钉住。
     */
    data class ModelFile(val remote: String, val local: String, val bytes: Long, val sha256: String)

    fun files(tier: Tier): List<ModelFile> = when (tier) {
        Tier.BASE -> listOf(
            ModelFile("model.int8.onnx", "model.int8.onnx", 26_342_340L,
                "68c9c943840f7d9cf3e8a4970ba50f404feb5277f611fa82b7e72267786fa84a"),
            ModelFile("tokens.txt", "tokens.txt", 13_366L,
                "6fed8c6c248516f38e7faa19404b57413e8ce259f1cbc1fa4aebc86eac32fdfd"),
        )
        Tier.HQ -> listOf(
            ModelFile("model.int8.onnx", "model.int8.onnx", 162_290_887L,
                "24ffdc19ba9aaed5a6a9beaede1e087745217d82425cf4041bca0c696661801e"),
            ModelFile("tokens.txt", "tokens.txt", 20_628L,
                "6193c7ea1c96d0d9a1e9652789b40d13a8a913b434a5451e93158f5a09fd6652"),
        )
    }

    fun dir(ctx: Context, tier: Tier): File = File(ctx.filesDir, tier.dirName).apply { mkdirs() }
    fun target(ctx: Context, tier: Tier, local: String): File = File(dir(ctx, tier), local)
    fun url(tier: Tier, remote: String): String = "${baseOf(tier)}/$remote"

    fun totalBytes(tier: Tier): Long = files(tier).sumOf { it.bytes }

    /** 该档位是否完整下好（逐个校验大小）。 */
    fun isComplete(ctx: Context, tier: Tier): Boolean = files(tier).all { f ->
        val p = target(ctx, tier, f.local)
        p.isFile && p.length() == f.bytes
    }

    /** 加载前校验哈希（2 秒级开销，只在真正加载时做）。返回错误描述或 null。 */
    fun verify(ctx: Context, tier: Tier): String? {
        for (f in files(tier)) {
            val p = target(ctx, tier, f.local)
            if (!p.isFile) return "${tier.label}：${f.local} 缺失，请重新下载"
            if (p.length() != f.bytes) {
                p.delete()
                return "${tier.label}：${f.local} 大小不对，已删除，请重新下载"
            }
            val actual = sha256Of(p)
            if (!actual.equals(f.sha256, ignoreCase = true)) {
                p.delete()
                return "${tier.label}：${f.local} 校验失败，已删除，请重新下载"
            }
        }
        return null
    }

    fun interface Progress {
        /** @param done 本档位已完成字节，@param total 本档位总字节 */
        fun onProgress(done: Long, total: Long, currentName: String)
    }

    /** 下载指定档位（**必须在后台线程调**）。null = 成功。 */
    fun download(ctx: Context, tier: Tier, onProgress: Progress,
                 isCancelled: () -> Boolean = { false }): String? {
        val list = files(tier)
        val total = totalBytes(tier)
        var done = list.sumOf { f ->
            val p = target(ctx, tier, f.local)
            if (p.isFile && p.length() == f.bytes) f.bytes else 0L
        }
        onProgress.onProgress(done, total, "")
        for (f in list) {
            if (isCancelled()) return "已取消"
            val dest = target(ctx, tier, f.local)
            if (dest.isFile && dest.length() == f.bytes) continue
            val before = done
            val err = downloadOne(tier, f, dest) { got ->
                onProgress.onProgress(before.coerceAtMost(total) + got, total, f.local)
            }
            if (err != null) return err
            val actual = sha256Of(dest)
            if (!actual.equals(f.sha256, ignoreCase = true)) {
                dest.delete()
                return "${f.local} 校验失败，已删除，请重试"
            }
            done = list.sumOf { ff ->
                val p = target(ctx, tier, ff.local)
                if (p.isFile && p.length() == ff.bytes) ff.bytes else 0L
            }
        }
        return null
    }

    private fun downloadOne(tier: Tier, f: ModelFile, dest: File,
                            onBytes: (Long) -> Unit): String? {
        val part = File(dest.parentFile, dest.name + ".part")
        var existing = if (part.isFile) part.length() else 0L
        if (existing > f.bytes) { part.delete(); existing = 0 }
        if (existing == f.bytes) return if (part.renameTo(dest)) null else "改名失败"
        val conn = try {
            (URL(url(tier, f.remote)).openConnection() as HttpURLConnection).apply {
                connectTimeout = 20_000
                readTimeout = 30_000
                instanceFollowRedirects = true
                setRequestProperty("User-Agent", "feihe-ime/1")
                if (existing > 0) setRequestProperty("Range", "bytes=$existing-")
            }
        } catch (e: Exception) { return "连接失败：${e.message}" }
        try {
            val code = conn.responseCode
            if (code != 200 && code != 206) return "HTTP $code"
            if (code == 200) existing = 0
            RandomAccessFile(part, "rw").use { raf ->
                raf.seek(existing)
                conn.inputStream.use { ins ->
                    val buf = ByteArray(64 * 1024)
                    var got = 0L
                    var last = 0L
                    while (true) {
                        val n = ins.read(buf)
                        if (n <= 0) break
                        raf.write(buf, 0, n)
                        got += n
                        if (got - last >= 256 * 1024) { last = got; onBytes(existing + got) }
                    }
                    onBytes(existing + got)
                }
            }
            if (part.length() != f.bytes)
                return "${f.local} 大小不符：期望 ${f.bytes}，实得 ${part.length()}"
            if (!part.renameTo(dest)) return "改名失败：${f.local}"
            Log.i(TAG, "下载完成 ${tier.label}/${f.local}")
            return null
        } catch (e: Exception) {
            Log.w(TAG, "下载中断 ${f.local}：${e.message}")
            return "下载中断：${e.message}（已保留进度，可重试续传）"
        } finally {
            conn.disconnect()
        }
    }

    fun sha256Of(f: File): String {
        val md = MessageDigest.getInstance("SHA-256")
        f.inputStream().use { ins ->
            val buf = ByteArray(1 shl 20)
            while (true) {
                val n = ins.read(buf)
                if (n <= 0) break
                md.update(buf, 0, n)
            }
        }
        return md.digest().joinToString("") { "%02x".format(it) }
    }
}
