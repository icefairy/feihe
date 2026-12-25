// Copyright (c) 2023 Xiaomi Corporation
// Vendored from github.com/k2-fsa/sherpa-onnx (Apache-2.0).
// Package/class/field names must stay verbatim: libsherpa-onnx-jni.so
// resolves JNI symbols by these exact names. See ../../../../handoff.md.
//
// 声纹（speaker embedding）提取：给一段 16k 单声道音频，返回一个 embedding 向量，
// 同一句话同一人说的余弦相似度高（>0.5 基本可判同一人），不同人低。
// 本项目的用途见 voice/SpeakerFilter.kt（「只识别一个人说话」）。
//
// 原生符号一直在 libsherpa-onnx-jni.so 里（Audio 侧用同一份 .so，见
// `nm -D libsherpa-onnx-jni.so | grep SpeakerEmbedding`），这里只是补 Kotlin 封装。
package com.k2fsa.sherpa.onnx

import android.content.res.AssetManager

/** CAM++ / WeSpeaker 等声纹模型配置。字段名必须与 JNI 侧 GetFieldID 一致。 */
data class SpeakerEmbeddingExtractorConfig(
    var model: String = "",
    var numThreads: Int = 1,
    var debug: Boolean = false,
    var provider: String = "cpu",
)

/**
 * @param assetManager 传 null 时走 `newFromFile`（[SpeakerEmbeddingExtractorConfig.model]
 *   是磁盘绝对路径）；传 assets 时走 `newFromAsset`（model 是 assets 里的相对名）。
 */
class SpeakerEmbeddingExtractor(
    assetManager: AssetManager? = null,
    config: SpeakerEmbeddingExtractorConfig,
) {
    private var ptr: Long

    init {
        ptr = if (assetManager != null) {
            newFromAsset(assetManager, config)
        } else {
            newFromFile(config)
        }
        require(ptr != 0L) {
            "Invalid SpeakerEmbeddingExtractorConfig: failed to create native SpeakerEmbeddingExtractor"
        }
    }

    protected fun finalize() {
        if (ptr != 0L) {
            delete(ptr)
            ptr = 0
        }
    }

    fun release() = finalize()

    fun createStream(): OnlineStream {
        val p = createStream(ptr)
        return OnlineStream(p)
    }

    /** 这段音频够不够长。太短（<0.5s 左右）会 false，此时 [compute] 不可靠。 */
    fun isReady(stream: OnlineStream) = isReady(ptr, stream.ptr)

    /** embedding 向量（CAM++ 是 192 维）。 */
    fun compute(stream: OnlineStream) = compute(ptr, stream.ptr)

    /** 向量维度，给聚类做自检用。 */
    fun dim() = dim(ptr)

    private external fun newFromAsset(
        assetManager: AssetManager,
        config: SpeakerEmbeddingExtractorConfig,
    ): Long

    private external fun newFromFile(
        config: SpeakerEmbeddingExtractorConfig,
    ): Long

    private external fun delete(ptr: Long)

    private external fun createStream(ptr: Long): Long

    private external fun isReady(ptr: Long, streamPtr: Long): Boolean

    private external fun compute(ptr: Long, streamPtr: Long): FloatArray

    private external fun dim(ptr: Long): Int

    companion object {
        init {
            System.loadLibrary("sherpa-onnx-jni")
        }
    }
}
