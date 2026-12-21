//! 飞鹤输入法 · IMM32（老的 IME 接口）兼容层
//!
//! ## 为什么要有这一层
//!
//! TSF 只对「TSF-aware」的宿主有效。IE 的一些老控件、更老的 Win32 程序只认
//! 老一套：往 `HKLM\SYSTEM\CurrentControlSet\Control\Keyboard Layouts\<KLID>`
//! 里写一条 `IME File`，由 imm32.dll 加载那个 DLL，再按
//! `ImeInquire` / `ImeProcessKey` / `ImeToAsciiEx` …… 这套回调来问它。
//!
//! 这一层把同一份引擎（`feihe-core` 的词库 / 双拼 / 全拼）用老接口再包一遍。
//! 它和 TSF 壳（`textservice.rs`）共用导出的那一份 `feihe.dll` —— 导出名不冲突：
//! TSF 走 `DllGetClassObject`，IMM32 走这里的 `Ime*`。
//!
//! ## 一次按键的数据流
//!
//! 1. [`ImeProcessKey`] —— 这个键我要不要？（组合态下认字母/数字/空格/退格……）
//! 2. [`ImeToAsciiEx`] —— 把编码写进 IMC（`ImmLockIMC` → `hCompStr` 里的
//!    `COMPOSITIONSTRING`），候选写进 `hCandInfo`（`CANDIDATEINFO` +
//!    `CANDIDATELIST`），再把要发给宿主窗口的 `WM_IME_*` 消息填进
//!    `TRANSMSGLIST`（imm32 会替我们 PostMessage 给宿主）；
//! 3. 宿主（编辑框 / IE）收到消息后调 `ImmGetCompositionString` /
//!    `ImmGetCandidateList` 读我们写好的数据；
//! 4. 上屏：结果串写到 `dwResultStr*`，发
//!    `WM_IME_COMPOSITION(GCS_RESULTSTR)`。
//!
//! 候选窗还是 [`candidate`] 那个自绘 popup（跟 TSF 模式同一份样式），
//! 鼠标点击走 `candidate::set_click_handler` → 直接往宿主窗口发上屏消息。
//!
//! ## 取舍
//!
//! 只做「字母编码 → 候选 → 数字/空格上屏」这条主路；TSF 壳里的辅助码 /
//! 分词 / 快捷输入 / 联想 这里先不接（老软件里用到它们的场合少）。
//! 中英切换：单击 Shift（看 IMC 的 `fdwConversion` 里的 `IME_CMODE_NATIVE`）。
//!
//! 注意：所有单位跟 immdev.h 的约定一致（[`COMPOSITIONSTRING`]）——
//! `dwCompStrLen` 是**字符数**（Unicode IME），偏移量是**字节**。

#![allow(non_snake_case)]

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Ime::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::candidate;
use crate::config;
use crate::dict;
use crate::textservice::{FeiheTextService, Punct};

/// IME UI 窗口类名（由 [`ImeInquire`] 交给系统；系统用它 CreateWindowEx）。
const UI_CLASS: PCWSTR = w!("FeiheImeUI");

/// `ImeProcessKey` 最近看到的那个 HIMC —— 候选窗的鼠标点击回调要用它
/// （回调里拿不到 hIMC，只能靠这个「当前输入上下文」）。
static CUR_HIMC: AtomicIsize = AtomicIsize::new(0);

/// 候选一页几条。跟 TSF 那边候选窗的格数一致（`candidate::PAGE_SIZE`）。
const PAGE: usize = candidate::PAGE_SIZE;

/// 每次查候选最多取多少条（TSF 那边是 usize::MAX，这里给个上限，
/// 老宿主里一次回太多数据只会拖慢）。
const LOOKUP_LIMIT: usize = 200;

// ─────────────────────────────────────────────────────────────
// TRANSMSG（immdev.h）—— ImeToAsciiEx 的返回值缓冲区
// ─────────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TransMsg {
    message: u32,
    wparam: usize,
    lparam: isize,
}

/// `TRANSMSGLIST` 的头部：一个 u32 计数 + 紧挨着的 TRANSMSG 数组。
/// 数组长度由 imm32 那边定（默认能放 ≥ 10 条），我们只负责从 `msg` 开始写。
#[repr(C)]
pub struct TransMsgList {
    count: u32,
    msg: [TransMsg; 1],
}

fn tmsg(message: u32, wparam: usize, lparam: isize) -> TransMsg {
    TransMsg {
        message,
        wparam,
        lparam,
    }
}

// ─────────────────────────────────────────────────────────────
// 每个 HIMC 一份状态
// ─────────────────────────────────────────────────────────────

struct State {
    /// 已敲的编码（含手动分隔符 `'`）
    code: String,
    /// 当前候选（全量）
    cands: Vec<String>,
    /// 页内选中下标
    selected: usize,
    /// 页号
    page: usize,
    /// 下一个双引号是不是左半边（同 textservice 的 quote_open）
    quote_open: bool,
    /// Shift 按住期间有没有按过别的键（区分「单击 Shift」与 Shift+键）
    shift_used: bool,
    /// 候选列表当前是不是「打开」状态（决定发 OPENCANDIDATE 还是 CHANGECANDIDATE）
    cand_open: bool,
}

impl State {
    fn new() -> State {
        State {
            code: String::new(),
            cands: Vec::new(),
            selected: 0,
            page: 0,
            quote_open: true,
            shift_used: false,
            cand_open: false,
        }
    }
}

fn states() -> &'static Mutex<HashMap<usize, State>> {
    static MAP: OnceLock<Mutex<HashMap<usize, State>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key_of(himc: HIMC) -> usize {
    himc.0 as usize
}

// ─────────────────────────────────────────────────────────────
// UI 窗口类（ImeInquire 返回类名，系统用它建 IME UI 窗口）
// ─────────────────────────────────────────────────────────────

unsafe extern "system" fn ui_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// 注册 UI 窗口类。`DllMain`（DLL_PROCESS_ATTACH）里调一次；
/// 每次 `ImeInquire` 也顺手兜一下（幂等）。
pub fn register_ui_class() {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_IME,
            lpfnWndProc: Some(ui_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 2 * std::mem::size_of::<isize>() as i32,
            hInstance: HINSTANCE(hinst.0),
            lpszClassName: UI_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
    }
}

// ─────────────────────────────────────────────────────────────
// 对 IMC 的读写（组合串 / 候选表）
// ─────────────────────────────────────────────────────────────

/// 当前是不是中文态（IMC 的 fdwConversion 里的 IME_CMODE_NATIVE 位）。
unsafe fn is_chinese(himc: HIMC) -> bool {
    let imc = ImmLockIMC(himc);
    if imc.is_null() {
        return false;
    }
    let conv = (*imc).fdwConversion;
    let _ = ImmUnlockIMC(himc);
    conv & IME_CMODE_NATIVE.0 != 0
}

/// 单击 Shift 切中英（走 ImmSetConversionStatus，顺手通知宿主换指示）。
unsafe fn toggle_chinese(himc: HIMC) {
    let mut conv = IME_CONVERSION_MODE(0);
    let mut sent = IME_SENTENCE_MODE(0);
    if ImmGetConversionStatus(himc, Some(&mut conv), Some(&mut sent)).as_bool() {
        let mut v = conv.0;
        if v & IME_CMODE_NATIVE.0 != 0 {
            v &= !IME_CMODE_NATIVE.0;
        } else {
            v |= IME_CMODE_NATIVE.0;
        }
        let _ = ImmSetConversionStatus(himc, IME_CONVERSION_MODE(v), sent);
    }
}

/// 把组合串（+ 结果串）写进 IMC 的 `hCompStr`（`COMPOSITIONSTRING`）。
///
/// 长度单位：`dwCompStrLen` 是**字符数**（Unicode IME）——和 imm32 的
/// `ImmGetCompositionStringW` 约定一致（见 wine imm32 的测试：他们也是
/// `wcslen(comp_string)` 往上填）。偏移一律是**字节**。
unsafe fn write_comp(himc: HIMC, comp: &str, result: &str, cursor: usize) {
    let imc = ImmLockIMC(himc);
    if imc.is_null() {
        return;
    }
    let cw: Vec<u16> = comp.encode_utf16().collect();
    let rw: Vec<u16> = result.encode_utf16().collect();

    let head = std::mem::size_of::<COMPOSITIONSTRING>();
    let off_str = head;
    let off_attr = off_str + (cw.len() + 1) * 2; // 字符串后面（含 NUL）放属性
    let off_clause = (off_attr + cw.len() + 3) & !3; // 4 字节对齐
    let off_res = (off_clause + 8 + 1) & !1;
    let total = off_res + (rw.len() + 1) * 2;

    let mut h = (*imc).hCompStr;
    if h.is_invalid() {
        h = ImmCreateIMCC(total as u32);
    } else if ImmGetIMCCSize(h) < total as u32 {
        h = ImmReSizeIMCC(h, total as u32);
    }
    if h.is_invalid() {
        let _ = ImmUnlockIMC(himc);
        return;
    }
    (*imc).hCompStr = h;

    let p = ImmLockIMCC(h) as *mut u8;
    if p.is_null() {
        let _ = ImmUnlockIMC(himc);
        return;
    }
    std::ptr::write_bytes(p, 0, total);
    let cs = p as *mut COMPOSITIONSTRING;
    (*cs).dwSize = total as u32;
    (*cs).dwCompStrOffset = off_str as u32;
    (*cs).dwCompStrLen = cw.len() as u32;
    (*cs).dwCursorPos = cursor as u32;
    (*cs).dwCompAttrOffset = off_attr as u32;
    (*cs).dwCompAttrLen = cw.len() as u32;
    (*cs).dwCompClauseOffset = off_clause as u32;
    (*cs).dwCompClauseLen = 8;
    (*cs).dwResultStrOffset = off_res as u32;
    (*cs).dwResultStrLen = rw.len() as u32;

    if !cw.is_empty() {
        std::ptr::copy_nonoverlapping(cw.as_ptr(), p.add(off_str) as *mut u16, cw.len());
        // 属性：全 ATTR_INPUT（0）——write_bytes 已经清零
        let clause = p.add(off_clause) as *mut u32;
        *clause = 0;
        *clause.add(1) = cw.len() as u32;
    }
    if !rw.is_empty() {
        std::ptr::copy_nonoverlapping(rw.as_ptr(), p.add(off_res) as *mut u16, rw.len());
    }

    let _ = ImmUnlockIMCC(h);
    let _ = ImmUnlockIMC(himc);
}

/// 把候选表写进 IMC 的 `hCandInfo`（`CANDIDATEINFO` + 一个 `CANDIDATELIST`）。
unsafe fn write_cands(himc: HIMC, st: &State) {
    let imc = ImmLockIMC(himc);
    if imc.is_null() {
        return;
    }
    let n = st.cands.len();
    let ci_size = std::mem::size_of::<CANDIDATEINFO>();
    // CANDIDATELIST 的固定头（6 个 u32 = 24 字节）+ n 个 dwOffset
    let list_off = ci_size;
    let offs_len = 24 + n * 4;
    let mut total = list_off + offs_len;
    let mut str_off = Vec::with_capacity(n);
    for c in &st.cands {
        str_off.push(total);
        total += c.encode_utf16().count() * 2 + 2;
    }
    // 4 字节对齐
    total = (total + 3) & !3;

    let mut buf = vec![0u8; total];
    let base = buf.as_mut_ptr();
    {
        let ci = base as *mut CANDIDATEINFO;
        (*ci).dwSize = total as u32;
        (*ci).dwCount = 1;
        (*ci).dwOffset[0] = list_off as u32;
        if n == 0 {
            (*ci).dwCount = 0;
        } else {
            let cl = base.add(list_off) as *mut CANDIDATELIST;
            (*cl).dwSize = (total - list_off) as u32;
            (*cl).dwStyle = 0;
            (*cl).dwCount = n as u32;
            (*cl).dwSelection = (st.page * PAGE + st.selected) as u32;
            (*cl).dwPageStart = (st.page * PAGE) as u32;
            (*cl).dwPageSize = PAGE as u32;
            let offsets = (cl as *mut u32).add(6); // dwOffset[0] 紧跟 dwPageSize
            for (i, c) in st.cands.iter().enumerate() {
                // dwOffset 是相对 CANDIDATELIST 起点的（不是 CANDIDATEINFO）
                *offsets.add(i) = (str_off[i] - list_off) as u32;
                let w: Vec<u16> = c.encode_utf16().collect();
                let dst = base.add(str_off[i]) as *mut u16;
                std::ptr::copy_nonoverlapping(w.as_ptr(), dst, w.len());
            }
        }
    }

    let mut h = (*imc).hCandInfo;
    if h.is_invalid() {
        h = ImmCreateIMCC(total as u32);
    } else if ImmGetIMCCSize(h) < total as u32 {
        h = ImmReSizeIMCC(h, total as u32);
    }
    if !h.is_invalid() {
        (*imc).hCandInfo = h;
        let p = ImmLockIMCC(h) as *mut u8;
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(buf.as_ptr(), p, total);
            let _ = ImmUnlockIMCC(h);
        }
    }
    let _ = ImmUnlockIMC(himc);
}

// ─────────────────────────────────────────────────────────────
// 候选窗 / 光标位置 / 点击
// ─────────────────────────────────────────────────────────────

/// 光标左下方的屏幕坐标（候选窗摆那儿）。取不到就退到鼠标位置。
fn caret_pos() -> (i32, i32) {
    unsafe {
        let mut gti = GUITHREADINFO::default();
        gti.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(0, &mut gti).is_ok() && !gti.hwndCaret.0.is_null() {
            let mut pt = POINT {
                x: gti.rcCaret.left,
                y: gti.rcCaret.bottom,
            };
            if ClientToScreen(gti.hwndCaret, &mut pt).as_bool() {
                return (pt.x, pt.y);
            }
        }
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            return (pt.x, pt.y);
        }
        (0, 0)
    }
}

fn show_candidates(st: &State) {
    if st.cands.is_empty() {
        candidate::hide();
        return;
    }
    let refs: Vec<&str> = st.cands.iter().map(|s| s.as_str()).collect();
    let (x, y) = caret_pos();
    candidate::show(&refs, st.selected, st.page, 1, x, y);
}

/// 把消息 PostMessage 给宿主窗口（鼠标点击那一路没有 ImeToAsciiEx 的
/// TRANSMSGLIST 可用，只能自己发；窗口句柄取 IMC 的 `hWnd`）。
unsafe fn post_to_host(himc: HIMC, msgs: &[TransMsg]) {
    let imc = ImmLockIMC(himc);
    if imc.is_null() {
        return;
    }
    let hwnd = (*imc).hWnd;
    let _ = ImmUnlockIMC(himc);
    if hwnd.0.is_null() {
        return;
    }
    for m in msgs {
        let _ = PostMessageW(Some(hwnd), m.message, WPARAM(m.wparam), LPARAM(m.lparam));
    }
}

fn on_candidate_click(index: usize) {
    let raw = CUR_HIMC.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let himc = HIMC(raw as *mut core::ffi::c_void);
    let mut out: Vec<TransMsg> = Vec::new();
    {
        let mut map = states().lock().unwrap();
        let Some(st) = map.get_mut(&key_of(himc)) else {
            return;
        };
        if st.code.is_empty() {
            return;
        }
        let Some(w) = st.cands.get(index).cloned() else {
            return;
        };
        do_commit(himc, st, &mut out, &w);
    }
    unsafe { post_to_host(himc, &out) };
}

fn ensure_click_handler() {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if ONCE.swap(true, Ordering::SeqCst) {
        return;
    }
    candidate::set_click_handler(0x696d65, || Arc::new(on_candidate_click));
}

// ─────────────────────────────────────────────────────────────
// 状态机：查候选 / 发消息 / 上屏 / 取消
// ─────────────────────────────────────────────────────────────

/// 重新查候选（和 textservice 的 refresh 主路同源：lookup + 错音提示 + 降级流）。
fn refresh(st: &mut State) {
    st.selected = 0;
    st.page = 0;
    st.cands.clear();
    if st.code.is_empty() {
        return;
    }
    let query = FeiheTextService::query_code(&st.code).into_owned();
    let pinyin = config::pinyin_mode();
    let mut list = if pinyin {
        dict::lookup_pinyin(&query, LOOKUP_LIMIT)
    } else {
        dict::lookup(&query, LOOKUP_LIMIT)
    };
    for w in crate::hint::wrong_reading(&query, pinyin, 2) {
        if !list.iter().any(|x| x.as_ref() == w) {
            list.push(Cow::Borrowed(w));
        }
    }
    let extra = dict::fallback_candidates(&query, pinyin, &list, LOOKUP_LIMIT);
    list.extend(extra);
    st.cands = list.into_iter().map(|c| c.into_owned()).collect();
}

fn reset(st: &mut State) {
    st.code.clear();
    st.cands.clear();
    st.selected = 0;
    st.page = 0;
    st.cand_open = false;
}

fn resolve_punct(st: &mut State, p: Punct) -> &'static str {
    match p {
        Punct::One(s) => s,
        Punct::Pair(l, r) => {
            if st.quote_open {
                st.quote_open = false;
                l
            } else {
                st.quote_open = true;
                r
            }
        }
    }
}

/// 写组合串 + 候选表，并把「这一轮的变化」翻译成要给宿主的消息。
fn emit_update(himc: HIMC, st: &mut State, out: &mut Vec<TransMsg>, starting: bool) {
    unsafe {
        write_comp(himc, &st.code, "", st.code.chars().count());
        write_cands(himc, st);
    }
    if starting {
        out.push(tmsg(WM_IME_STARTCOMPOSITION, 0, 0));
    }
    out.push(tmsg(
        WM_IME_COMPOSITION,
        0,
        (GCS_COMPSTR.0 | GCS_COMPATTR.0 | GCS_COMPCLAUSE.0 | GCS_CURSORPOS.0) as isize,
    ));
    if !st.cands.is_empty() {
        if st.cand_open {
            out.push(tmsg(WM_IME_NOTIFY, IMN_CHANGECANDIDATE as usize, 0));
        } else {
            st.cand_open = true;
            out.push(tmsg(WM_IME_NOTIFY, IMN_OPENCANDIDATE as usize, 0));
        }
    } else if st.cand_open {
        st.cand_open = false;
        out.push(tmsg(WM_IME_NOTIFY, IMN_CLOSECANDIDATE as usize, 0));
    }
    ensure_click_handler();
    show_candidates(st);
}

/// 只换「候选高亮 / 页号」：重写候选表，发 IMN_CHANGECANDIDATE。
fn emit_cand_update(himc: HIMC, st: &mut State, out: &mut Vec<TransMsg>) {
    unsafe { write_cands(himc, st) };
    if st.cand_open {
        out.push(tmsg(WM_IME_NOTIFY, IMN_CHANGECANDIDATE as usize, 0));
    }
    show_candidates(st);
}

/// 上屏：把 `text` 写进结果串，发 GCS_RESULTSTR（+ ENDCOMPOSITION），然后清状态。
fn do_commit(himc: HIMC, st: &mut State, out: &mut Vec<TransMsg>, text: &str) {
    unsafe { write_comp(himc, "", text, 0) };
    out.push(tmsg(WM_IME_COMPOSITION, 0, GCS_RESULTSTR.0 as isize));
    if !st.code.is_empty() {
        out.push(tmsg(WM_IME_ENDCOMPOSITION, 0, 0));
    }
    if st.cand_open {
        out.push(tmsg(WM_IME_NOTIFY, IMN_CLOSECANDIDATE as usize, 0));
    }
    candidate::hide();
    reset(st);
}

/// 取消：组合串清空 + ENDCOMPOSITION。
fn do_cancel(himc: HIMC, st: &mut State, out: &mut Vec<TransMsg>) {
    unsafe { write_comp(himc, "", "", 0) };
    out.push(tmsg(WM_IME_COMPOSITION, 0, GCS_COMPSTR.0 as isize));
    out.push(tmsg(WM_IME_ENDCOMPOSITION, 0, 0));
    if st.cand_open {
        out.push(tmsg(WM_IME_NOTIFY, IMN_CLOSECANDIDATE as usize, 0));
    }
    candidate::hide();
    reset(st);
}

fn commit_selected(himc: HIMC, st: &mut State, out: &mut Vec<TransMsg>, suffix: &str) {
    let idx = st.page * PAGE + st.selected;
    let word = st
        .cands
        .get(idx)
        .cloned()
        .unwrap_or_else(|| FeiheTextService::query_code(&st.code).into_owned());
    let text = format!("{word}{suffix}");
    do_commit(himc, st, out, &text);
}

fn is_shift_key(vk: u8) -> bool {
    vk == VK_SHIFT.0 as u8 || vk == VK_LSHIFT.0 as u8 || vk == VK_RSHIFT.0 as u8
}

fn is_digit1_9(vk: u8) -> bool {
    (0x31..=0x39).contains(&vk)
}

fn is_letter(vk: u8) -> bool {
    vk.is_ascii_uppercase()
}

/// 组合态下这些键我们接管（其余键放给宿主，不去打扰它）。
fn handled_while_composing(vk: u8) -> bool {
    matches!(
        vk,
        0x08 | 0x20 | 0x0D | 0x1B | 0x25 | 0x27 | 0x26 | 0x28 | 0x21 | 0x22 | 0xBD | 0xBB
    ) || is_digit1_9(vk)
        || is_letter(vk)
        || FeiheTextService::is_separator_key(vk)
        || FeiheTextService::chinese_punct_for(vk).is_some()
}

/// 真正处理一个按键（`ImeToAsciiEx` 调）。
fn handle_key(himc: HIMC, st: &mut State, vk: u8, out: &mut Vec<TransMsg>) {
    // ── 中文态 Shift+标点（`￥` `……` `！` `？` `“”` …） ──
    if FeiheTextService::shift_down() {
        if let Some(p) = FeiheTextService::chinese_shift_punct(
            vk,
            FeiheTextService::layout_shift_char_is,
        ) {
            let text = resolve_punct(st, p);
            if st.code.is_empty() {
                do_commit(himc, st, out, text);
            } else {
                commit_selected(himc, st, out, text);
            }
        }
        return;
    }

    // ── 编码键：字母 → 追加；分隔符 → 追加 ──
    if let Some(ch) = FeiheTextService::code_char(vk) {
        if ch.is_ascii_lowercase() {
            let first = st.code.is_empty();
            st.code.push(ch);
            refresh(st);
            emit_update(himc, st, out, first);
            return;
        }
        if ch == FeiheTextService::SEP && !st.code.is_empty() {
            if FeiheTextService::can_insert_sep(&st.code) {
                st.code.push(ch);
                refresh(st);
                emit_update(himc, st, out, false);
            }
            return;
        }
    }

    // ── 组合态下的功能键 ──
    if !st.code.is_empty() {
        match vk {
            0x08 => {
                // 退格：去掉最后一个音节
                st.code = FeiheTextService::drop_last_syllable(&st.code);
                if st.code.is_empty() {
                    do_cancel(himc, st, out);
                } else {
                    refresh(st);
                    emit_update(himc, st, out, false);
                }
                return;
            }
            0x20 => {
                commit_selected(himc, st, out, "");
                return;
            }
            0x0D => {
                let raw = FeiheTextService::query_code(&st.code).into_owned();
                do_commit(himc, st, out, &raw);
                return;
            }
            0x1B => {
                do_cancel(himc, st, out);
                return;
            }
            v if is_digit1_9(v) => {
                let idx = st.page * PAGE + (v - 0x30) as usize - 1;
                if let Some(w) = st.cands.get(idx).cloned() {
                    do_commit(himc, st, out, &w);
                }
                return;
            }
            0x25 => {
                // ←
                st.selected = st.selected.saturating_sub(1);
                emit_cand_update(himc, st, out);
                return;
            }
            0x27 => {
                // →
                let max = (st.cands.len().saturating_sub(st.page * PAGE)).max(1) - 1;
                if st.selected < max {
                    st.selected += 1;
                }
                emit_cand_update(himc, st, out);
                return;
            }
            0x26 | 0x21 | 0xBD => {
                // ↑ / PageUp / - ：上一页
                if st.page > 0 {
                    st.page -= 1;
                    st.selected = 0;
                    emit_cand_update(himc, st, out);
                }
                return;
            }
            0x28 | 0x22 | 0xBB => {
                // ↓ / PageDown / = ：下一页
                let pages = st.cands.len().div_ceil(PAGE).max(1);
                if st.page + 1 < pages {
                    st.page += 1;
                    st.selected = 0;
                    emit_cand_update(himc, st, out);
                }
                return;
            }
            _ => {}
        }
    }

    // ── 中文标点（空闲态直接上屏；组合态先上屏候选再带标点） ──
    if let Some(p) = FeiheTextService::chinese_punct_for(vk) {
        let text = resolve_punct(st, p);
        if st.code.is_empty() {
            do_commit(himc, st, out, text);
        } else {
            commit_selected(himc, st, out, text);
        }
        return;
    }
}

// ─────────────────────────────────────────────────────────────
// IME 导出入口（immdev.h）
// ─────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "system" fn ImeInquire(
    lpimeinfo: *mut IMEINFO,
    lpszuiclass: *mut u16,
    dwsysteminfoflags: u32,
) -> BOOL {
    unsafe {
        if lpimeinfo.is_null() || lpszuiclass.is_null() {
            return BOOL::from(false);
        }
        register_ui_class();
        // 类名：拷贝进调用方的缓冲区（约定 256 个 wchar 够大）
        let name: Vec<u16> = "FeiheImeUI".encode_utf16().chain(std::iter::once(0)).collect();
        std::ptr::copy_nonoverlapping(name.as_ptr(), lpszuiclass, name.len());
        *lpimeinfo = IMEINFO {
            dwPrivateDataSize: 0,
            fdwProperty: IME_PROP_UNICODE,
            fdwConversionCaps: IME_CMODE_NATIVE.0 | IME_CMODE_FULLSHAPE.0,
            fdwSentenceCaps: IME_SMODE_NONE.0,
            fdwUICaps: UI_CAP_2700,
            fdwSCSCaps: 0,
            fdwSelectCaps: SELECT_CAP_CONVERSION,
        };
        let _ = dwsysteminfoflags;
        BOOL::from(true)
    }
}

#[no_mangle]
pub extern "system" fn ImeDestroy(_uforce: u32) -> BOOL {
    states().lock().unwrap().clear();
    candidate::hide();
    BOOL::from(true)
}

#[no_mangle]
pub extern "system" fn ImeSelect(himc: HIMC, fselect: BOOL) -> BOOL {
    if fselect.as_bool() {
        states().lock().unwrap().insert(key_of(himc), State::new());
        unsafe {
            // 默认进中文态（和「装完就能打中文」的预期一致）
            let imc = ImmLockIMC(himc);
            if !imc.is_null() {
                (*imc).fdwConversion = IME_CMODE_NATIVE.0;
                let _ = ImmUnlockIMC(himc);
            }
        }
        CUR_HIMC.store(himc.0 as isize, Ordering::Relaxed);
    } else {
        states().lock().unwrap().remove(&key_of(himc));
        candidate::hide();
    }
    BOOL::from(true)
}

#[no_mangle]
pub extern "system" fn ImeSetActiveContext(himc: HIMC, ffocus: BOOL) -> BOOL {
    if ffocus.as_bool() && !himc.0.is_null() {
        CUR_HIMC.store(himc.0 as isize, Ordering::Relaxed);
    }
    BOOL::from(true)
}

#[no_mangle]
pub extern "system" fn ImeProcessKey(
    himc: HIMC,
    vkey: u32,
    lkeydata: isize,
    _keystate: *const u8,
) -> BOOL {
    let vk = (vkey & 0xff) as u8;
    let is_up = ((lkeydata as u32) & 0x8000_0000) != 0;

    if !himc.0.is_null() {
        CUR_HIMC.store(himc.0 as isize, Ordering::Relaxed);
    }

    // ── Shift：单击切中英（按下时不决定，抬起时看中间有没有别的键） ──
    if is_shift_key(vk) {
        let mut toggled = false;
        {
            let mut map = states().lock().unwrap();
            let st = map.entry(key_of(himc)).or_insert_with(State::new);
            if is_up {
                toggled = !st.shift_used;
                st.shift_used = false;
            } else {
                st.shift_used = false;
            }
        }
        if toggled {
            unsafe { toggle_chinese(himc) };
        }
        return BOOL::from(false);
    }
    if let Some(st) = states().lock().unwrap().get_mut(&key_of(himc)) {
        st.shift_used = true;
    }

    if is_up {
        return BOOL::from(false);
    }
    if FeiheTextService::modifiers_down() {
        return BOOL::from(false);
    }
    if !unsafe { is_chinese(himc) } {
        return BOOL::from(false);
    }

    // 组合态：认我们处理的那批键
    let composing = states()
        .lock()
        .unwrap()
        .get(&key_of(himc))
        .is_some_and(|s| !s.code.is_empty());
    if composing {
        return BOOL::from(handled_while_composing(vk));
    }

    // 空闲态
    if FeiheTextService::shift_down() {
        // Shift+字母 → 大写，交还宿主；只有上档中文标点归我们
        return BOOL::from(
            FeiheTextService::chinese_shift_punct(vk, FeiheTextService::layout_shift_char_is)
                .is_some(),
        );
    }
    let take = is_letter(vk)
        || FeiheTextService::chinese_punct_for(vk).is_some();
    BOOL::from(take)
}

#[no_mangle]
pub extern "system" fn ImeToAsciiEx(
    uvkey: u32,
    _uscancode: u32,
    _keystate: *const u8,
    trans: *mut TransMsgList,
    _fustate: u32,
    himc: HIMC,
) -> u32 {
    let vk = (uvkey & 0xff) as u8;
    let mut out: Vec<TransMsg> = Vec::new();
    {
        let mut map = states().lock().unwrap();
        let st = map.entry(key_of(himc)).or_insert_with(State::new);
        handle_key(himc, st, vk, &mut out);
    }
    unsafe {
        if !trans.is_null() && !out.is_empty() {
            (*trans).count = out.len() as u32;
            let base = (*trans).msg.as_mut_ptr();
            for (i, m) in out.iter().enumerate() {
                *base.add(i) = *m;
            }
        }
    }
    out.len() as u32
}

#[no_mangle]
pub extern "system" fn ImeSetCompositionString(
    _himc: HIMC,
    _dwindex: u32,
    _lpcomp: *const core::ffi::c_void,
    _dwcomplen: u32,
    _lpread: *const core::ffi::c_void,
    _dwreadlen: u32,
) -> BOOL {
    BOOL::from(true)
}

#[no_mangle]
pub extern "system" fn NotifyIME(
    himc: HIMC,
    dwaction: u32,
    dwindex: u32,
    _dwvalue: u32,
) -> BOOL {
    // 宿主说「把组合串取消掉 / 完成」：清掉状态就好（没有再发消息的通道）
    if dwaction == NI_COMPOSITIONSTR.0 && dwindex == CPS_CANCEL.0 {
        if let Some(st) = states().lock().unwrap().get_mut(&key_of(himc)) {
            reset(st);
        }
        candidate::hide();
    }
    BOOL::from(true)
}

#[no_mangle]
pub extern "system" fn ImeConfigure(
    _hkl: *mut core::ffi::c_void,
    _hwnd: HWND,
    _mode: u32,
    _data: *mut core::ffi::c_void,
) -> BOOL {
    BOOL::from(false)
}

#[no_mangle]
pub extern "system" fn ImeEscape(
    _himc: HIMC,
    _uescape: u32,
    _data: *mut core::ffi::c_void,
) -> LRESULT {
    LRESULT(0)
}

#[no_mangle]
pub extern "system" fn ImeConversionList(
    _himc: HIMC,
    _src: *const u16,
    _dst: *mut core::ffi::c_void,
    _len: u32,
    _flag: u32,
) -> u32 {
    0
}

#[no_mangle]
pub extern "system" fn ImeRegisterWord(
    _reading: *const u16,
    _style: u32,
    _word: *const u16,
) -> BOOL {
    BOOL::from(false)
}

#[no_mangle]
pub extern "system" fn ImeUnregisterWord(
    _reading: *const u16,
    _style: u32,
    _word: *const u16,
) -> BOOL {
    BOOL::from(false)
}

#[no_mangle]
pub extern "system" fn ImeGetRegisterWordStyle(_nitem: u32, _buf: *mut core::ffi::c_void) -> u32 {
    0
}

#[no_mangle]
pub extern "system" fn ImeEnumRegisterWord(
    _proc: *mut core::ffi::c_void,
    _reading: *const u16,
    _style: u32,
    _word: *const u16,
    _data: *mut core::ffi::c_void,
) -> u32 {
    0
}

#[no_mangle]
pub extern "system" fn ImeGetImeMenuItems(
    _himc: HIMC,
    _flags: u32,
    _type_: u32,
    _parent: *mut core::ffi::c_void,
    _menu: *mut core::ffi::c_void,
    _size: u32,
) -> u32 {
    0
}
