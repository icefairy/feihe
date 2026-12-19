package com.feihe.ime.voice

import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.HttpURLConnection
import java.net.URL
import java.nio.charset.StandardCharsets

/**
 * AI 纠错的**网络层**：调 OpenAI 兼容的 `/v1/chat/completions`。
 *
 * 纯 `HttpURLConnection`，不引 OkHttp/协程——项目里模型下载已经在用同一个类，
 * 没必要为一个一问一答的小请求多一个依赖。所有阻塞调用都在调用方开的后台线程执行，
 * 本类不碰 Android 主线程、不碰 View。
 *
 * 失败一律抛 [AiCorrectException]，由调用方静默回落原文：这是"锦上添花"的功能，
 * 网络不通 / key 错 / 模型不存在都不该让语音输入本身坏掉。
 */
object AiCorrectClient {

    /** 默认上游，用户可在设置里改。 */
    const val DEFAULT_BASE_URL = "https://api.siliconflow.cn/v1"

    const val CONNECT_TIMEOUT_MS = 8_000
    const val READ_TIMEOUT_MS = 15_000

    class AiCorrectException(message: String, val kind: Kind) : Exception(message) {
        enum class Kind { NO_CONFIG, HTTP, NETWORK, EMPTY }
    }

    data class Config(
        val enabled: Boolean,
        val apiKey: String,
        val model: String,
        val baseUrl: String = DEFAULT_BASE_URL,
    ) {
        val configured: Boolean get() = apiKey.isNotBlank() && model.isNotBlank()
    }

    /**
     * 同步请求：返回纠错后的文本，失败抛 [AiCorrectException]。
     *
     * @param config 用户配置（开关由调用方判断，这里只校验 key/model 是否填了）
     * @param text 本地 ASR 识别出的原文
     */
    fun correct(config: Config, text: String): String {
        if (!config.configured) {
            throw AiCorrectException("未填写 API Key 或模型名称", AiCorrectException.Kind.NO_CONFIG)
        }
        if (text.isBlank()) {
            throw AiCorrectException("原文为空", AiCorrectException.Kind.EMPTY)
        }
        val url = "${config.baseUrl.trimEnd('/')}/chat/completions"
        val body = AiCorrect.buildRequestJson(
            model = config.model.trim(),
            system = AiCorrect.SYSTEM_PROMPT,
            user = AiCorrect.userPrompt(text),
        ).toByteArray(StandardCharsets.UTF_8)

        val conn = URL(url).openConnection() as HttpURLConnection
        try {
            conn.requestMethod = "POST"
            conn.connectTimeout = CONNECT_TIMEOUT_MS
            conn.readTimeout = READ_TIMEOUT_MS
            conn.setRequestProperty("Authorization", "Bearer ${config.apiKey.trim()}")
            conn.setRequestProperty("Content-Type", "application/json; charset=utf-8")
            conn.setRequestProperty("Accept", "application/json")
            conn.doOutput = true
            conn.outputStream.use { it.write(body) }

            val code = conn.responseCode
            val stream = if (code in 200..299) conn.inputStream else conn.errorStream
            val response = stream?.use { s ->
                BufferedReader(InputStreamReader(s, StandardCharsets.UTF_8)).use { it.readText() }
            }.orEmpty()
            if (code !in 200..299) {
                // 报错正文里可能有 key 的回显，只截前 200 字且不打日志，调用方显示通用提示。
                throw AiCorrectException("HTTP $code: ${response.take(200)}", AiCorrectException.Kind.HTTP)
            }
            return AiCorrect.extractContent(response)
                ?: throw AiCorrectException("响应里没有 content", AiCorrectException.Kind.EMPTY)
        } catch (e: AiCorrectException) {
            throw e
        } catch (e: Exception) {
            throw AiCorrectException(e.message ?: "网络错误", AiCorrectException.Kind.NETWORK)
        } finally {
            conn.disconnect()
        }
    }
}
