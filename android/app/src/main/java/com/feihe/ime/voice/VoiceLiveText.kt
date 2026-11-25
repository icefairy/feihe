package com.feihe.ime.voice

import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.util.TypedValue
import android.view.Gravity
import android.widget.TextView

/**
 * 流式识别的「实时文字」面板：说话时把中间结果显示在这里，不写输入框。
 *
 * 为什么不直接写输入框：输入框聚焦时，外部程序往里 setText 经常刷不出来（Android
 * 输入法/编辑器之间的更新时序问题）。所以说话阶段把字写在这个独立 View 上，
 * 松手定稿后再一次性 commit 到输入框——这也是微信/豆包语音输入的做法。
 *
 * 与 VoiceWaveView 占用同一个槽位（候选条高度），两者最多一个可见。
 */
class VoiceLiveText(ctx: Context) : TextView(ctx) {

    init {
        gravity = Gravity.CENTER_VERTICAL or Gravity.START
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 18f)
        setTypeface(typeface, Typeface.BOLD)
        setTextColor(Color.rgb(0x1A, 0x1A, 0x1A))
        maxLines = 1
        ellipsize = android.text.TextUtils.TruncateAt.END
        text = ""
        contentDescription = "语音实时识别文字"
    }

    /** 更新中间结果。空串显示一个占位提示，让用户知道在听。 */
    fun setPartial(text: String) {
        this.text = if (text.isBlank()) "正在聆听…" else text
    }

    fun clear() { text = "" }
}
