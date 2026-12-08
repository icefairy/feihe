//! 运行时诊断日志：写到数据目录的 `feihe.log`。
//!
//! ## 为什么需要它
//!
//! 输入法跑在**别人的进程**里（记事本、浏览器、游戏），出问题时没有任何可见的
//! 错误。用户能提供的只有三句话：「没有候选窗」「字母直接进文档」「浮窗也不见了」。
//! 而这三句话背后至少有四种完全不同的成因：
//!
//! - `config::no_popup()` 判成「该收起」（全屏 / 演示 / 用户设成不弹）
//! - 宿主声明 UILess，候选交给它画，它没画（见 `uielement`）
//! - 密码框判断误命中，连组合都不开始
//! - 按键通道压根没挂上（`AdviseKeyEventSink` 失败 / compartment 被写成 0）
//!
//! 这四种从外面看一模一样。不记日志就只能猜，一猜就是几轮来回。
//!
//! ## 一行长什么样
//!
//! ```text
//! [2026-12-08 12:21:17.483 pid21760 +512ms] commit_with: code="nihao" -> "你好"
//! ```
//!
//! - 第一段是**本地墙上时间**（带毫秒）。这是唯一能跨进程、跨运行对齐的坐标：
//!   以前只有 `+512ms`，那是「本进程第一次写日志以来的毫秒数」，每个宿主进程各
//!   从 0 开始（记事本里 +5ms、explorer 里 +325763470ms），既没有日期，也没法把
//!   两个进程的事件排到同一条时间轴上——「这个 PANIC 是今天还是上个月留下的」
//!   这种问题以前根本答不了。本地时间走 [`crate::clock`]：Windows 壳注册
//!   `GetLocalTime`，Android 由 Kotlin 设 UTC 偏移；都没注册时退化成 UTC，
//!   绝不为了一条日志 panic。
//! - `+512ms` 保留：它是进程内的单调计时，用来量 `Activate → ActivateEx` 这种
//!   毫秒级延迟（墙上时间会被系统对时跳变污染，单调时钟不会）。要跨进程比较
//!   先后，看前面的墙上时间。
//! - 每个进程**第一次**写日志时会先落一行头：
//!   `=== feihe 0.3.97 log start pid=21760 exe=notepad.exe at … UTC… ===`。
//!   这个文件是所有宿主进程**共用**的，没有这一行就切不开「哪几行属于同一次
//!   运行」，也看不出某条 PANIC 是哪个版本留下的。
//!
//! ## 开销 / 上限
//!
//! - 只记**生命周期**和**状态变化**（每种拒绝原因只记第一次），不在每个按键上写盘；
//! - 文件到 256 KB 就**轮转**：当前文件挪成 `feihe.log.1`，历史只留一代，磁盘
//!   占用上限 512 KB。以前这里只有一个**进程内**的字节计数器，可这个文件是所有
//!   宿主进程共享的：每进程各记各的 256 KB，现场那份 `feihe.log` 长到 2 MB、
//!   890 个 pid，上限形同虚设。现在改成定期看真实文件大小；
//! - 任何一步失败都静默放弃——诊断绝不许影响输入本身。
//!
//! ## 为什么这一坨在 core 里
//!
//! 因为 `freq` / `next` / `dict` 这些要搬进 core 的模块都要写日志。日志写哪个文件
//! 是**数据目录**的事（`paths`），跟平台无关；只有「前台窗口类名」是 Windows 专属，
//! 那一条留在壳里（`src/diag.rs`）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// 单个日志文件的上限（轮转后总占用 ≤ 2 倍）。
const LIMIT: u64 = 256 * 1024;

/// 每写这么多行才真去 `metadata()` 一次。
///
/// 每次写盘前都 stat 一次太浪费；而这个文件是**多进程共享**的，本进程自己数
/// 字节数没有意义（别的进程也在写），只能定期问文件系统。
const SIZE_CHECK_EVERY: usize = 32;

/// 本进程写完的行数（只用来触发上面那次 size check）。
static LINES: AtomicUsize = AtomicUsize::new(0);

/// 本进程是否已经写过文件头。轮转之后要清掉，让新文件重新带头。
static HEADER_WRITTEN: AtomicBool = AtomicBool::new(false);

pub fn log(args: std::fmt::Arguments<'_>) {
    let path = crate::config::dir().join("feihe.log");

    // 第一次写：先落一行头，不做 size check（新文件必然有空间）
    let header = !HEADER_WRITTEN.swap(true, Ordering::AcqRel);
    if !header
        && LINES.fetch_add(1, Ordering::Relaxed) % SIZE_CHECK_EVERY == 0
        && !ensure_room(&path)
    {
        return;
    }

    let mut text = String::with_capacity(192);
    if header {
        text.push_str(&header_line());
    }
    let t0 = *T0.get_or_init(Instant::now);
    text.push('[');
    text.push_str(&stamp());
    text.push_str(" pid");
    text.push_str(&std::process::id().to_string());
    text.push_str(" +");
    text.push_str(&t0.elapsed().as_millis().to_string());
    text.push_str("ms] ");
    text.push_str(&args.to_string());
    text.push('\n');

    append(&path, &text);
}

/// 只在「原因码变了」时记一行。
///
/// `OnTestKeyDown` 每按一个键都会走到拒绝判定，逐条写会把日志刷爆，也会拖慢打字。
/// 每个调用点自己持有一个 `AtomicU8` 槽位，原因不变就一个字都不写。
pub fn log_change(slot: &AtomicU8, code: u8, args: std::fmt::Arguments<'_>) {
    if slot.swap(code, Ordering::Relaxed) != code {
        log(args);
    }
}

fn append(path: &Path, text: &str) {
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = f.write_all(text.as_bytes());
}

/// 文件超上限就轮转一代。返回 false 表示这个进程别再写了（连截断都失败）。
fn ensure_room(path: &Path) -> bool {
    let Ok(md) = std::fs::metadata(path) else {
        // 文件还不存在（被用户删了）：照写
        return true;
    };
    if md.len() < LIMIT {
        return true;
    }
    let prev = rotated_path(path);
    let _ = std::fs::remove_file(&prev);
    if std::fs::rename(path, &prev).is_err() {
        // 别的进程正开着这个文件（Windows 上 rename 会失败）/ 权限不足：
        // 退化成截断，至少文件不再变长
        if std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .is_err()
        {
            return false;
        }
    }
    HEADER_WRITTEN.store(false, Ordering::Release);
    true
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".1");
    PathBuf::from(s)
}

/// 本地墙上时间 `2026-12-08 12:21:17.483`。
///
/// 日期部分走 [`crate::clock`]（壳注册的本地时间源，跨平台），毫秒从
/// `SystemTime` 取——`clock::LocalTime` 故意不带毫秒（自定义短语用不上）。
/// 两者之间可能跨过整秒边界，日志里表现为 `.999` 后面接 `00`，可以接受。
fn stamp() -> String {
    let t = crate::clock::now();
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.year, t.month, t.day, t.hour, t.minute, t.second, ms
    )
}

fn header_line() -> String {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "-".into());
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() % 86_400)
        .unwrap_or(0);
    format!(
        "=== feihe {} log start pid={} exe={} at {} UTC{:02}:{:02}:{:02} ===\n",
        crate::VERSION,
        std::process::id(),
        exe,
        stamp(),
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// 写日志的简写。
#[macro_export]
macro_rules! dlog {
    ($($arg:tt)*) => {
        $crate::log::log(format_args!($($arg)*))
    };
}

/// 只在原因码变化时写日志的简写。
#[macro_export]
macro_rules! dlog_change {
    ($slot:expr, $code:expr, $($arg:tt)*) => {
        $crate::log::log_change(&$slot, $code, format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 轮转目标就是同名加 `.1`：`feihe.log` → `feihe.log.1`。
    /// （`Path::with_extension` 会把 `.log` 整个换掉，不能拿来拼这个。）
    #[test]
    fn rotated_path_appends_suffix() {
        assert_eq!(
            rotated_path(Path::new("C:/soft/Feihe/feihe.log")),
            PathBuf::from("C:/soft/Feihe/feihe.log.1")
        );
    }

    /// 时间戳的形状要稳定到「能排序、能 grep」。
    #[test]
    fn stamp_shape() {
        let s = stamp();
        // 2026-12-08 12:21:17.483
        assert_eq!(s.len(), 23, "yyyy-MM-dd HH:mm:ss.SSS");
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], " ");
        assert_eq!(&s[13..14], ":");
        assert_eq!(&s[19..20], ".");
        assert!(s[..4].parse::<u32>().unwrap() >= 2020);
    }
}
