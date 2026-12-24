//! Windows 语音输入：和 Android 同一份离线模型（SenseVoiceSmall 中英微调 q8）+
//! 按需下载 + 全局热键。
//!
//! ## 三块拼起来
//!
//! 1. **模型（按需下载）**：`model_q8.onnx`（239 MB）+ `tokens.txt`（316 KB），
//!    来自 ModelScope `icefair2026/sensevoice-small-codeswitch-q8`——和 Android
//!    的默认档位是同一个仓库、同一组大小/sha256（见 `SenseVoiceDownloader.kt`）。
//!    下载走**动态加载的 urlmon**（`LoadLibrary` 拿 `URLDownloadToFileW`），
//!    所以本 DLL 的导入表里仍然没有网络 API（README 里那条 `objdump` 自查还成立）。
//! 2. **识别**：`sherpa-onnx-c-api.dll`（v1.12.21，`tools/fetch_sherpa_win.py` 拉，
//!    和 Android 的 `.so` 同一个大版本）。`LoadLibraryExW` + `GetProcAddress` 动态
//!    调用，不产生链接期依赖；缺 DLL 只是「语音不可用」，不影响打字。
//! 3. **录音**：`waveInOpen`（winmm，16k 单声道 16bit）。按住热键说话、再按一次停，
//!    识别完把文字插到当前光标。
//!
//! ## 为什么默认关
//!
//! 这个功能要用麦克风。`config.voice` 默认 false，用户在设置窗里**显式勾上**才生效；
//! 没勾时热键（Ctrl+Alt+V）什么都不做。模型也不随安装包走——不用语音的人不该
//! 替它背 239 MB。
//!
//! ## 线程模型
//!
//! 热键消息（`WM_HOTKEY`）和插入文本的 edit session 都必须在 TIP 的 UI 线程上
//! （`insert::insert_text` 用的是本线程的 thread manager）。所以：
//! - 录音 + 识别丢到 worker 线程；
//! - 结果放 `LAST`，用 `PostMessageW(hwnd, WM_VOICE_RESULT)` 叫醒 UI 线程；
//! - UI 线程（`statusbar.rs` 的 wndproc）取走结果再 `insert::insert_text`。
//!
//! `PHASE` 是唯一状态：0 空闲 / 1 录音中 / 2 识别中。录音中再按热键 = 停止录音
//! （不是丢弃）；识别中再按 = 忽略（还没好，等它出字）。

use std::ffi::{c_char, c_void, CStr, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::thread;

use windows::core::*;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LoadLibraryW, LOAD_WITH_ALTERED_SEARCH_PATH,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// 识别结果就绪后发给 UI 线程的消息（`statusbar.rs` 的 wndproc 接）。
pub const WM_VOICE_RESULT: u32 = WM_APP + 0x51;
/// 热键 id（`statusbar.rs` 注册/注销 + wndproc 分发都用它）。
pub const HOTKEY_ID: i32 = 0xF2;
/// 热键：Ctrl+Alt+V。
pub const HOTKEY_TEXT: &str = "Ctrl+Alt+V";

// ─────────────────────────────────────────────────────────────
// 模型：路径 + 校验 + 下载
// ─────────────────────────────────────────────────────────────

pub const MODEL_FILE: &str = "model_q8.onnx";
pub const TOKENS_FILE: &str = "tokens.txt";
/// 和 Android `SenseVoiceDownloader.Tier.Q8` 一致（2026-12-22 实拉钉死）。
pub const MODEL_BYTES: u64 = 239_234_164;
pub const MODEL_SHA256: &str = "67e6526e1d936ae0007dedbba9985b15b3b30013a970eec058ffced15058a277";
pub const TOKENS_BYTES: u64 = 315_894;
pub const TOKENS_SHA256: &str = "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc";
pub const TOTAL_BYTES: u64 = MODEL_BYTES + TOKENS_BYTES;

const BASE_URL: &str =
    "https://modelscope.cn/models/icefair2026/sensevoice-small-codeswitch-q8/resolve/master";

/// 模型目录：数据目录下 `asr_sensevoice/`（和 Android 的目录名一致）。
pub fn model_dir() -> PathBuf {
    crate::config::dir().join("asr_sensevoice")
}

fn file_size_ok(path: &std::path::Path, want: u64) -> bool {
    std::fs::metadata(path).map(|m| m.is_file() && m.len() == want).unwrap_or(false)
}

/// 两个文件都在且**大小对得上**（便宜的检查；sha256 在加载/下载完成时才算）。
pub fn model_ready() -> bool {
    let dir = model_dir();
    file_size_ok(&dir.join(MODEL_FILE), MODEL_BYTES) && file_size_ok(&dir.join(TOKENS_FILE), TOKENS_BYTES)
}

// 下载状态：设置窗靠它刷新状态文字
const DL_IDLE: u8 = 0;
const DL_RUNNING: u8 = 1;
const DL_OK: u8 = 2;
const DL_ERR: u8 = 3;
static DL_STATE: AtomicU8 = AtomicU8::new(DL_IDLE);
static DL_DONE: AtomicU64 = AtomicU64::new(0);
static DL_ERROR: Mutex<String> = Mutex::new(String::new());
/// 正在写的 `.part` 文件路径（进度轮询线程读它的大小）。
static DL_ACTIVE: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn is_downloading() -> bool {
    DL_STATE.load(Ordering::Acquire) == DL_RUNNING
}

/// 设置窗状态栏文案（模型状态 + 下载进度/错误）。
pub fn status_text() -> String {
    if model_ready() {
        return "模型已就绪（SenseVoice q8，自带标点）".to_string();
    }
    match DL_STATE.load(Ordering::Acquire) {
        DL_RUNNING => {
            let done = DL_DONE.load(Ordering::Acquire) as f64 / 1048576.0;
            let total = TOTAL_BYTES as f64 / 1048576.0;
            format!("正在下载模型：{done:.1} / {total:.0} MB")
        }
        DL_ERR => {
            let e = DL_ERROR.lock().map(|g| g.clone()).unwrap_or_default();
            format!("模型下载失败：{e}")
        }
        _ => format!(
            "模型未下载（q8，约 {} MB）——点右侧按钮下载",
            TOTAL_BYTES / 1048576
        ),
    }
}

/// 开始下载（后台线程）。已在下或已就绪时返回 false。
pub fn start_download() -> bool {
    if model_ready() || is_downloading() {
        return false;
    }
    DL_DONE.store(0, Ordering::Release);
    if let Ok(mut g) = DL_ERROR.lock() {
        g.clear();
    }
    DL_STATE.store(DL_RUNNING, Ordering::Release);
    thread::spawn(download_worker);
    true
}

fn download_worker() {
    unsafe {
        // urlmon 的 URLDownloadToFile 要求本线程初始化过 COM
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // 进度轮询线程：URLDownloadToFileW 没有进度回调，靠看 .part 文件大小
    thread::spawn(|| {
        let mut done_base = 0u64;
        while DL_STATE.load(Ordering::Acquire) == DL_RUNNING {
            let active = DL_ACTIVE.lock().ok().and_then(|g| g.clone());
            if let Some(p) = active {
                if let Ok(m) = std::fs::metadata(&p) {
                    DL_DONE.store(done_base + m.len(), Ordering::Release);
                }
            } else if model_ready() {
                done_base = TOKENS_BYTES;
            }
            thread::sleep(std::time::Duration::from_millis(200));
        }
    });

    let res = download_all();
    match &res {
        Ok(()) => DL_STATE.store(DL_OK, Ordering::Release),
        Err(e) => {
            if let Ok(mut g) = DL_ERROR.lock() {
                *g = e.clone();
            }
            DL_STATE.store(DL_ERR, Ordering::Release);
            crate::dlog!("voice: 模型下载失败：{e}");
        }
    }
    if let Ok(mut g) = DL_ACTIVE.lock() {
        *g = None;
    }
    unsafe { CoUninitialize() };
}

fn download_all() -> std::result::Result<(), String> {
    let dir = model_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("建目录失败：{e}"))?;

    let files = [
        (TOKENS_FILE, TOKENS_BYTES, TOKENS_SHA256),
        (MODEL_FILE, MODEL_BYTES, MODEL_SHA256),
    ];
    let mut base = 0u64;
    for (name, bytes, sha) in files {
        let dest = dir.join(name);
        if file_size_ok(&dest, bytes) {
            base += bytes;
            DL_DONE.store(base, Ordering::Release);
            continue;
        }
        let part = dir.join(format!("{name}.part"));
        let _ = std::fs::remove_file(&part);
        if let Ok(mut g) = DL_ACTIVE.lock() {
            *g = Some(part.clone());
        }
        let url = format!("{BASE_URL}/{name}");
        let _ = std::fs::remove_file(&dest);
        unsafe { urlmon_download(&url, &part)? };
        // 大小 + sha256 双校验：下截了/被中间页替换都能挡住，坏文件立刻删掉
        let got = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if got != bytes {
            let _ = std::fs::remove_file(&part);
            return Err(format!("{name} 大小不符（{got} != {bytes}）"));
        }
        let got_sha = sha256_file(&part).map_err(|e| format!("读 {name} 失败：{e}"))?;
        if !got_sha.eq_ignore_ascii_case(sha) {
            let _ = std::fs::remove_file(&part);
            return Err(format!("{name} 校验失败（sha256 {got_sha}）"));
        }
        std::fs::rename(&part, &dest).map_err(|e| format!("改名 {name} 失败：{e}"))?;
        base += bytes;
        DL_DONE.store(base, Ordering::Release);
    }
    Ok(())
}

type UrlDownloadToFileWFn =
    unsafe extern "system" fn(*mut c_void, *const u16, *const u16, u32, *mut c_void) -> i32;

/// 用系统自带的 urlmon 下载（动态 LoadLibrary，不进导入表）。
unsafe fn urlmon_download(url: &str, dest: &std::path::Path) -> std::result::Result<(), String> {
    let lib = LoadLibraryW(w!("urlmon.dll")).map_err(|e| format!("加载 urlmon 失败：{e}"))?;
    let Some(sym) = GetProcAddress(lib, s!("URLDownloadToFileW")) else {
        return Err("urlmon 里找不到 URLDownloadToFileW".to_string());
    };
    let f: UrlDownloadToFileWFn = std::mem::transmute(sym);
    let url_w: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let dst_w: Vec<u16> = dest
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let hr = f(
        std::ptr::null_mut(),
        url_w.as_ptr(),
        dst_w.as_ptr(),
        0,
        std::ptr::null_mut(),
    );
    if hr < 0 {
        return Err(format!("下载失败（HRESULT {:#x}）", hr as u32));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────
// SHA-256（不引依赖；下载完成后校验用，流式读 239 MB 不整块进内存）
// ─────────────────────────────────────────────────────────────

fn sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.hex())
}

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0; 64],
            len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        let mut used = (self.len % 64) as usize;
        self.len += data.len() as u64;
        if used > 0 {
            let take = (64 - used).min(data.len());
            self.buf[used..used + take].copy_from_slice(&data[..take]);
            used += take;
            data = &data[take..];
            if used == 64 {
                let block = self.buf;
                self.compress(&block);
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
        }
    }

    fn hex(mut self) -> String {
        let bits = self.len * 8;
        self.update(&[0x80]);
        while (self.len % 64) != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        self.state.iter().map(|w| format!("{w:08x}")).collect()
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }
}

// ─────────────────────────────────────────────────────────────
// sherpa-onnx C API（v1.12.21 头文件逐字段照抄；只用到 SenseVoice 那条）
// ─────────────────────────────────────────────────────────────

#[repr(C)]
struct SherpaFeatureConfig {
    sample_rate: i32,
    feature_dim: i32,
}
#[repr(C)]
struct OfflineTransducerModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    joiner: *const c_char,
}
#[repr(C)]
struct OfflineParaformerModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineNemoEncDecCtcModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineWhisperModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    language: *const c_char,
    task: *const c_char,
    tail_paddings: i32,
}
#[repr(C)]
struct OfflineTdnnModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineSenseVoiceModelConfig {
    model: *const c_char,
    language: *const c_char,
    use_itn: i32,
}
#[repr(C)]
struct OfflineMoonshineModelConfig {
    preprocessor: *const c_char,
    encoder: *const c_char,
    uncached_decoder: *const c_char,
    cached_decoder: *const c_char,
}
#[repr(C)]
struct OfflineFireRedAsrModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
}
#[repr(C)]
struct OfflineDolphinModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineZipformerCtcModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineCanaryModelConfig {
    encoder: *const c_char,
    decoder: *const c_char,
    src_lang: *const c_char,
    tgt_lang: *const c_char,
    use_pnc: i32,
}
#[repr(C)]
struct OfflineWenetCtcModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineOmnilingualAsrCtcModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineMedAsrCtcModelConfig {
    model: *const c_char,
}
#[repr(C)]
struct OfflineFunAsrNanoModelConfig {
    encoder_adaptor: *const c_char,
    llm: *const c_char,
    embedding: *const c_char,
    tokenizer: *const c_char,
    system_prompt: *const c_char,
    user_prompt: *const c_char,
    max_new_tokens: i32,
    temperature: f32,
    top_p: f32,
    seed: i32,
}
#[repr(C)]
struct OfflineModelConfig {
    transducer: OfflineTransducerModelConfig,
    paraformer: OfflineParaformerModelConfig,
    nemo_ctc: OfflineNemoEncDecCtcModelConfig,
    whisper: OfflineWhisperModelConfig,
    tdnn: OfflineTdnnModelConfig,
    tokens: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
    model_type: *const c_char,
    modeling_unit: *const c_char,
    bpe_vocab: *const c_char,
    telespeech_ctc: *const c_char,
    sense_voice: OfflineSenseVoiceModelConfig,
    moonshine: OfflineMoonshineModelConfig,
    fire_red_asr: OfflineFireRedAsrModelConfig,
    dolphin: OfflineDolphinModelConfig,
    zipformer_ctc: OfflineZipformerCtcModelConfig,
    canary: OfflineCanaryModelConfig,
    wenet_ctc: OfflineWenetCtcModelConfig,
    omnilingual: OfflineOmnilingualAsrCtcModelConfig,
    medasr: OfflineMedAsrCtcModelConfig,
    funasr_nano: OfflineFunAsrNanoModelConfig,
}
#[repr(C)]
struct OfflineLmConfig {
    model: *const c_char,
    scale: f32,
}
#[repr(C)]
struct HomophoneReplacerConfig {
    dict_dir: *const c_char,
    lexicon: *const c_char,
    rule_fsts: *const c_char,
}
#[repr(C)]
struct OfflineRecognizerConfig {
    feat_config: SherpaFeatureConfig,
    model_config: OfflineModelConfig,
    lm_config: OfflineLmConfig,
    decoding_method: *const c_char,
    max_active_paths: i32,
    hotwords_file: *const c_char,
    hotwords_score: f32,
    rule_fsts: *const c_char,
    rule_fars: *const c_char,
    blank_penalty: f32,
    hr: HomophoneReplacerConfig,
}
#[repr(C)]
struct OfflineRecognizerResult {
    text: *const c_char,
    timestamps: *mut f32,
    count: i32,
    tokens: *const c_char,
    tokens_arr: *const *const c_char,
    json: *const c_char,
    lang: *const c_char,
    emotion: *const c_char,
    event: *const c_char,
    durations: *mut f32,
    ys_log_probs: *mut f32,
}

struct SherpaApi {
    create: unsafe extern "C" fn(*const OfflineRecognizerConfig) -> *const c_void,
    destroy: unsafe extern "C" fn(*const c_void),
    create_stream: unsafe extern "C" fn(*const c_void) -> *const c_void,
    destroy_stream: unsafe extern "C" fn(*const c_void),
    accept: unsafe extern "C" fn(*const c_void, i32, *const f32, i32),
    decode: unsafe extern "C" fn(*const c_void, *const c_void),
    result: unsafe extern "C" fn(*const c_void) -> *const OfflineRecognizerResult,
    destroy_result: unsafe extern "C" fn(*const OfflineRecognizerResult),
}

// 函数指针本身是 Send 的；unsafe impl 是为了能把 SherpaApi 放进全局 Mutex
unsafe impl Send for SherpaApi {}

static API: Mutex<Option<SherpaApi>> = Mutex::new(None);

unsafe fn load_sherpa() -> std::result::Result<SherpaApi, String> {
    let dir = crate::datadir::module_dir()
        .ok_or("找不到 DLL 所在目录")?
        .join("sherpa")
        .join(if cfg!(target_pointer_width = "32") {
            "x86"
        } else {
            "x64"
        });
    let dll = dir.join("sherpa-onnx-c-api.dll");
    if !dll.is_file() {
        return Err(format!("缺少语音运行时：{}", dll.display()));
    }
    let path_w: Vec<u16> = dll
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let lib = LoadLibraryExW(PCWSTR(path_w.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH)
        .map_err(|e| format!("加载 sherpa 运行时失败（缺 VC 运行库？）：{e}"))?;

    macro_rules! sym {
        ($name:literal, $t:ty) => {{
            let Some(p) = GetProcAddress(lib, s!($name)) else {
                return Err(format!("sherpa 运行时缺少 {}", $name));
            };
            std::mem::transmute::<_, $t>(p)
        }};
    }
    Ok(SherpaApi {
        create: sym!("SherpaOnnxCreateOfflineRecognizer", _),
        destroy: sym!("SherpaOnnxDestroyOfflineRecognizer", _),
        create_stream: sym!("SherpaOnnxCreateOfflineStream", _),
        destroy_stream: sym!("SherpaOnnxDestroyOfflineStream", _),
        accept: sym!("SherpaOnnxAcceptWaveformOffline", _),
        decode: sym!("SherpaOnnxDecodeOfflineStream", _),
        result: sym!("SherpaOnnxGetOfflineStreamResult", _),
        destroy_result: sym!("SherpaOnnxDestroyOfflineRecognizerResult", _),
    })
}

fn with_api<T>(f: impl FnOnce(&SherpaApi) -> std::result::Result<T, String>) -> std::result::Result<T, String> {
    let mut g = API.lock().map_err(|_| "语音运行时锁坏了".to_string())?;
    if g.is_none() {
        g.replace(unsafe { load_sherpa()? });
    }
    f(g.as_ref().unwrap())
}

/// 用 SenseVoice q8 识别一段 16k 单声道 f32 采样。
fn recognize(samples: &[f32]) -> std::result::Result<String, String> {
    if samples.len() < SAMPLE_RATE as usize / 5 {
        return Err("录音太短".to_string());
    }
    with_api(|api| {
        let dir = model_dir();
        let cpath = |p: PathBuf| CString::new(p.to_string_lossy().as_bytes().to_vec());

        let model = cpath(dir.join(MODEL_FILE)).map_err(|_| "模型路径非法".to_string())?;
        let tokens = cpath(dir.join(TOKENS_FILE)).map_err(|_| "tokens 路径非法".to_string())?;
        let lang = CString::new("zh").unwrap();
        let provider = CString::new("cpu").unwrap();
        let decoding = CString::new("greedy_search").unwrap();

        let mut cfg: OfflineRecognizerConfig = unsafe { std::mem::zeroed() };
        cfg.feat_config.sample_rate = SAMPLE_RATE as i32;
        cfg.feat_config.feature_dim = 80;
        cfg.model_config.sense_voice.model = model.as_ptr();
        cfg.model_config.sense_voice.language = lang.as_ptr();
        cfg.model_config.sense_voice.use_itn = 1;
        cfg.model_config.tokens = tokens.as_ptr();
        cfg.model_config.num_threads = 2;
        cfg.model_config.provider = provider.as_ptr();
        cfg.decoding_method = decoding.as_ptr();

        let rec = unsafe { (api.create)(&cfg) };
        if rec.is_null() {
            return Err("创建识别器失败（模型文件损坏或运行时版本不符）".to_string());
        }
        let stream = unsafe { (api.create_stream)(rec) };
        if stream.is_null() {
            unsafe { (api.destroy)(rec) };
            return Err("创建识别流失败".to_string());
        }
        unsafe { (api.accept)(stream, SAMPLE_RATE as i32, samples.as_ptr(), samples.len() as i32) };
        unsafe { (api.decode)(rec, stream) };
        let r = unsafe { (api.result)(stream) };
        let text = if r.is_null() {
            String::new()
        } else {
            let p = unsafe { (*r).text };
            if p.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
            }
        };
        if !r.is_null() {
            unsafe { (api.destroy_result)(r) };
        }
        unsafe { (api.destroy_stream)(stream) };
        unsafe { (api.destroy)(rec) };
        Ok(text.trim().to_string())
    })
}

// ─────────────────────────────────────────────────────────────
// 录音 + 状态机
// ─────────────────────────────────────────────────────────────

const SAMPLE_RATE: u32 = 16_000;
/// 单次最长录音秒数，超过自动停（防止忘关）
const MAX_SECS: u64 = 60;
/// 缓冲区：8 块 × 0.5 秒
const BUF_SAMPLES: usize = 8_000;
const NBUF: usize = 8;

/// 状态：0 空闲 / 1 打开麦克风（waveInOpen 第一次要 1~2 秒）/ 2 录音中 / 3 识别中
pub const PHASE_IDLE: u8 = 0;
pub const PHASE_OPENING: u8 = 1;
pub const PHASE_RECORDING: u8 = 2;
pub const PHASE_RECOGNIZING: u8 = 3;

static PHASE: AtomicU8 = AtomicU8::new(PHASE_IDLE);
static STOP_REC: AtomicBool = AtomicBool::new(false);
static NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST: Mutex<Option<std::result::Result<String, String>>> = Mutex::new(None);

/// 波形电平：每 ~30ms 一段的绝对值峰值（0..1），供 HUD 画柱状图。
const LEVEL_SEG: usize = SAMPLE_RATE as usize / 33;
/// 保留最近多少段（≈ 2.9 秒历史）
const LEVEL_N: usize = 96;
static LEVELS: Mutex<Vec<f32>> = Mutex::new(Vec::new());

/// 给 HUD 用：最近 `LEVEL_N` 段电平，末尾是最新的。
pub fn levels() -> Vec<f32> {
    LEVELS.lock().map(|g| g.clone()).unwrap_or_default()
}

/// 当前阶段（`voicehud` 用）。
pub fn phase() -> u8 {
    PHASE.load(Ordering::Acquire)
}

/// 正在录音（含「打开麦克风」那一两秒）——状态浮窗按钮按它切「录音」。
pub fn is_recording() -> bool {
    matches!(PHASE.load(Ordering::Acquire), PHASE_OPENING | PHASE_RECORDING)
}

/// 热键 / 浮窗按钮 / HUD 点击都走这里：空闲→开始录，录音中→停，识别中→忽略。
pub fn toggle(hwnd: isize) {
    match PHASE.load(Ordering::Acquire) {
        PHASE_IDLE => {
            if !crate::config::get().voice {
                return; // 设置里没开，热键不干活
            }
            if !model_ready() {
                crate::dlog!("voice: 模型未下载，忽略热键");
                return;
            }
            STOP_REC.store(false, Ordering::Release);
            NOTIFY_HWND.store(hwnd, Ordering::Release);
            PHASE.store(PHASE_OPENING, Ordering::Release);
            crate::voicehud::show(); // 立刻弹波形窗（先显示「打开麦克风…」）
            thread::spawn(record_and_recognize);
        }
        PHASE_OPENING | PHASE_RECORDING => {
            STOP_REC.store(true, Ordering::Release);
        }
        _ => {}
    }
}

static WARMED: AtomicBool = AtomicBool::new(false);

/// 麦克风「预热」。
///
/// 本机实测：`waveInOpen` **第一次**要 1.8~2.3 秒（音频设备从省电状态唤醒），
/// 第二次只要 ~0.09 秒。热键按下去才开始开会话，前半秒说的话就直接丢了
/// （识别结果只剩「。」）。语音启用后在后台先开一次再关掉，之后每次热键都是秒开。
pub fn warmup() {
    if WARMED.swap(true, Ordering::AcqRel) {
        return;
    }
    thread::spawn(|| {
        let t = std::time::Instant::now();
        unsafe {
            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut hwi = HWAVEIN::default();
            if waveInOpen(Some(&mut hwi), WAVE_MAPPER, &wfx, None, None, CALLBACK_NULL) == 0 {
                let _ = waveInClose(hwi);
            }
        }
        crate::dlog!("voice: 麦克风预热完成（{}ms）", t.elapsed().as_millis());
    });
}

static HOTKEY_REG: AtomicBool = AtomicBool::new(false);

/// 热键注册跟随「浮窗可见 && 设置里开了语音」。
///
/// 为什么不在 Activate 时注册：每个宿主进程都有一份 TIP，`RegisterHotKey` 是
/// 全局独占的，第一个抢到的进程会永久占着——切到别的程序后热键还在往旧进程发。
/// 浮窗本来就是「只有前台进程显示」的，跟着它注册/注销（`WM_TIMER` 每 300ms
/// 调一次这里）正好。
pub fn sync_hotkey(hwnd: HWND) {
    if hwnd.is_invalid() {
        return;
    }
    // 别的进程里改了设置（勾掉语音），这里下一次 300ms 定时器就能跟上
    crate::config::refresh_if_changed();
    let want = crate::statusbar::is_visible() && crate::config::get().voice;
    if want {
        warmup(); // 只跑一次；把「第一次 waveInOpen 2 秒」的冷启动挪到用户看不见的地方
    }
    let reg = HOTKEY_REG.load(Ordering::Acquire);
    if want && !reg {
        let ok = unsafe {
            RegisterHotKey(
                Some(hwnd),
                HOTKEY_ID,
                MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                'V' as u32,
            )
        }
        .is_ok();
        if ok {
            HOTKEY_REG.store(true, Ordering::Release);
        } else {
            crate::dlog!("voice: 注册热键 {HOTKEY_TEXT} 失败（可能被别的程序占用）");
        }
    } else if !want && reg {
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
        }
        HOTKEY_REG.store(false, Ordering::Release);
    }
}

fn record_and_recognize() {
    if let Ok(mut g) = LEVELS.lock() {
        g.clear();
    }
    let res = match record_until_stop() {
        Ok(samples) if samples.len() >= SAMPLE_RATE as usize / 5 => {
            PHASE.store(PHASE_RECOGNIZING, Ordering::Release);
            let peak = samples.iter().fold(0f32, |a, &s| a.max(s.abs()));
            let rms = (samples.iter().map(|x| x * x).sum::<f32>() / samples.len() as f32).sqrt();
            crate::dlog!(
                "voice: 录音 {:.2}s（峰值 {peak:.3}，rms {rms:.4}）",
                samples.len() as f32 / SAMPLE_RATE as f32
            );
            let r = recognize(&samples);
            match &r {
                Ok(t) => crate::dlog!("voice: 识别 → {t:?}"),
                Err(e) => crate::dlog!("voice: 识别失败：{e}"),
            }
            r
        }
        Ok(_) => Err("录音太短".to_string()),
        Err(e) => Err(e),
    };
    if let Ok(mut g) = LAST.lock() {
        *g = Some(res);
    }
    PHASE.store(PHASE_IDLE, Ordering::Release);
    let h = NOTIFY_HWND.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(h as *mut c_void)),
                WM_VOICE_RESULT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// UI 线程取走识别结果（`statusbar.rs` 的 `WM_VOICE_RESULT` 分支调用）。
pub fn take_result() -> Option<std::result::Result<String, String>> {
    LAST.lock().ok().and_then(|mut g| g.take())
}

fn record_until_stop() -> std::result::Result<Vec<f32>, String> {
    let t_fn = std::time::Instant::now();
    unsafe {
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut hwi = HWAVEIN::default();
        let r = waveInOpen(Some(&mut hwi), WAVE_MAPPER, &wfx, None, None, CALLBACK_NULL);
        if r != 0 {
            return Err(format!("打开麦克风失败（MMRESULT {r}）"));
        }
        let mut data: Vec<Vec<i16>> = (0..NBUF).map(|_| vec![0i16; BUF_SAMPLES]).collect();
        let mut hdrs: Vec<WAVEHDR> = data
            .iter_mut()
            .map(|buf| WAVEHDR {
                lpData: PSTR(buf.as_mut_ptr() as *mut u8),
                dwBufferLength: (BUF_SAMPLES * 2) as u32,
                ..Default::default()
            })
            .collect();
        let hdr_size = std::mem::size_of::<WAVEHDR>() as u32;
        for h in hdrs.iter_mut() {
            if waveInPrepareHeader(hwi, h, hdr_size) != 0 {
                waveInClose(hwi);
                return Err("准备录音缓冲失败".to_string());
            }
            waveInAddBuffer(hwi, h, hdr_size);
        }
        waveInStart(hwi);
        crate::dlog!("voice: 麦克风就绪（{}ms）", t_fn.elapsed().as_millis());
        PHASE.store(PHASE_RECORDING, Ordering::Release);

        let mut out: Vec<f32> = Vec::new();
        let started = std::time::Instant::now();
        loop {
            for i in 0..NBUF {
                if hdrs[i].dwFlags & WHDR_DONE != 0 {
                    let n = ((hdrs[i].dwBytesRecorded as usize) / 2).min(BUF_SAMPLES);
                    let chunk = &data[i][..n];
                    out.extend(chunk.iter().map(|&s| s as f32 / 32768.0));
                    // 波形电平：每 ~30ms 一段取峰值，追加给 HUD。
                    if let Ok(mut g) = LEVELS.lock() {
                        for seg in chunk.chunks(LEVEL_SEG) {
                            let peak = seg
                                .iter()
                                .fold(0f32, |a, &s| a.max((s as f32 / 32768.0).abs()));
                            g.push(peak);
                        }
                        if g.len() > LEVEL_N {
                            let drop = g.len() - LEVEL_N;
                            g.drain(..drop);
                        }
                    }
                    // 只清 WHDR_DONE，**必须保留 WHDR_PREPARED**：把 dwFlags 整个清零
                    // 会让 waveInAddBuffer 返回 34（MMSYSERR_INVALPARAM，"缓冲区没 prepare"），
                    // 于是 8 块缓冲只录到第一块（0.5 秒）就再也不回来了——识别只有「。」。
                    hdrs[i].dwFlags &= !WHDR_DONE;
                    hdrs[i].dwBytesRecorded = 0;
                    let rc = waveInAddBuffer(hwi, &mut hdrs[i], hdr_size);
                    if rc != 0 {
                        crate::dlog!("voice: waveInAddBuffer 失败（{rc}）");
                    }
                }
            }
            if STOP_REC.load(Ordering::Acquire) || started.elapsed().as_secs() >= MAX_SECS {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        waveInStop(hwi);
        waveInReset(hwi);
        for h in hdrs.iter_mut() {
            waveInUnprepareHeader(hwi, h, hdr_size);
        }
        waveInClose(hwi);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h = Sha256::new();
        h.update(b"");
        assert_eq!(
            h.hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // 跨块边界：55/56/64 字节是 padding 的经典边界
        let long = vec![b'a'; 1000];
        let mut h = Sha256::new();
        for c in long.chunks(7) {
            h.update(c);
        }
        assert_eq!(
            h.hex(),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    /// 动态加载的 urlmon 下载器能真的把 ModelScope 的 tokens.txt 拉下来。
    /// ignore：要联网。`cargo test -p feihe --lib urlmon -- --ignored`
    #[test]
    #[ignore]
    fn e2e_urlmon_download_tokens() {
        let dir = std::env::temp_dir().join("feihe-voice-dl-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("tokens.txt");
        let _ = std::fs::remove_file(&out);
        unsafe {
            let r = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let res = urlmon_download(&format!("{BASE_URL}/{TOKENS_FILE}"), &out);
            CoUninitialize();
            let _ = r;
            res.expect("urlmon 下载失败");
        }
        assert_eq!(std::fs::metadata(&out).unwrap().len(), TOKENS_BYTES);
        assert_eq!(sha256_file(&out).unwrap(), TOKENS_SHA256);
    }

    /// 端到端：拿一段 TTS 合成的中文 wav 喂给真实模型，断言能出字。
    /// 默认 ignore（要 239 MB 模型 + sherpa DLL，只有本机调试时手动跑）：
    ///   FEIHE_TEST_WAV=C:\...	est.wav cargo test -p feihe --lib e2e -- --ignored
    /// 测试进程里 `config::dir()` 走 APPDATA\Feihe，模型要放到那儿。
    #[test]
    #[ignore]
    fn e2e_recognize_wav() {
        let wav = std::env::var("FEIHE_TEST_WAV").expect("FEIHE_TEST_WAV");
        let data = std::fs::read(&wav).unwrap();
        let mut pos = 12usize;
        let mut samples: Vec<f32> = Vec::new();
        while pos + 8 <= data.len() {
            let sz = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
            if &data[pos..pos + 4] == b"data" {
                let end = (pos + 8 + sz).min(data.len());
                samples = data[pos + 8..end]
                    .chunks_exact(2)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
                    .collect();
                break;
            }
            pos += 8 + sz + (sz & 1);
        }
        assert!(!samples.is_empty(), "wav 里没找到 data 块");
        // 顺手验一遍真实文件上的 sha256（239 MB 流式读，顺便核对内容确实是钉住的那份）
        let dir = model_dir();
        assert_eq!(sha256_file(&dir.join(MODEL_FILE)).unwrap(), MODEL_SHA256);
        assert_eq!(sha256_file(&dir.join(TOKENS_FILE)).unwrap(), TOKENS_SHA256);
        let text = recognize(&samples).expect("recognize");
        eprintln!("recognized: {text}");
        assert!(
            text.contains("你好") || text.contains("天气"),
            "识别结果不对：{text}"
        );
    }

    /// 模型的字节数/sha256 必须和 Android 的 q8 档一致——两边下的是同一个文件。
    #[test]
    fn model_pin_matches_android_q8() {
        assert_eq!(MODEL_BYTES, 239_234_164);
        assert_eq!(TOKENS_BYTES, 315_894);
        assert!(MODEL_SHA256.starts_with("67e6526e"));
        assert!(TOKENS_SHA256.starts_with("f449eb28"));
    }

    /// C 结构体布局：和 v1.12.21 头文件对不上，识别器会读到乱指针直接崩。
    /// 这里用「我们填的字段偏移」钉死关键的一点：sense_voice 在 model_config 里
    /// 的偏移必须等于「前面 4 个子结构 + 7 个指针/整型字段」之后的位置。
    #[test]
    fn ffi_layout_sanity() {
        // 64 位：5 个子结构大小之和（transducer 24 + paraformer 8 + nemo 8 +
        // whisper 40 + tdnn 8 = 88）+ tokens(8) + num_threads(4) + debug(4) +
        // provider/model_type/modeling_unit/bpe_vocab/telespeech_ctc(5×8=40) = 144
        let off = std::mem::offset_of!(OfflineModelConfig, sense_voice);
        if cfg!(target_pointer_width = "64") {
            // 2026-12-23 用 v1.12.21 的 c-api.h 编 C 程序实测：size=360、
            // sense_voice 偏移=144、recognizer size=464、decoding_method 偏移=384。
            assert_eq!(off, 144, "OfflineModelConfig::sense_voice 偏移变了");
            assert_eq!(std::mem::size_of::<OfflineModelConfig>(), 360);
            assert_eq!(std::mem::size_of::<OfflineRecognizerConfig>(), 464);
            assert_eq!(
                std::mem::offset_of!(OfflineRecognizerConfig, decoding_method),
                384
            );
            assert_eq!(std::mem::size_of::<OfflineRecognizerResult>(), 88);
        }
    }

    /// 探测真实麦克风电平（手动跑：`cargo test -p feihe --lib probe_record_level -- --ignored --nocapture`）。
    ///
    /// 用来确认「录音到底拿到没有」：3 秒里 samples 应该 ≈ 48000，peak/rms 随环境音量变。
    /// 2026-12-24 靠它抓到两个 bug：① `dwFlags = 0` 把 WHDR_PREPARED 也清了，
    /// waveInAddBuffer 返回 34，只录到第一块 0.5s；② 第一次 waveInOpen 要 ~2 秒。
    #[test]
    #[ignore]
    fn probe_record_level() {
        let _g = crate::config::test_guard(); // dlog 要数据目录
        // 先预热（真机上语音启用后 sync_hotkey 会做同一件事），否则第一下 waveInOpen 要 2 秒
        warmup();
        std::thread::sleep(std::time::Duration::from_millis(2600));
        STOP_REC.store(false, Ordering::Release);
        let stopper = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            STOP_REC.store(true, Ordering::Release);
        });
        let s = record_until_stop().unwrap();
        let _ = stopper.join();
        let peak = s.iter().fold(0f32, |a, &b| a.max(b.abs()));
        let rms = (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt();
        eprintln!(
            "samples={} secs={:.2} peak={peak:.4} rms={rms:.4}",
            s.len(),
            s.len() as f32 / 16000.0
        );
        assert!(
            s.len() >= 16000 * 2,
            "3 秒只录到 {:.2}s——缓冲没有回队，或者 waveInOpen 吃了冷启动",
            s.len() as f32 / 16000.0
        );
    }
}
