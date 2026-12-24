//! 语音录音 HUD：按下热键（`Ctrl+Alt+V`）或浮窗「语音」按钮后弹出的顶层小窗，
//! 实时画麦克风电平波形 + 状态文字。
//!
//! 为什么要有它：之前录音只有一个状态栏按钮「录音」在变色，用户没法判断
//! **到底有没有拾到声音**——第一次测试「识别结果只有一个句号」，全靠猜。
//! 现在一眼能看到：有柱子跳 = 麦克风在进声音；一条平线 = 没拾到（静音/选错设备）。
//!
//! 窗口：`WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE`，
//! 和候选窗/状态浮窗同一套路子——**不抢焦点**是硬要求，一抢焦点宿主文档就失焦。
//! 点一下窗口 = 停止录音（和再按一次热键等价）。
//!
//! 数据来自 `voice::levels()`（每 ~30ms 一段的峰值）与 `voice::phase()`
//! （0 空闲 / 1 打开麦克风 / 2 录音中 / 3 识别中）。显示/隐藏由 `voice::toggle`
//! 与 `statusbar` 的 `WM_VOICE_RESULT` 分支驱动；这里只用 33ms 的定时器重绘。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::font;
use crate::theme;

const CLASS_NAME: PCWSTR = w!("FeiheVoiceHud");

static WND: AtomicIsize = AtomicIsize::new(0);
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
/// 这一轮录音的开始时刻（算「录音中 0:03」用）
static STARTED: Mutex<Option<Instant>> = Mutex::new(None);

// ── 逻辑尺寸（96 DPI，真机过 `dpi::px`）───────────────────────
const W_L: i32 = 300;
const H_L: i32 = 62;
const PAD_L: i32 = 8;
/// 文字行高
const LINE_L: i32 = 18;
/// 波形柱子数（每根 = 一个 `voice::levels` 的 30ms 段）
const BARS: usize = 64;

const TIMER_ID: usize = 0xF4;
const TIMER_MS: u32 = 33;

fn width() -> i32 {
    crate::dpi::px(W_L)
}
fn height() -> i32 {
    crate::dpi::px(H_L)
}
fn pad() -> i32 {
    crate::dpi::px(PAD_L)
}
fn line_h() -> i32 {
    crate::dpi::px(LINE_L)
}

fn hwnd() -> HWND {
    HWND(WND.load(Ordering::Acquire) as *mut core::ffi::c_void)
}

unsafe fn ensure_class() -> bool {
    if CLASS_REGISTERED.load(Ordering::Acquire) {
        return true;
    }
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        hInstance: HINSTANCE(hinst.0),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        return false;
    }
    CLASS_REGISTERED.store(true, Ordering::Release);
    true
}

unsafe fn ensure_window() -> Option<HWND> {
    let raw = WND.load(Ordering::Acquire);
    if raw != 0 {
        return Some(HWND(raw as *mut core::ffi::c_void));
    }
    if !ensure_class() {
        return None;
    }
    let hinst = GetModuleHandleW(None).unwrap_or_default();
    let h = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
        CLASS_NAME,
        w!("飞鹤语音输入"),
        WS_POPUP,
        0,
        0,
        width(),
        height(),
        None,
        None,
        Some(HINSTANCE(hinst.0)),
        None,
    )
    .unwrap_or_default();
    if h.is_invalid() {
        return None;
    }
    WND.store(h.0 as isize, Ordering::Release);
    Some(h)
}

/// 放在光标本屏的**正中偏下**（水平居中）。
///
/// 原来放在顶部居中，用户反馈「把输入光标所在的位置挡住了」——光标通常在屏幕
/// 中上部/编辑区，顶部正好压在它上面。中间偏下一段（约中心线以下 70 逻辑像素）
/// 离输入区和候选窗最远，又不至于贴到任务栏。
unsafe fn place_center_below(h: HWND) {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let area = crate::screen::work_at(pt.x, pt.y);
    let x = area.left + (area.right - area.left - width()) / 2;
    let mid = area.top + (area.bottom - area.top - height()) / 2;
    let y = (mid + crate::dpi::px(72)).min(area.bottom - height() - crate::dpi::px(8));
    let _ = SetWindowPos(
        h,
        Some(HWND_TOPMOST),
        x,
        y,
        width(),
        height(),
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
}

/// 弹出波形窗（`voice::toggle` 开始录音时调；此时可能还在「打开麦克风」阶段）。
pub fn show() {
    unsafe {
        let Some(h) = ensure_window() else { return };
        if let Ok(mut g) = STARTED.lock() {
            *g = Some(Instant::now());
        }
        place_center_below(h);
        let _ = SetTimer(Some(h), TIMER_ID, TIMER_MS, None);
        let _ = InvalidateRect(Some(h), None, true);
    }
}

/// 收窗（识别结束 / 出错时由 `statusbar` 的 `WM_VOICE_RESULT` 分支调）。
pub fn hide() {
    let h = hwnd();
    if h.is_invalid() {
        return;
    }
    unsafe {
        let _ = KillTimer(Some(h), TIMER_ID);
        let _ = ShowWindow(h, SW_HIDE);
    }
    if let Ok(mut g) = STARTED.lock() {
        *g = None;
    }
}

/// 在 `(x, y)` 画一行 13px 文字（左对齐）
unsafe fn text_at(hdc: HDC, x: i32, y: i32, s: &str, color: COLORREF) {
    if s.is_empty() {
        return;
    }
    let wide: Vec<u16> = s.encode_utf16().collect();
    SetTextColor(hdc, color);
    let _ = TextOutW(hdc, x, y, &wide);
}

unsafe fn paint(h: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(h, &mut ps);
    if hdc.is_invalid() {
        return;
    }
    let mut rc = RECT::default();
    let _ = GetClientRect(h, &mut rc);

    let p = theme::current();
    font::fill(hdc, &rc, p.bg);
    font::frame(hdc, &rc, p.border);

    SelectObject(hdc, font::ui());
    SetBkMode(hdc, TRANSPARENT);

    let phase = crate::voice::phase();
    let elapsed = STARTED
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|t| t.elapsed().as_secs())
        .unwrap_or(0);
    let (label, hint) = match phase {
        crate::voice::PHASE_OPENING => ("正在打开麦克风…".to_string(), "第一次约 1~2 秒".to_string()),
        crate::voice::PHASE_RECORDING => (
            format!("● 录音中 {elapsed}s"),
            format!("再按 {} 停止", crate::voice::HOTKEY_TEXT),
        ),
        crate::voice::PHASE_RECOGNIZING => ("识别中…".to_string(), String::new()),
        _ => ("准备中…".to_string(), String::new()),
    };

    let pad = pad();
    let lh = line_h();
    text_at(hdc, pad, pad, &label, p.on);
    // 右侧提示（小一号、次要色）
    if !hint.is_empty() {
        SelectObject(hdc, font::small());
        let wide: Vec<u16> = hint.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
        SetTextColor(hdc, p.dim);
        let _ = TextOutW(
            hdc,
            rc.right - pad - sz.cx,
            pad + crate::dpi::px(2),
            &wide,
        );
        SelectObject(hdc, font::ui());
    }

    // ── 波形 ──
    let top = pad + lh + crate::dpi::px(4);
    let bottom = rc.bottom - pad;
    let left = pad;
    let right = rc.right - pad;
    if bottom - top < crate::dpi::px(8) || right - left < crate::dpi::px(40) {
        let _ = EndPaint(h, &ps);
        return;
    }
    let mid = (top + bottom) / 2;
    let max_h = (bottom - top) / 2 - 1;
    let levels = crate::voice::levels();
    // 右侧是最新的一段：把最后 BARS 个对齐到右缘
    let start = levels.len().saturating_sub(BARS);
    let shown = &levels[start..];
    let bw = ((right - left) / BARS as i32 - 1).max(1);
    let brush = CreateSolidBrush(p.on);
    for (k, &lv) in shown.iter().enumerate() {
        // 语音电平很小（probe 实测 0.01~0.2）：夸张一点，sqrt 让小声也看得见
        let f = ((lv * 8.0).min(1.0)).sqrt();
        let hh = ((max_h as f32) * f).max(crate::dpi::px(1) as f32) as i32;
        let x = right - (shown.len() - k) as i32 * (bw + 1);
        if x < left {
            continue;
        }
        let r = RECT {
            left: x,
            top: mid - hh,
            right: x + bw,
            bottom: mid + hh,
        };
        FillRect(hdc, &r, brush);
    }
    let _ = DeleteObject(HGDIOBJ(brush.0));
    let _ = EndPaint(h, &ps);
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(h);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DPICHANGED => {
            crate::dpi::update_for_window(h);
            place_center_below(h);
            let _ = InvalidateRect(Some(h), None, true);
            LRESULT(0)
        }
        // 点一下 HUD = 停止录音（和再按一次热键等价）。只在真的在录时才有意义。
        WM_LBUTTONDOWN => {
            let phase = crate::voice::phase();
            if phase == crate::voice::PHASE_OPENING || phase == crate::voice::PHASE_RECORDING {
                crate::voice::toggle(0);
            }
            LRESULT(0)
        }
        WM_TIMER if w.0 == TIMER_ID => {
            // 录音已结束但没收到收窗请求（worker 异常等）：自己收掉，别赖在屏幕上。
            if crate::voice::phase() == crate::voice::PHASE_IDLE {
                hide();
            } else {
                let _ = InvalidateRect(Some(h), None, false);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            hide();
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, w, l),
    }
}
