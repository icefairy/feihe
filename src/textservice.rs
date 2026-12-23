//! 飞鹤输入法 · TSF 文本服务核心
//!
//! 链路：按键 sink → 双拼码累积 → 词库前缀查候选 → 组合串（composition）显示码
//! → 空格/数字选词 → 提交候选，结束 composition。
//!
//! 关键点：
//! - 所有文档写操作都在 edit session 内完成（TSF 硬性要求）。
//! - 组合串走 `ITfContextComposition::StartComposition`，而不是裸 `SetText`。
//!   这样 TSF 才知道这是"待编辑文本"，宿主应用和系统都能正确处理（撤销、光标、
//!   输入法状态），也是后面加下划线样式的前提。
//! - 按键默认放行：只有组合态或字母键才接管，Ctrl/Alt/Win 组合一律放行。

use crate::assist::AssistMode;
use crate::candidate;
use crate::config;
use crate::dict;
use crate::dllcount;
use crate::insert;
use crate::quick;
use crate::settings;
use crate::shuangpin::Scheme;
// `shuangpin::split_pinyin` 只剩测试用（生产路径走 `feihe_core::segment`）
#[cfg(test)]
use crate::shuangpin;
use crate::softkbd;
use crate::statusbar;
use crate::uielement;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, VkKeyScanExW, VK_0, VK_1, VK_4, VK_6, VK_9, VK_CONTROL,
    VK_LWIN, VK_MENU, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7,
    VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::TextServices::*;
use windows_core::{implement, IUnknownImpl};

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

/// 「按键被拒」的原因码，只在变化时写一行日志（见 `diag::log_change`）。
///
/// 用户报「字母直接进文档」时，最需要知道的就是**在哪一步被拒的**：modifiers、
/// 密码框、还是根本没进 TIP。这几条从外面看完全一样。
static KEY_REFUSE: AtomicU8 = AtomicU8::new(255);

/// 每个进程只记前 KEY_TRACE_N 次按键的逐键轨迹，之后彻底静默。
///
/// 为什么按「进程里的前几个键」而不是给个开关：报障永远发生在**新开的窗口**里
/// （Xshell 每开一个窗口就是一个新进程），要看的也正是这个进程的头几个键——
/// 「第一个键丢了」这种症状，除了逐键轨迹没有别的证据可留。前 12 个键的写盘
/// 开销可以忽略，却省掉「让用户去改配置打开调试」这一步。
static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);
static DOWN_SEQ: AtomicUsize = AtomicUsize::new(0);
const KEY_TRACE_N: usize = 12;

/// 记一条「某个键走到了哪一步」。Test 有、Down 没有 = 键在 OnKeyDown 之前就没了
/// （宿主/系统吞的）；两条都有但文档里没字 = 我们自己吞的，看后面的状态和拒绝码。
/// 这两种情况以前在日志里长得一模一样（都是什么都没有）。
pub fn tracing() -> bool {
    TEST_SEQ.load(Ordering::Relaxed) < KEY_TRACE_N || DOWN_SEQ.load(Ordering::Relaxed) < KEY_TRACE_N
}

fn trace_key(seq: &AtomicUsize, tag: &str, vk: u8, chinese: bool, composing: bool, suggesting: bool) {
    let n = seq.load(Ordering::Relaxed);
    if n >= KEY_TRACE_N {
        return;
    }
    seq.store(n + 1, Ordering::Relaxed);
    crate::dlog!(
        "Key{tag} #{n} vk=0x{vk:02x} chinese={chinese} composing={composing} suggesting={suggesting} fg={}",
        crate::diag::fg_class()
    );
}

/// 候选不设上限：有多少取多少（`usize::MAX` 就是「不截断」）。
///
/// 这里曾经按码长衰减（1 键 18、2 键 45、3 键 90），理由是「后面都是生僻字，
/// 翻不完反而让人怀疑」。那是拿**大多数情况**替用户做了决定，而输入法唯一的硬
/// 指标是「想打的字能打出来」：`ji` 的单字有 128 个、`yi` 136 个、`yu` 117 个，
/// 45 条上限把第 46 名之后全藏了——用户不知道它们存在，只会以为词库缺字。
/// （`玑` 在 `ji` 里排第 57，「璇玑」的第二个字当初就是这么打不出来的。）
///
/// 代价是每次按键要把该码下的条目全排一遍，见 `dict::top_by_rank` 的全排序快路径：
/// 最大的一档是单键（`n` 命中几千条），仍是毫秒级；候选列表只影响这一次查询，
/// 不会常驻内存。
const CANDIDATE_LIMIT: usize = usize::MAX;

/// 拼写纠错最多给几条。
///
/// 8 条 = 8 种「可能的按错方式」。纠错本来就是猜的，给多了用户反而无从选起；
/// 给少了（比如 3 条）又容易把所有可能性都漏掉。
const CORRECT_LIMIT: usize = 8;

enum EditOp {
    /// 建立 composition 并写入首个双拼码。
    /// 文本由 `begin_composition` 现场从 `composition_text()` 取，字段只是占位。
    Start,
    /// 更新 composition 文本（继续敲键 / 退格）
    Update(String),
    /// 用最终文本替换组合串，结束 composition
    Commit(String),
    /// 不建 composition，直接在光标处插入文本（全角标点、软键盘符号）
    Insert(String),
    /// 清空组合串，结束 composition
    Cancel,
}

/// 分词模式里的一段
#[derive(Clone, Debug)]
struct Segment {
    /// 这一段的编码（如 `vhsj`）
    code: String,
    /// 这一段当前选中的词（未确认时是第一个候选）
    word: String,
    /// 用户是否用空格/数字**手动确认过**这一段。
    ///
    /// 回车是「我就要这些字母」，但用户已经逐段选出来的字不能跟着丢掉，
    /// 所以上屏字母时 `picked` 的段保留汉字，其余段输出原始编码。
    picked: bool,
}

/// 中文态一个标点键该上屏什么。
///
/// 大部分键是一个固定字符；只有双引号是**一个键出两个字符**（`“` / `”`），
/// 靠交替解决。做成枚举而不是「查表得 char + 到处 if 判是不是引号」，
/// 是为了让「这个键需要状态」这件事在类型上就看得见——调用点必须走
/// `resolve_punct`，绕不过交替逻辑。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Punct {
    /// 固定文本（破折号/省略号是两个码位，所以不是 `char`）
    One(&'static str),
    /// 成对交替：`(左, 右)`
    Pair(&'static str, &'static str),
}

#[implement(
    ITfTextInputProcessorEx,
    ITfKeyEventSink,
    ITfEditSession,
    ITfCompositionSink,
    ITfDisplayAttributeProvider
)]
pub struct FeiheTextService {
    tid: Cell<u32>,
    thread_mgr: RefCell<Option<ITfThreadMgr>>,
    context: RefCell<Option<ITfContext>>,
    composition: RefCell<Option<ITfComposition>>,
    /// 已输入的双拼码
    code: RefCell<String>,
    /// 已输入的辅助码（Tab 之后输入的键）
    assist: RefCell<String>,
    /// 是否处于辅助码输入态
    assist_active: Cell<bool>,
    /// 本次输入里用户已经拒绝过一次「3 键直出」，别再拆了。
    ///
    /// 没有这个位，开了开关就**永远打不出「代价」**：`dd`+`j` 被自动拆成辅助码，
    /// 退格回到 `dd` 后再打 `j` 又被拆一次，死循环。拒绝一次就放过，直到这次
    /// 组合结束（上屏 / Esc）——用户真想用辅助码还有 `Tab`。
    assist_direct_denied: Cell<bool>,
    /// 当前辅助码是「3 键直出」**自动**拆出来的（不是用户按的 Tab）。
    ///
    /// 自动拆是猜测，猜错必须能自己退回来：`xrji` 打「璇玑」，第 3 键 `xrj`
    /// 会被拆成 `xr`+`j`（`xr`+`j` 恰好筛得出「铉/券」），第 4 键 `i` 再进辅助码
    /// 变成 `xr`+`ji` —— 一条候选都没有，候选窗直接消失。用户看到的是
    /// 「输入 xrji 什么都没有，连单字模式都没有」。
    ///
    /// 用户手动 Tab 拆的辅助码**不置这一位**：那是明确意图，加多少个字母都该继续筛。
    assist_auto: Cell<bool>,
    /// 当前候选，已按词频降序
    candidates: RefCell<Vec<Cow<'static, str>>>,
    /// 当前页内选中索引
    selected: Cell<usize>,
    /// 当前页号（多行摊开时是**活动页**：数字键选的就是这一页）
    page: Cell<usize>,
    /// 候选窗摊开成多行了没有。`+` / `=` 第一次按下时展开，回到第一页再按 `-` 收起。
    ///
    /// 摊开几行来自 `config::candidate_rows()`（默认 5）。这个位**只影响显示**：
    /// 翻页的步子仍然是一行，数字键仍然只认活动页——所以展开与不展开，打出来的
    /// 字完全一样，只是「能一眼看到多少」不同。
    expanded: Cell<bool>,
    /// 「光标位置变了，候选窗该重新摆一次」的待处理标记。
    ///
    /// 光标是在编辑会话里取的，但**弹窗必须等会话结束之后**：在
    /// `DoEditSession` 里 `CreateWindowEx` / `SetWindowPos` 会同步派发窗口消息，
    /// 第一次建候选窗时前台会切到它自己身上，宿主随即判定丢焦点、结束组合串——
    /// 实测（Notepad，新进程第一个键）组合串在 `begin_composition` 还没返回时就被
    /// 结束，编码被清空，用户看到的就是「第一个键丢了，候选框也不出来」。
    want_show: Cell<bool>,
    /// 上次探测过「是不是密码框」的 context（`as_raw` 指针），用来缓存结论。
    ///
    /// 探测要开一个同步编辑会话（`ITfReadOnlyProperty::GetValue` 要 edit cookie），
    /// 每次按键都做一次太贵；同一个输入位置只探一次，换焦点（context 变）才重探。
    /// `Activate` 时清 0，切输入法必定重探——指针被复用（旧 context 销毁、新 context
    /// 落到同一地址）是最坏情况，那时至少还有一次激活能纠正。
    pw_ctx: Cell<isize>,
    /// 上面那个 context 是不是密码框。true 时一个键都不接管。
    pw: Cell<bool>,
    /// 上一次算出的光标位置（屏幕坐标），翻页/移动选择时复用
    caret_x: Cell<i32>,
    caret_y: Cell<i32>,
    pending_op: RefCell<Option<EditOp>>,
    /// Shift 按住期间有没有按过别的键。用来区分「单击 Shift」和「Shift+字母」：
    /// 单击切中英，组合键照旧交给应用（大写字母、Shift 选择都靠它）。
    shift_used: Cell<bool>,
    /// 下一个双引号该出左半还是右半（true = `“`）。
    ///
    /// 中文里引号必须成对，但键盘只有一个键。搜狗的做法是**交替**：第一次 `“`、
    /// 第二次 `”`、第三次又回到 `“`。这里就存这一位。
    ///
    /// 为什么不按上下文猜（看光标前是不是汉字、前一个是不是中文标点）：那要开
    /// 只读编辑会话读前文，每次按引号键都付一次代价；而且猜错了更糟——用户会
    /// 拿到两个左引号。交替是**纯本地、零代价、永远成对**的做法，业界默认。
    ///
    /// 状态跟着 TextService 实例走（每个线程一份），跨应用、跨组合串都连续；
    /// 不随输入结束重置——引号本来就跨句使用（`他说：“……”` 再 `“……”`）。
    quote_open: Cell<bool>,
    /// 上一次上屏的**汉字词**（联想用的「上一个词」）。
    ///
    /// 只在「上屏文本以汉字开头」时更新：标点、字母串、数字都不动它。这样
    /// 「他说：」里的冒号不会把配对链打断，下一个词仍然和「他说」配对。
    /// 用户切到别的应用打了字，我们不知道——链会在下一次回到本应用时接上，
    /// 这是「本地词对表」的固有局限，比读前文划算。
    last_word: RefCell<Option<String>>,
    /// 候选窗里现在显示的是**联想词**，不是某个编码的候选。
    ///
    /// 有它才能把同一个 `candidates` 列表当成两种东西用：联想态下 `code` 是空的、
    /// `is_composing()` 为假，数字键和鼠标点击要走另一条路（`pick_suggestion`）。
    suggesting: Cell<bool>,
    /// 「前台窗口换人了，候选窗/联想窗该收」的待处理标记。
    ///
    /// **不在本结构里**：真值是 `caretwatch::take_dirty()`（一个 `AtomicBool`）。
    /// 这里曾经是一个 `Cell<bool>`，由看门狗线程直接 `set(true)`——但
    /// `FeiheTextService_Impl` 整个是 `!Sync` 的，从别的线程写它属于 UB，
    /// 0.3.20 的表现就是「点设置就崩」。现在看门狗线程只置那个原子量，
    /// 本结构这边在 `OnSetFocus` / 按键里用 `take_dirty()` 抢清。
    /// 分词模式的段列表。空 Vec 表示不在分词模式。
    segments: RefCell<Vec<Segment>>,
    /// 分词模式下光标落在第几段
    seg_idx: Cell<usize>,
    /// 宿主是不是 UI-less 线程（独占全屏游戏）。由 `ActivateEx` 的 `dwflags` 决定。
    ///
    /// 置位后候选走 `ITfUIElementMgr` 交给宿主画，我们自己一个窗口都不弹。
    /// 宿主不接（`BeginUIElement` 回 TRUE）就降级回自绘窗，这个位会清掉。
    ui_less: Cell<bool>,
    /// UILess 会话。激活时建一次，反激活时销毁。
    ///
    /// 存 `Rc` 是为了能用「克隆一份句柄再调用」的方式用：`update` 会同步回调进
    /// 宿主的 sink，宿主要是再问我们要候选（`GetString`），`RefCell` 上还会多一层
    /// 借用——万一重入就是 panic。拿句柄、放借用、再调，绕开这个坑。
    uielement: RefCell<Option<Rc<uielement::Session>>>,
    /// 存活令牌。候选窗的点击回调拿着它的 `Weak`——对象析构后 `upgrade()` 失败，
    /// 回调就不会去碰已经释放的地址。见 `install_click_handler`。
    alive: Arc<()>,
}

impl FeiheTextService {
    pub fn new() -> Self {
        dllcount::object_created();
        Self {
            tid: Cell::new(0),
            thread_mgr: RefCell::new(None),
            context: RefCell::new(None),
            composition: RefCell::new(None),
            code: RefCell::new(String::new()),
            assist: RefCell::new(String::new()),
            assist_active: Cell::new(false),
            assist_direct_denied: Cell::new(false),
            assist_auto: Cell::new(false),
            candidates: RefCell::new(Vec::new()),
            selected: Cell::new(0),
            page: Cell::new(0),
            expanded: Cell::new(false),
            want_show: Cell::new(false),
            pw_ctx: Cell::new(0),
            pw: Cell::new(false),
            caret_x: Cell::new(0),
            caret_y: Cell::new(0),
            pending_op: RefCell::new(None),
            shift_used: Cell::new(false),
            quote_open: Cell::new(true),
            last_word: RefCell::new(None),
            suggesting: Cell::new(false),
            segments: RefCell::new(Vec::new()),
            seg_idx: Cell::new(0),
            ui_less: Cell::new(false),
            uielement: RefCell::new(None),
            alive: Arc::new(()),
        }
    }

    fn is_composing(&self) -> bool {
        !self.code.borrow().is_empty()
    }

    /// 清掉输入状态（不动文档，也不动 composition 引用）
    fn clear_state(&self) {
        // 编码被谁清掉是「第一个键没了」的核心线索：清空那一刻手里还剩什么、
        // 在哪个宿主里。只在进程头几个键的轨迹窗口里记（见 `tracing`）。
        if tracing() {
            crate::dlog!(
                "clear_state: code={:?} segments={} suggesting={} fg={}",
                self.code.borrow(),
                self.segments.borrow().len(),
                self.suggesting.get(),
                crate::diag::fg_class()
            );
        }
        self.code.borrow_mut().clear();
        self.assist.borrow_mut().clear();
        self.assist_active.set(false);
        self.assist_direct_denied.set(false);
        self.assist_auto.set(false);
        self.segments.borrow_mut().clear();
        self.seg_idx.set(0);
        self.candidates.borrow_mut().clear();
        self.selected.set(0);
        self.page.set(0);
        self.expanded.set(false);
        self.pending_op.borrow_mut().take();
        self.suggesting.set(false);
        self.want_show.set(false);
        self.hide_candidates();
    }

    /// 收掉候选显示。自绘窗和 UILess 元素都要收——只收一边的话，提交后宿主的
    /// 候选框会一直挂在屏幕上（它不知道我们这边组合已经结束了）。
    fn hide_candidates(&self) {
        if tracing() {
            crate::dlog!(
                "hide_candidates: code={:?} fg={}",
                self.code.borrow(),
                crate::diag::fg_class()
            );
        }
        candidate::hide();
        // 先把句柄克隆出来再调用，别让 RefCell 的借用跨过 COM 回调
        let sess = self.uielement.borrow().as_ref().cloned();
        if let Some(s) = sess {
            s.end();
        }
    }

    fn deactivate_sink(&self) {
        if let Some(tim) = self.thread_mgr.borrow().as_ref() {
            if let Ok(mgr) = tim.cast::<ITfKeystrokeMgr>() {
                unsafe {
                    let _ = mgr.UnadviseKeyEventSink(self.tid.get());
                }
            }
        }
        self.thread_mgr.borrow_mut().take();
        self.context.borrow_mut().take();
        self.composition.borrow_mut().take();
        self.clear_state();
        // 看门狗线程不再需要了：反激活之后没有窗口可收，留着只是个每 120ms
        // 醒一次的线程。`disable` 会唤醒并 join 它——必须等它真的退出：本 DLL
        // 可能随后被卸载，线程若还在跑就是 use-after-unload。下次 Activate 会重装。
        crate::caretwatch::disable();
        // UILess 会话握着 ITfThreadMgr 的派生接口，反激活时必须先放掉，
        // 否则 MSCTF 会在线程管理器已经失效之后还来问候选数据。
        self.uielement.borrow_mut().take();
        self.ui_less.set(false);
        candidate::destroy();
    }

    pub(crate) fn modifiers_down() -> bool {
        unsafe {
            let down = |vk: u16| (GetKeyState(vk as i32) as u16) & 0x8000 != 0;
            down(VK_CONTROL.0) || down(VK_MENU.0) || down(VK_LWIN.0) || down(VK_RWIN.0)
        }
    }

    pub(crate) fn shift_down() -> bool {
        unsafe { (GetKeyState(VK_SHIFT.0 as i32) as u16) & 0x8000 != 0 }
    }

    /// 只按了 Ctrl（不含 Alt / Win）。
    ///
    /// `Ctrl+数字` 是「置顶当前候选」，和 `Ctrl+A` 那类系统快捷键不是一回事，
    /// 所以单独判一次——`modifiers_down` 分不出是哪个修饰键。
    fn ctrl_only() -> bool {
        unsafe {
            let down = |vk: u16| (GetKeyState(vk as i32) as u16) & 0x8000 != 0;
            down(VK_CONTROL.0) && !down(VK_MENU.0) && !down(VK_LWIN.0) && !down(VK_RWIN.0)
        }
    }

    /// 手动分隔符。内部统一存成 `'`，组合串里也原样显示。
    pub(crate) const SEP: char = '\'';

    /// 这个虚拟键是不是「手动分隔」键。
    ///
    /// 全拼和微软双拼用单引号键（`'`）——全拼的 `xi'an` 是老习惯，
    /// 微软双拼的分号被 `ing` 韵母占用（`;` = ing），也只能用 `'`。
    /// 小鹤双拼的分号空闲，仍用分号键（`;`）。
    pub(crate) fn is_separator_key(vk: u8) -> bool {
        if !config::pinyin_mode() && dict::scheme() != Scheme::Ms {
            vk == VK_OEM_1.0 as u8
        } else {
            vk == VK_OEM_7.0 as u8
        }
    }

    /// 引导符本身当字符上屏时的样子。开了全角标点就给全角 `／`，和 `，` `。` 一致。
    ///
    /// 抽成纯函数是为了能单测——`commit_raw` 要 `&self`，测试里造不出来。
    fn prefix_literal(fullwidth: bool) -> char {
        if fullwidth {
            '／'
        } else {
            '/'
        }
    }

    /// 快捷输入（`/` 引导）的候选列表。
    ///
    /// **空的引导符也要有候选**：第一项固定是斜杠本身。以前这一栏只有命令预览，
    /// 于是用户想打一个 `/`（「他/她」、路径、分数），按 `/` 再按空格，上屏的是
    /// 「2026年10月28日」——一个最基本的字符打不出来。把 `/` 放第一位之后，
    /// `/`+空格 就是 `/`，命令预览仍然排在后面，一条路都没少。
    fn quick_list(key: &str, fullwidth: bool) -> Vec<Cow<'static, str>> {
        let mut list: Vec<Cow<'static, str>> = quick::candidates(key)
            .into_iter()
            .map(Cow::Owned)
            .collect();
        if key.is_empty() {
            list.insert(0, Cow::Owned(Self::prefix_literal(fullwidth).to_string()));
        }
        list
    }

    /// 去掉手动分隔符，得到真正拿去查词库的编码。
    ///
    /// 分隔符只影响**怎么切**，不影响**查什么**：`nihao'ma` 和 `nihaoma`
    /// 查的是同一批候选，只是前者强制在 `hao` 后面断一刀。
    pub(crate) fn query_code(code: &str) -> Cow<'_, str> {
        if code.contains(Self::SEP) {
            Cow::Owned(code.replace(Self::SEP, ""))
        } else {
            Cow::Borrowed(code)
        }
    }

    /// 按当前模式查词库（全拼走全拼索引，双拼走双拼索引）。
    ///
    /// 分词 / 拆分上屏都要「拿一小段码试一下有没有候选」，两种模式的索引不同，
    /// 所以统一收口到这里，避免每个调用点都写一遍 `if pinyin_mode()`。
    fn lookup_any(code: &str, limit: usize) -> Vec<Cow<'static, str>> {
        if config::pinyin_mode() {
            dict::lookup_pinyin(code, limit)
        } else {
            dict::lookup(code, limit)
        }
    }

    /// 同上，但只要**第一名**（探测用：这段码默认该上什么字）。
    ///
    /// 和 `lookup_any(code, 1)` 的区别是意图，也是**结果**：那读起来像「候选只取一条」，
    /// 而只取一条会在动态词频置换之前就截断——`ji` 只取一条是「级」，跑完整流水线
    /// （词频学过的词会被提上来）才是「奇」。分词默认字、合并上屏都要的是后者，
    /// 否则组合串显示的字和候选窗第一项对不上。
    fn lookup_any_first(code: &str) -> Option<Cow<'static, str>> {
        if config::pinyin_mode() {
            dict::first_pinyin(code)
        } else {
            dict::first(code)
        }
    }

    /// 同 [Self::lookup_any]，但带**辅助码筛选**。
    ///
    /// 分词态里每一段都是一个完整音节，所以辅助码在这里和单音节态是同一件事：
    /// `jp` + `tl` → 只留「劫」。走 `dict::lookup_filtered` 那套，和普通态的
    /// 辅助码共用同一张表和同一个匹配规则，不另写一份。
    fn lookup_any_filtered(
        code: &str,
        assist: &str,
        mode: AssistMode,
        limit: usize,
    ) -> Vec<Cow<'static, str>> {
        if config::pinyin_mode() {
            dict::lookup_pinyin_filtered(code, assist, mode, limit)
        } else {
            dict::lookup_filtered(code, assist, mode, limit)
        }
    }

    /// 同上，只问「这段码有没有候选」。切分要在候选里挑最优切法，每一步都在问
    /// 存在性，所以这里可以便宜（一条命中就停），和第一名无关。
    fn lookup_any_has(code: &str) -> bool {
        if config::pinyin_mode() {
            dict::any_pinyin(code)
        } else {
            dict::any(code)
        }
    }

    /// 带辅助码查一次，只关心「筛出东西没有」。
    ///
    /// 走 `dict::any_*`（存在性探测），不走 `lookup(..., 1)`——存不存在和顺序、候选
    /// 上限都无关，所以这里允许收集器找到一条就停；但那个 `1` 的语义必须写在函数名
    /// 上，不能靠调用点自己记住（`iam` 那次就是把「探测」和「取候选」混成一个 limit）。
    fn assist_hit(prefix: &str, assist: &str, mode: AssistMode) -> bool {
        if prefix.is_empty() || assist.is_empty() {
            return false;
        }
        if config::pinyin_mode() {
            dict::any_pinyin_filtered(prefix, assist, mode)
        } else {
            dict::any_filtered(prefix, assist, mode)
        }
    }

    /// 「先连打、再按 Tab」：把编码末尾的辅助码拆出来。
    ///
    /// 自然码 / 小鹤音形的习惯是**一个码打完就完**（自然码 拼音+部首、小鹤 拼音+首末形），
    /// 所以很多人会先把 `ddj` 敲完再想起辅助码。这时按 `Tab`，若末尾 1~2 键能当辅助码
    /// 用（剥掉之后还能出候选），就挪过去，组合串直接变成 `dd j`——不用退格重来。
    ///
    /// 判据里那条**前缀长度必须是偶数**是关键：双拼每个音节恰好两键，剥完还剩奇数
    /// 长度说明剥的是「半个音节」（`de` + Tab 不该把 `e` 当成辅助码），这种情况一律不拆。
    ///
    /// 全拼模式不走这套：音节长度 1~6 不定，奇偶没意义，只能靠用户手动 Tab。
    ///
    /// 抽成纯函数是为了能单测（`self` 里全是 COM 句柄，测试进程造不出来）。
    fn split_trailing_assist(
        code: &str,
        max: usize,
        mut hit: impl FnMut(&str, &str) -> bool,
    ) -> Option<(String, String)> {
        if max == 0 || code.contains(Self::SEP) {
            return None;
        }
        let bytes = code.as_bytes();
        if !bytes.iter().all(u8::is_ascii_lowercase) {
            return None;
        }
        for t in (1..=max).rev() {
            // 剩不下两个键（至少一个完整音节）就试下一个更短的上限——`ddj` + 小鹤
            // 上限 2 时，2 键试不了但 1 键能试，所以是 continue 不是 break
            if bytes.len() < t + 2 {
                continue;
            }
            let cut = bytes.len() - t;
            // 剩下半个音节就不拆：`de` 的 `e` 不是辅助码
            if cut % 2 != 0 {
                continue;
            }
            let (head, tail) = code.split_at(cut);
            if hit(head, tail) {
                return Some((head.to_string(), tail.to_string()));
            }
        }
        None
    }

    /// 「3 键直出」用的命中判定：筛出的第一项必须是**单字**。
    ///
    /// 为什么不与 `assist_hit` 共用：3 键那一下是有歧义的（那 1 键也可能是在打下一个
    /// 音节），要求「筛出单字」能把误伤压到很低——半截音节 `ni` + `h` 这种组合通常
    /// 连候选都没有，而 `dd` + 部首 `j` 的第一项恰好就是单字「带」。
    fn assist_hit_single(prefix: &str, assist: &str, mode: AssistMode) -> bool {
        if prefix.is_empty() || assist.is_empty() {
            return false;
        }
        let top = if config::pinyin_mode() {
            dict::first_pinyin_filtered(prefix, assist, mode)
        } else {
            dict::first_filtered(prefix, assist, mode)
        };
        top.is_some_and(|w| w.chars().count() == 1)
    }

    /// 「3 键直出」：音形模式下敲到第 3 键就把末尾 1~2 键挪进辅助码（`ddj` → `dd`+`j`）。
    ///
    /// 为什么只认 3 键：双拼每个音节恰好 2 键，所以 3 键永远是「1 个完整音节 +
    /// 1 个孤立键」；4 键可能已经是一个完整词（`ddji`），5 键可能是两个半音节，
    /// 越长的码越不该替用户猜。**3 键这一处是唯一「猜错了也还算合理」的位置。**
    ///
    /// 抽成纯函数是为了能单测（`self` 里全是 COM 句柄，测试进程造不出来）。
    fn auto_assist_split(
        code: &str,
        max: usize,
        hit: impl FnMut(&str, &str) -> bool,
    ) -> Option<(String, String)> {
        if code.len() != 3 {
            return None;
        }
        FeiheTextService::split_trailing_assist(code, max, hit)
    }

    /// 把「3 键直出」落到状态上。只动编码，候选随后由 `refresh` 统一重算。
    ///
    /// 拆完把 `assist_active` 置真，等价于用户自己按了一下 `Tab`：组合串显示成
    /// `dd j`，Tab 再按一次退回（清掉辅助码）。后续字母进辅助码而不是编码——
    /// 这是刻意的，猜错了由 `undo_auto_assist` 兜底（筛空或并回整串有词时退回去，
    /// 见 `assist_should_fold_back`：`ykwf` 这种两字词就靠它救回来）。
    fn auto_assist(&self) {
        let cfg = config::get();
        let mode = cfg.assist_mode;
        if !cfg.assist_direct
            || mode == AssistMode::Off
            || config::pinyin_mode()
            || self.assist_active.get()
            || self.assist_direct_denied.get()
        {
            return;
        }
        let code = self.code.borrow().clone();
        let Some((head, tail)) = FeiheTextService::auto_assist_split(&code, mode.max_keys(), |p, a| {
            FeiheTextService::assist_hit_single(p, a, mode)
        }) else {
            return;
        };
        self.code.borrow_mut().clone_from(&head);
        self.assist.borrow_mut().clone_from(&tail);
        self.assist_active.set(true);
        self.assist_auto.set(true);
    }

    /// 自动拆出来的辅助码该不该并回编码（纯函数）。
    ///
    /// 两个触发条件，**满足任一就并回**：
    ///
    /// 1. **筛空了**：辅助码筛选是前缀匹配，一旦这个码+辅助码筛空，再往辅助码上
    ///    加字母只会更空（集合只会缩小）。空着留在辅助码态永远看不到候选；并回
    ///    编码至少还有分词模式这条出路（`assist_active` 为真时 `try_segment` 直接
    ///    返回 false，两个出口同时关死）。
    /// 2. **并回整串是一个有候选的完整码**：3 键直出本质是在猜。用户打两字词
    ///    `ykwf`（英文）时，第 3 键被拆成 `yk`+`w`（恰好筛得出「赢」），第 4 键
    ///    进辅助码后 `yk`+`wf` 仍然筛得出「赢 x」——条件 1 永远不触发，而 `英文`
    ///    被挡在筛选外面，翻页也翻不到（筛选是过滤不是排序）。第 4 键把一个两字词
    ///    的码补完整了，用户要的显然是词不是筛选；整串一查有候选，就该并回。
    ///
    /// 为什么不是回到旧规则：旧规则把「整串查得到」当**必要条件**——词库里没有的
    /// 词（`lmhdilvi` 联海创智）整串永远查不到，于是筛空了也并不回去，用户卡在空
    /// 候选窗里连分词都进不去。现在它是**充分条件之一**，两个条件取或，两条逃生路都在。
    fn assist_should_fold_back(
        auto: bool,
        code: &str,
        assist: &str,
        hit: bool,
        merged_hit: bool,
    ) -> bool {
        auto && !code.is_empty() && !assist.is_empty() && (!hit || merged_hit)
    }

    fn undo_auto_assist(&self) {
        let auto = self.assist_auto.get();
        let code = self.code.borrow().clone();
        let assist = self.assist.borrow().clone();
        if !auto || code.is_empty() || assist.is_empty() {
            return;
        }
        let mode = config::get().assist_mode;
        // 两条都是**存在性**判定（筛空了没有 / 并回去有东西没有），所以用 `any_*`：
        // 与排序、候选上限无关，代价是一条命中就停。
        let hit = if config::pinyin_mode() {
            dict::any_pinyin_filtered(&code, &assist, mode)
        } else {
            dict::any_filtered(&code, &assist, mode)
        };
        // 并回整串（双拼下没有分隔符，直接拼）
        let merged = format!("{code}{assist}");
        // 「整串是一个有候选的完整码」也是并回的理由：两字词的第 4 键把它补完整了
        // （`yk`+`wf` 筛得出「赢 x」，但用户要的是并回去之后的「英文」）。
        // 注意这里必须查**不带筛选**的整串——带筛选查等于没并。
        let merged_hit = if config::pinyin_mode() {
            dict::any_pinyin(&merged)
        } else {
            dict::any(&merged)
        };
        if !FeiheTextService::assist_should_fold_back(auto, &code, &assist, hit, merged_hit) {
            return;
        }
        self.code.borrow_mut().clone_from(&merged);
        self.assist.borrow_mut().clear();
        self.assist_active.set(false);
        self.assist_auto.set(false);
        // 本次输入别再自动拆了：用户已经用行为否掉了一次
        self.assist_direct_denied.set(true);
    }

    /// 把「按错读音打」的词追加到候选末尾（`zhongqing` → 重庆）。
    ///
    /// 抽成纯函数是为了能单测：`refresh()` 要 `&self`，而 `self` 里全是 COM 句柄，
    /// 测试进程造不出来。逻辑本身很薄——去重、追加、不改变已有顺序——但「追加到
    /// 末尾」这个位置是刻意的：撞码的变体里排前面的永远是用户真正想要的那个
    /// （`zhongqing` 首先是「钟情」）。
    fn append_wrong_reading(list: &mut Vec<Cow<'static, str>>, code: &str, flat: bool) {
        for w in crate::hint::wrong_reading(code, flat, 2) {
            if !list.iter().any(|x| x.as_ref() == w) {
                list.push(Cow::Borrowed(w));
            }
        }
    }

    /// 全拼串 → 音节序列。
    ///
    /// 实现在 `shuangpin::split_pinyin`（core 里，Android 也要用同一份）。
    /// 生产路径已经全部走 `feihe_core::segment`，这个薄壳只剩测试在用，
    /// 所以带 `cfg(test)`——留着是为了那些用例一个字都不用改。
    #[cfg(test)]
    fn split_pinyin(s: &str) -> Option<Vec<String>> {
        shuangpin::split_pinyin(s)
    }

    /// 双拼串 → 音节序列（定长 2）。某个分组长度是奇数说明音节没打完。
    ///
    /// 实现在 `feihe_core::segment`（桌面和手机共用一份）。生产路径已经直接调
    /// core，这里只剩测试在用。
    #[cfg(test)]
    fn syllables_ds(code: &str) -> Vec<String> {
        // 实现搬去了 `feihe_core::segment`：Android 端要复用同一份切分规则，
        // 两边各写一遍一定会对不上（症状是「手机和桌面切出来的词不一样」）。
        // 这里只保留转发，调用点和测试都不用改。
        feihe_core::segment::double_syllables(code)
    }

    /// 全拼串 → 音节序列。任一分组切不出来就整体放弃。
    #[cfg(test)]
    fn syllables_full(code: &str) -> Vec<String> {
        feihe_core::segment::full_syllables(code)
    }

    /// 把编码拆成音节序列，`'` 是用户强制指定的边界，一定在那里断开。
    ///
    /// 返回空 Vec 表示「还不能切」——双拼某个分组长度是奇数、或全拼某个分组
    /// 切不出合法音节。调用方据此决定再等等，而不是急着拆分上屏。
    fn syllables(code: &str) -> Vec<String> {
        feihe_core::segment::syllables(code, config::pinyin_mode())
    }

    /// 把第 `idx` 段拆成逐音节段（「李明」→「李」+「明」）。
    ///
    /// 返回 `false` 表示拆不动——本来就是单音节段。
    ///
    /// 自动分段是 DP 贪心取最长（`limkyr` → `李明|远`），但那个切法只是**词库里
    /// 最长的匹配**，不一定是用户想要的。退格把这一段拆开，用户就能一个字一个字
    /// 自己组。拆出来的每段先给第一个候选当默认值，和首次进入分词时一个口径。
    fn expand_segment(segs: &mut Vec<Segment>, idx: usize) -> bool {
        let Some(seg) = segs.get(idx) else {
            return false;
        };
        let units = FeiheTextService::syllables(&seg.code);
        if units.len() < 2 {
            return false;
        }
        let split: Vec<Segment> = units
            .iter()
            .map(|u| Segment {
                code: u.clone(),
                word: FeiheTextService::lookup_any_first(u)
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                picked: false,
            })
            .collect();
        segs.splice(idx..=idx, split);
        true
    }

    /// 退格该拆哪一段：当前段优先，其次最后一个还能拆的段。
    ///
    /// 「最后」而不是「第一个」是因为退格的方向是从右往左——用户刚打出来的那个词
    /// 才是他想改的。全都不够拆（每段都是单字）返回 `None`，调用方去删音节。
    fn pick_expand_target(segs: &[Segment], idx: usize) -> Option<usize> {
        let splittable = |i: usize| {
            segs.get(i)
                .is_some_and(|s| FeiheTextService::syllables(&s.code).len() > 1)
        };
        if splittable(idx) {
            return Some(idx);
        }
        (0..segs.len()).rev().find(|&i| splittable(i))
    }

    /// 去掉编码末尾的一个完整音节（连同它后面的分隔符）。
    ///
    /// 双拼音节定长 2，只删一个键会留下 `tsirl` 这种半截串——屏幕上是一堆没有
    /// 意义的字母，用户还得再按一次才回到 `tsir`。按音节退，一次退到上一个
    /// 能出候选的位置。
    ///
    /// 切不出音节（还没打完）时退一个字符，保证退格永远有反应。
    pub(crate) fn drop_last_syllable(code: &str) -> String {
        // 末尾是分隔符就先删它——那是用户上一步刚敲的键，不该连音节一起吞掉
        if let Some(s) = code.strip_suffix(Self::SEP) {
            return s.to_string();
        }
        let mut s = code.to_string();
        let units = FeiheTextService::syllables(&s);
        let n = units
            .last()
            .map(|u| u.chars().count())
            .unwrap_or(1)
            .max(1);
        for _ in 0..n {
            if s.pop().is_none() {
                break;
            }
        }
        s.trim_end_matches(Self::SEP).to_string()
    }

    /// 把分段选择拼成上屏文本。纯函数，理由同 `plan_segments`。
    ///
    /// 空段必须兜底：`plan_segments` 退到逐音节时，个别音节可能查不到候选，
    /// 直接拼 `word` 会把它**静默吞掉**——用户敲了 3 个音节只得到 2 个字，
    /// 而且屏幕上没有任何提示。先按段码再查一次，仍然没有就上屏段码本身
    /// （和 `commit_raw` 一个口径：宁可让用户看见自己敲了什么）。
    /// 分词模式下「原样上屏」要上屏什么：确认过的段出汉字，其余段出原始编码。
    ///
    /// 纯函数，好单测。`mmap` 这种串会被切成 `mm`+`ap`，`ap` 没有候选（`word` 为空），
    /// 于是整串回落成 `mmap`；用户要是先按空格确认了「面」，那就是 `面ap`——
    /// 他自己选的字不该被吃掉。
    fn raw_text(segs: &[Segment]) -> String {
        let mut s = String::new();
        for seg in segs {
            if seg.picked && !seg.word.is_empty() {
                s.push_str(&seg.word);
            } else {
                s.push_str(&seg.code);
            }
        }
        s
    }

    /// 组合串里**一段**的显示文本：有词显示词，没词显示码。
    ///
    /// 空词段显示码的理由见 `composition_text`：前缀候选之后剩下一段切不开的码时，
    /// 屏幕上必须看得见它，否则「选了一个字，拼音都没了」的体感原封不动。
    /// 显示层过一遍简繁（`zhconv`），和上屏一致。
    fn segment_display(seg: &Segment) -> String {
        if seg.word.is_empty() {
            seg.code.clone()
        } else {
            crate::zhconv::apply(&seg.word).to_string()
        }
    }

    /// 前缀候选 → 逐段态的段表（纯逻辑：`plan` / `first` 从参数进来，好单测）。
    ///
    /// 输入 `query` 是**去掉分隔符的整串码**，`consumed` 是这条候选吃掉的键数，
    /// `word` 是用户点的那条候选。第一段固定成「用户选好的词」，后面是剩下的码
    /// 切出来的段（`plan` 由 `segment::plan` 算，和自动分词同一份规则）。
    ///
    /// 剩下的码切不成多段时只留**一段**，那一段的 `word` 怎么填是关键：
    ///
    /// - 剩的是**整个音节**（`xtxi|rf` 点「学习」剩 `rf`）：填第一候选（人），
    ///   和自动分段一个口径，空格就上屏汉字。
    /// - 剩的是**半个音节**（`xtxi|...|r`，用户没打完就点了候选）：填**字母本身**。
    ///   绝不能留给 `merge_segments` 的空词兜底去补查——那个补查是前缀匹配，
    ///   会给 `xirfhenwr`（差一键）凑出「袭人河内容」，替用户多写几个没打完的字；
    ///   而填字母是确定的：用户按空格/回车，上屏的就是他自己敲的那串。
    fn prefix_segments(
        query: &str,
        consumed: usize,
        word: &str,
        plan: Vec<String>,
        first: impl Fn(&str) -> Option<String>,
    ) -> Vec<Segment> {
        let mut segs = vec![Segment {
            code: query.get(..consumed).unwrap_or("").to_string(),
            word: word.to_string(),
            picked: true,
        }];
        if plan.is_empty() {
            let rest = query.get(consumed..).unwrap_or("");
            // 音节切得完 = 一个完整音节（`plan` 对「单音节」和「半截码」都返回空，
            // 只能靠 `syllables` 自己判断）。
            let units = FeiheTextService::syllables(rest);
            let whole = !units.is_empty() && units.concat() == rest;
            let w = match first(rest) {
                Some(w) if whole => w,
                _ => rest.to_string(),
            };
            segs.push(Segment {
                code: rest.to_string(),
                word: w,
                picked: false,
            });
            return segs;
        }
        for c in plan {
            let w = first(&c).unwrap_or_default();
            segs.push(Segment {
                code: c,
                word: w,
                picked: false,
            });
        }
        segs
    }

    fn merge_segments(segs: &[Segment]) -> String {
        segs.iter()
            .map(|s| {
                if !s.word.is_empty() {
                    return s.word.clone();
                }
                // 空词段**补查一次**：段码查得到就回填候选（否则上屏会吞掉用户敲的码）。
                // 这条兜底不能拿掉——`merge_segments_keeps_empty_segment_visible`
                // 盯着它。正因为有这条兜底，前缀候选那条路（`prefix_segments`）才必须
                // **自己把段词填满**：半截码（`xirfhenwr` 差一键）交给这里补查会被
                // 前缀匹配凑出「袭人河内容」，替用户多写几个还没打完的字。
                FeiheTextService::lookup_any_first(&s.code)
                    .map(|w| w.to_string())
                    .unwrap_or_else(|| s.code.clone())
            })
            .collect()
    }

    /// 从一次分词上屏里推导出「该记成自造词的新词」。
    ///
    /// 纯函数，`lookup` 是「码 + 词 → 全拼」的反查（生产路径传 `dict::pinyin_of`，
    /// 测试传假数据）。返回 `None` 表示这次不该记——下面每条都是为了让表里
    /// 只留「用户真的一个一个字点出来的新词」：
    ///
    /// 1. 至少两段：单字不叫组词，单字的排序已经由动态词频管了
    /// 2. 每段都真有词：空段是 `merge_segments` 兜底时塞的段码，不是用户选的
    /// 3. 段码拼起来等于用户敲的那串：中途改过编码的话，码和词已经对不上了
    /// 4. 词库里本来就有：自动切分沿用默认候选时不该记重复数据
    ///
    /// 全拼**任何一段查不到就整体放弃**：拿不到可靠的全拼，这个词在换方案、
    /// 开全拼模式之后就再也打不出来，记了反而更糟（用户以为记下了）。
    fn compose_phrase(
        segs: &[Segment],
        code: &str,
        lookup: impl Fn(&str, &str) -> Option<String>,
    ) -> Option<(String, String)> {
        if segs.len() < 2 {
            return None;
        }
        if segs.iter().any(|s| s.word.is_empty() || s.word.is_ascii()) {
            return None;
        }
        if segs.iter().map(|s| s.code.as_str()).collect::<String>() != code {
            return None;
        }
        let word: String = segs.iter().map(|s| s.word.as_str()).collect();
        if lookup(code, &word).is_some() {
            return None;
        }
        let mut py = String::new();
        for s in segs {
            let p = lookup(&s.code, &s.word)?;
            if !py.is_empty() {
                py.push(' ');
            }
            py.push_str(&p);
        }
        Some((word, py))
    }

    /// 把编码切成若干段。纯函数，不碰 `self`——分段策略是长句输入的核心决策，
    /// 必须能单测（`_Impl` 在 windows-rs 里构造不出来，没法拿实例测）。
    ///
    /// 先按「每段都能出候选」做 DP；DP 失败（某个音节词库里完全没有）就退到逐音节。
    /// 返回空 Vec 表示音节不完整（还没打完），调用方应「再等等」。
    fn plan_segments(code: &str, has: impl Fn(&str) -> bool) -> Vec<String> {
        feihe_core::segment::plan(code, config::pinyin_mode(), has)
    }

    /// 把音节序列切成多段，要求**每一段都能出候选**。
    /// 返回空 Vec 表示无法完整切分（调用方应退回别的策略）。
    ///
    /// 用 DP 而不是贪心最长：`vhsjli` 纯贪心会切成 `vh`(张) + `sj`(三) + `li`(李)，
    /// 因为 `vh` 单独就有候选。先算 `ok[i]`（从第 i 个音节起能否切完），
    /// 再在可行的前提下贪心取最长段，得到 `vhsj`(张三) + `li`(李)。
    #[cfg(test)]
    fn split_segments_units(units: &[String], has: impl Fn(&str) -> bool) -> Vec<String> {
        feihe_core::segment::split_segments(units, has)
    }

    /// 按当前模式切段（生产路径直接用 `split_segments_units`，因为它已经拿着
    /// `units`；这个包装只给测试和排查用）
    #[cfg(test)]
    fn split_segments(code: &str) -> Vec<String> {
        let units = Self::syllables(code);
        Self::split_segments_units(&units, Self::lookup_any_has)
    }

    /// 是不是 Shift 键本身。宿主可能报 VK_SHIFT(0x10)，也可能报左右键(0xA0/0xA1)。
    fn is_shift(vk: u8) -> bool {
        vk == VK_SHIFT.0 as u8 || vk == 0xA0 || vk == 0xA1
    }

    /// 中文标点映射（只处理不带 Shift 的那一排键）。
    /// Shift 组合见 `SHIFT_PUNCT`（那边还要过布局闸）。
    ///
    /// `\` → `、` 是照搜狗的习惯。`/` **不再**出顿号——它是快捷输入的引导符
    /// （见 `quick::PREFIX`），顿号留 `\` 一个键就够，两拨用户的习惯里 `\` 是
    /// 更主流的那个。
    ///
    /// 单引号 `'` 恒出 `’`（**不交替**）：搜狗也是这么做的——`‘` 只在整段引用
    /// 的开头出现，实际写作里几乎用不到；而 `’` 在 `’` 之后接 `s`（英文所有格）、
    /// 表示分钟/英尺时都要紧跟着打，交替会让这些场景每次都要多按一下。
    /// 双引号不一样：它成对出现，且 `“”` 两个方向肉眼可见，交替才有意义。
    fn fullwidth_punct(vk: u8) -> Option<Punct> {
        let p = match vk {
            v if v == VK_OEM_COMMA.0 as u8 => Punct::One("，"),
            v if v == VK_OEM_PERIOD.0 as u8 => Punct::One("。"),
            v if v == VK_OEM_1.0 as u8 => Punct::One("；"),
            v if v == VK_OEM_5.0 as u8 => Punct::One("、"),
            // 反引号（Tab 上方、1 左边那个键）：中文里它是**间隔号** `·`，
            // 打人名（弗拉基米尔·普京）、书名、日期分隔时都要用。搜狗也是这么放的，
            // 而 Shift+` 仍然是全角波浪线 `～`（见 SHIFT_PUNCT）。
            v if v == VK_OEM_3.0 as u8 => Punct::One("·"),
            v if v == VK_OEM_4.0 as u8 => Punct::One("【"),
            v if v == VK_OEM_6.0 as u8 => Punct::One("】"),
            v if v == VK_OEM_7.0 as u8 => Punct::One("’"),
            v if v == VK_OEM_MINUS.0 as u8 => Punct::One("－"),
            v if v == VK_OEM_PLUS.0 as u8 => Punct::One("＝"),
            // `/` 只在「编码为空」时是快捷输入的引导符（见 `is_code_key` 的调用顺序）。
            // 已经有编码时它是普通标点，全角模式下也该给全角。
            v if v == VK_OEM_2.0 as u8 => Punct::One("／"),
            _ => return None,
        };
        Some(p)
    }

    /// 中文态下「Shift + 一个键」该出的中文标点。
    ///
    /// 每个条目是 `(虚拟键, 这个键按 Shift 应该给出的 ASCII, 中文里该出什么)`。中间
    /// 那一列是**布局校验的锚点**：只有当前布局上 `Shift+这个键` 真的给出那个 ASCII，
    /// 才换成中文标点（见 `layout_shift_char_is`）。这样法语 AZERTY（数字键要按 Shift
    /// 才出数字）、德语（`$` `_` 要 AltGr）等布局自动不换，用户拿到的仍是布局该给的字符。
    ///
    /// ## 依据是搜狗的中文标点表
    ///
    /// 分两类：
    ///
    /// 1. **中文里没有半角对位**（必须换，否则打不出来）：`￥` `……` `——` `《》`。
    ///    省略号是两个 U+2026、破折号是两个 U+2014，拿 ASCII 拼不出来。
    /// 2. **中文标点体系里的对位**（搜狗/微软拼音中文态都这么出）：`！` `？` `：`
    ///    `（` `）` `＋` `～`，以及 `"` → `“”`（见下面 `Punct::Pair`）。
    ///
    /// 换掉的代价是「中文态打不出半角符号」——但那本来就是「切英文态」的意思，
    /// 和中文态打不出半角逗号是同一件事。
    ///
    /// ## 故意**不**换的
    ///
    /// - `@` `#` `%` `&` `*`：中文里没有对位，搜狗也原样给半角（`@` 尤其要留给邮箱）。
    /// - `|` `{` `}`：这三样在中文写作里几乎只出现在**代码**中，换成 `｜` `「` `」`
    ///   会让中文态里写代码的人吃亏；搜狗默认也没换。
    /// - `^`：`Shift+6` 在某些布局上不是 `^`，且 `……` 已经占了那个键。
    ///
    /// 顺序就是查找顺序，`vk` 互不相同所以不影响结果；改这张表时**别只改这里**——
    /// `OnTestKeyDown` 的认键判定和 `OnKeyDown` 的插字都走 `chinese_shift_punct`，
    /// 单一出处。
    const SHIFT_PUNCT: [(u8, char, Punct); 13] = [
        // 中文里没有半角对位
        (VK_4.0 as u8, '$', Punct::One("￥")),
        (VK_6.0 as u8, '^', Punct::One("……")),
        (VK_OEM_MINUS.0 as u8, '_', Punct::One("——")),
        (VK_OEM_COMMA.0 as u8, '<', Punct::One("《")),
        (VK_OEM_PERIOD.0 as u8, '>', Punct::One("》")),
        // 中文标点的 ASCII 对位（搜狗规则）
        (VK_1.0 as u8, '!', Punct::One("！")),
        (VK_9.0 as u8, '(', Punct::One("（")),
        (VK_0.0 as u8, ')', Punct::One("）")),
        (VK_OEM_1.0 as u8, ':', Punct::One("：")),
        (VK_OEM_2.0 as u8, '?', Punct::One("？")),
        (VK_OEM_3.0 as u8, '~', Punct::One("～")),
        (VK_OEM_PLUS.0 as u8, '+', Punct::One("＋")),
        // 唯一需要状态的：一个键出两个字符，交替成对
        (VK_OEM_7.0 as u8, '"', Punct::Pair("“", "”")),
    ];

    /// 查表 + 布局校验。`layout_ok(vk, ascii)` 回答「这个布局上 `vk` 按 Shift 出不出
    /// `ascii`」。
    ///
    /// 做成闭包是为了**别为不相关的键付 FFI 代价**：这个函数在每次按键的判定路径上
    /// （`OnTestKeyDown` / `OnKeyDown` 各一次），而真正命中表里的键极少。
    ///
    /// 返回 `Punct` 而不是字符串：双引号要交替，解析（翻转 `quote_open`）必须发生在
    /// **真正要上屏**的那一刻——`OnTestKeyDown` 只是「让我看一眼」，它要是也跟着
    /// 解析，每次按键都会白翻一次，用户拿到的引号方向就反了。
    pub(crate) fn chinese_shift_punct(
        vk: u8,
        layout_ok: impl FnOnce(u8, char) -> bool,
    ) -> Option<Punct> {
        let (_, ascii, p) = Self::SHIFT_PUNCT.iter().find(|(k, _, _)| *k == vk)?;
        layout_ok(vk, *ascii).then_some(*p)
    }

    /// 把 `Punct` 解析成实际上屏的文本：`Pair` 在这里翻转交替位。
    ///
    /// **上屏路径才有资格调它**（`insert_direct` / `commit_with` / `commit_segments`
    /// 之前那一步）。所有调用点都在 `OnKeyDown` 里，`OnTestKeyDown` 一次都不能调。
    fn resolve_punct(&self, p: Punct) -> &'static str {
        match p {
            Punct::One(s) => s,
            Punct::Pair(l, r) => Self::next_quote(&self.quote_open, l, r),
        }
    }

    /// 成对交替的纯逻辑：这一下该出左半还是右半。
    ///
    /// 抽成不碰 `self` 的纯函数是为了单测能直接构造 `Cell<bool>`——`#[implement]`
    /// 生成的实现体在测试里不好造。
    fn next_quote(open: &Cell<bool>, left: &'static str, right: &'static str) -> &'static str {
        if open.get() {
            open.set(false);
            left
        } else {
            open.set(true);
            right
        }
    }

    /// 这个布局上，`vk` 按 Shift 打出来的是不是 `want`。
    ///
    /// `VkKeyScanExW` 返回「VK（低字节）+ 修饰位（高字节）」：1 = Shift、2 = Ctrl、
    /// 4 = Alt，`AltGr` 是 2|4。要求高字节**恰好等于 1**：德语布局的 `$` 要 AltGr、
    /// 法语 AZERTY 的数字键要 Shift 才出数字，那些布局按 `Shift+这个键` 本来就不是
    /// 这个 ASCII，不该被我们换掉。
    pub(crate) fn layout_shift_char_is(vk: u8, want: char) -> bool {
        unsafe {
            let r = VkKeyScanExW(want as u16, GetKeyboardLayout(0));
            // 负值 = 这个布局根本打不出这个字符
            if r < 0 {
                return false;
            }
            let found = (r as u16 & 0xFF) as u8;
            let mods = (r as u16 >> 8) as u8;
            found == vk && mods == 1
        }
    }

    /// 这个键在**中文态**下要不要自己输出中文标点。
    ///
    /// 「用哪套标点」跟**中英切换**走：中文态恒出中文标点（，。、；……本来就占
    /// 一个汉字宽），英文态恒出半角标点。以前这里还受「全角标点」开关控制——
    /// 关掉它中文态就出半角逗号句号，等於把「标点语言」和「字符宽度」两件事
    /// 混在一个开关上，用户关掉它多半只是想要半角宽度，得到的却是英文标点。
    /// 现在全角开关只管宽度（见 `fullwidth_ascii_for`），这里不再看它。
    ///
    /// 唯一的门是 Shift：Shift 组合交给 `chinese_shift_punct`（那张表有自己的
    /// 布局闸），这里只管不带 Shift 的那一排。「没在组合态」和「正在组合态」
    /// 两条路都要用，收在一处。
    ///
    /// 返回 `Punct` 是给上屏路径用的——多字符的符号（破折号/省略号）和需要交替的
    /// 引号都得靠它，`Option<char>` 表达不了。
    pub(crate) fn chinese_punct_for(vk: u8) -> Option<Punct> {
        if Self::shift_down() {
            return None;
        }
        Self::fullwidth_punct(vk)
    }

    /// 英文态 + 全角开关打开时，标点键换成**全角英文标点**。
    ///
    /// 全角 = 字符占一个汉字的宽度，和半角是**不同的码位**（Unicode FF0x 区）：
    /// 句号是「．」（FF0E）不是中文的「。」（3002），逗号「，」（FF0C）与中文
    /// 逗号共用一个码位。这样英文态下也能让标点跟汉字对齐排——这正是全角
    /// 开关的本意，而不是「换成中文标点」。
    ///
    /// 同样只认不带 Shift 的键位（理由同 `chinese_punct_for`）；字母数字仍为
    /// 半角（主流输入法的全角字母是另一个开关的事，这里不掺和）。
    fn fullwidth_ascii_for(vk: u8) -> Option<char> {
        if !config::get().fullwidth || Self::shift_down() {
            return None;
        }
        Self::fullwidth_ascii(vk)
    }

    /// 全角英文标点表（纯表，不含开关判断，见 `fullwidth_ascii_for`）。
    fn fullwidth_ascii(vk: u8) -> Option<char> {
        let ch = match vk {
            v if v == VK_OEM_COMMA.0 as u8 => '，',
            v if v == VK_OEM_PERIOD.0 as u8 => '．',
            v if v == VK_OEM_1.0 as u8 => '；',
            v if v == VK_OEM_7.0 as u8 => '＇',
            v if v == VK_OEM_MINUS.0 as u8 => '－',
            v if v == VK_OEM_PLUS.0 as u8 => '＝',
            v if v == VK_OEM_2.0 as u8 => '／',
            v if v == VK_OEM_4.0 as u8 => '［',
            v if v == VK_OEM_6.0 as u8 => '］',
            v if v == VK_OEM_5.0 as u8 => '＼',
            _ => return None,
        };
        Some(ch)
    }

    /// 该虚拟键是否属于当前方案的编码键。
    /// 双拼：小鹤只有字母；微软双拼的 `ing` 落在分号键上，所以还要放行 VK_OEM_1。
    /// 全拼：只有字母。
    /// 另外都接受手动分隔键（见 `is_separator_key`）和快捷输入的引导符 `/`。
    fn is_code_key(vk: u8) -> bool {
        if vk.is_ascii_uppercase() {
            return true;
        }
        // Shift 组合不参与编码：`Shift+/` 要输出 `?`、`Shift+\` 要输出 `|`，
        // 这些都得原样交给应用。字母不受影响（上面已经返回 true 了）。
        if Self::shift_down() {
            return false;
        }
        // 快捷输入的引导符 `/`
        if vk == VK_OEM_2.0 as u8 {
            return true;
        }
        // 微软双拼的 `ing` 在分号键
        if vk == VK_OEM_1.0 as u8 && !config::pinyin_mode() && dict::scheme() == Scheme::Ms {
            return true;
        }
        // 手动分隔
        Self::is_separator_key(vk)
    }

    /// Shift+字母要直接上屏的那个大写字母。
    ///
    /// 只认 A–Z。数字和标点键（`Shift+1`→`!`、`Shift+/`→`?`）不认——那些字符
    /// 由键盘布局决定，我们按 VK 自己映射，换成非 QWERTY 布局就会算错，
    /// 还是交给应用去换算。
    fn shifted_letter(vk: u8) -> Option<char> {
        if vk.is_ascii_uppercase() {
            return Some(vk as char);
        }
        None
    }

    /// 虚拟键 → 编码字符
    pub(crate) fn code_char(vk: u8) -> Option<char> {
        if vk.is_ascii_uppercase() {
            return Some((vk as char).to_ascii_lowercase());
        }
        if vk == VK_OEM_2.0 as u8 {
            return Some(quick::PREFIX);
        }
        if vk == VK_OEM_1.0 as u8 && !config::pinyin_mode() && dict::scheme() == Scheme::Ms {
            return Some(';');
        }
        if Self::is_separator_key(vk) {
            return Some(Self::SEP);
        }
        None
    }

    /// 组合串里允许出现哪些字符（全拼模式放宽到纯字母，两种模式都允许手动分隔符）
    fn code_allowed(s: &str) -> bool {
        // 快捷输入：引导符（`/`，见 quick::PREFIX）后面的规则在 `quick` 里，
        // 因为 `/c1+2` 和 `/u4e00` 要放行数字和运算符，和普通编码不是一套规则
        if let Some(rest) = s.strip_prefix(quick::PREFIX) {
            return quick::code_ok(rest);
        }
        if config::pinyin_mode() {
            s.chars().all(|c| c.is_ascii_lowercase() || c == Self::SEP)
        } else {
            s.chars()
                .all(|c| dict::scheme().is_code_char(c) || c == Self::SEP)
        }
    }

    /// 当前编码是不是在计算模式（`/c` 开头）。
    fn in_calc(code: &str) -> bool {
        code.strip_prefix(quick::PREFIX)
            .is_some_and(|rest| rest.starts_with(quick::EXPR_KEY))
    }

    /// 计算模式下这一键对应的字符。
    ///
    /// **数字键在这里归算式，不归选词。** 输入法里数字键本来是选候选的，但进了 `/c`
    /// 就是在写算式（见 `quick` 的模块文档）——两种含义抢同一个键，只能选一个。
    /// 选候选改用空格（第一项）、方向键或鼠标，规则简单且可预测。
    ///
    /// **Shift 组合也认**：`*`（Shift+8）、`(`（Shift+9）、`)`（Shift+0）、
    /// `^`（Shift+6）都得能打出来，而 `is_code_key` 是按「Shift 组合不进编码」
    /// 设计来排除它们的，所以这条路必须自己判，不能借用。
    fn calc_char(vk: u8, shift: bool) -> Option<char> {
        match vk {
            // 主键盘 0–9。Shift 在 6/8/9/0 上是运算符，其余键上 Shift 没有别的含义
            0x30..=0x39 => {
                let digit = (b'0' + (vk - 0x30)) as char;
                Some(match (vk, shift) {
                    (0x36, true) => '^',
                    (0x38, true) => '*',
                    (0x39, true) => '(',
                    (0x30, true) => ')',
                    _ => digit,
                })
            }
            // 小键盘：一路上都是算式字符，不用 Shift
            0x60..=0x69 => Some((b'0' + (vk - 0x60)) as char),
            0x6A => Some('*'), // VK_MULTIPLY
            0x6B => Some('+'), // VK_ADD
            0x6D => Some('-'), // VK_SUBTRACT
            0x6E => Some('.'), // VK_DECIMAL
            0x6F => Some('/'), // VK_DIVIDE
            // VK_OEM_PLUS / VK_OEM_MINUS / VK_OEM_2 / VK_OEM_PERIOD。
            // `VK_OEM_2` 平时是引导符，在算式里是除号。
            0xBB => Some('+'),
            0xBD => Some('-'),
            0xBF => Some('/'),
            0xBE => Some('.'),
            // `x` 当乘号：`*` 要 Shift+8，笔记本键盘上不一定好按
            0x58 => Some('x'),
            _ => None,
        }
    }

    /// 中文态下按**字面数字**上屏的键：小键盘 0–9、小键盘小数点，以及主键盘 `0`。
    ///
    /// 这一条是给「版本号 / 金额 / IP」这类输入留的：中文态里数字键本来是选词的，
    /// 但主键盘只认 `1`–`9`（见 `OnKeyDown` 的 `0x31..=0x39` 分支），`0` 和小键盘
    /// 一直没人管。以前它们落在兜底分支「先提交、再把键还给应用」上，看起来没问题——
    /// 可 `OnTestKeyDown` 在组合态 / 联想态对**所有键**返回 TRUE，经典宿主（记事本 /
    /// EmEditor / Windows Terminal）认下之后，`OnKeyDown` 再回 FALSE 也补不回来
    /// （同一个坑见 `handoff.md` 的「联想窗会吃掉一次回车」）。于是「0.8.7」在中文态
    /// 里偶发少字符，还只在部分窗口出现——WinUI3 / Chromium 不调 `OnTestKeyDown`，
    /// 那边反而是好的。
    ///
    /// 所以这几个键改成**由我们插字并吞掉键**：在哪个宿主里都一样，不依赖宿主行为。
    /// 小数点固定给半角 `.`，不能走 `chinese_punct_for`（那会变成「。」）。
    ///
    /// 小键盘的 `* + - /` 不在这里：它们只在计算模式（`calc_char`）里有意义，
    /// 其余时候照旧交给应用。
    fn literal_digit(vk: u8) -> Option<char> {
        match vk {
            0x60..=0x69 => Some((b'0' + (vk - 0x60)) as char),
            0x6E => Some('.'), // VK_DECIMAL
            0x30 => Some('0'), // 主键盘 0，本来就不是选词键
            _ => None,
        }
    }

    /// 中文态下这个键**现在**该不该按字面数字上屏。
    ///
    /// Shift 组合一律不算。数字键的上档位是标点：`Shift+0` 该出 `）`、`Shift+9` 出
    /// `（`（见 `SHIFT_PUNCT`）。这条判断在 `OnKeyDown` 里位于 Shift 标点那一段
    /// **之前**，漏掉 Shift 就等于把上档标点整个吞掉——0.3.82 的现场就是
    /// 「Shift+9 出 `（`、Shift+0 还是 `0`」（`VK_9` 不在 `literal_digit` 里，
    /// 只有 `VK_0` 被抢走，所以只坏一半，更难看出来）。
    ///
    /// 小键盘的 Shift 组合同样不该由我们插字：`Shift+小键盘1` 在宿主里是 `End`。
    fn literal_digit_for(vk: u8, shift: bool) -> Option<char> {
        if shift {
            return None;
        }
        Self::literal_digit(vk)
    }

    /// 中文态下 `1`–`9` 选第几个候选。
    ///
    /// Shift 按下时**一般**不算选词：`Shift+2` 在美式布局上是 `@`，用户要的是
    /// 那个符号（同 `Shift+0` 出 `）` 的道理）。
    ///
    /// 例外是「要按 Shift 才出数字」的布局（法语 AZERTY）：那里的 `Shift+2`
    /// **就是** `2`，按下去当然是要选词。所以这里跟 `SHIFT_PUNCT` 用同一个布局闸
    /// （`layout_shift_char_is`），而不是一刀切。
    fn select_digit(
        vk: u8,
        shift: bool,
        layout_shift_char_is: impl FnOnce(u8, char) -> bool,
    ) -> Option<usize> {
        if !(0x31..=0x39).contains(&vk) {
            return None;
        }
        let d = (vk - 0x30) as usize;
        if shift && !layout_shift_char_is(vk, (b'0' + d as u8) as char) {
            return None;
        }
        Some(d)
    }

    /// 分隔符能不能插在当前编码后面。
    ///
    /// 三种情况没有信息量，直接吞掉：编码为空、已经有分隔符结尾、快捷输入态。
    /// 双拼额外要求断在**完整音节**之后（音节定长 2），否则 `vh'sj` 这种
    /// 半截音节会让整串切不出来，反而更难用。
    pub(crate) fn can_insert_sep(code: &str) -> bool {
        if code.is_empty() || code.ends_with(Self::SEP) || code.starts_with(quick::PREFIX) {
            return false;
        }
        if config::pinyin_mode() {
            return true;
        }
        let tail = code.rsplit(Self::SEP).next().unwrap_or("");
        tail.chars().count() % 2 == 0
    }

    /// 单键组合态下的「一简次选」：`d;` → 打。
    ///
    /// 只认**恰好一个字母**，并且只在双拼下：全拼里一个字母后面还能跟分隔符
    /// （`xi'an` 这类），分号键不能挪作他用。双拼恰好相反——`can_insert_sep`
    /// 要求断在完整音节（2 键）之后，所以单键后面的分号本来就被吞掉，
    /// 这个键位是空的，正好接小鹤的次选键。
    fn brief_alt(code: &str) -> Option<&'static str> {
        if config::pinyin_mode() {
            return None;
        }
        crate::brief::alt_for(code)
    }

    /// 重新查候选并回到第一页第一项
    /// 当前分词段正在用的形码：没开形码态、或还没打形码时是空串。
    ///
    /// 抽成函数是为了让 `refresh` 和 `confirm_segment` **问同一个问题**。这两处一旦
    /// 各写一遍，迟早出现「显示的候选和空格上屏的字不是同一个」。
    fn segment_assist(&self) -> String {
        if self.assist_active.get() {
            self.assist.borrow().clone()
        } else {
            String::new()
        }
    }

    fn refresh(&self) {
        // 分词模式：候选就是当前这一段的
        if !self.segments.borrow().is_empty() {
            let idx = self.seg_idx.get().min(self.segments.borrow().len() - 1);
            let code = self.segments.borrow()[idx].code.clone();
            let word = self.segments.borrow()[idx].word.clone();
            // 形码态：候选是「这一段 + 已打的形码」筛出来的。没开形码态时走原路，
            // 行为一个字都不该变。
            let assist = self.segment_assist();
            let list = if assist.is_empty() {
                FeiheTextService::lookup_any(&code, CANDIDATE_LIMIT)
            } else {
                FeiheTextService::lookup_any_filtered(
                    &code,
                    &assist,
                    config::get().assist_mode,
                    CANDIDATE_LIMIT,
                )
            };
            // 选中项对齐到这一段当前选中的词，左右移动时不会跳回第一项。
            // 页号也要跟着算出来：`sel` 可能落在第二页（「鹤」在 `he` 的第 12 位），
            // 只把 `selected` 设成 12 会让高亮框跑到页外，翻页也从错的页起翻。
            let sel = list.iter().position(|w| **w == word).unwrap_or(0);
            self.candidates.borrow_mut().clone_from(&list);
            self.selected.set(sel % candidate::PAGE_SIZE);
            self.page.set(sel / candidate::PAGE_SIZE);
            // 摊开状态也归零：上一轮按 `=` 摊成 5 行，换段 / 换编码之后候选已经
            // 全变了，还留着摊开的话窗口一开就是 5 行、活动页压在最底下，用户看到
            // 的是「候选窗停在第 5 行」，要按好几次 `-` 才收得回第一行。
            self.expanded.set(false);
            return;
        }

        let code = self.code.borrow().clone();

        // 快捷输入：`\rq` 这类，不走词库
        if let Some(key) = code.strip_prefix(quick::PREFIX) {
            let list = FeiheTextService::quick_list(key, config::get().fullwidth);
            self.candidates.borrow_mut().clone_from(&list);
            self.selected.set(0);
            self.page.set(0);
            return;
        }

        // 手动分隔符只影响切分，查询时要去掉：`ni'hao` 和 `nihao` 查同一批候选
        let query = FeiheTextService::query_code(&code);
        let query: &str = query.as_ref();

        // 新敲的字母 = 新一轮找字：收起摊开的多行、回到第一行。不然上一轮翻到
        // 6 行开外再打字，候选窗还停在原地，得按好几下 `-` 才回得来。
        // （翻页本身走 turn_page，不经过这里，所以「翻着看」不受影响。）
        self.expanded.set(false);

        let assist_prefix = self.assist.borrow().clone();
        let mode = config::get().assist_mode;
        let limit = CANDIDATE_LIMIT;
        let mut list = if config::pinyin_mode() {
            // 全拼模式：前缀是「全拼去掉空格」的串（nihao），走另一套索引
            dict::lookup_pinyin_filtered(query, &assist_prefix, mode, limit)
        } else if assist_prefix.is_empty() {
            dict::lookup(query, limit)
        } else {
            dict::lookup_filtered(query, &assist_prefix, mode, limit)
        };

        // 错音容错：用户按「这个字的默认读音」打多音字词时（`zhongqing` 想打「重庆」），
        // 词库里那条词条挂在 chóng 下，正常查询永远出不来，用户只会以为没这个词。
        // `hint` 表里存了这些词的默认读音码，命中就**追加到末尾**——不抢任何正常
        // 候选的位置，因为撞码的 142 个变体（`zhongqing` 本来就有「钟情」）里，
        // 排在前面的一定是用户真正想要的。
        //
        // 带辅助码时不追加：辅助码是按**首字读音**算的，错音词的首字读音本来就不同，
        // 硬塞进来等于把用户刚做的那道筛选当没发生。
        if assist_prefix.is_empty() {
            FeiheTextService::append_wrong_reading(&mut list, query, config::pinyin_mode());
            // 全拼次优切分候选（xian → 西安）：插到第一候选之后，与手机端共用 core
            // 一份真值。以「错音容错之后、降级流之前」的 list 为去重基准，取词频最高
            // 的前 3 条插到 [1]，保住第一候选（退格拆字判据只看它）。只在全拼生效。
            if config::pinyin_mode() {
                let alt = feihe_core::dict::alt_split_candidates(
                    query,
                    true,
                    &list,
                    3usize.min(limit),
                );
                if !alt.is_empty() {
                    list.splice(1..1, alt);
                }
            }
            // 候选降级流：词翻完之后接「整句拆字 + 首音节全部候选字」，
            // 一路翻页就能从词走到字，不用反复退格拆码（对齐搜狗 / 豆包手感）。
            // 与手机端共用 core 的 fallback_candidates 一份真值——同一串码两端
            // 翻出来的降级候选必须一模一样。
            let extra = feihe_core::dict::fallback_candidates(
                query,
                config::pinyin_mode(),
                &list,
                limit,
            );
            list.extend(extra);
        }

        self.candidates.borrow_mut().clone_from(&list);
        self.selected.set(0);
        self.page.set(0);
    }

    /// 退格该不该进逐字（纯函数，`self` 里有 COM 句柄，测试造不出来）。
    ///
    /// 见 `backspace_into_segments` 的说明：判据是「第一候选是多字词」。
    fn backspace_splits(cands: &[Cow<'static, str>]) -> bool {
        match cands.first() {
            // 还没打完 / 查不到：退格就是删字母
            None => false,
            // 整串只有一个候选，且它是个词 → 这个码被一个词占满
            Some(_) if cands.len() == 1 => true,
            // 多候选时只看第一条：上屏结果是个词（xrji → 璇玑）才进逐字；
            // 是单字（de → 的）说明这码本来就是「一堆同码字」，退格不该劫持。
            Some(first) => {
                first.chars().count() >= 2
                    && first.chars().all(|c| !c.is_ascii_alphanumeric())
            }
        }
    }

    /// 组合串显示内容。
    ///
    /// 分词模式下把每一段已选的词拼起来，当前段用 `[]` 括住——这样用户能从
    /// 组合串直接看出光标在哪一段、前后段选了什么。
    fn composition_text(&self) -> String {
        if !self.segments.borrow().is_empty() {
            let segs = self.segments.borrow();
            let cur = self.seg_idx.get().min(segs.len() - 1);
            let mut s = String::new();
            for (i, seg) in segs.iter().enumerate() {
                // 组合串要显示「将来会写进文档的样子」，否则开了繁体之后
                // 预览是简体、上屏是繁体，看着像 bug
                //
                // 空词段显示**它的码**：前缀候选落进来的第一段之后，剩下的码如果
                // 切不成词（还差半个音节、或词库里没有能对齐的段），就只剩下这一种
                // 段。渲染成空白的话，用户点了「学」就看不见后面还剩什么，
                // 和「拼音丢了」是同一个体感——这正是要修的那个报障。
                let word = FeiheTextService::segment_display(seg);
                if i == cur {
                    s.push('[');
                    s.push_str(&word);
                    // 形码态下把已打的形码一起显示（空的显示 `_` 当光标），
                    // 用户才知道按键吃进去了、还差几键。
                    if self.assist_active.get() {
                        let a = self.assist.borrow();
                        s.push(' ');
                        if a.is_empty() {
                            s.push('_');
                        } else {
                            s.push_str(&a);
                        }
                    }
                    s.push(']');
                } else {
                    s.push_str(&word);
                }
            }
            s.push_str(&self.no_popup_hint());
            return s;
        }
        let code = self.code.borrow();
        let assist = self.assist.borrow();
        let mut s = if assist.is_empty() {
            code.clone()
        } else {
            format!("{code} {assist}")
        };
        s.push_str(&self.no_popup_hint());
        s
    }

    /// 不弹窗模式下，把当前这一页的候选拼到组合串后面。
    ///
    /// 为什么必须这么做：候选窗不弹了，用户就只剩「空格上屏第一候选」这一条路。
    /// 双拼同码字多（`de` 有几十个），看不见候选等于盲打——那还不如不用。
    /// 组合串是**宿主自己画在文档里的**，全屏游戏里通常仍能显示，所以把候选塞
    /// 进去是这条路下唯一还能给用户看的通道。
    ///
    /// 两种情况返回空串：开关没开；或者宿主已经接管了候选绘制（真 UILess）——
    /// 后者宿主自己会画一份，再塞进组合串就成了两份。
    fn no_popup_hint(&self) -> String {
        if self.ui_less.get() || !config::no_popup() {
            return String::new();
        }
        let cands = self.candidates.borrow();
        FeiheTextService::format_candidates(&cands, self.page.get())
    }

    /// 把一页候选拼成 `  1.你好 2.拟好 3.你号` 这样的尾部提示。
    ///
    /// 抽成纯函数才能单测——`no_popup_hint` 要 `&self`，而 `self` 里有 COM 句柄，
    /// 测试进程里造不出来。
    fn format_candidates(cands: &[Cow<'static, str>], page: usize) -> String {
        if cands.is_empty() {
            return String::new();
        }
        let start = page * candidate::PAGE_SIZE;
        let mut s = String::from("  ");
        for (i, w) in cands
            .iter()
            .skip(start)
            .take(candidate::PAGE_SIZE)
            .enumerate()
        {
            if i > 0 {
                s.push(' ');
            }
            s.push_str(&format!("{}.{}", i + 1, crate::zhconv::apply(w)));
        }
        s
    }

        // 当前选中的词；没有候选时退化成原始双拼码（保证空格能原样上屏）
        fn current_word(&self) -> String {
            // 分词模式：返回当前段已选的词
            if !self.segments.borrow().is_empty() {
                let segs = self.segments.borrow();
                let i = self.seg_idx.get().min(segs.len() - 1);
                if !segs[i].word.is_empty() {
                    return segs[i].word.clone();
                }
            }
            let idx = self.page.get() * candidate::PAGE_SIZE + self.selected.get();
            self.candidates
                .borrow()
                .get(idx)
                .map(|s| s.to_string())
                .unwrap_or_else(|| FeiheTextService::query_code(&self.code.borrow()).into_owned())
        }

}

// 以下方法需要 `self` 的 COM 接口（用来创建 ITfEditSession / ITfCompositionSink），
// 只能定义在 #[implement] 生成的 FeiheTextService_Impl 上。
impl FeiheTextService_Impl {
    fn start_composition(&self) {
        let code = self.code.borrow().clone();
        // 兜底：组合串只允许当前模式的编码键。万一有控制字符漏进来（例如宿主直接调
        // OnKeyDown 送来了 Ctrl / 退格），宁可不组合，也绝不写进文档。
        if code.is_empty() || !FeiheTextService::code_allowed(&code) {
            // 这里清掉编码就等于「键没了」：编码不合法时组合串开不起来，用户看到
            // 文档里什么都没多。记一笔才能和「宿主根本没派发」区分开。
            crate::dlog_change!(
                KEY_REFUSE,
                41,
                "组合串编码不合法，丢弃（fg={} code={}）",
                crate::diag::fg_class(),
                self.code.borrow()
            );
            self.clear_state();
            return;
        }
        self.pending_op.borrow_mut().replace(EditOp::Start);
        self.request_edit_session();
    }

    fn update_composition(&self) {
        let text = self.composition_text();
        self.pending_op.borrow_mut().replace(EditOp::Update(text));
        self.request_edit_session();
    }

    /// Shift 按住期间按下别的键 → 记成组合键，抬起时不切中英
    fn note_shift_combo(&self, vk: u8) {
        if !FeiheTextService::is_shift(vk) && FeiheTextService::shift_down() {
            self.shift_used.set(true);
        }
    }

    /// 切中英：改状态、把没上屏的组合串提交掉、重绘浮窗。
    ///
    /// 手上还有拼音串时，**按回车的语义原样上屏**（`commit_raw`），不是「提交选中的
    /// 候选」。用户按 Shift 想的是「别猜了，我就要这串字母」；「选第一个候选」是空格
    /// 的事，两者混了会让「Shift 上屏」变成「Shift 帮我选词」。
    ///
    /// 于是单击 Shift 一举两得：拼音上屏 + 切到英文，正是用户要的一键两用。
    fn toggle_chinese(&self) {
        // 联想窗还开着就先收掉（联想态本来就没有输入状态，收窗不动文档）
        self.dismiss_suggestion();
        if !self.segments.borrow().is_empty() {
            // 分词态和回车一样：已选中的段保留汉字，其余原样上屏
            self.commit_raw_segments("");
        } else if self.is_composing() {
            self.commit_raw();
        }
        let next = !insert::chinese();
        insert::set_chinese(next);
        statusbar::repaint();
    }

    fn commit_current(&self) {
        self.commit_with("");
    }

    /// 直接上屏一段文本，**不经过候选列表**。
    ///
    /// 一简次选 `d;` 用它：要出什么由键位决定，跟候选里选中的那个没关系。
    /// 别拿 `commit_with` 顶替——那个是「当前候选 + 后缀」，会拼出「的打」。
    fn commit_literal(&self, text: &str) {
        let code = FeiheTextService::query_code(&self.code.borrow()).into_owned();
        crate::freq::bump(&code, text);
        self.pending_op
            .borrow_mut()
            .replace(EditOp::Commit(text.to_string()));
        self.request_edit_session();
        self.clear_state();
        // 必须在 `clear_state()` **之后**：它会清掉 `candidates` 并收窗，
        // 联想要在那之后再摆出来，否则刚设置就被清空。
        self.after_commit(text);
    }

    /// 选中第 `idx` 个联想词：上屏它，并且**不再往下联想**。
    ///
    /// 连续联想（选完再给下一个）在搜狗里是可配的，默认只跳一次。这里跟默认走：
    /// 一直追着给词会让人怀疑输入法在替自己写句子，而且一跳一跳地打断打字节奏。
    ///
    /// 放在 `_Impl` 里是因为要 `request_edit_session()`——那个方法在实现体上，
    /// `FeiheTextService` 那一侧调不到。
    fn pick_suggestion(&self, idx: usize) {
        let Some(word) = self.candidates.borrow().get(idx).map(|s| s.to_string()) else {
            self.dismiss_suggestion();
            return;
        };
        self.suggesting.set(false);
        self.candidates.borrow_mut().clear();
        self.hide_candidates();
        // 用户选了联想词 = 又产生了一对（上一个词, 这个词），要学
        if let Some(prev) = self.last_word.borrow().clone() {
            crate::next::record(&prev, &word);
        }
        self.last_word.borrow_mut().replace(word.clone());
        self.pending_op.borrow_mut().replace(EditOp::Insert(word));
        self.request_edit_session();
    }

    /// 提交当前候选，并在后面粘上一段文本（通常是全角标点）。
    ///
    /// 必须合成**一个** `EditOp`：`pending_op` 只有一个槽位，连着发 `Commit` 和
    /// `Insert` 会把前一个冲掉，结果是字没上屏、只剩标点。
    fn commit_with(&self, suffix: &str) {
        // 空格 / 标点是「选当前候选」的另一种按法，前缀候选同样只吃自己那段码。
        // 已经进了逐段态（或整串候选）就不必再判一次，`start_segments_from_prefix`
        // 自己在第一行挡住。
        if self.start_segments_from_prefix(&self.current_word()) {
            if !suffix.is_empty() {
                self.commit_segments(suffix);
            }
            return;
        }
        let word = self.current_word();
        if tracing() {
            crate::dlog!(
                "commit_with: code={:?} -> {:?} suffix={:?} fg={}",
                self.code.borrow(),
                word,
                suffix,
                crate::diag::fg_class()
            );
        }
        // 学的是「拼上标点之前」的那个词。晚一步就会把「你好，」当成一个词记进去，
        // 而候选里永远不会有带标点的词，这条记录等于白存。
        // 码一起带上：同一个词在不同码下的次数要分开算（多音字）。
        // 必须用 `query_code`（去掉手动分隔符）：排序那边是按去分隔符的码查的，
        // 这里留个 `ni'hao` 就永远对不上，那条学习记录等于白记。
        let code = FeiheTextService::query_code(&self.code.borrow()).into_owned();
        // 快捷输入 / 计算的候选是现场生成的串（「2026年10月28日」「3」），学它没有
        // 意义——码是 `/rq`、`/c1+2`，下次也命不中，只会在 `freq.txt` 里堆垃圾。
        if !code.starts_with(quick::PREFIX) {
            crate::freq::bump(&code, &word);
        }
        let mut text = word;
        text.push_str(suffix);
        self.pending_op
            .borrow_mut()
            .replace(EditOp::Commit(text.clone()));
        self.request_edit_session();
        self.clear_state();
        self.after_commit(&text);
    }

    /// 回车：把已经敲进去的编码原样上屏。
    ///
    /// 和空格的区别就在这儿——空格是「选第一个候选」，回车是「我就要这几个字母」。
    /// 快捷输入（`/rq`）例外：`/rq` 本身没有意义，退回第一个候选（当前日期）。
    /// 但**只敲了引导符本身**时又回到「原样上屏」：`/` 现在是引导符，不给这条
    /// 出口的话中文模式下就再也打不出斜杠了。
    fn commit_raw(&self) {
        let code = self.code.borrow().clone();
        let text = if code.starts_with(quick::PREFIX) {
            if code.chars().count() == 1 {
                FeiheTextService::prefix_literal(config::get().fullwidth).to_string()
            } else {
                self.current_word()
            }
        } else {
            // 手动分隔符是打字辅助，不该进文档：`ni'hao` 上屏的是 `nihao`
            FeiheTextService::query_code(&code).into_owned()
        };
        self.pending_op.borrow_mut().replace(EditOp::Commit(text));
        self.request_edit_session();
        self.clear_state();
    }

    fn cancel(&self) {
        self.pending_op.borrow_mut().replace(EditOp::Cancel);
        self.request_edit_session();
        self.clear_state();
    }

    /// 不建组合串，直接在光标处插入文本
    fn insert_direct(&self, text: &str) {
        self.pending_op
            .borrow_mut()
            .replace(EditOp::Insert(text.to_string()));
        self.request_edit_session();
    }

    /// 音节已经打完、但整串一个候选都没有时，切成多段交给用户逐段选。
    ///
    /// **这里绝不上屏。** 早期版本在这条路上加了「拆分上屏」：把左边能匹配的
    /// 部分直接提交、剩下的编码开新一轮。那是替用户做决定——他敲 `viuiq`
    /// 想打「指示器」，屏幕上却凭空出现「只是」，后面的 `qi` 又变成一个新的
    /// 单字组合。用户的原话：「我没有敲空格就不应该上屏任何字或者词」。
    ///
    /// 现在只有显式动作（空格 / 数字 / 回车 / 标点）才会把字写进文档。
    ///
    /// 触发条件：音节完整（双拼偶数长度 / 全拼能切出合法音节）、至少 2 个音节、
    /// 整串候选为空。切不出多段就什么都不做，等用户继续敲或退格。
    fn maybe_split(&self) {
        self.try_segment(&[], false);
    }

    /// 一条候选都没有时试拼写纠错（`/` 开头的快捷输入除外）。
    ///
    /// **放在 `maybe_split` 之后**，顺序不能反。自动分词救的是「词库没这个词，我
    /// 逐字组给你」，纠错救的是「你按错了一个键」——前者覆盖面更广，先让它试。
    /// 反过来的话，任何「词库没收录的两字组合」都会先看到一屏纠错候选，凑不出
    /// 用户真正想要的字（`dict::corrected` 的注释里写了这条的来龙去脉）。
    ///
    /// 只有真的山穷水尽——切不成段、或者切开了某段根本没字——才轮到这里。
    fn try_correction(&self) {
        if !self.is_composing()
            || !self.candidates.borrow().is_empty()
            || !self.segments.borrow().is_empty()
            || self.assist_active.get()
        {
            return;
        }
        let code = self.code.borrow().clone();
        if code.starts_with(quick::PREFIX) {
            return;
        }
        let query = FeiheTextService::query_code(&code);
        let list = dict::corrected(&query, config::pinyin_mode(), CORRECT_LIMIT);
        if list.is_empty() {
            return;
        }
        self.candidates.borrow_mut().clone_from(&list);
        self.selected.set(0);
        self.page.set(0);
        // 不弹窗模式下候选是塞在组合串里的，不刷一次用户什么也看不到
        self.update_composition();
    }

    /// 尝试进入分词模式。成功返回 `true`（已 refresh + 更新组合串）。
    ///
    /// `prev` 是上一轮的分段选择：继续敲字重新分段时，如果某一段的码没变，
    /// 就沿用用户已经选过的词。否则「选完第一段再往下打」会把选择冲掉。
    ///
    /// `force` 只由左右键传 `true`：**整串已经有候选也要进**。为什么必须留这个口子——
    /// 自造词是「整串一个码」，`limkyr` 学会「李明远」之后这个码的候选永远非空，
    /// 老条件就再也进不了分词模式，用户没法在同一个码下再造一个「李明源」。
    /// 自动触发（`maybe_split`）仍然要用非强制版：有候选就该正常选词。
    fn try_segment(&self, prev: &[(String, String, bool)], force: bool) -> bool {
        if self.assist_active.get() {
            return false;
        }
        let code = self.code.borrow().clone();
        if code.starts_with(quick::PREFIX) {
            return false; // 快捷输入不拆
        }
        if !force && !self.candidates.borrow().is_empty() {
            return false; // 有候选，正常走
        }
        let has = |p: &str| FeiheTextService::lookup_any_has(p);
        let codes = FeiheTextService::plan_segments(&code, has);
        if codes.len() < 2 {
            return false;
        }

        let segments: Vec<Segment> = codes
            .iter()
            .enumerate()
            .map(|(i, c)| {
                // 码没变的段沿用上一轮的选择，连同「用户确认过」这个状态一起带过来
                let (word, picked) = match prev.get(i) {
                    Some((pc, w, pk)) if pc == c => (w.clone(), *pk),
                    _ => (
                        FeiheTextService::lookup_any_first(c)
                            .map(|s| s.to_string())
                            .unwrap_or_default(),
                        false,
                    ),
                };
                Segment {
                    code: c.clone(),
                    word,
                    picked,
                }
            })
            .collect();

        let n = segments.len();
        *self.segments.borrow_mut() = segments;
        // 光标留在原来的段上（首次进入是 0），越界就夹到末段
        self.seg_idx.set(self.seg_idx.get().min(n - 1));
        self.refresh();
        self.update_composition();
        true
    }

    /// 退格：整串的**上屏结果已经是一个词**时，不删字母，改成切成段逐字选。
    ///
    /// 这是用户按搜狗手感要求的入口：打 `zuci` 出来「组词」，想再造一个「祖祠」，
    /// 以前只能用 `←` 硬拐进分词模式，退格却是「删一个字母」——一个键干两件事才对。
    ///
    /// ## 判据为什么从「恰好一个候选」放宽
    ///
    /// 原来是「候选恰好 1 条」——那时候选确实只有整串那一个词。但只要用户用这个
    /// 入口造过一个同码词（造过「祖祠」之后 `zuci` 就有两条），或者动态词频把
    /// 同码的别的词顶上来，判据就永远不成立，入口等于消失。用户报的
    /// 「`xrji` 按退格只会少一个字母、候选还是那堆词组」就是这个。
    ///
    /// 现在的判据是**第一候选是不是多字词**：整串的上屏结果是个词（`xrji`→璇玑、
    /// `zuci`→组词），说明这个码是「一个词占着」；第一候选是单字（`de`→的）或
    /// 根本没候选（还没打完）时，退格仍然是删字母——那才是改错的常用场景。
    fn backspace_into_segments(&self) -> bool {
        if !self.segments.borrow().is_empty() {
            return false;
        }
        if !FeiheTextService::backspace_splits(&self.candidates.borrow()) {
            return false;
        }
        if !self.try_segment(&[], true) {
            return false;
        }
        // 从第一个字开始，按顺序往右选
        self.seg_idx.set(0);
        self.refresh();
        self.update_composition();
        true
    }

    /// `←` / `→`：能拆就进分词模式并在段间移动，拆不了才退化成页内移动。
    ///
    /// 这是「用左右键一个字一个字选」的入口，也是**同码第二个自造词唯一能做出来的
    /// 路径**：`limkyr` 已经学会「李明远」之后整串就有候选，`try_segment` 的老条件
    /// （候选为空才拆）永远不成立，用户只能删掉编码重来。所以这里传 `force`。
    ///
    /// 单音节的码（`de`、`ni`）拆不开，原样保留页内移动的老手感：这类码本来
    /// 就没有「哪个字」可选，只有「哪个候选」可选。
    fn arrow_into_segments(&self, delta: isize) -> bool {
        if !self.try_segment(&[], true) {
            return false;
        }
        let n = self.segments.borrow().len() as isize;
        let i = (self.seg_idx.get() as isize + delta).clamp(0, n - 1);
        self.seg_idx.set(i as usize);
        self.refresh();
        self.update_composition();
        true
    }

    /// 分词模式下确认当前段的第 `sel` 个候选，光标后移一段；已经是最后一段就整体上屏。
    ///
    /// `sel` 是**全表下标**（`页号 * PAGE_SIZE + 页内序号`），和 `pick` 一致。
    /// 这里曾经收页内序号，于是分词态翻页后按数字键，命中的永远是第一页那个字：
    /// 用户打 `fwhe` 拆成 `[飞][鹤]`，翻到第二页点「鹤」，上屏的却是第一页的「合」。
    /// 单字（不分词）走 `pick`，那条路径一直是对的，所以 bug 只在组词时出现。
    fn confirm_segment(&self, sel: usize) {
        let n = self.segments.borrow().len();
        if n == 0 {
            return;
        }
        let idx = self.seg_idx.get().min(n - 1);
        let assist = self.segment_assist();
        let word = {
            let segs = self.segments.borrow();
            // **必须和 refresh 用同一份筛选结果**：辅助码态下候选条显示的是筛过的
            // 列表，这里若按未筛选的列表取第 N 个，空格会把「另一个字」上屏——而且
            // 用户很难复现（同一个空格，有时对有时错）。
            let list = if assist.is_empty() {
                FeiheTextService::lookup_any(&segs[idx].code, CANDIDATE_LIMIT)
            } else {
                FeiheTextService::lookup_any_filtered(
                    &segs[idx].code,
                    &assist,
                    config::get().assist_mode,
                    CANDIDATE_LIMIT,
                )
            };
            list.get(sel)
                .or_else(|| list.first())
                .map(|s| s.to_string())
        };
        let Some(word) = word else {
            // 这一段一个候选都没有——前缀候选后面剩下**半个音节**时就是这样
            // （`xtxirfhenwr` 少打一键，点「学习」，余码 `rfhenwr` 拆不出整音节）。
            // 这里绝不能默默 `return`：空格就成了死键，用户按下去什么都不发生，
            // 只能靠回车才发现「原来要按回车」。按「确认到底」处理，和回车同义。
            self.commit_segments("");
            return;
        };
        {
            let mut segs = self.segments.borrow_mut();
            segs[idx].word = word;
            // 用户按了空格/数字，这一段就是他明确要的字
            segs[idx].picked = true;
        }

        if idx + 1 < n {
            self.seg_idx.set(idx + 1);
            // 形码属于**上一段**：下一段从空形码开始等输入，但「形码态」本身保持
            // ——造词时一段一段筛，不用每段重新按 Tab。
            self.assist.borrow_mut().clear();
            self.refresh();
            // 换到下一段 = 重新挑这个字，候选窗该从第一行开始。`refresh` 会把
            // 页对齐到这一段「已选的词」上，那个词可能是自动分段时给的靠后候选，
            // 于是窗口一开就在后面几页——用户得按好几次 `-` 才回到第一行。
            self.page.set(0);
            self.selected.set(0);
            self.update_composition();
        } else {
            self.commit_segments("");
        }
    }

    /// 把「用户逐段拼出来的词」记成自造词（`phrase` 模块）。
    ///
    /// 场景：词库里没有的词（人名、公司名），用户把一长串编码切开、一段一段选字
    /// 拼出来。这个词只活到这次上屏为止——下一次敲同样的码，词库还是不认识它，
    /// 用户看到的就是「我刚组出来的词怎么又没了」。
    ///
    /// 下面四个判断都是为了**不记垃圾**，缺一个就会开始往表里灌废话：
    /// 1. 至少两段——单字不叫「组词」，单字的排序已经由动态词频管了
    /// 2. 每段都真有词——空段是 `merge_segments` 兜底时塞的段码，不是用户选的
    /// 3. 段码拼起来等于用户敲的那串——中途改过编码的话，码和词已经对不上了
    /// 4. 词库里本来就有这个词就跳过——自动切分沿用默认候选时不该记重复数据
    ///
    /// 全拼从词库反查（词库存的就是全拼），**任何一段查不到就整体放弃**：
    /// 拿不到可靠的全拼，这个词在换方案、开全拼模式之后就再也打不出来，
    /// 记了反而更糟（用户以为记下了）。
    fn remember_phrase(&self) {
        if !config::get().learn {
            return;
        }
        let code = FeiheTextService::query_code(&self.code.borrow()).into_owned();
        let mode = config::pinyin_mode();
        let segs = self.segments.borrow();
        if let Some((word, py)) =
            FeiheTextService::compose_phrase(&segs, &code, |c, w| dict::pinyin_of(c, w, mode))
        {
            crate::phrase::learn(&word, &py);
            // 顺手记一次词频，让自造词和词库候选进同一个排序（见 `dict::search`）。
            // 不记的话，刚造的词是 0 次，只和「同样 0 次的词库候选」打平，而平局是
            // 词库先来——用户造完立刻敲同一个码，第一位可能还是那个同音的旧词。
            crate::freq::bump(&code, &word);
        }
    }

    /// 回车 / 拼音串末尾跟标点：上屏字母而不是候选（见 `raw_text`）。
    fn commit_raw_segments(&self, suffix: &str) {
        let mut text = {
            let segs = self.segments.borrow();
            FeiheTextService::raw_text(&segs)
        };
        // 确认过的段是用户明确选的词，词频照记；字母部分没有词可记，
        // 也不该进自造词表——那是一串英文，不是词。
        {
            let segs = self.segments.borrow();
            for s in segs.iter().filter(|s| s.picked && !s.word.is_empty()) {
                crate::freq::bump(&s.code, &s.word);
            }
        }
        text.push_str(suffix);
        self.segments.borrow_mut().clear();
        self.seg_idx.set(0);
        if text.is_empty() {
            self.cancel();
            return;
        }
        self.pending_op.borrow_mut().replace(EditOp::Commit(text));
        self.request_edit_session();
        self.clear_state();
    }

    /// 分词模式整体上屏：把所有段已选的词拼起来提交。
    ///
    /// 空段兜底交给 `merge_segments`。`suffix` 用来粘全角标点——必须和正文合成
    /// 一个 `EditOp`，否则标点会把正文那个待处理的 op 冲掉。
    fn commit_segments(&self, suffix: &str) {
        // 逐段学：分词上屏是「用户一段一段选出来的」，每一段都是明确的选择。
        // 必须在 merge 之前学——merge 出来的是整串（「指示器」），
        // 而候选是按段（「指示」+「器」）出来的，学整串没有下次能被命中的机会。
        {
            let segs = self.segments.borrow();
            for s in segs.iter() {
                crate::freq::bump(&s.code, &s.word);
            }
        }
        // 整串记成自造词：下次同样的码打满就直接出这个词，不用再拆一遍。
        // 放在逐段 bump 之后：`remember_phrase` 要读 segments，不能和上面的
        // 借用嵌套（它会再借一次 RefCell，同线程重入会 panic）。
        self.remember_phrase();
        let mut text = FeiheTextService::merge_segments(&self.segments.borrow());
        text.push_str(suffix);
        self.segments.borrow_mut().clear();
        self.seg_idx.set(0);
        if text.is_empty() {
            self.cancel();
            return;
        }
        self.pending_op
            .borrow_mut()
            .replace(EditOp::Commit(text.clone()));
        self.request_edit_session();
        self.clear_state();
        self.after_commit(&text);
    }

    /// 退出分词模式，并退掉编码末尾的一个音节。
    fn exit_segment_mode(&self) {
        self.segments.borrow_mut().clear();
        self.seg_idx.set(0);
        // 退出分词就别留着形码态了：回到普通态后它的语义变成了「筛整个编码」，
        // 用户刚才打的形码属于被拆掉的那一段，留着只会筛出一片空白。
        self.assist_active.set(false);
        self.assist.borrow_mut().clear();
        self.pop_syllable();
    }

    /// 删掉编码末尾的一个完整音节，然后重新查候选。
    fn pop_syllable(&self) {
        let empty = {
            let mut code = self.code.borrow_mut();
            let next = FeiheTextService::drop_last_syllable(&code);
            *code = next;
            code.is_empty()
        };
        if empty {
            self.cancel();
        } else {
            self.refresh();
            self.update_composition();
        }
    }

    /// 分词模式下的退格：先「拆词」，拆不动再退一个音节。
    ///
    /// 搜狗那套手感的核心就是这一层：自动组出来的词不是你要的，按退格把它拆回
    /// 单个字，候选窗立刻变成这一段第一个字的候选，选完自动跳到下一个字——
    /// 于是「词库里没有的词」也能一个字一个字拼出来。
    ///
    /// 退格永远不丢编码（除非整串退空）：`limkyr` 退一次变 `[李][明]远`，
    /// 再退才删掉 `yr` 变 `limk`（李明）。
    fn segment_backspace(&self) {
        let idx = {
            let n = self.segments.borrow().len();
            if n == 0 {
                return;
            }
            self.seg_idx.get().min(n - 1)
        };
        let target = FeiheTextService::pick_expand_target(&self.segments.borrow(), idx);
        if let Some(t) = target {
            FeiheTextService::expand_segment(&mut self.segments.borrow_mut(), t);
            // 光标停在拆出来的第一段，从这个字开始往右重选
            self.seg_idx.set(t);
            self.refresh();
            self.update_composition();
            return;
        }
        // 全是单字了，再退就是删掉最后一个音节，回到「整串有候选」的普通态
        self.exit_segment_mode();
    }

    /// 分词模式的按键处理。`←`/`→` 移段，`↑`/`↓` 和 `-`/`=` 翻页，数字选词，
    /// 空格确认，回车上屏，退格拆词（拆不动再退音节），编码键延长编码并重新分段，
    /// 标点等其他键整体上屏后原样交给应用。
    fn on_segment_key(&self, vk: u8) -> Result<BOOL> {
        let n = self.segments.borrow().len();
        // 翻页：分词模式下候选是「当前这一段」的，翻的就是它的页
        if let Some(turned) = self.handle_page_key(vk) {
            if turned && config::no_popup() {
                self.update_composition();
            }
            return Ok(BOOL::from(true));
        }
        match vk {
            // Tab：给**当前这一段**开形码。分词态每段就是一个完整音节，正好是辅助码
            // 能筛的形态；开了之后一直保持，造词时一段一段筛，不用每段重按。
            // 辅助码方案关掉时不动：照旧整体上屏，把 Tab 还给应用。
            0x09 => {
                let mode = config::get().assist_mode;
                if mode == AssistMode::Off {
                    self.commit_segments("");
                    return Ok(BOOL::from(false));
                }
                let next = !self.assist_active.get();
                self.assist_active.set(next);
                // 用户亲手按的 Tab：这条形码是他的本意，不许自动撤销
                self.assist_auto.set(false);
                self.assist.borrow_mut().clear();
                self.refresh();
                self.update_composition();
                Ok(BOOL::from(true))
            }
            // 左：光标移到上一段
            0x25 => {
                let i = self.seg_idx.get();
                if i > 0 {
                    self.seg_idx.set(i - 1);
                    // 形码属于上一段，换段就清掉（态本身保持）
                    self.assist.borrow_mut().clear();
                    self.refresh();
                    self.update_composition();
                }
                Ok(BOOL::from(true))
            }
            // 右：光标移到下一段
            0x27 => {
                let i = self.seg_idx.get();
                if i + 1 < n {
                    self.seg_idx.set(i + 1);
                    self.assist.borrow_mut().clear();
                    self.refresh();
                    self.update_composition();
                }
                Ok(BOOL::from(true))
            }
            // 空格：确认当前段**高亮**的那个候选（和普通态 `commit_current` 同义）
            0x20 => {
                self.confirm_segment(self.page.get() * candidate::PAGE_SIZE + self.selected.get());
                Ok(BOOL::from(true))
            }
            // 回车：原样上屏字母，和普通组合态一个语义
            0x0D => {
                self.commit_raw_segments("");
                Ok(BOOL::from(true))
            }
            // 1-9：选当前段第 n 个候选（翻过页就要带上页偏移）
            // Shift 组合不算选词，见 `select_digit`。
            v if FeiheTextService::select_digit(
                v,
                FeiheTextService::shift_down(),
                FeiheTextService::layout_shift_char_is,
            )
            .is_some() =>
            {
                self.confirm_segment(
                    self.page.get() * candidate::PAGE_SIZE + (vk - 0x30) as usize - 1,
                );
                Ok(BOOL::from(true))
            }
            // 退格：形码态下先删形码（一格一格），删空之后再按一次退出形码态；
            // 不在形码态时才是原来的「先拆词、拆不动退音节」。
            0x08 => {
                if self.assist_active.get() {
                    let popped = { self.assist.borrow_mut().pop().is_some() };
                    if popped {
                        self.refresh();
                        self.update_composition();
                        return Ok(BOOL::from(true));
                    }
                    self.assist_active.set(false);
                    self.refresh();
                    self.update_composition();
                    return Ok(BOOL::from(true));
                }
                self.segment_backspace();
                Ok(BOOL::from(true))
            }
            0x1B => {
                self.cancel();
                Ok(BOOL::from(true))
            }
            // 编码键：接着往下打就**延长编码、重新分段**，不能整体上屏。
            //
            // 这是长句输入的关键：用户打「指示器」+「在哪」会一路敲 `viuiqizdnc`，
            // 中途进来分词模式后如果按老逻辑「先整体上屏再把键交给应用」，
            // 屏幕上就会凭空出现半句话，后面那个字母还会被当成普通字符插进去。
            v if FeiheTextService::is_code_key(v) => {
                let Some(ch) = FeiheTextService::code_char(v) else {
                    return Ok(BOOL::from(true));
                };
                // 形码态：字母归形码，不延长编码。打满之后多按的键**直接吞掉**——
                // 放它去延长编码会重新分段，刚筛出来的那一段就没了。
                if self.assist_active.get() {
                    if ch == FeiheTextService::SEP || ch == quick::PREFIX {
                        return Ok(BOOL::from(true));
                    }
                    let max = config::get().assist_mode.max_keys();
                    let full = { self.assist.borrow().chars().count() >= max };
                    if full {
                        return Ok(BOOL::from(true));
                    }
                    self.assist.borrow_mut().push(ch);
                    self.refresh();
                    self.update_composition();
                    return Ok(BOOL::from(true));
                }
                // 分词态里按 `/` 同理：它不是引导符（编码非空），是标点。
                // 以前这条分支会把它当成编码键 push 进去，`de` 变 `de/`、
                // 候选整列清空，用户还得退格才能继续。
                if ch == quick::PREFIX {
                    if let Some(p) = FeiheTextService::chinese_punct_for(v) {
                        let punct = self.resolve_punct(p);
                        self.commit_segments(punct);
                        return Ok(BOOL::from(true));
                    }
                    self.commit_segments("");
                    return Ok(BOOL::from(false));
                }
                if ch == FeiheTextService::SEP
                    && !FeiheTextService::can_insert_sep(&self.code.borrow())
                {
                    return Ok(BOOL::from(true));
                }
                // 记下已选的词，重新分段时码没变的段沿用
                let prev: Vec<(String, String, bool)> = self
                    .segments
                    .borrow()
                    .iter()
                    .map(|s| (s.code.clone(), s.word.clone(), s.picked))
                    .collect();

                self.code.borrow_mut().push(ch);
                self.segments.borrow_mut().clear();
                self.refresh();
                // 新编码可能整串就有候选了（或音节还没打完），那就退出分词模式
                if self.try_segment(&prev, false) {
                    // 焦点跟到**新打出来的最后一段**上。停在旧段的话，候选窗会对齐
                    // 到旧段已选的词——那个词可能是翻了很多页才选中的，表现就是
                    // 「打了新字母，候选窗还停在 6 行开外，要按好几下 - 才回第一行」。
                    let n = self.segments.borrow().len();
                    self.seg_idx.set(n.saturating_sub(1));
                    self.expanded.set(false);
                    self.refresh();
                    // 新字母 = 新一轮找字：页和选中项都归零
                    self.page.set(0);
                    self.selected.set(0);
                }
                self.update_composition();
                Ok(BOOL::from(true))
            }
            // 其他键（标点、Tab 之类）：整体上屏，键再交给应用。
            // 标点上屏是主流输入法的通行做法，也是长句的自然结束方式。
            // 全角标点自己粘上去并吞键，理由同普通组合态。
            _ => {
                if let Some(p) = FeiheTextService::chinese_punct_for(vk) {
                    let punct = self.resolve_punct(p);
                    // 有段根本选不出字（音节不像拼音，多半是在打英文）→ 整体上屏
                    // 会拼出「面ap，」这种东西，按字母上屏才对。
                    let has_letters = self.segments.borrow().iter().any(|s| s.word.is_empty());
                    if has_letters {
                        self.commit_raw_segments(punct);
                    } else {
                        self.commit_segments(punct);
                    }
                    return Ok(BOOL::from(true));
                }
                self.commit_segments("");
                Ok(BOOL::from(false))
            }
        }
    }

    fn backspace(&self) {
        // 辅助码态：先删辅助码，删空后退回双拼码
        if self.assist_active.get() {
            let empty = {
                let mut a = self.assist.borrow_mut();
                a.pop();
                a.is_empty()
            };
            if empty {
                self.assist_active.set(false);
                // 用户把这键退了，说明他不是要辅助码（`ddj` 想打「代价」）。
                // 记下来，等他重新敲 `j` 时别再自动拆一次，否则按几次退格都白搭。
                self.assist_direct_denied.set(true);
            }
            self.refresh();
            self.update_composition();
            return;
        }
        // 整串唯一命中一个词：退格不删字母，改成逐字选（再造一个同码词）
        if self.backspace_into_segments() {
            return;
        }
        let empty = {
            let mut c = self.code.borrow_mut();
            c.pop();
            c.is_empty()
        };
        if empty {
            self.cancel();
        } else {
            self.refresh();
            self.update_composition();
        }
    }

    /// 数字键选词（n 从 1 开始，**活动页**内）
    fn pick(&self, n: usize) {
        self.pick_index(self.page.get() * candidate::PAGE_SIZE + (n - 1));
    }

    /// 候选只覆盖输入的**前半段**码时，不整串上屏，把剩下的码留成逐段态继续打。
    ///
    /// ## 这是 Rime 的 `Candidate::end()` 语义
    ///
    /// librime 那边每条候选都记着自己在输入里**结束于哪一键**（`Phrase(start_, end_, ...)`），
    /// 点它就只消耗到那个位置（`ConcreteEngine::OnSelect`：`seg.end == input.length()`
    /// 才算打完，否则 `composition().Forward()` 继续组）。所以打 `nihao` 时点「你」
    /// 留下 `hao`、点「你好」才整串收工。
    ///
    /// 飞鹤以前每条候选都按整串处理（那时候候选里确实只有整条），没有这个语义；
    /// 一旦把**前缀词**列进候选轴（`dict::prefix_phrases`，用户的现场：
    /// `xtxirfhenwrs` 出「学习任何内容 / 学习 / 学」），选「学」就必须只吃两键，
    /// 否则症状正是用户报的「选了一个字，其余拼音全没了」。
    ///
    /// ## 为什么落到「逐段态」而不是「上屏 + 重新开组合串」
    ///
    /// TSF 的组合串是一个**文档区间**，往里插字只能结束它（`EndComposition`），
    /// 想接着组合就得在同一把按键里重开一个新的——那条路要跨两次编辑会话，
    /// 宿主中途取消一次就丢字。逐段态本来就有「已选段 + 待选段」这套状态，
    /// 组合串一直活着，上屏推迟到用户确认到最后一段（`commit_segments`），
    /// 一条既有路径就够了。`picked = true` 保证中途按**回车**时这一段仍是汉字
    /// （`raw_text` 的语义：选过的段不还原成字母）。
    ///
    /// 返回 `true` = 已接管（组合串、候选、页号都更新了），调用方不要再上屏。
    fn start_segments_from_prefix(&self, word: &str) -> bool {
        // 逐段态自己有另一套确认流程（`confirm_segment`）；形码态筛的是整串；
        // 全拼模式的码不是双拼码（`consumed_len` 查的是双拼索引，问不出答案）。
        if !self.segments.borrow().is_empty() || self.assist_active.get() || config::pinyin_mode() {
            return false;
        }
        let raw = self.code.borrow().clone();
        if raw.is_empty() || raw.starts_with(quick::PREFIX) {
            return false;
        }
        let query = FeiheTextService::query_code(&raw).into_owned();
        let consumed = dict::consumed_len(&query, word);
        // 吃掉整串（普通候选，绝大多数）或者一看到底也认不出（自造词、错音提示词）
        // → 保持原来的整串上屏。**这条判断是回归保险**：只有真·前缀候选才走新路。
        if consumed == 0 || consumed >= query.len() {
            return false;
        }
        let rest = query[consumed..].to_string();
        let has = |p: &str| FeiheTextService::lookup_any_has(p);
        let segs = FeiheTextService::prefix_segments(
            &query,
            consumed,
            word,
            FeiheTextService::plan_segments(&rest, has),
            |c| FeiheTextService::lookup_any_first(c).map(|s| s.to_string()),
        );

        let n = segs.len();
        *self.segments.borrow_mut() = segs;
        // 焦点落在「剩下的码」的第一段上：用户点了「学」，接着要选的是后面那个词。
        self.seg_idx.set(1.min(n - 1));
        self.assist.borrow_mut().clear();
        self.refresh();
        self.page.set(0);
        self.selected.set(0);
        self.update_composition();
        self.show_candidates();
        true
    }

    /// 按**全表下标**上屏。多行摊开时鼠标可能点的是任意可见页里的项，
    /// 所以鼠标路径必须能直接指定全表下标，不能再假设「点的都在当前页」。
    fn pick_index(&self, idx: usize) {
        let word = self.candidates.borrow().get(idx).map(|s| s.to_string());
        match word {
            Some(w) => {
                // 前缀候选：只消耗属于它的那段码，剩下的留在组合串里继续打。
                // 必须在下面的 `clear_state()` 之前——它会清掉 `code`。
                if self.start_segments_from_prefix(&w) {
                    return;
                }
                // **选词就要学**。数字键和鼠标点是和空格完全等价的「我选了这个词」。
                //
                // 这里以前直接上屏、不记次数，于是只有**空格选中的第一个候选**会被学，
                // 越是「翻页 / 按数字键 / 点鼠标去找那个对的词」，越学不到。用户报的
                // 「选了『自然码』好几次，下次第一位还是『自然吗』」就是这么来的：
                // `freq.txt` 里只有 `zirjma→自然吗 4`（他按了 4 次空格），而「自然码」
                // 一次都没有——他每次都是用数字键/鼠标选的，那些选择全被丢了。
                //
                // 快捷输入的候选项是「2026年10月28日」这种现场生成的串，钉它没有意义，
                // 学它同样没有——码是 `/rq`，下次也命不中。
                let code = FeiheTextService::query_code(&self.code.borrow()).into_owned();
                if !code.starts_with(quick::PREFIX) {
                    crate::freq::bump(&code, &w);
                }
                self.pending_op.borrow_mut().replace(EditOp::Commit(w));
                self.request_edit_session();
                self.clear_state();
            }
            None => self.commit_current(),
        }
    }

    /// 取出「第 idx 个候选」以及它该记在哪个码上（置顶和降权共用）。
    ///
    /// idx 是**全表下标**（`page * PAGE_SIZE + 页内序号`）。快捷输入的候选是
    /// 「2026年10月23日」这种生成出来的串，钉它、降它都没有意义，直接返回 None。
    fn candidate_target(&self, idx: usize) -> Option<(String, String)> {
        if self.code.borrow().starts_with(quick::PREFIX) {
            return None;
        }
        let word = self.candidates.borrow().get(idx)?.to_string();
        // 分词模式下候选属于**当前这一段**，置顶/降权也要记到那一段的码上，
        // 记整串会让下次打同一个词时对不上。
        let code = if self.segments.borrow().is_empty() {
            FeiheTextService::query_code(&self.code.borrow()).into_owned()
        } else {
            let segs = self.segments.borrow();
            let i = self.seg_idx.get().min(segs.len() - 1);
            segs[i].code.clone()
        };
        if code.is_empty() {
            return None;
        }
        Some((code, word))
    }

    /// `Ctrl+数字`：把这个候选**钉**到当前编码上，然后照常上屏。
    ///
    /// 返回是否真的做了。做不到（没有这个候选、快捷输入态）就返回 false，
    /// 让按键落回「修饰键组合 → 提交组合串并交还应用」的老路。
    ///
    /// 为什么不另开一个「置顶模式」：置顶是「我看到这个候选不对，换一个」的
    /// 即时动作，最自然的入口就是选词本身——`Ctrl` 表示「这次选词顺便记住」。
    fn pin_candidate(&self, n: usize) -> bool {
        let idx = self.page.get() * candidate::PAGE_SIZE + (n - 1);
        let Some((code, word)) = self.candidate_target(idx) else {
            return false;
        };
        crate::pin::toggle(&code, &word);

        self.pending_op.borrow_mut().replace(EditOp::Commit(word));
        self.request_edit_session();
        self.clear_state();
        true
    }

    /// 右键：切换置顶，**不提交**。
    ///
    /// 和 `Ctrl`+数字 的区别就在这里——后者顺带把词上屏（置顶是它的副作用），
    /// 而多页签程序里 `Ctrl+1..9` 被浏览器抢去切页签，用户需要一个纯鼠标入口。
    /// 切换后立刻重新查候选：钉上的词跳到第一位、取消的回到原位，这就是反馈，
    /// 不用再弹任何提示。
    fn toggle_pin_candidate(&self, idx: usize) -> bool {
        let Some((code, word)) = self.candidate_target(idx) else {
            return false;
        };
        crate::pin::toggle(&code, &word);
        self.refresh();
        self.show_candidates();
        true
    }

    /// 把候选窗的点击路由回本对象。
    ///
    /// 存裸地址是必要的：windows-rs 的 `#[implement]` 只生成「结构体 → 接口」，
    /// 没有「接口 → 结构体」的路径，而点击回调需要的正是 `_Impl` 上的
    /// `pick` / `confirm_segment`——它们要 `to_interface()` 去开 edit session，
    /// 光有内部数据结构的引用办不到。
    ///
    /// 安全性靠 `alive` 令牌：闭包只持有 `Weak`，对象析构后 `upgrade()` 失败，
    /// 就不会去解引用一个已经释放的地址。地址本身在 COM 对象生命周期内不变
    /// （宏把对象分配在堆上，之后不会移动）。
    fn install_click_handler(&self) {
        let addr = self as *const FeiheTextService_Impl as usize;
        let alive = Arc::downgrade(&self.alive);
        let alive2 = alive.clone();
        let alive3 = alive.clone();
        crate::candidate::set_click_handler(addr, move || {
            let alive = alive.clone();
            Arc::new(move |index: usize| {
                let Some(_token) = alive.upgrade() else {
                    return;
                };
                // SAFETY: 令牌还活着 ⇒ 对象没析构；地址在生命周期内不变。
                let this = unsafe { &*(addr as *const FeiheTextService_Impl) };
                this.on_candidate_click(index);
            })
        });
        crate::candidate::set_right_click_handler(addr, move || {
            Arc::new(move |index: usize| {
                let Some(_token) = alive2.upgrade() else {
                    return;
                };
                // SAFETY: 同上——令牌活着说明对象没析构，地址在生命周期内不变
                let this = unsafe { &*(addr as *const FeiheTextService_Impl) };
                this.on_candidate_right_click(index);
            })
        });
        crate::candidate::set_demote_click_handler(addr, move || {
            Arc::new(move |index: usize| {
                let Some(_token) = alive3.upgrade() else {
                    return;
                };
                // SAFETY: 同上
                let this = unsafe { &*(addr as *const FeiheTextService_Impl) };
                this.on_candidate_demote_click(index);
            })
        });
    }

    /// 右键点候选：切换置顶（不上屏、不打断组合态）。
    fn on_candidate_right_click(&self, index: usize) {
        if !self.is_composing() {
            return;
        }
        self.toggle_pin_candidate(index);
    }

    /// `Ctrl`+左键点候选：切换降权（不上屏、不打断组合态）。
    ///
    /// 和置顶一样，切完立刻重查候选：被按下去的词沉到最后，这就是反馈，不用再弹
    /// 任何提示。再按一次同一个词就恢复——手势复用，用户不必记「怎么取消」。
    fn on_candidate_demote_click(&self, index: usize) {
        if !self.is_composing() {
            return;
        }
        let Some((code, word)) = self.candidate_target(index) else {
            return;
        };
        crate::demote::toggle(&code, &word);
        self.refresh();
        self.show_candidates();
    }

    /// 候选窗被点了第 `index` 项（**全表下标**，0 基）。
    ///
    /// 行为和「翻到那一页再按对应数字键」完全一致——鼠标只是数字键的另一种入口，
    /// 不应该有第二套语义。多行摊开后每一行属于不同的页，所以窗口传过来的必须是
    /// 全表下标（`candidate::hit` 已经按行换算好了），不能再加 `page` 偏移。
    fn on_candidate_click(&self, index: usize) {
        // 联想窗：点哪条就上屏哪条，和按数字键同一个出口
        if self.suggesting.get() {
            self.pick_suggestion(index);
            return;
        }
        // 窗口可能还挂在屏幕上，但组合态已经结束（宿主刚提交、或按了 Esc）
        if !self.is_composing() {
            return;
        }
        if !self.segments.borrow().is_empty() {
            // 分词模式：确认当前段并跳到下一段（最后一段则整体上屏）
            self.confirm_segment(index);
        } else {
            self.pick_index(index);
        }
    }
}

impl FeiheTextService {
    fn move_selection(&self, delta: isize) {
        let total = self.candidates.borrow().len();
        if total == 0 {
            return;
        }
        let start = self.page.get() * candidate::PAGE_SIZE;
        let count = (total - start).min(candidate::PAGE_SIZE) as isize;
        let next = (self.selected.get() as isize + delta).clamp(0, count - 1);
        self.selected.set(next as usize);
        self.show_candidates();
    }

    /// 翻页键：`-` / `↑` 上一页，`=` / `↓` 下一页。返回方向，不是翻页键返回 None。
    ///
    /// `-` `=` 是搜狗、微软拼音、QQ 输入法的通行键位；`↑` `↓` 保留给习惯方向键的人。
    /// **只在组合态生效**——非组合态 `-` `=` 还是全角标点 `－` `＝`（见 `fullwidth_punct`）。
    fn page_delta(vk: u8) -> Option<isize> {
        match vk {
            0x26 => Some(-1), // ↑
            0x28 => Some(1),  // ↓
            v if v == VK_OEM_MINUS.0 as u8 => Some(-1),
            v if v == VK_OEM_PLUS.0 as u8 => Some(1),
            _ => None,
        }
    }

    /// 翻页键处理：是翻页键就吃掉并返回 `Some(是否真的换了页)`。
    ///
    /// 哪怕只有一页也吃掉，行为才可预测——否则「按了没反应」和「突然上屏一个＝」
    /// 会随机出现。想打 `－` `＝` 先按空格把候选上屏再敲。
    ///
    /// 返回「有没有真的翻」是给「不弹窗」模式用的：那个模式下候选是拼进组合串的，
    /// 翻页必须连组合串一起刷，否则数字键选的是新一页、屏幕上还显示着旧一页。
    fn handle_page_key(&self, vk: u8) -> Option<bool> {
        match Self::page_delta(vk) {
            Some(d) => Some(self.turn_page(d)),
            None => None,
        }
    }

    /// 翻页：`+` / `=` 往下走**一行**，`-` / `↑` 往上走一行。
    ///
    /// ## 为什么「一行」而不是「一页」
    ///
    /// 候选窗收起时一行就是一页（9 个），和以前完全一样；展开成多行之后一屏能看
    /// 5 页，如果翻页还是一翻 5 页，用户刚看见的那几页就整块跳过去了——「在第 3 行
    /// 看到想要的字，按两下 `=` 让它在最下面一行，数字键选它」这条路就走不通。
    ///
    /// 所以步子永远是「一行」，也就是 `page` 永远加一减一。视觉上：
    /// 活动页贴着窗口最后一行（见 `candidate::window_of`），每按一次 `=` 整窗上滚
    /// 一行，新的第 6 行从底下来、第 1 行从上面走。
    ///
    /// ## 展开 / 收起
    ///
    /// - 第一次按 `=`：展开（摊成设置里的行数），同时走到第 2 页
    /// - 退回第 1 页再按 `-`：收起回单行
    ///
    /// 收起放在「第 1 页再往上」这个位置，是因为那时再往上也没有候选了——一个按了
    /// 本来就不会有反应的键，用来收起窗口正好。想连续翻回去的人也不会误收起：
    /// 从第 3 页连按两下 `-` 到第 1 页，第三下才收起。
    fn turn_page(&self, delta: isize) -> bool {
        let total = self.candidates.borrow().len();
        if total == 0 {
            return false;
        }
        let pages = total.div_ceil(candidate::PAGE_SIZE).max(1);
        let old = self.page.get();

        if delta > 0 {
            // 只要不止一页就摊开：哪怕已经翻不动了，摊开也能把上面几页露出来
            if !self.expanded.get() && pages > 1 {
                self.expanded.set(true);
            }
            self.page.set((old + 1).min(pages - 1));
        } else if old > 0 {
            self.page.set(old - 1);
        } else if self.expanded.get() {
            // 已经在第一页，再往上就是收起
            self.expanded.set(false);
            self.selected.set(0);
            self.show_candidates();
            return true;
        } else {
            return false;
        }

        if self.page.get() == old && !self.expanded.get() {
            return false;
        }
        self.selected.set(0);
        self.show_candidates();
        true
    }

    fn show_candidates(&self) {
        // 先克隆一份快照，避免借用跨过 candidate::show（它会加锁、发窗口消息）
        let snapshot: Vec<Cow<'static, str>> = self.candidates.borrow().clone();
        if tracing() {
            crate::dlog!(
                "show_candidates: {} 条 at ({}, {}) sel={} page={} ui_less={} fg={}",
                snapshot.len(),
                self.caret_x.get(),
                self.caret_y.get(),
                self.selected.get(),
                self.page.get(),
                self.ui_less.get(),
                crate::diag::fg_class()
            );
        }
        if snapshot.is_empty() {
            self.hide_candidates();
            return;
        }

        // 宿主声明了 UI-less（独占全屏游戏）：先问它接不接。
        // 接了它自己画，我们一个窗口都不弹——这是「全屏游戏里看得见候选」的通道。
        if self.ui_less.get() {
            let items: Vec<String> = snapshot.iter().map(|s| s.to_string()).collect();
            let (sel, page) = (self.selected.get(), self.page.get());
            let sess = self.uielement.borrow().as_ref().cloned();
            let handled = match sess {
                Some(s) => s.update(items, page * candidate::PAGE_SIZE + sel, page),
                None => false,
            };
            if handled {
                return;
            }
            // 宿主不接，或者拿不到 ITfUIElementMgr：降级回自绘窗，
            // 本轮激活里不再问它（每次按键都问一遍是纯浪费）。
            self.ui_less.set(false);
        }

        let items: Vec<&str> = snapshot.iter().map(|s| s.as_ref()).collect();
        // 行数：收起时 1 行（老样子），展开时取设置里的值。真正画几行还要看候选
        // 够不够、屏幕放不放得下，那些 `candidate::show` 自己会夹。
        let rows = if self.expanded.get() {
            config::candidate_rows()
        } else {
            1
        };
        candidate::show(
            &items,
            self.selected.get(),
            self.page.get(),
            rows,
            self.caret_x.get(),
            self.caret_y.get(),
        );
    }

    /// 只记光标屏幕位置，不刷候选窗。
    ///
    /// 上屏动作（`EditOp::Commit`）之后要用它：那时 `candidates` 已经不该再显示了，
    /// 但联想窗要贴着新的光标位置弹。走 `remember_caret` 会顺手把**旧候选**
    /// 再画一遍（它调用时 `clear_state` 还没执行），屏幕会闪一下。
    fn store_caret(&self, context: &ITfContext, ec: u32, range: &ITfRange) {
        if let Some(rc) = unsafe { caret_screen_rect(context, ec, range) } {
            self.caret_x.set(rc.left);
            self.caret_y.set(rc.bottom);
            statusbar::set_caret(rc.left, rc.bottom);
        }
    }

    /// 记住光标屏幕位置，并**预约**一次候选窗刷新。
    ///
    /// 刷新本身要等到编辑会话结束之后（见 `want_show`）：在会话里建窗 / 挪窗会把
    /// 前台抢走，宿主当场结束组合串，第一个键就没了。
    fn remember_caret(&self, context: &ITfContext, ec: u32, range: &ITfRange) {
        self.store_caret(context, ec, range);
        self.want_show.set(true);
    }

    // ─────────────────────────────────────────────────────────
    // 联想（`next` 模块）
    // ─────────────────────────────────────────────────────────

    /// 上屏之后：记词对，决定要不要给联想。
    ///
    /// **三个前提缺一不可**：上屏文本以汉字开头（否则不是词）、整段只有这个词
    /// （带标点说明句子结束了，此时联想「下一个词」没意义）、配置里开着联想。
    fn after_commit(&self, text: &str) {
        let word = crate::next::leading_word(text);
        if word.is_empty() {
            return;
        }
        if let Some(prev) = self.last_word.borrow().clone() {
            crate::next::record(&prev, word);
        }
        self.last_word.borrow_mut().replace(word.to_string());
        // 带标点的那次上屏是「句子」的结束，不是「词」的结束：`你好，` 之后
        // 联想「你好」的后续词，用户已经在写下一句了，摆出来只会碍事。
        if word.len() != text.len() {
            return;
        }
        self.show_suggestion(word);
    }

    /// 把联想候选摆出来。空表、关配置、不弹窗模式都直接返回。
    ///
    /// 走的是同一个 `candidates` 列表和同一个候选窗——联想不是第二种窗口，
    /// 它只是「没有编码时的候选」。这样翻页、鼠标点击、`no_popup` 那套闸门
    /// 全都不用重写一遍。
    fn show_suggestion(&self, word: &str) {
        if !config::get().suggest || config::no_popup() {
            return;
        }
        let list = crate::next::suggest(word, crate::next::SHOW);
        if list.is_empty() {
            return;
        }
        let items: Vec<Cow<'static, str>> = list.into_iter().map(Cow::Owned).collect();
        self.candidates.borrow_mut().clone_from(&items);
        self.selected.set(0);
        self.page.set(0);
        self.expanded.set(false);
        self.suggesting.set(true);
        self.show_candidates();
    }

    /// 收掉联想窗（不动输入状态——联想态本来就没有输入状态）。
    fn dismiss_suggestion(&self) {
        if !self.suggesting.get() {
            return;
        }
        self.suggesting.set(false);
        self.candidates.borrow_mut().clear();
        self.selected.set(0);
        self.page.set(0);
        self.expanded.set(false);
        self.hide_candidates();
    }

}

impl FeiheTextService_Impl {
    /// 在光标处开一个新的组合串，文本取 `composition_text()`。
    ///
    /// 只在 `EditOp::Start` 里用。注意组合串一旦 `EndComposition`，文档里那串字
    /// 就落定了——所以任何「继续往下打」的路径都必须走 `EditOp::Update`
    /// 改现有组合，绝不能靠「结束旧的 + 开新的」来模拟。
    unsafe fn begin_composition(&self, context: &ITfContext, ec: u32) -> Result<()> {
        let text = self.composition_text();
        let Ok(range) = caret_range(context, ec) else {
            return Err(Error::new(E_FAIL, "no caret range"));
        };
        // 手上还留着旧组合引用（`clear_state` 故意不动它）就先结束掉。
        // 直接 `replace` 会把它从 RefCell 里丢掉，而文档里那串仍然处于「组合中」：
        // 宿主从此不画光标、也不再把它当普通文本——用户看到的就是「输入法死了、
        // 光标没了，点一下输入框才恢复」。
        if let Some(old) = self.composition.borrow_mut().take() {
            // 旧组合若带着显示属性一起遗留下来，先清掉（下划线不该跟着正文走）
            if let Ok(r) = old.GetRange() {
                crate::displayattr::clear(context, ec, &r);
            }
            let _ = old.EndComposition(ec);
        }
        let comp_mgr: ITfContextComposition = context.cast()?;
        let sink: ITfCompositionSink = self.to_interface();
        let comp = comp_mgr.StartComposition(ec, &range, &sink)?;

        // 从这里往后任何一步失败，都必须把这个组合**结束掉**再返回。
        // 只管 `return Err` 的话，组合串留在文档里、我们又没存引用 = 僵尸组合：
        // 宿主不画光标，后面每个键也写不进去（要等下一次按键重新起一串）。
        let written = (|| -> Result<()> {
            let r = comp.GetRange()?;
            r.SetText(ec, 0, &to_utf16(&text))?;
            // 整串组合码打上下划线：必须在 Collapse 之前（Collapse 后 range 是空点）
            crate::displayattr::apply(context, ec, &r);
            r.Collapse(ec, TF_ANCHOR_END)?;
            put_caret(context, ec, &r);
            self.remember_caret(context, ec, &r);
            Ok(())
        })();
        if let Err(e) = written {
            let _ = comp.EndComposition(ec);
            return Err(e);
        }

        self.composition.borrow_mut().replace(comp);
        if tracing() {
            crate::dlog!("组合串建立: text={:?} fg={}", text, crate::diag::fg_class());
        }
        Ok(())
    }

    fn request_edit_session(&self) {
        let Some(context) = self.context.borrow().as_ref().cloned() else {
            // 静默丢弃 = 键被吞、什么都没上屏，查起来没有头绪（0.3.85 排查
            // 「小键盘数字打不出来」时补的日志）。每种原因只记第一次。
            crate::dlog_change!(
                KEY_REFUSE,
                35,
                "编辑会话没有 context，op 丢弃（fg={}）",
                crate::diag::fg_class()
            );
            return;
        };
        let session: ITfEditSession = self.to_interface();
        let hr = unsafe {
            context.RequestEditSession(self.tid.get(), &session, TF_ES_SYNC | TF_ES_READWRITE)
        };
        if hr.is_err() {
            crate::dlog_change!(
                KEY_REFUSE,
                36,
                "RequestEditSession 失败，op 丢弃（fg={} hr={hr:?}）",
                crate::diag::fg_class()
            );
            self.pending_op.borrow_mut().take();
        } else if self.want_show.replace(false) {
            // 会话已经结束，现在弹窗不会打断任何组合串（见 `remember_caret`）。
            self.show_candidates();
        }
    }
}

impl Drop for FeiheTextService {
    fn drop(&mut self) {
        // 兜底：对象销毁时反注册 key sink，避免 MSCTF 持有悬空指针
        self.deactivate_sink();
        dllcount::object_destroyed();
    }
}

// ─────────────────────────────────────────────────────────────
// 生命周期
// ─────────────────────────────────────────────────────────────

impl ITfTextInputProcessor_Impl for FeiheTextService_Impl {
    fn Activate(&self, ptim: Ref<'_, ITfThreadMgr>, tid: u32) -> Result<()> {
        let tim: ITfThreadMgr = ptim.ok()?.clone();

        // 焦点文档不一定已存在，容错处理（否则 Activate 失败会让服务被判为加载失败）
        let context = unsafe { tim.GetFocus() }
            .ok()
            .and_then(|doc| unsafe { doc.GetTop() }.ok());

        // 换激活就重新探测密码框：context 指针可能被系统复用，不能跨激活信
        self.pw_ctx.set(0);
        self.pw.set(false);

        // 读配置并按当前双拼方案准备词库索引（方案变了会重建，约 30ms）
        let cfg = config::load();
        dict::set_scheme(cfg.scheme);

        // 别的进程可能刚重编译了 user.bin（设置窗里点「编译成二进制」、或导入词库）。
        // 本进程还映射着旧文件，看不到新词；每次激活探一次（两次文件属性查询，可忽略）。
        dict::refresh_user_bin();

        // 同理，别的宿主进程可能刚学过词。不拉过来的话，在 Word 里把「诊断」
        // 选到第一位，切到浏览器里它又沉回去了——用户会觉得这功能时灵时不灵。
        // `refresh` 内部按 mtime 判断，没变化就只做一次 stat。
        crate::freq::refresh();

        // 置顶表同理：在设置窗里清空、或手改了 pinned.txt，别的进程要能看见。
        crate::pin::refresh();

        // 自造词同理：在别的宿主里刚拼出来的词，切过来也要能打。同样按 mtime 判断。
        crate::phrase::refresh();

        // 自定义短语是用户拿编辑器手改的文件，改完切回窗口就该生效。
        crate::custom::refresh();

        // 降权表同理：手改或删掉 `demoted.txt` 之后要能看到变化。
        crate::demote::refresh();

        // 联想词对也是别的进程在写（Word 里打的对，浏览器也该看得见）。
        // 另外「删掉 next.txt 即清空」靠的就是这里——重读一遍表就空了。
        crate::next::refresh();

        // 自动检测「是不是全屏」的结果也丢掉重问：用户刚从全屏游戏 Alt+Tab 回来，
        // 不该还要等缓存过期才看得见候选窗。
        crate::fullscreen::invalidate();

        // 候选窗鼠标点击：把「点了第几个」路由回本对象。
        // 放在 Activate 里而不是每次 show——闭包要捕获对象地址，只在对象身份
        // 变化时才需要重建，`set_click_handler` 内部按 id 判断。
        self.install_click_handler();
        self.setup_hidden_handler();
        self.setup_foreground_watch();

        // 中英文开关。关着的时候 MSCTF 不会把按键交给 TIP，症状就是
        // 「切到飞鹤拼音后字母直接进应用、没有任何候选窗」。
        //
        // 初值来自配置（用户在哪个进程里切过中英，下次开机就还是那个状态）。
        // 以前这里读的是进程内默认值 true，等于每次启动都强制回中文。
        //
        // **顺序要紧**：`set_client_tid` 必须先登记，`init_chinese` 里写 compartment
        // 需要 client id，id 还是 0 的话它只能什么都不做——那正好是「激活后按键不
        // 进 TIP」的另一种成因。
        insert::set_client_tid(tid);
        let chinese = config::get().chinese;
        insert::init_chinese(chinese);

        crate::dlog!(
            "Activate: tid={} chinese={} no_popup={} scene={} fg={}",
            tid,
            chinese,
            config::no_popup(),
            crate::fullscreen::scene().key(),
            crate::diag::fg_class()
        );

        let keystroke_mgr: ITfKeystrokeMgr = tim.cast()?;
        let key_sink: ITfKeyEventSink = self.to_interface();
        // 第三个参数 fForeground 必须是 TRUE。
        // 官方文档：TRUE 才把本 sink 设为「前台 key sink」，而
        // 「前台 key sink 接收所有键盘事件；非前台 key sink 只接收 preserved key
        // 和发生在自己拥有的文本上的按键」。
        // 传 FALSE 会导致 Activate 成功、sink 挂上，但 OnTestKeyDown 永远不被调用，
        // 表现就是「切到输入法后字母直接进应用、没有候选窗」。
        let hr = unsafe { keystroke_mgr.AdviseKeyEventSink(tid, &key_sink, true) };
        if let Err(e) = &hr {
            // 挂不上就等于「输入法装了但收不到键」——外部表现和没注册一样
            crate::dlog!("  AdviseKeyEventSink FAILED: {e:?}");
        }
        hr?;

        self.thread_mgr.borrow_mut().replace(tim);
        *self.context.borrow_mut() = context;
        self.tid.set(tid);
        // 组合串下划线：注册显示属性 GUID 拿到进程内 TfGuidAtom。
        // 必须在 TIP 的 UI 线程上做（CategoryMgr 按当前 client id 记 GUID 归属）；
        // 失败只是没下划线，不拦激活。
        if !crate::displayattr::register_guid_atom() {
            crate::dlog!(
                "DisplayAttribute GUID 注册失败（组合串无下划线，fg={}）",
                crate::diag::fg_class()
            );
        }
        // 软键盘 / 设置窗要靠这个 client id 才能 RequestEditSession 和改中英开关
        // （`set_client_tid` 已经在上面登记过，这里不再重复）
        statusbar::show();
        Ok(())
    }

    fn Deactivate(&self) -> Result<()> {
        // 和 `Activate` 成对：老日志里 Activate 带 fg=、Deactivate 不带，
        // 「切窗口后拼音残留」这类问题对不上账。code / segments 是半截编码的第一手线索。
        crate::dlog!(
            "Deactivate: tid={} code={:?} segments={} fg={}",
            self.tid.get(),
            self.code.borrow(),
            self.segments.borrow().len(),
            crate::diag::fg_class()
        );
        KEY_REFUSE.store(255, std::sync::atomic::Ordering::Relaxed);
        self.deactivate_sink();
        // 浮窗、软键盘、设置窗都属于本 TIP，反激活时一并销毁，
        // 否则切走输入法后它们还挂在屏幕上（而且窗口过程指针会随 DLL 卸载失效）。
        statusbar::destroy();
        softkbd::destroy();
        settings::destroy();
        crate::font::destroy();
        Ok(())
    }
}

/// 判断宿主是不是要 UILess。两条路都要看，因为**参数不一定到得了**：
///
/// 1. 正常情况下 MSCTF 会把宿主的 `TF_TMAE_UIELEMENTENABLEDONLY`(4) 转成
///    `TF_AE_UIELEMENTENABLEDONLY`(1) 传进 `dwflags`；
/// 2. 但 TIP 常常不是由宿主的 `ActivateEx` 拉起来的——user32 的 IMM32 兼容层会在
///    建窗口 / 拿焦点时抢先把它激活一遍，那时 `dwflags` 恒为 0。宿主的意图这时只
///    留在线程管理器上，`GetActiveFlags` 里读得到（实测为 0x80000004）。
///
/// 只认第 1 条的话，真实游戏里永远进不了 UILess，而且一点错都不报。见
/// `tools/tsfhost` 里的实测记录。
fn ui_less_requested(tim: &ITfThreadMgr, dwflags: u32) -> bool {
    if dwflags & uielement::TF_AE_UIELEMENTENABLEDONLY != 0 {
        return true;
    }
    let Ok(ex) = tim.cast::<ITfThreadMgrEx>() else {
        return false;
    };
    unsafe { ex.GetActiveFlags() }
        .map(|f| f & uielement::TF_TMAE_UIELEMENTENABLEDONLY != 0)
        .unwrap_or(false)
}

/// 宿主声明 UILess 时，**只有真全屏才照办**（纯函数）。
///
/// `TF_TMAE_UIELEMENTENABLEDONLY` 只说明「宿主愿意接 UIElement」，不等于
/// 「我们自己开的窗口画不出来」。而 Windows 11 的记事本（WinUI3 文本控件）就是
/// 带着这个标志激活 TSF 的：它在 `BeginUIElement` 里回 `show = FALSE`（表示
/// 「我来画」），然后**什么都没画**。用户看到的就是「能上字，但一个候选框都没有，
/// 连状态浮窗也没了」——因为浮窗那边我们主动 `hide()` 了，理由同样是「全屏时画了
/// 也看不见」，而这条理由在窗口化宿主身上根本不成立。
///
/// 判据借 `fullscreen::active()`（QUNS）：真全屏（游戏 / 演示 / 全屏 UWP）时才
/// 值得把候选交给宿主；窗口化的宿主 DWM 正常，自绘一定能显示——那就该我们画。
///
/// 注意「真全屏」不等于「自绘画不出来」：现代 Windows 上全屏游戏绝大多数是
/// 无边框窗口化（D3D 独占全屏被 DWM 的全屏优化接管），自绘窗盖得上去。这条闸的
/// 真正作用是**别跟宿主抢着画**——宿主声明了 UILess 就是「候选我来」，我们就不该
/// 再弹一个。宿主不接（`BeginUIElement` 回 show=TRUE）时照旧降级回自绘窗。
fn ui_less_allowed(requested: bool, fullscreen: bool) -> bool {
    requested && fullscreen
}

impl ITfTextInputProcessorEx_Impl for FeiheTextService_Impl {
    fn ActivateEx(&self, ptim: Ref<'_, ITfThreadMgr>, tid: u32, dwflags: u32) -> Result<()> {
        // 先留一份再交给 Activate——`Ref` 不实现 Copy，先 clone 才不会被 move 走
        let tim: ITfThreadMgr = ptim.ok()?.clone();
        self.Activate(ptim, tid)?;

        // 宿主把线程管理器按 UI-less 方式激活了（典型：独占全屏游戏）。全屏下 DWM
        // 被绕开，我们自己开的窗口画了也不上屏，候选只能交给宿主画——见 `uielement`。
        let requested = ui_less_requested(&tim, dwflags);
        let fs = crate::fullscreen::active();
        let ui_less = ui_less_allowed(requested, fs);
        crate::dlog!(
            "ActivateEx: dwflags=0x{dwflags:x} requested={requested} scene={} ui_less={ui_less} fg={}",
            crate::fullscreen::scene().key(),
            crate::diag::fg_class()
        );
        self.ui_less.set(ui_less);
        if ui_less {
            self.setup_uielement();
            // 会话没建起来（拿不到 ITfUIElementMgr）就不算 UILess，浮窗照旧
            if self.ui_less.get() {
                // 状态浮窗同理：全屏下它只会变成一个看不见的窗口
                statusbar::hide();
            }
        }
        Ok(())
    }
}

impl FeiheTextService_Impl {
    /// 装前台窗口看门狗：切到**别的程序**时候选窗/联想窗立刻收掉。
    ///
    /// 为什么不靠 `WM_ACTIVATEAPP` / `OnSetFocus`：前者只投给被激活/被取消激活的
    /// **那个进程**的窗口，我们活在宿主进程里，切走时收到消息的是宿主；后者在
    /// 「切到别的程序」时宿主根本不发（文档没失焦，只是不在前台了）。0.3.19
    /// 就是栽在这里：联想窗一直挂在新窗口前面，直到用户再敲一个键。
    ///
    /// 看门狗（`crate::caretwatch`）是进程内的小线程，每 120ms 比一次
    /// `GetForegroundWindow()`；变了它只做两件**跨线程安全**的事：置原子脏标记 +
    /// 给候选窗投一条 `WM_FG_CHANGED`。收窗在候选窗的 UI 线程里做，联想状态由
    /// 本对象在 `OnSetFocus` / 按键里用 `caretwatch::take_dirty()` 抢清。
    ///
    /// **这里刻意不给看门狗线程任何回调**：0.3.20 让它在别的线程上直接
    /// `ShowWindow` + 写本对象的 `Cell`，点「设置」就崩。本 DLL 是进程内 COM
    /// 组件，跨线程碰 `!Sync` 状态或窗口都是雷，线程只碰原子量和消息队列。
    fn setup_foreground_watch(&self) {
        crate::caretwatch::enable();
    }

    /// 前台换过人了：把还在挂着的联想窗/候选状态收干净。
    ///
    /// 必须赶在按键处理之前调：联想态亮着的话，回文档后的第一个按键会被当成
    /// 「还在联想」而白吃一次（收一个已经不在的窗，键也没了）。
    ///
    /// 脏标记由看门狗线程置在 `caretwatch::DIRTY`（原子量），这里抢清；候选窗
    /// 的「藏起来」另由它自己收到 `WM_FG_CHANGED` 在 UI 线程完成，所以这里只管
    /// 文本服务自己记着的那部分状态。
    fn flush_foreground_change(&self) {
        if !crate::caretwatch::take_dirty() {
            return;
        }
        // 窗口那边已经收过（或即将由 WM_FG_CHANGED 收），这里清「我们以为还在显示」
        self.suggesting.set(false);
        self.candidates.borrow_mut().clear();
        self.selected.set(0);
        self.page.set(0);
        self.expanded.set(false);
    }

    /// 候选窗自己收起时（切窗口）把联想标记清掉。
    ///
    /// 候选窗被 `WM_ACTIVATEAPP` 收起来时没有任何调用方，`suggesting` 还亮着的话，
    /// 回到文档后第一个按键会被当成「还在联想态」——先收一个已经不在的窗，键也没了。
    fn setup_hidden_handler(&self) {
        let addr = self as *const FeiheTextService_Impl as usize;
        let alive = Arc::downgrade(&self.alive);
        candidate::set_hidden_handler(Arc::new(move || {
            let Some(_token) = alive.upgrade() else {
                return;
            };
            // SAFETY: 令牌还活着 ⇒ 对象没析构；地址在生命周期内不变（同点击回调）。
            let this = unsafe { &*(addr as *const FeiheTextService_Impl) };
            this.dismiss_suggestion();
        }));
    }

    /// 建 UILess 会话。
    ///
    /// 拿不到 `ITfUIElementMgr`（很老的系统，或宿主不是 MSCTF 线程管理器）就退回
    /// 自绘窗——宁可候选窗看不见，也不能让按键流程因为少个接口就断掉。
    fn setup_uielement(&self) {
        let tim = self.thread_mgr.borrow().as_ref().cloned();
        let Some(tim) = tim else {
            self.ui_less.set(false);
            return;
        };
        let Ok(mgr) = tim.cast::<ITfUIElementMgr>() else {
            self.ui_less.set(false);
            return;
        };
        // 元素要报自己的 document manager，宿主可能用它判断候选属于哪个文档
        let doc = unsafe { tim.GetFocus() }.ok();
        let sess = uielement::Session::new(mgr, doc);
        self.uielement.borrow_mut().replace(Rc::new(sess));
    }
}

// ─────────────────────────────────────────────────────────────
// 按键
// ─────────────────────────────────────────────────────────────

impl ITfKeyEventSink_Impl for FeiheTextService_Impl {
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        // 看门狗发现前台换过人：先收掉挂着的联想窗（见 `flush_foreground_change`）
        self.flush_foreground_change();
        // 焦点回到文档时自检「键盘打开」compartment。线程级 compartment 可能被宿主
        // 在 Activate 之后写成 0（Windows Terminal + WSL 切 pane/窗口时常见），一旦
        // 为 0 按键就不再进 TIP，浮窗却还显示中、Shift 也切不动。这里在 UI 线程上
        // 修回 1；更稳的兜底是状态浮窗的 300ms 定时器（见 statusbar 的 WM_TIMER）。
        if fforeground.as_bool() {
            insert::ensure_keyboard_open();
        }
        // 焦点事件也会「顺手把组合串上屏」（下面那条 commit_current）——新窗口里
        // 焦点事件和第一个按键挨得极近，这条日志能说明是不是它把刚敲的字交出去的。
        if tracing() {
            crate::dlog!(
                "OnSetFocus fg_fore={} composing={} code={:?} fg={}",
                fforeground.as_bool(),
                self.is_composing(),
                self.code.borrow(),
                crate::diag::fg_class()
            );
        }
        // 失焦即提交，避免组合串残留在别人的文档里
        if self.is_composing() {
            self.commit_current();
        }
        // 掉到后台（Alt+Tab 到别的程序）：联想窗和候选窗都收掉，别挂在新窗口前面。
        // 主路径在候选窗自己的 `WM_ACTIVATEAPP`（候选窗不抢焦点，宿主未必发这里），
        // 这条是给那些`WM_ACTIVATEAPP` 到不了的宿主兜底；窗口已经收着时是空操作。
        if !fforeground.as_bool() {
            self.dismiss_suggestion();
            self.hide_candidates();
        }
        Ok(())
    }

    fn OnTestKeyDown(
        &self,
        _pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = (wparam.0 & 0xff) as u8;
        trace_key(
            &TEST_SEQ,
            "Test",
            vk,
            insert::chinese(),
            self.is_composing(),
            self.suggesting.get(),
        );
        // 记住「Shift 是按着不动的组合键」——经典宿主里 Shift 自己的 OnKeyDown
        // 收不到（OnTestKeyDown 拒了就不派发），所以只能在这里做标记。
        self.note_shift_combo(vk);
        if FeiheTextService::modifiers_down() {
            return Ok(BOOL::from(false));
        }
        // 联想态（刚上屏幕上一个词）：**所有键都认下来**，包括英文态下的键。
        //
        // 联想窗是自动弹出来的，收场必须覆盖每一个出口。这里不认，经典宿主就不派发
        // `OnKeyDown`，那些「我们本来不处理」的键（`Ctrl`、`Alt`、切中英的 Shift）
        // 永远到不了收窗那条路——窗口会一直挂着，切窗口也不一定触得掉（候选窗不抢
        // 焦点，`WM_KILLFOCUS` 未必发）。
        //
        // 放在英文态判断**之前**：英文态那段直接返回 FALSE，联想窗就再也收不掉了。
        if self.suggesting.get() {
            // 回车 / 退格 / 空格：**在这里就收掉联想窗并放行**。
            //
            // 不能照旧返回 TRUE：经典宿主（记事本 / EmEditor / Windows Terminal）
            // 一旦在 OnTestKeyDown 认下这个键，OnKeyDown 再回 FALSE 也补不回来——
            // 键已经不在队列里了。用户看到的就是「第一次按键只关掉联想窗，第二次
            // 才换行 / 退格 / 出空格」。收窗提前到这里，OnKeyDown 那条路照旧
            //（WinUI3 不调 OnTestKeyDown）。
            //
            // 空格必须放行：联想态没有组合串，空格的本分是上屏一个真空格，
            // 不是选第一个联想词（见 handoff「空格不选词」）。返回 TRUE 会被宿主
            // 吞掉，于是「第一次空格只收窗、第二次才出空格」。回车 / 退格同理。
            if vk == 0x0D || vk == 0x08 || vk == 0x20 {
                self.dismiss_suggestion();
                return Ok(BOOL::from(false));
            }
            // 经典宿主里 OnTestKeyDown 回 TRUE 就等于把这个键从队列里拿走了，
            // OnKeyDown 再回 FALSE 也补不回来。这条日志出现而后面文档里没字，
            // 说明「收联想窗」那一步把用户的键一起带走了（fg 就是出事宿主）。
            crate::dlog_change!(
                KEY_REFUSE,
                40,
                "联想态在 OnTestKeyDown 认下键（fg={}）",
                crate::diag::fg_class()
            );
            return Ok(BOOL::from(true));
        }
        // 英文态：默认一个键都不吃，全部交给应用。
        // 这一步不能省——宿主不会替我们挡住按键（见 insert::CHINESE 的注释）。
        // 全角开关开着时例外：标点键要接过来换成全角形式（占一个汉字宽），
        // 不认下来 OnKeyDown 就没机会插字。
        if !insert::chinese() {
            return Ok(BOOL::from(FeiheTextService::fullwidth_ascii_for(vk).is_some()));
        }
        if self.is_composing() {
            return Ok(BOOL::from(true));
        }
        // 除了编码键，**全角标点键也必须认**。经典宿主（记事本、Word）里
        // OnTestKeyDown 返回 FALSE 就不会派发 OnKeyDown，我们连看都看不到这个键，
        // 全角标点开关等于失效。返回 TRUE 只是「让我看一眼」，OnKeyDown 里
        // 该拒绝的照样返回 FALSE，键最终还是会交给应用。
        //
        // `Shift+4` `Shift+6` `Shift+-` `Shift+,` `Shift+.`（`￥` `……` `——` `《》`）
        // 同理：不认下来，OnKeyDown 根本没机会插字，应用会插 ASCII 那个字符。
        let take = FeiheTextService::is_code_key(vk)
            || FeiheTextService::chinese_punct_for(vk).is_some()
            || (FeiheTextService::shift_down()
                && FeiheTextService::chinese_shift_punct(
                    vk,
                    FeiheTextService::layout_shift_char_is,
                )
                .is_some());
        // 诊断：字面数字（小键盘 0-9 等）空闲态交还应用插字。这行出现 = 宿主走
        // OnTestKeyDown（经典宿主）；没有这行说明宿主不调 Test（WinUI3/Chromium），
        // 数字走 OnKeyDown 的 insert_direct 那条路——两端哪个环节断了日志能对上。
        if !take && FeiheTextService::literal_digit_for(vk, FeiheTextService::shift_down()).is_some()
        {
            crate::dlog_change!(
                KEY_REFUSE,
                39,
                "字面数字空闲态交还应用（fg={}）",
                crate::diag::fg_class()
            );
        }
        Ok(BOOL::from(take))
    }

    fn OnKeyDown(
        &self,
        pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = (wparam.0 & 0xff) as u8;

        // 逐键轨迹：只在这个进程的头几个键上写（见 trace_key）
        trace_key(
            &DOWN_SEQ,
            "Down",
            vk,
            insert::chinese(),
            self.is_composing(),
            self.suggesting.get(),
        );

        // 在应用里敲键就说明用户已经回到打字，软键盘可以收了
        softkbd::hide();

        // 别的进程（设置窗口）可能刚保存过配置：勾了「3 键直出」、把辅助码改成
        // 音形之类。这里每次按键探一次文件指纹，变了就重读——否则用户改完设置
        // 回到文档接着打字，用的还是旧副本，看起来就像「设置没生效」。
        if config::refresh_if_changed() {
            // 双拼方案也跟着切（`load` 只更新配置，词库索引要单独通知）
            dict::set_scheme(config::get().scheme);
        }

        if let Ok(context) = pic.ok() {
            self.context.borrow_mut().replace(context.clone());
        } else {
        }

        // ── Shift：单击切中英 ──────────────────────────────
        // 按下时什么也不做，键照常交给应用（大写字母要用它）；抬起时才判定。
        self.note_shift_combo(vk);

        // ── 密码框：一个键都不接管 ────────────────────────
        //
        // 这不是「弹不弹候选」的策略问题，是权限问题：密码框里的按键只属于用户和
        // 那个应用。以前这里没有判断，用户在登录框里打 `nihao` 会看到候选，
        // 一个空格就把「你好」写进密码框——登录当场失败，而且没人会想到是输入法干的。
        //
        // 放在 Shift 之后：Shift 单击切中英在密码框里照样该能用（用户可能就想切英文）。
        // 探测结果按 context 缓存，见 `pw_ctx` 的说明。
        if let Ok(context) = pic.ok() {
            let raw = context.as_raw() as isize;
            if self.pw_ctx.get() != raw {
                self.pw_ctx.set(raw);
                self.pw.set(crate::secure::is_password(&context));
            }
            if self.pw.get() {
                crate::dlog_change!(
                    KEY_REFUSE,
                    1,
                    "OnKeyDown 被密码框判断拦下（fg={}）——所有按键都会直出",
                    crate::diag::fg_class()
                );
                // 万一上一处留了组合串（焦点从普通框切进来的极端情况），先收干净
                if self.is_composing() {
                    self.clear_state();
                }
                self.hide_candidates();
                return Ok(BOOL::from(false));
            }
        }

        // ── 联想窗：**任何键都先经过这里** ──────────────────────────
        //
        // 位置在所有分支之前（包括 Shift / 修饰键 / 英文态），因为联想窗是「自动
        // 弹出来的」，它的收场必须覆盖每一个出口：
        //
        // - 数字键（中文态、无修饰键）→ 选第 n 个联想词
        // - 其余一切（字母 / 标点 / Shift / Ctrl / 方向键）→ 先收掉联想，再照常往下走
        //
        // 空格也走「收掉」这条，故意**不**选第一个联想词：联想是自动弹的，用户下一
        // 个动作很可能是打空格，劫持它等于每打完一个词都要防着。想选有数字键和鼠标。
        //
        // 放在 `!insert::chinese()` 之前是必须的：英文态下那段会直接 return，
        // 联想窗就再也收不掉了（切到英文后按任何键它都挂着）。
        // 前台换过人（切去别的程序又切回来）：标记必须在这轮按键之前清掉，
        // 否则下面这条 `suggesting` 分支会把「回到文档的第一个键」当成联想态
        // 的按键白吃一次。收窗本身看门狗已经做过，这里只是对齐 UI 线程的认知。
        self.flush_foreground_change();
        if self.suggesting.get() {
            // Shift+数字不是选联想词：那是上档标点（`Shift+1` → `！`），
            // 得往下走 `SHIFT_PUNCT` 那条路。见 `select_digit`。
            if insert::chinese() && !FeiheTextService::modifiers_down() {
                if let Some(n) = FeiheTextService::select_digit(
                    vk,
                    FeiheTextService::shift_down(),
                    FeiheTextService::layout_shift_char_is,
                ) {
                    let idx = self.page.get() * candidate::PAGE_SIZE + n - 1;
                    self.pick_suggestion(idx);
                    return Ok(BOOL::from(true));
                }
            }
            self.dismiss_suggestion();
            if vk == 0x1B {
                // Esc 只收联想，不往下走（否则会顺手取消一个已经不存在的组合串）
                return Ok(BOOL::from(true));
            }
        }

        // ── 字面数字：小键盘 0–9、小键盘小数点、主键盘 0 ──────────
        //
        // 这几个键以前落在兜底分支（先提交、再返回 FALSE），但 `OnTestKeyDown` 在
        // 组合态 / 联想态会把它们一起认下来，经典宿主于是把键吃掉——症状就是中文态
        // 里打「0.8.7」偶发少字符。根因和修法见 `literal_digit` 的注释。
        //
        // 放在联想态之后：上面那条分支已经把联想窗收掉了，这里只管插字。
        // 计算模式（`/c`）除外——算式里的数字归算式，判在 `calc_char` 那条路上。
        // 组合态 / 分词态先按正常语义把已有的字上屏，数字**粘在同一个 EditOp 里**，
        // 不能先 commit 再 insert：`pending_op` 只有一个槽位，后写的会把前一个冲掉。
        if insert::chinese()
            && !FeiheTextService::modifiers_down()
            && !FeiheTextService::in_calc(&self.code.borrow())
        {
            if let Some(ch) =
                FeiheTextService::literal_digit_for(vk, FeiheTextService::shift_down())
            {
                let mut buf = [0u8; 4];
                let text = ch.encode_utf8(&mut buf);
                if !self.segments.borrow().is_empty() {
                    // 和标点那条路一样：有段根本选不出字（多半在打英文）就按字母上屏，
                    // 否则会拼出「面ap0」这种东西
                    let has_letters = self.segments.borrow().iter().any(|s| s.word.is_empty());
                    if has_letters {
                        self.commit_raw_segments(text);
                    } else {
                        self.commit_segments(text);
                    }
                } else if self.is_composing() {
                    self.commit_with(text);
                } else {
                    self.insert_direct(text);
                }
                return Ok(BOOL::from(true));
            }
        }

        if FeiheTextService::is_shift(vk) {
            return Ok(BOOL::from(false));
        }

        // ── Ctrl+Shift+U：临时切换「弹不弹窗」 ──────────────
        //
        // 打开后会连状态浮窗一起藏起来，而浮窗上的「设置」是进设置窗的**唯一**
        // 入口。不给个键盘出口的话，用户在「始终不弹」下就把自己锁在外面了，
        // 只能去手改 config.ini。所以这个组合键必须存在，而且必须在下面那条
        // 「修饰键一律交还应用」之前拦下来。
        //
        // 它切的是**运行时覆盖**（`config::toggle_popup_override`），不写配置：
        // 这是「这一会儿先这么着」的应急键，真想要长期行为去设置里改。
        // 也因此它按一次覆盖、再按一次回到「跟随设置（含自动检测）」。
        //
        // 键位沿用 U（这个开关以前叫 UILess，老用户已经记住了）；它和宿主驱动的
        // 真 UILess 不是一回事——那个没有开关，由 `ActivateEx` 的 dwflags 决定。
        //
        // 必须放在 `is_shift` 判断之后：Shift 按下时那条已经先返回了，
        // 而 `note_shift_combo` 也记下了「Shift 是配合别的键用的」，
        // 抬起时不会误切中英。
        if FeiheTextService::ctrl_only() && FeiheTextService::shift_down() && vk == 0x55 {
            config::toggle_popup_override();
            // 不管切到哪一档，都用「当前的实际结论」决定窗口该显示还是收起
            if config::no_popup() {
                self.hide_candidates();
                statusbar::hide();
            } else {
                statusbar::show();
            }
            if self.is_composing() {
                self.commit_current();
            }
            return Ok(BOOL::from(true));
        }

        // ── Shift + 字母：直接上屏大写 ──────────────────────
        //
        // 中文态下 Shift 不进编码，`A` 和 `Shift+A` 都会往组合串里塞一个 `a`，
        // 于是「按住 Shift 想打大写字母」和直接敲键没区别。用户按住 Shift 想要
        // 的显然是大写字母本身，所以这里把已有组合串先结掉，再把大写字母直插文档。
        //
        // 位置有讲究：必须在 `modifiers_down()` 之前（那里会把键交还应用，大写
        // 就变成「先切英文再打」），也必须在 `Ctrl+Shift+U` 之后（那个组合同样
        // 带 Shift，不能被这里抢走）。条件里排除 Ctrl/Alt/Win，`Ctrl+Shift+A`
        // 这类系统快捷键仍然原样交还。
        if !FeiheTextService::modifiers_down() && FeiheTextService::shift_down() {
            if let Some(ch) = FeiheTextService::shifted_letter(vk) {
                let mut buf = [0u8; 4];
                let letter = ch.encode_utf8(&mut buf);
                // 上屏和提交必须合成一个 EditOp（`pending_op` 只有一个槽位），
                // 两个函数都接受 suffix，正好一起粘上去。
                if !self.segments.borrow().is_empty() {
                    self.commit_segments(letter);
                } else if self.is_composing() {
                    self.commit_with(letter);
                } else {
                    self.insert_direct(letter);
                }
                return Ok(BOOL::from(true));
            }
        }

        // ── 中文态 Shift+标点：`￥` `……` `——` `《》` `！` `？` `：` `“”` ──────
        //
        // 位置紧跟在上面那条之后：同一个 Shift 分支里，字母走「大写直出」，
        // 表里的标点键走中文符号（见 `SHIFT_PUNCT`），其余 Shift 组合（`@` `#`
        // `%` `&` `*` `|` `{` `}`）照旧交还应用。
        //
        // 必须自己判中文态——这条路径在下面「英文态整段交还应用」之前，英文态
        // `Shift+4` 仍然是 `$`、`Shift+-` 仍然是 `_`（ASCII 符号由键盘布局决定）。
        //
        // 三种态都要接住（分词 / 组合 / 空闲），否则「打到一半按 Shift+4」会走到
        // 数字键那条分支去选第 4 个候选、`Shift+-` 会去翻上一页——用户按的是符号，
        // 不是选词也不是翻页。
        //
        // `resolve_punct` 放在这里而不是查表时：只有真上屏才翻转引号交替位。
        if insert::chinese()
            && !FeiheTextService::modifiers_down()
            && FeiheTextService::shift_down()
        {
            if let Some(p) = FeiheTextService::chinese_shift_punct(
                vk,
                FeiheTextService::layout_shift_char_is,
            ) {
                let text = self.resolve_punct(p);
                if !self.segments.borrow().is_empty() {
                    self.commit_segments(text);
                } else if self.is_composing() {
                    self.commit_with(text);
                } else {
                    self.insert_direct(text);
                }
                return Ok(BOOL::from(true));
            }
        }

        // 组合态下按修饰键（Ctrl / Alt / Win）：先把组合串提交，键原样交给应用。
        // 否则 Ctrl+A、Ctrl+C 会被当成字母吃进组合串。
        //
        // 唯一的例外是 Ctrl+数字 = 「置顶当前候选」。它必须在下面那条之前处理，
        // 否则会被当成普通修饰键组合直接提交掉。组合态下按 Ctrl+1 没人是想切
        // 浏览器标签页——那会儿用户正盯着候选窗选词。
        if FeiheTextService::ctrl_only() && (0x31..=0x39).contains(&vk) && self.is_composing() {
            if self.pin_candidate((vk - 0x30) as usize) {
                return Ok(BOOL::from(true));
            }
        }

        if FeiheTextService::modifiers_down() {
            if self.is_composing() {
                self.commit_current();
            }
            return Ok(BOOL::from(false));
        }

        // 英文态：不组合、不拦键——**标点除外**。全角开关开着时，标点键自己
        // 插全角形式（，．；……占一个汉字宽），然后把键吞掉，否则应用会插半角。
        // 全角关着（半角）时维持老样子：一切原样进应用，标点由键盘布局决定。
        if !insert::chinese() {
            if self.is_composing() {
                self.commit_current();
            }
            if let Some(ch) = FeiheTextService::fullwidth_ascii_for(vk) {
                let mut buf = [0u8; 4];
                self.insert_direct(ch.encode_utf8(&mut buf));
                return Ok(BOOL::from(true));
            }
            return Ok(BOOL::from(false));
        }

        // 分词模式：左右移段、数字选词、空格确认、回车整体上屏
        if !self.segments.borrow().is_empty() {
            return self.on_segment_key(vk);
        }

        if !self.is_composing() {
            // 注意：WinUI3 / CoreText 宿主不会调用 OnTestKeyDown，OnKeyDown 会收到
            // 任意按键（实测 Ctrl、退格都会进来）。这里必须自己过滤，只认字母，
            // 否则控制字符会被塞进组合串并 SetText 到文档里，表现为「打出符号」。
            if FeiheTextService::is_code_key(vk) {
                let Some(ch) = FeiheTextService::code_char(vk) else {
                    return Ok(BOOL::from(false));
                };
                // 分隔符不能开新组合串（没有可分隔的东西），落到下面的全角标点分支
                if ch != FeiheTextService::SEP {
                    self.code.borrow_mut().push(ch);
                    self.refresh();
                    self.start_composition();
                    return Ok(BOOL::from(true));
                }
            }

            // 全角标点：自己插字，不建组合串
            if let Some(p) = FeiheTextService::chinese_punct_for(vk) {
                let punct = self.resolve_punct(p);
                self.insert_direct(punct);
                return Ok(BOOL::from(true));
            }
            return Ok(BOOL::from(false));
        }

        // 计算模式（`/c…`）：数字和运算符归算式，不归选词、也不归翻页。
        // 必须放在 `handle_page_key` 之前——`-` 和 `=` 在这里是减号，不是翻页键。
        if FeiheTextService::in_calc(&self.code.borrow()) {
            if let Some(ch) = FeiheTextService::calc_char(vk, FeiheTextService::shift_down()) {
                self.code.borrow_mut().push(ch);
                self.refresh();
                self.update_composition();
                return Ok(BOOL::from(true));
            }
            // 算式里没有别的字母（`x` 上面已经当乘号收下了）。吞掉而不是让它进编码，
            // 否则 `/c1+2a` 这种会变成一个算不出来的码，候选整片消失。
            if vk.is_ascii_uppercase() {
                return Ok(BOOL::from(true));
            }
        }

        // - / = 和 ↑ / ↓：翻页。放在 match 之前，因为 match 里没法写
        // `VK_OEM_MINUS.0 as u8` 这种带转换的模式；而且分词模式要走同一套，
        // 所以抽成 handle_page_key 而不是在 match 里列四条 arm。
        if let Some(turned) = self.handle_page_key(vk) {
            // 不弹窗模式下候选在组合串里，翻页要一起刷（见 handle_page_key 的注释）
            if turned && config::no_popup() {
                self.update_composition();
            }
            return Ok(BOOL::from(true));
        }

        match vk {
            // 空格：提交选中候选
            0x20 => {
                self.commit_current();
                Ok(BOOL::from(true))
            }
            // 回车：把已输入的编码原样上屏，不选候选
            0x0D => {
                self.commit_raw();
                Ok(BOOL::from(true))
            }
            // Esc：取消
            0x1B => {
                self.cancel();
                Ok(BOOL::from(true))
            }
            // 退格：删一个双拼键
            0x08 => {
                self.backspace();
                Ok(BOOL::from(true))
            }
            // 1-9：选第 n 个候选（Shift 组合见 `select_digit`：那是上档标点）
            v if FeiheTextService::select_digit(
                v,
                FeiheTextService::shift_down(),
                FeiheTextService::layout_shift_char_is,
            )
            .is_some() =>
            {
                self.pick((vk - 0x30) as usize);
                Ok(BOOL::from(true))
            }
            // 左右：先把整串切成段逐字选（同码第二个自造词就靠这条路），
            // 拆不开的（单个音节）才退回页内移动
            0x25 => {
                if !self.arrow_into_segments(-1) {
                    self.move_selection(-1);
                }
                Ok(BOOL::from(true))
            }
            0x27 => {
                if !self.arrow_into_segments(1) {
                    self.move_selection(1);
                }
                Ok(BOOL::from(true))
            }
            // 上下：翻页（和 - / = 一起由 handle_page_key 统一处理）
            // 这里不再单独列 0x26 / 0x28，避免两处逻辑走岔
            // Tab：进入/退出辅助码筛选（辅助码关闭时把 Tab 还给应用）
            0x09 => {
                let mode = config::get().assist_mode;
                if mode == AssistMode::Off {
                    self.commit_current();
                    return Ok(BOOL::from(false));
                }
                let next = !self.assist_active.get();
                self.assist_active.set(next);
                // 用户亲手按的 Tab，这条辅助码就是他的本意，不许再自动撤销
                self.assist_auto.set(false);
                if next {
                    // 连打之后再按 Tab：末尾的形码该挪进辅助码（`ddj` → `dd j`）。
                    // 只动编码，不动候选——随后 `refresh` 统一重算。
                    if !config::pinyin_mode() {
                        let code = self.code.borrow().clone();
                        if let Some((head, tail)) =
                            FeiheTextService::split_trailing_assist(&code, mode.max_keys(), |p, a| {
                                FeiheTextService::assist_hit(p, a, mode)
                            })
                        {
                            self.code.borrow_mut().clone_from(&head);
                            self.assist.borrow_mut().clone_from(&tail);
                        }
                    }
                } else {
                    self.assist.borrow_mut().clear();
                    // Tab 退出 = 明确说「这键不是辅助码」，同一次输入里别再自动拆
                    self.assist_direct_denied.set(true);
                }
                self.refresh();
                self.update_composition();
                Ok(BOOL::from(true))
            }
            // 编码键：累积双拼码；辅助码态下累积辅助码
            v if FeiheTextService::is_code_key(v) => {
                if let Some(ch) = FeiheTextService::code_char(v) {
                    // `/` 是快捷输入的引导符，只能出现在**开头**。已经有编码时它不是
                    // 引导符，而是普通标点：先上屏当前候选，再让斜杠落到文档里。
                    //
                    // 以前这里直接 `return true` 把键吞掉——用户打「你好/」，斜杠凭空
                    // 消失，候选窗照旧，没有任何反馈；分词态更糟，那条路会把它塞进编码
                    // （`de` → `de/`），候选当场清空。
                    if ch == quick::PREFIX && !self.code.borrow().is_empty() {
                        if let Some(p) = FeiheTextService::chinese_punct_for(v) {
                            let punct = self.resolve_punct(p);
                            self.commit_with(punct);
                            return Ok(BOOL::from(true));
                        }
                        self.commit_current();
                        return Ok(BOOL::from(false));
                    }
                    if ch == FeiheTextService::SEP {
                        // 一简次选键：单键后面本来就插不了分隔符（见 `brief_alt`），
                        // 分号在这个位置是空键，接过来当 `d;` → 打。
                        if vk == VK_OEM_1.0 as u8 {
                            let alt = FeiheTextService::brief_alt(&self.code.borrow());
                            if let Some(w) = alt {
                                self.commit_literal(w);
                                return Ok(BOOL::from(true));
                            }
                        }
                        // 手动分隔：位置不合理就吞掉，不打扰用户
                        if !FeiheTextService::can_insert_sep(&self.code.borrow()) {
                            return Ok(BOOL::from(true));
                        }
                        self.code.borrow_mut().push(ch);
                    } else if self.assist_active.get() {
                        self.assist.borrow_mut().push(ch);
                        // 自动拆出来的辅助码，加一个字母之后筛空了（第 3 键猜错，
                        // 用户其实在打更长的码）或者刚好把一个两字词的码补完整了
                        // （`yk`+`wf` ← `ykwf` 英文）→ 趁现在并回编码，别把用户
                        // 锁在辅助码态里翻不到想要的词。见 `assist_should_fold_back`。
                        self.undo_auto_assist();
                    } else {
                        self.code.borrow_mut().push(ch);
                    }
                }
                // 3 键直出：默认关，开了就在 refresh 之前把末尾那 1 键挪进辅助码
                self.auto_assist();
                self.refresh();
                self.update_composition();
                // 顺序要紧：先给它自动分词的机会，分词也不行才纠错
                self.maybe_split();
                self.try_correction();
                Ok(BOOL::from(true))
            }
            // 其他键：先提交，再把键还给应用。
            //
            // 全角标点例外——不能把键还给应用，应用会插半角。自己粘上去，
            // 并且要吞掉这个键（返回 true），否则用户会得到「，,」两个字符。
            _ => {
                if let Some(p) = FeiheTextService::chinese_punct_for(vk) {
                    let punct = self.resolve_punct(p);
                    self.commit_with(punct);
                    return Ok(BOOL::from(true));
                }
                self.commit_current();
                Ok(BOOL::from(false))
            }
        }
    }

    fn OnTestKeyUp(
        &self,
        _pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        // 只有 Shift 需要「测试」，其它键抬起我们都不关心
        let vk = (wparam.0 & 0xff) as u8;
        Ok(BOOL::from(FeiheTextService::is_shift(vk)))
    }

    fn OnKeyUp(
        &self,
        _pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = (wparam.0 & 0xff) as u8;

        // 单击 Shift（期间没按别的键）→ 切中英。
        // 必须在抬起时判定：按下时还无法区分「单击」和「Shift+A」。
        // 单击 Shift（按住期间没按过别的键）→ 切中英。
        // 必须在抬起时判定：按下时还无法区分「单击」和「Shift+A」。
        if FeiheTextService::is_shift(vk) {
            let used = self.shift_used.replace(false);
            if !used {
                self.toggle_chinese();
            }
        }
        Ok(BOOL::from(false))
    }

    fn OnPreservedKey(&self, _pic: Ref<'_, ITfContext>, _rguid: *const GUID) -> Result<BOOL> {
        Ok(BOOL::from(false))
    }
}

// ─────────────────────────────────────────────────────────────
// Composition sink
// ─────────────────────────────────────────────────────────────

impl ITfCompositionSink_Impl for FeiheTextService_Impl {
    fn OnCompositionTerminated(
        &self,
        ec: u32,
        composition: Ref<'_, ITfComposition>,
    ) -> Result<()> {
        // 宿主结束时残留文本还会留在文档里：把下划线属性一起清掉。
        if let (Ok(comp), Some(ctx)) = (composition.ok(), self.context.borrow().as_ref()) {
            if let Ok(range) = unsafe { comp.GetRange() } {
                unsafe { crate::displayattr::clear(ctx, ec, &range) };
            }
        }
        // 系统或宿主应用主动结束了组合（点了别处、应用被关掉等）。
        // 这条**一定要记**：它会连编码一起清掉，从外面看就是「刚敲的字母没了」。
        // 以前这里是全静默的，日志里「组合没了」和「宿主没派发按键」因此分不开。
        crate::dlog!(
            "OnCompositionTerminated: 宿主结束了组合 code={:?} fg={}",
            self.code.borrow(),
            crate::diag::fg_class()
        );
        self.composition.borrow_mut().take();
        self.clear_state();
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────
// 显示属性（组合串下划线）：TSF 来 QI 本对象取样式
// ─────────────────────────────────────────────────────────────

impl ITfDisplayAttributeProvider_Impl for FeiheTextService_Impl {
    fn EnumDisplayAttributeInfo(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        Ok(crate::displayattr::DisplayAttributeEnum::new().into())
    }

    fn GetDisplayAttributeInfo(&self, guid: *const GUID) -> Result<ITfDisplayAttributeInfo> {
        if guid.is_null() {
            return Err(Error::from(E_INVALIDARG));
        }
        // SAFETY: TSF 传进来的 guid 指针在调用期间有效
        let guid = unsafe { *guid };
        if guid == crate::clsid::GUID_DISPLAY_FEIHE {
            Ok(crate::displayattr::DisplayAttributeInfo.into())
        } else {
            Err(Error::from(E_INVALIDARG))
        }
    }
}

// ─────────────────────────────────────────────────────────────
// Edit session：唯一允许写文档的地方
// ─────────────────────────────────────────────────────────────

impl ITfEditSession_Impl for FeiheTextService_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        self.run_edit_session(ec)
    }
}

impl FeiheTextService_Impl {
    fn run_edit_session(&self, ec: u32) -> Result<()> {
        let Some(op) = self.pending_op.borrow_mut().take() else {
            return Ok(());
        };
        let Some(context) = self.context.borrow().as_ref().cloned() else {
            self.composition.borrow_mut().take();
            return Ok(());
        };

        unsafe {
            match op {
                EditOp::Start => {
                    if self.begin_composition(&context, ec).is_err() {
                        // 组合串没开起来（宿主刚拿到焦点、选区还没就绪、文档只读……）。
                        // **编码保留，不清状态**：下一个键会再试一次（见下面 Update 的
                        // else 分支），用户打进去的字一个都不会丢。
                        //
                        // 以前这里连 code 一起清掉：屏幕上什么都不出现，用户看到的就是
                        // 「第一个键没了、输入法像闪退」，而且只发生在新窗口/新输入框的
                        // 第一次按键上，重敲一次又好了——最难查的那类 bug。
                        crate::dlog_change!(
                            KEY_REFUSE,
                            32,
                            "组合串开不起来，编码保留待重试（fg={} code={}）",
                            crate::diag::fg_class(),
                            self.code.borrow()
                        );
                    }
                }
                EditOp::Update(text) => {
                    // 先把引用 clone 出来，避免 RefCell 借用跨越 EndComposition 之类的重入
                    let comp = self.composition.borrow().as_ref().cloned();
                    if let Some(comp) = comp {
                        let written = (|| -> Result<()> {
                            let r = comp.GetRange()?;
                            r.SetText(ec, 0, &to_utf16(&text))?;
                            crate::displayattr::apply(&context, ec, &r);
                            r.Collapse(ec, TF_ANCHOR_END)?;
                            put_caret(&context, ec, &r);
                            self.remember_caret(&context, ec, &r);
                            Ok(())
                        })();
                        if let Err(e) = written {
                            // 组合串已经失效（宿主换了文档 / 只读区 / range 被回收）。
                            // 必须先结束它再清状态：留着就是一个「文档里在组合、我们
                            // 这边没有引用」的僵尸串，宿主从此不画光标。
                            crate::dlog_change!(
                                KEY_REFUSE,
                                33,
                                "组合串更新失败，已结束组合（fg={} err={e:?}）",
                                crate::diag::fg_class()
                            );
                            self.composition.borrow_mut().take();
                            let _ = comp.EndComposition(ec);
                            self.clear_state();
                        }
                    } else {
                        // 手上没有组合对象，但编码里有字：说明上一次 Start 没落地，或者
                        // 宿主在别处把组合串结束了而我们没收到通知。这时**重新开一串**，
                        // 别让用户后面打的每个键都写进虚空（症状就是「输入法像死了，
                        // 点一下输入框又好了」）。
                        let _ = self.begin_composition(&context, ec);
                    }
                }
                EditOp::Commit(text) => {
                    // 简繁转换只在这一个出口做：候选里存的永远是词库原文（简体），
                    // 显示层和上屏层各自转。这样切换字形不需要重建任何索引。
                    let text = crate::zhconv::apply(&text);
                    let comp = self.composition.borrow_mut().take();
                    if let Some(comp) = comp {
                        let written = (|| -> Result<()> {
                            let r = comp.GetRange()?;
                            // 下划线只属于组合串：上屏前清掉，别留在正文上
                            crate::displayattr::clear(&context, ec, &r);
                            r.SetText(ec, 0, &to_utf16(&text))?;
                            r.Collapse(ec, TF_ANCHOR_END)?;
                            put_caret(&context, ec, &r);
                            // 上屏后光标右移了：联想窗要贴新位置，不能贴旧位置
                            // （贴旧位置会盖住刚打出来的字）。必须在 EndComposition
                            // 之前取——那之后这个 range 就失效了。
                            self.store_caret(&context, ec, &r);
                            Ok(())
                        })();
                        if let Err(e) = written {
                            // 写失败时**不能**再补插一遍：SetText 可能已经生效，
                            // 补插就是「你好你好」。记录一笔，让日志能说明白。
                            crate::dlog_change!(
                                KEY_REFUSE,
                                34,
                                "上屏写组合串失败（fg={} err={e:?}）",
                                crate::diag::fg_class()
                            );
                        }
                        let _ = comp.EndComposition(ec);
                    } else {
                        // 没有组合串（Start 没落地 / 宿主结束了组合）：**字不能丢**，
                        // 直接插到光标处。以前这条 else 是空的，空格一按下去候选就
                        // 凭空消失，用户只能重打。
                        if let Ok(range) = caret_range(&context, ec) {
                            range.SetText(ec, 0, &to_utf16(&text))?;
                            range.Collapse(ec, TF_ANCHOR_END)?;
                            put_caret(&context, ec, &range);
                            self.store_caret(&context, ec, &range);
                        }
                    }
                    self.hide_candidates();
                }
                EditOp::Insert(text) => {
                    // 标点、软键盘符号转换是空操作（它们本来就不在简繁映射里），
                    // 但快捷输入的日期/星期文本要跟着走，所以统一在这里过一遍
                    let text = crate::zhconv::apply(&text);
                    let Ok(range) = caret_range(&context, ec) else {
                        crate::dlog_change!(
                            KEY_REFUSE,
                            37,
                            "直插拿不到光标 range（fg={}）",
                            crate::diag::fg_class()
                        );
                        return Ok(());
                    };
                    if let Err(e) = range.SetText(ec, 0, &to_utf16(&text)) {
                        crate::dlog_change!(
                            KEY_REFUSE,
                            38,
                            "直插 SetText 失败（fg={} err={e:?}）",
                            crate::diag::fg_class()
                        );
                        return Ok(());
                    }
                    range.Collapse(ec, TF_ANCHOR_END)?;
                    put_caret(&context, ec, &range);
                    // 标点插进去之后光标也动了：下一次联想（以及状态浮窗跟随）
                    // 用的是这个新位置。
                    self.store_caret(&context, ec, &range);
                }
                EditOp::Cancel => {
                    let comp = self.composition.borrow_mut().take();
                    if let Some(comp) = comp {
                        // 清空失败也**必须**结束组合，否则留下僵尸串（光标消失）。
                        let _ = (|| -> Result<()> {
                            let r = comp.GetRange()?;
                            crate::displayattr::clear(&context, ec, &r);
                            r.SetText(ec, 0, &[])?;
                            r.Collapse(ec, TF_ANCHOR_END)?;
                            put_caret(&context, ec, &r);
                            Ok(())
                        })();
                        let _ = comp.EndComposition(ec);
                    }
                    self.hide_candidates();
                }
            }
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────
// TSF 小工具
// ─────────────────────────────────────────────────────────────

fn to_utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe fn caret_range(context: &ITfContext, ec: u32) -> Result<ITfRange> {
    let mut sel = [TF_SELECTION::default()];
    let mut fetched: u32 = 0;
    context.GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)?;
    if fetched == 0 {
        return Err(Error::new(E_FAIL, "no selection"));
    }
    sel[0]
        .range
        .take()
        .ok_or_else(|| Error::new(E_FAIL, "selection has no range"))
}

/// 把插入符放到 range 末尾（range 已 Collapse 到 END）
unsafe fn put_caret(context: &ITfContext, ec: u32, range: &ITfRange) {
    let mut sel = [TF_SELECTION::default()];
    let mut fetched: u32 = 0;
    if context
        .GetSelection(ec, TF_DEFAULT_SELECTION, &mut sel, &mut fetched)
        .is_err()
        || fetched == 0
    {
        return;
    }
    // TF_SELECTION.range 是 ManuallyDrop，数组析构时不会释放里面的引用，
    // 所以两处引用都要手动 take 出来让 Option 自己 drop：
    //   1) GetSelection 返回给我们的那份（由调用方负责释放）
    //   2) 我们 clone 进去、SetSelection 内部会 AddRef 的那份
    drop(sel[0].range.take());
    sel[0].range.replace(range.clone());
    let _ = context.SetSelection(ec, &sel);
    drop(sel[0].range.take());
}

unsafe fn caret_screen_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<RECT> {
    let view = context.GetActiveView().ok()?;
    let mut rc = RECT::default();
    let mut clipped = BOOL::default();
    view.GetTextExt(ec, range, &mut rc, &mut clipped).ok()?;
    Some(rc)
}

#[cfg(test)]
mod tests {
    /// UILess 只在**真全屏**时生效。
    ///
    /// 反例就是用户报的那次：Windows 11 记事本带着 `TF_TMAE_UIELEMENTENABLEDONLY`
    /// 激活 TSF，`BeginUIElement` 回 `show = FALSE` 表示「我来画」，然后什么都没画。
    /// 窗口化宿主 DWM 正常，自绘窗口一定能上屏，没有理由把候选交出去。
    #[test]
    fn ui_less_only_when_really_fullscreen() {
        assert!(ui_less_allowed(true, true), "真全屏：交给宿主画，这是游戏里唯一能显示的路");
        assert!(
            !ui_less_allowed(true, false),
            "窗口化宿主（记事本 / 浏览器）：必须自绘，交出去就是一片空白"
        );
        assert!(!ui_less_allowed(false, true), "宿主没要求就照旧自绘");
        assert!(!ui_less_allowed(false, false));
    }

    use super::*;

    /// 前缀候选落成逐段态：第一段是**用户选好的词**（`picked`），后面是剩下的码。
    ///
    /// 现场（用户报障）：`xtxirfhenwrs` 的候选轴是「学习任何内容 / 学习 / 学」，
    /// 点「学」必须只吃 2 键，剩下 `xirfhenwrs` 留在组合串里继续选。以前没有这个
    /// 段表，点它不仅上屏「学」，整串码还被 `clear_state()` 一起丢掉。
    #[test]
    fn prefix_segments_keep_rest() {
        let _g = crate::config::test_guard();
        let _g2 = lock();
        config::set_pinyin_mode(false);
        let segs = FeiheTextService::prefix_segments(
            "xtxirfhenwrs",
            2,
            "学",
            vec!["xirf".to_string(), "henw".to_string(), "rs".to_string()],
            |c| Some(format!("[{c}]")),
        );
        assert_eq!(segs.len(), 4, "第一段 + 剩余三段：{segs:?}");
        assert_eq!(segs[0].code, "xt");
        assert_eq!(segs[0].word, "学");
        assert!(segs[0].picked, "用户点过的段要算确认过：回车也不能还原成字母");
        assert_eq!(segs[1].code, "xirf");
        assert!(!segs[1].picked);
        // 段码拼起来还是整串 —— `remember_phrase` 靠这个等式判定「码和词对得上」
        let joined: String = segs.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(joined, "xtxirfhenwrs");
    }

    /// 剩下的码切不成多段时，那一段**按字母**留着：不丢、也不瞎猜成别处的词。
    ///
    /// 现场：`xtxirfhenwr`（差一键）时点「学习」，剩的 `xirfhenwr` 不是一个完整音节。
    /// 交给 `merge_segments` 的空词兜底去补查，会被前缀匹配凑出「袭人河内容」——
    /// 用户少打的那一键被输入法替他补完了。所以这里直接把字母填进段词。
    #[test]
    fn prefix_segments_keep_unsplittable_rest_as_letters() {
        // `syllables` / `segment_display` 都读 config（方案、简繁），要这两把锁
        let _g = crate::config::test_guard();
        let _g2 = lock();
        config::set_pinyin_mode(false);
        let segs = FeiheTextService::prefix_segments(
            "xtxirfhenwr",
            4,
            "学习",
            Vec::new(),
            |_| Some("袭人河内容".to_string()),
        );
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[1].code, "rfhenwr");
        assert_eq!(
            segs[1].word, "rfhenwr",
            "半截码填字母：不能让它落到 merge_segments 的空段补查上去凑词"
        );
        assert_eq!(
            FeiheTextService::merge_segments(&segs),
            "学习rfhenwr",
            "上屏：选过的段出汉字，没打完的那截出字母"
        );
        assert_eq!(
            FeiheTextService::raw_text(&segs),
            "学习rfhenwr",
            "回车原样上屏：选过的段仍是汉字"
        );
        // 组合串要**看得见**那半截
        assert_eq!(FeiheTextService::segment_display(&segs[1]), "rfhenwr");
        assert_eq!(FeiheTextService::segment_display(&segs[0]), "学习");
    }

    /// 测试用：把 `Punct` 摊平成实际文本，`Pair` 取左半。
    ///
    /// 双引号的方向由 `next_quote` 单独测（它有状态，断言里每调一次都会翻一位），
    /// 其余断言只关心「这个键映射到哪个符号」。
    fn flat(p: Option<Punct>) -> Option<&'static str> {
        match p? {
            Punct::One(s) => Some(s),
            Punct::Pair(l, _) => Some(l),
        }
    }

    /// 反引号已经彻底退出键位表，只有测试还要断言「它确实什么都不做」。
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_OEM_3;

    /// 碰 `SCHEME` / `pinyin_mode` 的用例统一拿 dict 模块那把共享锁串行，
    /// 否则和 dict.rs 的测试并行跑会互相篡改（小鹤码在微软方案下查不到）。
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        dict::scheme_guard()
    }

    /// 错音容错只能**追加**，绝不能挤掉或重排正常候选。
    ///
    /// `zhongqing` 在词库里本来就有「钟情」，用户想打的「重庆」挂在 chóng 下面。
    /// 如果容错词抢了 0 号位，正常打字的人按空格就会上屏一个自己没想要的词。
    #[test]
    fn wrong_reading_appends_at_end() {
        let mut list: Vec<Cow<'static, str>> = vec![Cow::Borrowed("钟情")];
        FeiheTextService::append_wrong_reading(&mut list, "zhongqing", true);
        assert_eq!(list[0], "钟情", "正常候选被挤掉了");
        assert!(
            list.iter().skip(1).any(|w| w == "重庆"),
            "没把重庆补进来：{list:?}"
        );

        // 已经在候选里（打对了读音）就不该重复
        let mut dup: Vec<Cow<'static, str>> = vec![Cow::Borrowed("重庆")];
        FeiheTextService::append_wrong_reading(&mut dup, "chongqing", true);
        assert_eq!(dup.len(), 1, "重复追加：{dup:?}");

        // 不相干的码一个都不该加
        let mut none: Vec<Cow<'static, str>> = Vec::new();
        FeiheTextService::append_wrong_reading(&mut none, "nihao", true);
        assert!(none.is_empty(), "乱给了：{none:?}");
    }

    /// 用户报「翻页选字上屏了第一页的字」的那个码，数据层面重现一遍。
    ///
    /// `fwhe` 切成 `[飞][鹤]`；「鹤」当时在 `he` 的第二页第 3 位（下标 11）。
    /// `confirm_segment` 当年把数字键当页内序号用，按 3 取到的是 `list[2]`「何」，
    /// 也就是第一页那个字。这条测试不测 UI，只钉住「跨页时全表下标怎么算」。
    ///
    /// 具体名次**刻意不写死**：动态词频会把它挪走（用户选过几次「鹤」之后它就
    /// 上第一页了），那就是本条用例被自己的正常使用弄红——要钉的是换算，不是座次。
    #[test]
    fn fwhe_splits_with_he_on_second_page() {
        let has = |p: &str| !FeiheTextService::lookup_any(p, 1).is_empty();
        assert_eq!(FeiheTextService::plan_segments("fwhe", has), ["fw", "he"]);

        let he = FeiheTextService::lookup_any("he", 45);
        assert!(he.iter().any(|w| w.as_ref() == "鹤"), "he 的候选里应该有 鹤");
        assert!(
            he.len() > candidate::PAGE_SIZE,
            "he 的候选得不止一页，否则跨页这件事根本不存在"
        );

        // 目标项取**列表自己的**第 2 页第 3 项，不写死「鹤」：这台机器上的动态
        // 词频会把常选的字顶上来（选过几次「鹤」它就跑到第一页了），写死具体字
        // 等于让用户正常打字把测试弄红。要钉的是下标换算，不是某个字的座次。
        let idx = candidate::PAGE_SIZE + 2;
        let target = he[idx].to_string();
        let pos = he.iter().position(|w| **w == target).unwrap();
        assert_eq!(pos / candidate::PAGE_SIZE, 1, "第 2 页第 3 项的全表下标必须是 9 + 2");
        assert_eq!(pos % candidate::PAGE_SIZE, 2);
    }

    /// 用户报的「zuci 只有组词一个候选，想再造祖祠」：判据是「第一候选是个词」
    /// 且能切成两段。`backspace_into_segments` 就卡这两个条件。
    #[test]
    fn zuci_unique_candidate_is_splittable() {
        let has = |p: &str| !FeiheTextService::lookup_any(p, 1).is_empty();
        // **不要断言 `len == 1`。** 基础词库里 `zuci` 确实只有「组词」，但这台机器
        // 上用退格造过「祖祠」之后 phrase.txt 会多一条，候选就成了两条——拿这条
        // 用例自己的产物把它判红是荒谬的（CI 不带个人词库，本地必红）。
        // 这里只钉「成词词条在、能拆成两段、两段都出得了字」。
        assert!(
            FeiheTextService::lookup_any("zuci", 45)
                .iter()
                .any(|w| w.as_ref() == "组词"),
            "zuci 的候选里应该有「组词」"
        );
        assert_eq!(FeiheTextService::plan_segments("zuci", has), ["zu", "ci"]);

        // 两段的候选里都得有用户要的字，否则「切成段」也拼不出祖祠
        let zu = FeiheTextService::lookup_any("zu", 45);
        let ci = FeiheTextService::lookup_any("ci", 45);
        assert!(zu.iter().any(|w| w.as_ref() == "祖"), "zu 应该有 祖");
        assert!(ci.iter().any(|w| w.as_ref() == "祠"), "ci 应该有 祠");
    }

    /// 退格进逐字的判据：**第一候选是不是词**。
    ///
    /// 原来是「候选恰好 1 条」，用户造过一个同码词之后这个条件就永远不成立，
    /// 入口等于消失（`xrji` 按退格只会少一个字母）。现在放宽成「第一候选是多字词」，
    /// 单字（`de` → 的）仍然走删字母——那才是退格最常用的场景。
    #[test]
    fn backspace_splits_only_when_top_candidate_is_a_word() {
        // 这批用例会走到 `dict::lookup` → `config::dir()`，而 core 的数据目录
        // 解析器是在 `test_guard()` 里注册的。不拿锁就会在 core 侧 panic。
        let _t = crate::config::test_guard();
        fn cand(v: &[&'static str]) -> Vec<Cow<'static, str>> {
            v.iter().map(|s| Cow::Borrowed(*s)).collect()
        }
        assert!(!FeiheTextService::backspace_splits(&[]), "没候选就删字母");
        assert!(
            FeiheTextService::backspace_splits(&cand(&["组词"])),
            "唯一命中一个词 → 逐字"
        );
        // xrji 的实际情况：璇玑在，但同码词不止一条
        assert!(
            FeiheTextService::backspace_splits(&cand(&["璇玑", "玄机", "悬记"])),
            "第一候选是词就该进逐字，哪怕候选有一屏"
        );
        // de 这类：第一候选是单字，退格仍然是改错
        assert!(
            !FeiheTextService::backspace_splits(&cand(&["的", "得", "地"])),
            "第一候选是单字时不许劫持退格"
        );
        assert!(
            !FeiheTextService::backspace_splits(&cand(&["abc", "abd"])),
            "英文候选不是「一个词占满」，不该进逐字"
        );

        // 用真实词库再钉一次：用户报的那个码必须真的会进逐字
        let xrji = FeiheTextService::lookup_any("xrji", 9);
        assert!(!xrji.is_empty(), "xrji 应该有候选");
        assert!(
            xrji[0].chars().count() >= 2,
            "xrji 的第一候选应该是词（实际 {:?}）",
            xrji.first()
        );
        assert!(
            FeiheTextService::backspace_splits(&xrji),
            "xrji 按退格必须进逐字（用户报的就是这个）"
        );
    }

    /// 用户报的「璇玑的第二个字打不出来」。
    ///
    /// `玑` 在 `ji` 的单字里排第 57 位，当年两键的候选额度是 45（5 页），
    /// 翻页到底也够不着——不是词库缺字，是被额度截断了。现在不设上限：
    /// 这条同时钉住「列表长度超过旧上限」和「玑真的在列表里」。
    /// **不要断言它的具体名次**——本机词频会把它往前挪。
    #[test]
    fn rare_single_char_is_reachable() {
        let list = FeiheTextService::lookup_any("ji", CANDIDATE_LIMIT);
        assert!(
            list.len() > 90,
            "ji 的候选应该超过旧上限 90（实际 {}），否则说明还在截断",
            list.len()
        );
        assert!(
            list.iter().any(|w| w.as_ref() == "玑"),
            "ji 的候选里应该有「玑」"
        );
    }

    /// 单键不截断：`n` 开头的单字一个不少（旧上限只给 18 个）。
    ///
    /// 这里**不**断言「候选里没有词组」：一简次选（`n` → 「内容」）会刻意往单键候选里
    /// 插一个常用两字词放在第二位，那是设计不是漏网。词库层「单键只出单字」由
    /// `dict::tests::single_key_yields_only_single_chars` 守。
    ///
    /// 这条原来叫 `single_key_returns_every_candidate`，断言「单键几千条」——那是
    /// 「候选不设上限」时期的样子。后来加了「词的码长最多比输入多一个音节」的收窄，
    /// 单键（半个音节）就只剩码长 ≤ 3 的单字，两字词（4 键）不再列进来：`n` 之后
    /// 还可能是 `ni`/`nu`/`na` 任何音节，这时把「你好」排进去纯属噪音。
    #[test]
    fn single_key_shows_every_single_char() {
        let one = FeiheTextService::lookup_any("n", CANDIDATE_LIMIT);
        let chars = one.iter().filter(|w| w.chars().count() == 1).count();
        assert!(
            chars > 100,
            "单键 n 的单字应该上百个，实际 {chars}（截断或者码长收窄写错了）"
        );
        // 同一个码查两次长度必须一致：全量、不截断，也不受翻页状态影响
        assert_eq!(
            FeiheTextService::lookup_any("n", CANDIDATE_LIMIT).len(),
            one.len()
        );
    }

    /// 「璇玑」是整词，不该逼用户去逐个选字。`extra_dict.txt` 里补了它。
    #[test]
    fn xuanji_is_a_whole_word() {
        let _g = crate::config::test_guard();
        // 码由 `encode_pinyin` 生成，不手写（手写双拼码太容易错）
        let code = shuangpin::encode_pinyin(Scheme::Xiaohe, "xuan ji").expect("xuan ji");
        assert!(
            FeiheTextService::lookup_any(&code, CANDIDATE_LIMIT)
                .iter()
                .any(|w| w.as_ref() == "璇玑"),
            "敲 {code}（xuan ji）的候选里应该有「璇玑」"
        );
    }

    /// 不弹窗模式下候选要拼进组合串：没有候选窗，这是用户唯一能看到候选的地方。
    #[test]
    fn no_popup_hint_lists_current_page() {
        let cands: Vec<Cow<'static, str>> = ["你好", "拟好", "你号"]
            .iter()
            .map(|s| Cow::Borrowed(*s))
            .collect();
        // 前缀是两个空格，序号从 1 开始，中间单空格分隔
        assert_eq!(
            FeiheTextService::format_candidates(&cands, 0),
            "  1.你好 2.拟好 3.你号"
        );
        // 空候选不产生任何尾部（否则组合串后面会挂两个空格）
        assert_eq!(FeiheTextService::format_candidates(&[], 0), "");
        // 翻页后从第 10 条起，序号重新从 1 数——用户按的就是页内序号
        let many: Vec<Cow<'static, str>> = (1..=12)
            .map(|i| Cow::Owned(format!("候选{i}")))
            .collect();
        assert_eq!(
            FeiheTextService::format_candidates(&many, 1),
            "  1.候选10 2.候选11 3.候选12"
        );
    }

    #[test]
    fn code_allowed_rejects_control_chars() {
        let _g = crate::config::test_guard();
        let _g = lock();
        config::set_pinyin_mode(false);
        // 组合串只允许编码字符：Ctrl / 退格漏进来时必须被拒
        assert!(FeiheTextService::code_allowed("nihc"));
        assert!(!FeiheTextService::code_allowed("nih\u{1}"));
        assert!(!FeiheTextService::code_allowed("ni\u{8}c"));
        // 快捷输入的引导符 + 字母是合法的
        assert!(FeiheTextService::code_allowed("/rq"));
        assert!(!FeiheTextService::code_allowed("/r1"));
        // 旧的 `\` 引导符已经让给顿号，反引号也不再是编码字符
        assert!(!FeiheTextService::code_allowed("\\rq"));
        assert!(!FeiheTextService::code_allowed("`rq"));
    }

    #[test]
    fn fullwidth_punct_only_for_unshifted_keys() {
        use FeiheTextService as S;
        assert_eq!(flat(S::fullwidth_punct(VK_OEM_COMMA.0 as u8)), Some("，"));
        assert_eq!(flat(S::fullwidth_punct(VK_OEM_PERIOD.0 as u8)), Some("。"));
        // 顿号只留 `\` 一个键（搜狗习惯）
        assert_eq!(flat(S::fullwidth_punct(VK_OEM_5.0 as u8)), Some("、"));
        // `/` 只在**已有编码**时当标点（编码为空时它是快捷输入引导符）；
        // 全角模式下给全角，别让用户打出一个半角斜杠夹在汉字中间
        assert_eq!(flat(S::fullwidth_punct(VK_OEM_2.0 as u8)), Some("／"));
        // 反引号 = 间隔号（人名中间那个点），和搜狗一致；Shift+` 仍是 `～`
        assert_eq!(flat(S::fullwidth_punct(VK_OEM_3.0 as u8)), Some("·"));
        // 字母键不是标点
        assert_eq!(S::fullwidth_punct(0x41), None);
    }

    /// 中文态下 Shift 组合出中文标点（搜狗规则），不是 ASCII。
    ///
    /// 分两类：**没有半角对位**的（省略号/破折号是双字符、书名号 U+300A/300B）
    /// 和**有对位**的（`！？：（）＋～`）。双引号单独测——它有状态。
    #[test]
    fn shift_combos_give_chinese_punctuation() {
        use FeiheTextService as S;
        let ok = |_vk: u8, _ascii: char| true;
        for (vk, want) in [
            (VK_4.0 as u8, "￥"),
            (VK_6.0 as u8, "……"),
            (VK_OEM_MINUS.0 as u8, "——"),
            (VK_OEM_COMMA.0 as u8, "《"),
            (VK_OEM_PERIOD.0 as u8, "》"),
            (VK_1.0 as u8, "！"),
            (VK_9.0 as u8, "（"),
            (VK_0.0 as u8, "）"),
            (VK_OEM_1.0 as u8, "："),
            (VK_OEM_2.0 as u8, "？"),
            (VK_OEM_3.0 as u8, "～"),
            (VK_OEM_PLUS.0 as u8, "＋"),
        ] {
            assert_eq!(flat(S::chinese_shift_punct(vk, ok)), Some(want), "vk=0x{vk:02x}");
        }
    }

    /// 双引号是唯一「一个键出两个字符」的标点：交替成对，和搜狗一致。
    ///
    /// 交替状态必须**只在真正上屏时**翻转——`OnTestKeyDown` 也走查表逻辑，
    /// 它要是顺手解析一次，用户每次按键都会被多翻一位，方向就反了。
    /// 所以 `chinese_shift_punct` 只返回 `Punct::Pair`，翻转留给 `resolve_punct`。
    #[test]
    fn quote_pairs_alternate() {
        use FeiheTextService as S;
        let ok = |_vk: u8, _ascii: char| true;
        let p = S::chinese_shift_punct(VK_OEM_7.0 as u8, ok);
        assert_eq!(p, Some(Punct::Pair("“", "”")), "查表不该翻转状态");

        let open = Cell::new(true);
        assert_eq!(S::next_quote(&open, "“", "”"), "“");
        assert_eq!(S::next_quote(&open, "“", "”"), "”");
        assert_eq!(S::next_quote(&open, "“", "”"), "“", "第三次回到左引号");
        // 奇数次要能停在右引号上收尾（用户关掉引号后不清状态，下次接左）
        assert_eq!(S::next_quote(&open, "“", "”"), "”");
        assert!(open.get(), "翻回左引号待命");
    }

    /// 表的中间那一列就是布局校验的锚点：`layout_ok` 收到的是「这个键该给的 ASCII」。
    ///
    /// 布局不对（AZERTY 的数字键要 Shift 才出数字、德语 `$` `_` 要 AltGr）时整条失效，
    /// 用户拿到的仍是布局该给的字符。
    #[test]
    fn shift_table_anchors_on_the_ascii_char() {
        use FeiheTextService as S;
        let mut seen: Vec<(u8, char)> = Vec::new();
        let probe = |vk: u8, ascii: char| {
            seen.push((vk, ascii));
            false
        };
        assert_eq!(S::chinese_shift_punct(VK_6.0 as u8, probe), None);
        assert_eq!(seen, vec![(VK_6.0 as u8, '^')], "问了才知道布局对不对");
        // 布局说「不对」就一条都不换
        let no = |_: u8, _: char| false;
        for vk in [VK_4.0 as u8, VK_6.0 as u8, VK_OEM_MINUS.0 as u8] {
            assert_eq!(S::chinese_shift_punct(vk, no), None, "vk=0x{vk:02x}");
        }
    }

    /// 表外的 Shift 组合仍然交给应用。
    ///
    /// `@` `#` `%` `&` `*` 在中文里没有对位（`@` 还要留给邮箱）；`|` `{` `}`
    /// 在中文写作里基本只出现在代码中，换了会让中文态写代码的人吃亏——搜狗默认
    /// 也没换。
    #[test]
    fn other_shift_combos_are_left_alone() {
        let ok = |_: u8, _: char| true;
        for vk in [
            0x32u8,           // 2 @
            0x33,             // 3 #
            0x35,             // 5 %
            0x37,             // 7 &
            0x38,             // 8 *
            VK_OEM_5.0 as u8, // \ → |
            VK_OEM_4.0 as u8, // [ → {
            VK_OEM_6.0 as u8, // ] → }
            0x41,             // A（大写走 shifted_letter）
        ] {
            assert_eq!(
                FeiheTextService::chinese_shift_punct(vk, ok),
                None,
                "vk=0x{vk:02x} 不该被换掉"
            );
        }
    }

    /// 布局探测只在**命中表**时才发生——它在每次按键的判定路径上，
    /// 不能为 `A` `B` `;` 这些键白付一次 `VkKeyScanExW`。
    #[test]
    fn layout_probe_only_runs_for_table_keys() {
        use std::cell::Cell;
        let called = Cell::new(0);
        let probe = |_: u8, _: char| {
            called.set(called.get() + 1);
            true
        };
        assert_eq!(FeiheTextService::chinese_shift_punct(0x41, probe), None);
        assert_eq!(called.get(), 0, "字母键不该触发布局探测");
        let probe = |_: u8, _: char| {
            called.set(called.get() + 1);
            true
        };
        assert!(FeiheTextService::chinese_shift_punct(VK_6.0 as u8, probe).is_some());
        assert_eq!(called.get(), 1);
    }

    /// 本机布局下这五个锚点字符分别落在哪个键 + 什么修饰，以及布局闸是否放行。
    ///
    /// 排障用：用户报「按 Shift+- 出的是下划线不是破折号」时，先跑这一条看
    /// `布局命中=false` 的那一行——那就是他的键盘布局上这个字符本来就不在 Shift 上，
    /// 我们按设计不换（换成中文标点会打出他没按的字符）。
    #[test]
    #[ignore = "只在真机上跑，打印当前键盘布局的结果"]
    fn zz_probe_shift_table() {
        for (vk, ascii, cn) in FeiheTextService::SHIFT_PUNCT {
            let hit = FeiheTextService::layout_shift_char_is(vk, ascii);
            println!("vk=0x{vk:02X} ascii={ascii:?} -> {cn:?}  布局命中={hit}");
        }
    }

    /// 英文态的全角标点是**全角英文**，不是中文标点。
    ///
    /// 全角 = 占一个汉字宽（Unicode FF0x 区的独立码位），句号是「．」不是「。」。
    /// 「用哪套标点」跟中英切换走：中文态恒出中文标点（`fullwidth_punct`），
    /// 英文态全角开才出这套。两张表必须是不同的映射。
    #[test]
    fn fullwidth_ascii_differs_from_chinese_punct() {
        use FeiheTextService as S;
        // 句号：英文全角「．」(FF0E) ≠ 中文「。」(3002)
        assert_eq!(S::fullwidth_ascii(VK_OEM_PERIOD.0 as u8), Some('．'));
        assert_eq!(flat(S::fullwidth_punct(VK_OEM_PERIOD.0 as u8)), Some("。"));
        // 逗号共用「，」；分号引号括号斜杠都是全角形式
        assert_eq!(S::fullwidth_ascii(VK_OEM_COMMA.0 as u8), Some('，'));
        assert_eq!(S::fullwidth_ascii(VK_OEM_1.0 as u8), Some('；'));
        assert_eq!(S::fullwidth_ascii(VK_OEM_7.0 as u8), Some('＇'));
        assert_eq!(S::fullwidth_punct(VK_OEM_7.0 as u8), Some(Punct::One("’")), "中文态是弯引号");
        assert_eq!(S::fullwidth_ascii(VK_OEM_2.0 as u8), Some('／'));
        assert_eq!(S::fullwidth_ascii(VK_OEM_4.0 as u8), Some('［'));
        assert_eq!(S::fullwidth_ascii(VK_OEM_6.0 as u8), Some('］'));
        // 反引号、字母照旧不接
        assert_eq!(S::fullwidth_ascii(VK_OEM_3.0 as u8), None);
        assert_eq!(S::fullwidth_ascii(0x41), None);
    }

    /// 空的引导符必须有候选，而且第一项就是斜杠本身。
    ///
    /// 回归的是「打不出 `/`」：以前 `/`+空格 上屏的是「2026年10月28日」。
    #[test]
    fn bare_slash_is_its_own_first_candidate() {
        let half = FeiheTextService::quick_list("", false);
        assert_eq!(half.first().map(|s| s.as_ref()), Some("/"), "第一项该是半角斜杠");
        // 命令预览还在后面，发现性没丢（至少还有日期/时间这些）
        assert!(half.len() > 1, "命令预览不能因为插了斜杠就没了：{half:?}");

        let full = FeiheTextService::quick_list("", true);
        assert_eq!(full.first().map(|s| s.as_ref()), Some("／"), "全角模式给全角斜杠");

        // 非空的 key 不插：`/rq` 的第一项仍然是日期
        let rq = FeiheTextService::quick_list("rq", false);
        assert!(!rq.is_empty());
        assert_ne!(rq.first().map(|s| s.as_ref()), Some("/"));
    }

    /// 计算模式的候选要原样透到候选列表：`/c1+2` 第一位是 `3`。
    #[test]
    fn calc_result_reaches_the_candidate_list() {
        let v = FeiheTextService::quick_list("c1+2", false);
        assert_eq!(v.first().map(|s| s.as_ref()), Some("3"), "{v:?}");
        assert_eq!(v.get(1).map(|s| s.as_ref()), Some("1+2=3"));

        let v = FeiheTextService::quick_list("c123", false);
        assert_eq!(v.first().map(|s| s.as_ref()), Some("一百二十三"), "{v:?}");
        // 全角模式不带斜杠前缀（这里本来就没有 `/`），结果不受影响
        assert_eq!(v, FeiheTextService::quick_list("c123", true));
    }

    #[test]
    fn shift_letter_is_the_uppercase_letter_itself() {
        // Shift+字母：上屏的是大写字母本身，不是编码
        assert_eq!(FeiheTextService::shifted_letter(0x41), Some('A'));
        assert_eq!(FeiheTextService::shifted_letter(0x5A), Some('Z'));
        // 编码路径仍然只认小写：两者必须分工，别哪天又合流
        assert_eq!(FeiheTextService::code_char(0x41), Some('a'));
        // 数字和标点不认：`Shift+1`→`!`、`Shift+/`→`?` 由键盘布局换算，
        // 我们自己按 VK 映射会在非 QWERTY 布局上算错
        for vk in [0x31u8, 0x30, VK_OEM_2.0 as u8, VK_OEM_5.0 as u8, 0x20, 0x0D] {
            assert_eq!(FeiheTextService::shifted_letter(vk), None, "vk=0x{vk:02x}");
        }
    }

    /// 计算模式只认 `/c` 开头，别的 `/x` 一律不算——否则 `/rq` 里的数字会被当算式。
    #[test]
    fn calc_mode_is_only_the_slash_c_prefix() {
        use FeiheTextService as S;
        assert!(S::in_calc("/c"));
        assert!(S::in_calc("/c1+2"));
        assert!(!S::in_calc("/rq"));
        assert!(!S::in_calc("/"));
        assert!(!S::in_calc(""));
        assert!(!S::in_calc("c1+2"), "没有引导符就不是快捷输入");
    }

    /// 算式里的键位映射。数字、运算符、小键盘都要认。
    #[test]
    fn calc_keys_map_to_expression_chars() {
        use FeiheTextService as S;
        // 主键盘数字
        assert_eq!(S::calc_char(0x31, false), Some('1'));
        assert_eq!(S::calc_char(0x30, false), Some('0'));
        // Shift + 6/8/9/0 是 ^ * ( )
        assert_eq!(S::calc_char(0x36, true), Some('^'));
        assert_eq!(S::calc_char(0x38, true), Some('*'));
        assert_eq!(S::calc_char(0x39, true), Some('('));
        assert_eq!(S::calc_char(0x30, true), Some(')'));
        // 四个符号键：`=` 和 `+` 是同一个键，算式里只可能想要 `+`
        assert_eq!(S::calc_char(VK_OEM_PLUS.0 as u8, false), Some('+'));
        assert_eq!(S::calc_char(VK_OEM_MINUS.0 as u8, false), Some('-'));
        assert_eq!(S::calc_char(VK_OEM_2.0 as u8, false), Some('/'), "算式里斜杠是除号");
        assert_eq!(S::calc_char(VK_OEM_PERIOD.0 as u8, false), Some('.'));
        // `x` 当乘号
        assert_eq!(S::calc_char(0x58, false), Some('x'));
        // 小键盘
        assert_eq!(S::calc_char(0x65, false), Some('5'));
        assert_eq!(S::calc_char(0x6A, false), Some('*'));
        assert_eq!(S::calc_char(0x6B, false), Some('+'));
        // 别的字母、空格、退格都不归算式
        for vk in [0x41u8, 0x5A, 0x20, 0x08, 0x0D] {
            assert_eq!(S::calc_char(vk, false), None, "vk=0x{vk:02x}");
        }
    }

    /// 字面数字：小键盘 0–9 / 小键盘小数点 / 主键盘 0 要认，其余都是别人的键。
    ///
    /// 这条测试守的是「中文态打版本号」那条路：`1`–`9` 归选词、小键盘运算符归算式，
    /// 谁都不能被 `literal_digit` 抢走，否则要么选不了词、要么算式里多出个数字。
    #[test]
    fn literal_digits_cover_numpad_and_zero() {
        use FeiheTextService as S;
        for d in 0..=9u8 {
            assert_eq!(
                S::literal_digit(0x60 + d),
                Some((b'0' + d) as char),
                "小键盘 {d}"
            );
        }
        assert_eq!(S::literal_digit(0x6E), Some('.'), "VK_DECIMAL 给半角句点");
        assert_eq!(S::literal_digit(0x30), Some('0'), "主键盘 0 不是选词键");
        // Shift 组合不归这条：数字键的上档位是标点（`Shift+0` → `）`）。
        // 这里守的是「主键盘 0 被字面数字抢走」那个回归——只有 0 会中，
        // `Shift+9` 本来就轮不到 literal_digit，于是坏一半、极难发现。
        for vk in [0x30u8, 0x60, 0x61, 0x6E] {
            assert_eq!(
                S::literal_digit_for(vk, true),
                None,
                "Shift 按下时 vk=0x{vk:02x} 必须留给上档字符"
            );
        }
        assert_eq!(S::literal_digit_for(0x30, false), Some('0'));
        assert_eq!(S::literal_digit_for(0x60, false), Some('0'));
        // 主键盘 1–9 是选词键，不能在这条路上重复认
        for d in 1..=9u8 {
            assert_eq!(S::literal_digit(0x30 + d), None, "vk=0x{:02x}", 0x30 + d);
        }
        // 小键盘运算符只归算式
        for vk in [0x6Au8, 0x6B, 0x6D, 0x6F] {
            assert_eq!(S::literal_digit(vk), None, "vk=0x{vk:02x}");
        }
        // 字母 / 空格 / 回车 / 退格不掺和
        for vk in [0x41u8, 0x20, 0x0D, 0x08] {
            assert_eq!(S::literal_digit(vk), None, "vk=0x{vk:02x}");
        }
    }

    /// `1`–`9` 的选词判定：Shift 组合默认不是选词（那是上档符号），
    /// 只有「这个布局上 Shift+键 本身就出这个数字」才继续当数字用。
    ///
    /// 布局判据做成闭包注入，才能在没有真实键盘布局的机器上把两边都断言到。
    #[test]
    fn shift_digits_select_only_where_shift_is_the_digit() {
        use FeiheTextService as S;
        let qwerty = |_: u8, _: char| false; // 美式：数字键不用 Shift
        let azerty = |vk: u8, c: char| vk == 0x32 && c == '2'; // 法语：Shift+2 才出 2

        // Shift+2 在美式布局上是 `@`，不能拿去选第二个候选
        assert_eq!(S::select_digit(0x32, true, qwerty), None);
        assert_eq!(S::select_digit(0x32, false, qwerty), Some(2));
        // 不用 Shift 的选词照旧
        for d in 1..=9usize {
            assert_eq!(S::select_digit(0x30 + d as u8, false, qwerty), Some(d));
        }
        // AZERTY：Shift+2 就是「2」，该选词
        assert_eq!(S::select_digit(0x32, true, azerty), Some(2));
        // 0 / 字母 / 小键盘都不在这条路上
        for vk in [0x30u8, 0x41, 0x60, 0x61] {
            assert_eq!(S::select_digit(vk, false, qwerty), None, "vk=0x{vk:02x}");
        }
    }

    #[test]
    fn page_keys_are_minus_equals_and_arrows() {
        // 中文输入法通行键位：- 上一页 / = 下一页
        assert_eq!(FeiheTextService::page_delta(VK_OEM_MINUS.0 as u8), Some(-1));
        assert_eq!(FeiheTextService::page_delta(VK_OEM_PLUS.0 as u8), Some(1));
        // 方向键保留
        assert_eq!(FeiheTextService::page_delta(0x26), Some(-1));
        assert_eq!(FeiheTextService::page_delta(0x28), Some(1));
        // 字母 / 空格 / 回车 / 左右方向键都不是翻页键
        for vk in [0x41u8, 0x20, 0x0D, 0x25, 0x27] {
            assert_eq!(FeiheTextService::page_delta(vk), None, "vk=0x{vk:02x}");
        }
    }

    #[test]
    fn slash_is_prefix_and_backslash_is_dunhao() {
        // `\` 不再进编码：中文+全角标点时它输出「、」，Shift 组合交给应用出「|」
        assert!(!FeiheTextService::is_code_key(VK_OEM_5.0 as u8));
        assert_eq!(FeiheTextService::code_char(VK_OEM_5.0 as u8), None);
        // `/` 接管快捷输入引导符。
        //
        // `is_code_key` 会读**真实键盘状态**（`GetKeyState`）把 Shift 组合排除在编码
        // 之外，所以这条断言能不能立住取决于跑测试时有没有按着 Shift——按住时 `/`
        // 会被判成「交给应用」。这不是被测逻辑的问题（映射是死的），而是断言不该
        // 依赖物理键盘：跳过即可，下面 `code_char` 那条不读键盘状态，照样钉住映射。
        if !FeiheTextService::shift_down() {
            assert!(FeiheTextService::is_code_key(VK_OEM_2.0 as u8));
        }
        assert_eq!(
            FeiheTextService::code_char(VK_OEM_2.0 as u8),
            Some(crate::quick::PREFIX)
        );
        // 反引号彻底退出：既不是引导符也不是顿号
        assert!(!FeiheTextService::is_code_key(VK_OEM_3.0 as u8));
        assert_eq!(FeiheTextService::code_char(VK_OEM_3.0 as u8), None);
    }

    #[test]
    fn bare_prefix_commits_a_slash() {
        // 只敲了引导符本身再回车：中文模式下必须还能打出斜杠
        assert_eq!(FeiheTextService::prefix_literal(false), '/');
        assert_eq!(FeiheTextService::prefix_literal(true), '／');
    }

    /// 一个小词典，模拟「vhsjli = 张三 + 李」但整串无候选的场景
    fn seg_dict(p: &str) -> bool {
        matches!(p, "vhsj" | "li" | "si" | "vh" | "sj")
    }

    #[test]
    fn split_segments_prefers_word_over_single_chars() {
        // 关键用例：vhsjli 既能切成 [vhsj, li]（张三+李），
        // 也能切成 [vh, sj, li]（张+三+李）。必须取前者。
        let r = FeiheTextService::split_segments_units(
            &FeiheTextService::syllables_ds("vhsjli"),
            seg_dict,
        );
        assert_eq!(r, vec!["vhsj", "li"]);
    }

    #[test]
    fn split_segments_three_parts() {
        let r = FeiheTextService::split_segments_units(
            &FeiheTextService::syllables_ds("vhsjlisi"),
            seg_dict,
        );
        assert_eq!(r, vec!["vhsj", "li", "si"]);
    }

    #[test]
    fn split_segments_gives_up_when_unseggable() {
        // 有一段完全匹配不上 → 无法完整切分 → 返回空，让调用方退回别的策略
        let r = FeiheTextService::split_segments_units(
            &FeiheTextService::syllables_ds("vhsjzz"),
            seg_dict,
        );
        assert!(r.is_empty(), "got {r:?}");
        // 少于两个音节不切（调用方只在整串零候选时才进来，这里防呆）
        let r1 = FeiheTextService::split_segments_units(
            &FeiheTextService::syllables_ds("vh"),
            seg_dict,
        );
        assert!(r1.is_empty());
        // vhsj 本身能切成 vh + sj，但真实场景里它整串就有候选，走不到这里
        let r2 = FeiheTextService::split_segments_units(
            &FeiheTextService::syllables_ds("vhsj"),
            seg_dict,
        );
        assert_eq!(r2, vec!["vhsj"]);
    }

    #[test]
    fn split_segments_full_pinyin() {
        let has = |p: &str| matches!(p, "nihao" | "ni" | "hao" | "shi" | "shijie");
        // shijie 有候选，贪心取长 → [nihao, shijie]，而不是 [nihao, shi, jie]
        let units = FeiheTextService::syllables_full("nihaoshijie");
        assert_eq!(units, vec!["ni", "hao", "shi", "jie"]);
        assert_eq!(
            FeiheTextService::split_segments_units(&units, has),
            vec!["nihao", "shijie"]
        );
        // 没有 shijie 时才退到单音节
        let has2 = |p: &str| matches!(p, "nihao" | "ni" | "hao" | "shi" | "jie");
        assert_eq!(
            FeiheTextService::split_segments_units(&units, has2),
            vec!["nihao", "shi", "jie"]
        );
        // 有一段彻底没候选（jie 不在词库）→ 整串切不动，返回空
        let has3 = |p: &str| matches!(p, "nihao" | "ni" | "hao" | "shi");
        assert!(FeiheTextService::split_segments_units(&units, has3).is_empty());
    }

    #[test]
    fn split_pinyin_handles_variable_length_syllables() {
        // 全拼音节不定长：ni(2) / hao(3) / zhuang(6) / a(1)
        assert_eq!(
            FeiheTextService::split_pinyin("nihaozhuang").unwrap(),
            vec!["ni", "hao", "zhuang"]
        );
        // 长音节优先：xian 不切成 xi + an
        assert_eq!(FeiheTextService::split_pinyin("xian").unwrap(), vec!["xian"]);
        assert_eq!(
            FeiheTextService::split_pinyin("fangan").unwrap(),
            vec!["fang", "an"]
        );
        // 切不出来（不是合法拼音）→ None，调用方据此「再等等」
        assert!(FeiheTextService::split_pinyin("zzz").is_none());
        assert!(FeiheTextService::split_pinyin("").is_none());
    }

    #[test]
    fn manual_separator_forces_boundary() {
        // 全拼：ni'hao 强制断在 ni 后面，即使 nihao 本身能整串切
        assert_eq!(
            FeiheTextService::syllables_full("ni'hao"),
            vec!["ni", "hao"]
        );
        // xian 默认整串，加分隔符后强制拆开
        assert_eq!(FeiheTextService::syllables_full("xi'an"), vec!["xi", "an"]);
        // 双拼：分隔符同样生效（音节定长，位置不动）
        assert_eq!(
            FeiheTextService::syllables_ds("vh'sjli"),
            vec!["vh", "sj", "li"]
        );
        // 双拼奇数分组 → 音节没打完，整串放弃
        assert!(FeiheTextService::syllables_ds("vh's").is_empty());
        // 结尾/连续分隔符被忽略
        assert_eq!(FeiheTextService::syllables_ds("vhsj'"), vec!["vh", "sj"]);
    }

    /// 长句分段决策。`viuiqi`（指示器）这种「整串没候选」的输入，
    /// 必须切成多段让用户逐段选，**不能替他上屏**。
    #[test]
    fn plan_segments_splits_long_input() {
        // 假词典：只要 `viui`(只是) 和 `qi`(其) 有词
        let has = |p: &str| matches!(p, "viui" | "qi");
        assert_eq!(FeiheTextService::plan_segments("viuiqi", has), vec!["viui", "qi"]);

        // 音节没打完（双拼奇数长度）→ 空，调用方「再等等」
        assert!(FeiheTextService::plan_segments("viuiq", has).is_empty());

        // 单音节不拆
        assert!(FeiheTextService::plan_segments("vi", has).is_empty());
    }

    /// DP 要求「每段都能出候选」，某个音节词库里完全没有时会整串失败。
    /// 这时退到逐音节——可能有个别段空着，但至少看得见、能退格，不替他上屏。
    #[test]
    fn plan_segments_falls_back_to_single_syllables() {
        // `ui` 查不到，`vi`/`qi` 有 → DP 覆盖不了整串
        let has = |p: &str| matches!(p, "vi" | "qi");
        assert_eq!(
            FeiheTextService::plan_segments("viuiqi", has),
            vec!["vi", "ui", "qi"]
        );
    }

    /// 整串本身就是一个「词」（自造词、超长词条）时，也必须能拆成逐音节。
    ///
    /// 这是「同码第二个自造词造不出来」的回归测试：`djdjth` 学会「蛋蛋堂」之后，
    /// 这个码整串就有候选，DP 贪心会取最长（整串一段），左右键进分词模式后
    /// 只能看到一段、退格直接退音节。`plan_segments` 见到「只切出一段」必须
    /// 退回逐音节，否则逐字选择这条路就断了。
    #[test]
    fn plan_segments_splits_whole_code_word_into_syllables() {
        // 假词典：只有整串这个词，单音节也都有字（真实情况就是这样）
        let has = |p: &str| matches!(p, "djdjth" | "dj" | "th");
        assert_eq!(
            FeiheTextService::plan_segments("djdjth", has),
            vec!["dj", "dj", "th"],
            "整串是一个词时也要拆到逐音节"
        );
    }

    /// 分段不能吞字：拼回去必须还是原编码。
    #[test]
    fn plan_segments_preserves_every_char() {
        let has = |p: &str| matches!(p, "vhsj" | "li" | "vh" | "sj");
        let segs = FeiheTextService::plan_segments("vhsjli", has);
        assert!(segs.len() >= 2, "got {segs:?}");
        assert_eq!(segs.concat(), "vhsjli");
    }

    #[test]
    fn merge_segments_keeps_empty_segment_visible() {
        let _g = crate::config::test_guard();
        let _g = lock();
        config::set_pinyin_mode(false);
        dict::set_scheme(Scheme::Xiaohe);
        let seg = |code: &str, word: &str| Segment {
            code: code.to_string(),
            word: word.to_string(),
            picked: false,
        };
        // 正常段：直接拼已选的词
        assert_eq!(
            FeiheTextService::merge_segments(&[seg("vhsj", "张三"), seg("li", "李")]),
            "张三李"
        );
        // 空段但段码查得到：补查回来，不能吞
        let first = FeiheTextService::lookup_any("li", 1)
            .first()
            .map(|s| s.to_string())
            .expect("li 至少有一个候选");
        let got = FeiheTextService::merge_segments(&[seg("vhsj", "张三"), seg("li", "")]);
        assert_eq!(got, format!("张三{first}"));
        // 空段且段码也查不到：上屏段码本身，至少让用户看见敲了什么
        // （段码得现找——`zzzz` 这种看着像乱码的其实是合法双拼码，能查出「走走」）
        let dead = ["qqqq", "vvvv", "bbbb", "pppp", "mmmm"]
            .into_iter()
            .find(|c| FeiheTextService::lookup_any(c, 1).is_empty())
            .expect("至少要有一个查不到候选的段码");
        let got = FeiheTextService::merge_segments(&[seg("vhsj", "张三"), seg(dead, "")]);
        assert_eq!(got, format!("张三{dead}"));
    }

    #[test]
    fn query_code_strips_separator() {
        assert_eq!(FeiheTextService::query_code("ni'hao").as_ref(), "nihao");
        assert_eq!(FeiheTextService::query_code("vhsj").as_ref(), "vhsj");
    }

    /// 「先连打、再按 Tab」：末尾的形码该拆出去，但**不能拆掉半个音节**。
    ///
    /// 用户是拿自然码 / 小鹤的习惯先把整个码敲完（`ddj`）再按 Tab 的，老行为下
    /// 这一按只是「进入辅助码态但辅助码为空」，接着敲的 `j` 会跟 `ddj` 拼成前缀，
    /// 查了个空——用户看到的就是「辅助码对我没用」。
    #[test]
    fn split_trailing_assist_takes_shape_keys() {
        let always = |_: &str, _: &str| true;
        // 自然码 1 键：dd + j
        assert_eq!(
            FeiheTextService::split_trailing_assist("ddj", 1, always),
            Some(("dd".into(), "j".into()))
        );
        // 小鹤 2 键：先试 2 键，成了就不再多试
        assert_eq!(
            FeiheTextService::split_trailing_assist("ddj", 2, |h, t| h == "dd" && t == "j"),
            Some(("dd".into(), "j".into()))
        );
        assert_eq!(
            FeiheTextService::split_trailing_assist("ddfj", 2, always),
            Some(("dd".into(), "fj".into()))
        );
    }

    /// 完码不能被拆：`de` 是按 Tab 想筛「的」，不是把 `e` 当辅助码。
    /// 判据是「剥完剩下的前缀长度必须是偶数」——双拼每个音节固定两键。
    #[test]
    fn split_trailing_assist_keeps_whole_syllable() {
        let always = |_: &str, _: &str| true;
        assert_eq!(FeiheTextService::split_trailing_assist("de", 1, always), None);
        assert_eq!(FeiheTextService::split_trailing_assist("de", 2, always), None);
        // 单键码更不可能拆
        assert_eq!(FeiheTextService::split_trailing_assist("d", 2, always), None);
        // 手动分隔符 / 非字母：不碰
        assert_eq!(FeiheTextService::split_trailing_assist("dd'j", 1, always), None);
        assert_eq!(FeiheTextService::split_trailing_assist("dd1", 1, always), None);
        // 剥了也筛不出东西，就别剥（用户可能只是打错了一个键）
        assert_eq!(
            FeiheTextService::split_trailing_assist("ddj", 1, |_, _| false),
            None
        );
    }

    /// 真表验证：`dd` + `j`（自然码，部首 巾）确实能筛出「带」，
    /// `dd` + `fj`（小鹤，带上 + 巾）也能。这条把「拆出来的码真的有用」钉住——
    /// 上面几条只用假闭包，码表坏了它们照样过。
    #[test]
    fn split_trailing_assist_hits_real_table() {
        let _g = dict::scheme_guard();
        dict::set_scheme(Scheme::Xiaohe);
        for (mode, code) in [
            (AssistMode::Ziranma, "ddj"),
            (AssistMode::Xiaohe, "ddfj"),
        ] {
            let got = FeiheTextService::split_trailing_assist(code, mode.max_keys(), |p, a| {
                FeiheTextService::assist_hit(p, a, mode)
            });
            assert!(got.is_some(), "{mode:?} 的 {code} 应该能拆");
            let (_, assist) = got.unwrap();
            let hit = dict::lookup_filtered("dd", &assist, mode, 45);
            assert!(
                hit.iter().any(|w| &**w == "带"),
                "{mode:?} dd + {assist} 应该筛出「带」，实际 {hit:?}"
            );
        }
    }

    /// 「3 键直出」只认 3 键：4 键 `ddfj` 是小鹤的正常码长（2 音节 + 2 形码），
    /// 2 键是完整音节，5 键可能是两个半音节——越长的码越不该替用户猜。
    #[test]
    fn auto_assist_split_only_three_keys() {
        let always = |_: &str, _: &str| true;
        assert_eq!(
            FeiheTextService::auto_assist_split("ddj", 1, always),
            Some(("dd".into(), "j".into()))
        );
        assert_eq!(FeiheTextService::auto_assist_split("ddfj", 2, always), None);
        assert_eq!(FeiheTextService::auto_assist_split("dd", 1, always), None);
        assert_eq!(FeiheTextService::auto_assist_split("dj", 1, always), None);
        // 拆出来也筛不出东西就别拆——第 3 键原样留在编码里
        assert_eq!(
            FeiheTextService::auto_assist_split("ddj", 1, |_, _| false),
            None
        );
    }


    /// 「3 键直出」猜错时必须能自己退回来。
    ///
    /// 用户报的现象：勾了 3 键直出，输入 `xrji`（璇玑）**什么都没有**，连候选窗都不弹。
    /// 链路是：第 3 键 `xrj` 被拆成 `xr`+`j`（`xr`+`j` 确实筛得出「铉/券」，
    /// 所以判定「拆得对」），第 4 键 `i` 进辅助码 → `xr`+`ji` 一条候选都没有 →
    /// 候选窗收起。整串 `xrji` 本来是有「璇玑」的，只是被那次拆分挡在外面。
    #[test]
    fn wrong_auto_split_folds_back() {
        let _g = dict::scheme_guard();
        dict::set_scheme(Scheme::Xiaohe);
        let mode = AssistMode::Xiaohe;

        // 第 3 键确实会被拆：xr + j 筛得出单字
        let got = FeiheTextService::auto_assist_split("xrj", mode.max_keys(), |p, a| {
            FeiheTextService::assist_hit_single(p, a, mode)
        });
        assert_eq!(got, Some(("xr".into(), "j".into())));

        // 拆完再打进第 4 键：辅助码 `ji` 一条候选都没有，但整串 `xrji` 有
        let hit = dict::lookup_filtered("xr", "ji", mode, 1);
        assert!(hit.is_empty(), "xr+ji 应该是空的（这正是用户看到的现象）");
        let merged = dict::lookup("xrji", 1);
        assert!(!merged.is_empty(), "xrji 整串必须有候选，否则没法并回去");
        assert!(
            FeiheTextService::assist_should_fold_back(
                true,
                "xr",
                "ji",
                !hit.is_empty(),
                !merged.is_empty()
            ),
            "自动拆错 + 现在空 + 并回去有东西 → 必须并回编码"
        );
    }

    /// 真表回归：`vhmu`（账目）这条链路上 3 键直出必须**先拆、第 4 键再并回**。
    ///
    /// 用户报「输入 `vhmu` 打不出账目，中间自动多个空格，进不了组词」：第 3 键
    /// `vhm` 被拆成 `vh` + `m`（`vh`+`m` 筛出的第一名正好是单字「张」，判定拆得
    /// 对），第 4 键 `u` 之后 `vh`+`mu` **仍然**筛得出「张」——「筛空才并回」永远
    /// 不触发，用户就被锁在辅助码态：候选只剩「张/樟/樟脑」，分词也进不去。
    /// 第 4 键把一个两音节词补完整了，用户要的显然是词，不是继续筛选。
    #[test]
    fn vhmu_folds_back_and_finds_the_word() {
        let _g = dict::scheme_guard();
        dict::set_scheme(Scheme::Xiaohe);
        let mode = AssistMode::Xiaohe;

        let split = FeiheTextService::auto_assist_split("vhm", mode.max_keys(), |p, a| {
            FeiheTextService::assist_hit_single(p, a, mode)
        });
        assert_eq!(
            split,
            Some(("vh".into(), "m".into())),
            "`vh`+`m` 筛得出单字「张」，第 3 键会被自动拆开"
        );

        let (head, mut assist) = split.unwrap();
        assist.push('u');
        let hit = dict::any_filtered(&head, &assist, mode);
        let merged = dict::lookup("vhmu", 5);
        assert!(!merged.is_empty(), "整串 `vhmu` 必须有词，否则并回去也没用");
        assert!(
            FeiheTextService::assist_should_fold_back(
                true,
                &head,
                &assist,
                hit,
                !merged.is_empty()
            ),
            "第 4 键补完整两音节后必须并回（hit={hit}）"
        );
    }

    /// 并回的各道门槛（纯逻辑）。
    #[test]
    fn fold_back_needs_auto_and_an_empty_filter() {
        use FeiheTextService as S;
        // 自动拆的 + 筛空了 → 并回
        assert!(S::assist_should_fold_back(true, "xr", "ji", false, false));
        // 用户手动 Tab 拆的：不许动（那是明确意图，他自己再按一下 Tab 就退出）
        assert!(!S::assist_should_fold_back(false, "xr", "ji", false, false));
        // 还筛得出东西、整串也不是词：拆对了，别动
        assert!(!S::assist_should_fold_back(true, "ji", "wj", true, false));
        // 空码不算
        assert!(!S::assist_should_fold_back(true, "", "ji", false, false));
        assert!(!S::assist_should_fold_back(true, "xr", "", false, false));
    }

    /// 两字词被「3 键直出」抢走时必须能并回（用户报的 `ykwf` → 英文）。
    ///
    /// 第 3 键 `ykw` 被拆成 `yk`+`w`（恰好筛得出「赢」），第 4 键进辅助码后
    /// `yk`+`wf` 仍然筛得出「赢 x」——旧的「筛空才并回」永远不触发，`英文`
    /// 被挡在筛选外面：翻页翻不到（筛选是过滤不是排序）、Tab 之外的分词也进不去。
    /// 「并回整串有候选」是唯一的出口。一律用假值，不碰真实词库。
    #[test]
    fn two_syllable_word_folds_back_even_when_filter_still_hits() {
        use FeiheTextService as S;
        // 筛选有结果，但整串 ykwf 是个词 → 并回
        assert!(S::assist_should_fold_back(true, "yk", "wf", true, true));
        // 整串无词且筛得出 → 尊重筛选，别动
        assert!(!S::assist_should_fold_back(true, "yk", "wf", true, false));
    }

    /// 筛空就并回，**不看**「并回整串查不查得到」。
    ///
    /// 辅助码筛选是前缀匹配，空了以后加字母只会更空；而词库里没有的词（四字公司名、
    /// 生僻人名）整串永远查不到。旧规则要求「并回去有东西」，等于把这类词锁死：
    /// 候选窗永远空，`assist_active` 还挡着分词模式。
    #[test]
    fn empty_assist_folds_back_even_when_whole_code_is_unknown() {
        use FeiheTextService as S;
        // `lm`+`hdi` 空，`lmhdi` 也查不到 —— 照样要并回
        assert!(S::assist_should_fold_back(true, "lm", "hdi", false, false));
        // 辅助码还没到上限、但已经空了，同样并回（更早恢复，用户少看一会儿空窗）
        assert!(S::assist_should_fold_back(true, "dd", "j", false, false));
    }

    /// 真表验证「筛出单字」这道门槛：`dd` + `j`（自然码，部首 巾）第一项是单字，
    /// 所以 3 键直出能落地；这条同时钉住 `ddj` → 「带」。
    #[test]
    fn auto_assist_split_hits_single_char() {
        // 这批用例会走到 `dict::lookup` → `config::dir()`，而 core 的数据目录
        // 解析器是在 `test_guard()` 里注册的。不拿锁就会在 core 侧 panic。
        let _t = crate::config::test_guard();
        let _g = dict::scheme_guard();
        dict::set_scheme(Scheme::Xiaohe);
        let mode = AssistMode::Ziranma;
        let got = FeiheTextService::auto_assist_split("ddj", mode.max_keys(), |p, a| {
            FeiheTextService::assist_hit_single(p, a, mode)
        });
        assert_eq!(got, Some(("dd".into(), "j".into())));

        let hit = dict::lookup_filtered("dd", "j", mode, 1);
        assert!(
            hit.first().is_some_and(|w| w.chars().count() == 1),
            "第一位必须是单字，否则 3 键直出会吞掉「代价」这类词：{hit:?}"
        );
        let wide = dict::lookup_filtered("dd", "j", mode, 45);
        assert!(wide.iter().any(|w| &**w == "带"), "dd + j 应该筛出「带」");
    }

    /// 小鹤音形 + 3 键直出：`jiw` 必须能拆成 `ji` + `w`，接着敲 `j` 就是「玑」。
    ///
    /// 这条是用户真实反馈的回归测试：反查工具写着「玑 = jiwj」，设置了音形、
    /// 勾了 3 键直出，敲 `jiwj` 却一个字都出不来。根因是 `dict::collect` 先用
    /// `limit` 截断再按辅助码过滤，`limit = 1` 时（判定命中用的额度）拿到的是
    /// `ji` 词频最高的「机」，它不带 `w`，于是永远判定「筛不出」→ 不拆。
    #[test]
    fn ji_with_shape_key_is_auto_split() {
        let _g = dict::scheme_guard();
        dict::set_scheme(Scheme::Xiaohe);
        let mode = AssistMode::Xiaohe;
        let got = FeiheTextService::auto_assist_split("jiw", mode.max_keys(), |p, a| {
            FeiheTextService::assist_hit_single(p, a, mode)
        });
        assert_eq!(got, Some(("ji".into(), "w".into())));

        // 第 4 键接上首形码的第二个键 → 只剩「玑」
        let hit = dict::lookup_filtered("ji", "wj", mode, 90);
        assert_eq!(hit.first().map(|w| w.to_string()).as_deref(), Some("玑"));
    }

    /// 自造词的准入规则：`li`+`mk`+`yr` → 李明远，四道门全过才记。
    #[test]
    fn compose_phrase_learns_new_word() {
        let seg = |code: &str, word: &str| Segment {
            code: code.to_string(),
            word: word.to_string(),
            picked: false,
        };
        let segs = vec![seg("li", "李"), seg("mk", "明"), seg("yr", "远")];
        // 整串查不到（词库里没有「李明远」），单段能查到全拼
        let lookup = |code: &str, word: &str| match (code, word) {
            ("limkyr", _) => None,
            ("li", "李") => Some("li".to_string()),
            ("mk", "明") => Some("ming".to_string()),
            ("yr", "远") => Some("yuan".to_string()),
            _ => None,
        };
        let got = FeiheTextService::compose_phrase(&segs, "limkyr", lookup);
        assert_eq!(
            got,
            Some(("李明远".to_string(), "li ming yuan".to_string()))
        );
    }

    /// 回车 = 字母；但用户确认过的段保留汉字，不能连人带字一起丢掉。
    ///
    /// 这条是「输入 `mmap` 回车却出「面ap」」的回归测试。
    #[test]
    fn raw_text_keeps_only_picked_segments() {
        let mk = |code: &str, word: &str, picked: bool| Segment {
            code: code.into(),
            word: word.into(),
            picked,
        };
        // 一段都没确认：整串原样回落成字母
        let segs = vec![mk("mm", "面", false), mk("ap", "", false)];
        assert_eq!(FeiheTextService::raw_text(&segs), "mmap");
        // 确认过第一段：「面」是他选的，后面的字母照原样
        let segs = vec![mk("mm", "面", true), mk("ap", "", false)];
        assert_eq!(FeiheTextService::raw_text(&segs), "面ap");
        // 确认过但词是空的（理论上不会发生）：退回编码，绝不产出半个空串
        let segs = vec![mk("mm", "", true)];
        assert_eq!(FeiheTextService::raw_text(&segs), "mm");
        // 全部确认过：等价于整体上屏
        let segs = vec![mk("limk", "李明", true), mk("yr", "远", true)];
        assert_eq!(FeiheTextService::raw_text(&segs), "李明远");
    }

    /// 四个「不该记」的条件，逐个验一遍。
    #[test]
    fn compose_phrase_rejects_junk() {
        let seg = |code: &str, word: &str| Segment {
            code: code.to_string(),
            word: word.to_string(),
            picked: false,
        };
        let all = |_: &str, _: &str| -> Option<String> { Some("li ming yuan".into()) };

        // 1. 只有一段：单字不叫组词
        let one = vec![seg("li", "李")];
        assert_eq!(FeiheTextService::compose_phrase(&one, "li", all), None);

        // 2. 有空段：那段是兜底塞的段码，不是用户选的
        let empty = vec![seg("li", "李"), seg("mk", ""), seg("yr", "远")];
        assert_eq!(FeiheTextService::compose_phrase(&empty, "limkyr", all), None);

        // 3. 段码拼起来和用户敲的对不上（编码中途改过）
        let mismatch = vec![seg("li", "李"), seg("mk", "明")];
        assert_eq!(
            FeiheTextService::compose_phrase(&mismatch, "limkyr", all),
            None
        );

        // 4. 词库里本来就有：查得到整串就跳过（自动切分沿用默认不该记）
        let known = vec![seg("li", "李"), seg("mk", "明"), seg("yr", "远")];
        let in_dict = |_: &str, _: &str| -> Option<String> { Some("li ming yuan".into()) };
        assert_eq!(
            FeiheTextService::compose_phrase(&known, "limkyr", in_dict),
            None
        );

        // 5. 有一段拿不到全拼：整体放弃，宁可这次不记，也不记个残缺的
        let segs = vec![seg("li", "李"), seg("mk", "明"), seg("yr", "远")];
        let partial = |code: &str, word: &str| -> Option<String> {
            match (code, word) {
                ("limkyr", _) => None,
                ("li", "李") => Some("li".into()),
                ("mk", "明") => None,
                _ => Some("yuan".into()),
            }
        };
        let got = FeiheTextService::compose_phrase(&segs, "limkyr", partial);
        assert_eq!(got, None);
    }

    #[test]
    fn can_insert_sep_guards() {
        let _g = crate::config::test_guard();
        let _g = lock();
        config::set_pinyin_mode(false);
        dict::set_scheme(Scheme::Xiaohe);
        // 空编码 / 连续分隔符 / 半截音节都不接受
        assert!(!FeiheTextService::can_insert_sep(""));
        assert!(!FeiheTextService::can_insert_sep("vhsj'"));
        assert!(!FeiheTextService::can_insert_sep("vhs"));
        assert!(!FeiheTextService::can_insert_sep("`rq"));
        // 完整音节之后可以
        assert!(FeiheTextService::can_insert_sep("vhsj"));
        // 全拼不限制位置（音节不定长，交给 DP 判断）
        config::set_pinyin_mode(true);
        assert!(FeiheTextService::can_insert_sep("niha"));
        config::set_pinyin_mode(false);
    }

    /// 分隔键的键位表：全拼 / 微软双拼用 `'`，小鹤双拼用 `;`。
    /// 全拼以前用 `;`——按用户要求改成 `'`（`xi'an` 的老习惯），`;` 还原成「；」。
    #[test]
    fn separator_key_by_mode() {
        let _g = crate::config::test_guard();
        let _g = lock();
        let semi = VK_OEM_1.0 as u8;
        let quote = VK_OEM_7.0 as u8;

        // 小鹤双拼：分号
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);
        assert!(FeiheTextService::is_separator_key(semi));
        assert!(!FeiheTextService::is_separator_key(quote));
        assert_eq!(FeiheTextService::code_char(semi), Some(FeiheTextService::SEP));

        // 全拼：单引号，分号不再是分隔键（归中文标点「；」）
        config::set_pinyin_mode(true);
        assert!(FeiheTextService::is_separator_key(quote));
        assert!(!FeiheTextService::is_separator_key(semi));
        assert_eq!(FeiheTextService::code_char(quote), Some(FeiheTextService::SEP));
        assert_eq!(FeiheTextService::code_char(semi), None);
        config::set_pinyin_mode(false);

        // 微软双拼：单引号（分号是 ing）
        dict::set_scheme(Scheme::Ms);
        assert!(FeiheTextService::is_separator_key(quote));
        assert!(!FeiheTextService::is_separator_key(semi));
        dict::set_scheme(Scheme::Xiaohe);
    }

    #[test]
    fn brief_alt_only_for_single_letter_in_shuangpin() {
        let _g = crate::config::test_guard();
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);
        assert_eq!(FeiheTextService::brief_alt("d"), Some("打"));
        assert_eq!(FeiheTextService::brief_alt("c"), Some("词库"));
        assert_eq!(FeiheTextService::brief_alt("de"), None, "只有单键才有次选");
        assert_eq!(FeiheTextService::brief_alt(""), None);
        // 全拼下一个字母后面还能跟分隔符（`a'i`），分号不能挪作次选键
        config::set_pinyin_mode(true);
        assert_eq!(FeiheTextService::brief_alt("d"), None);
        config::set_pinyin_mode(false);
    }

    #[test]
    fn split_segments_real_dict() {
        let _g = crate::config::test_guard();
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);
        for c in ["nihcui", "womfui", "vhsjui", "vhsjlisi", "vhsjzz", "nihczz",
                  "uijmgo", "vsgouijm", "nihaoshijie"] {
            let segs = FeiheTextService::split_segments(c);
            let has_cand = !dict::lookup(c, 1).is_empty();
            println!("{c:<12} cand={has_cand:<5} segs={segs:?}");
        }

        // 全拼走另一套索引（lookup_pinyin），单独跑一遍确认没接错
        config::set_pinyin_mode(true);
        for c in ["nihaoshijie", "woyaochifan", "xianzai", "ni'hao", "zhongguoren"] {
            let segs = FeiheTextService::split_segments(c);
            let has_cand = !dict::lookup_pinyin(c, 1).is_empty();
            println!("{c:<12} cand={has_cand:<5} segs={segs:?}");
        }
        config::set_pinyin_mode(false);
    }

    /// 用户实际反馈的串：`limkyr`（李明远）整串无候选时，自动切成 `李明|远`。
    ///
    /// 这里用假词典固定切法，不依赖真实词库里是否恰好有整串能命中的词——
    /// 那种词会走「有候选、不分词」的另一条路，就测不到分段本身了。
    #[test]
    fn limkyr_splits_into_word_plus_char() {
        let _g = lock();
        config::set_pinyin_mode(false);
        let units = FeiheTextService::syllables_ds("limkyr");
        assert_eq!(units, ["li", "mk", "yr"]);
        let r = FeiheTextService::split_segments_units(&units, |p| {
            matches!(p, "li" | "mk" | "yr" | "limk")
        });
        assert_eq!(r, vec!["limk", "yr"]);
    }

    #[test]
    fn expand_segment_splits_word_into_single_chars() {
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);
        let mut segs = vec![
            Segment {
                code: "limk".into(),
                word: "李明".into(),
                picked: false,
            },
            Segment {
                code: "yr".into(),
                word: "远".into(),
                picked: false,
            },
        ];
        assert!(FeiheTextService::expand_segment(&mut segs, 0));
        let codes: Vec<&str> = segs.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(codes, vec!["li", "mk", "yr"]);
        // 拆出来的每段都要有默认候选，不能是空词
        assert!(segs.iter().all(|s| !s.word.is_empty()), "{segs:?}");
        // 原来那个「李明」已经被拆掉了，不能残留在第一段
        assert_ne!(segs[0].word, "李明");
    }

    #[test]
    fn expand_segment_refuses_single_syllable() {
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);
        let mut segs = vec![
            Segment {
                code: "limk".into(),
                word: "李明".into(),
                picked: false,
            },
            Segment {
                code: "yr".into(),
                word: "远".into(),
                picked: false,
            },
        ];
        // 第 1 段本来就是单音节 → 拆不动，调用方应该退而去删音节
        assert!(!FeiheTextService::expand_segment(&mut segs, 1));
        assert_eq!(segs.len(), 2);
        // 越界也不能 panic（组合态可能刚好被宿主打断）
        assert!(!FeiheTextService::expand_segment(&mut segs, 9));
    }

    #[test]
    fn pick_expand_target_prefers_cursor_then_last() {
        let _g = lock();
        config::set_pinyin_mode(false);
        let seg = |code: &str, word: &str| Segment {
            code: code.into(),
            word: word.into(),
            picked: false,
        };
        // 光标在多音节段上 → 拆它
        let segs = vec![seg("limk", "李明"), seg("yr", "远")];
        assert_eq!(FeiheTextService::pick_expand_target(&segs, 0), Some(0));
        // 光标停在单字上 → 拆最后一个还能拆的段（退格是从右往左）
        assert_eq!(FeiheTextService::pick_expand_target(&segs, 1), Some(0));
        // 全是单字 → 拆不动，交给删音节
        let segs = vec![seg("li", "李"), seg("mk", "明"), seg("yr", "远")];
        assert_eq!(FeiheTextService::pick_expand_target(&segs, 2), None);
        // 越界索引不 panic
        assert_eq!(FeiheTextService::pick_expand_target(&segs, 9), None);
    }

    #[test]
    fn drop_last_syllable_goes_by_syllable() {
        let _g = lock();
        config::set_pinyin_mode(false);
        // 一次退一个音节（2 键），不会停在 `limky` 这种半截串上
        assert_eq!(FeiheTextService::drop_last_syllable("limkyr"), "limk");
        assert_eq!(FeiheTextService::drop_last_syllable("limk"), "li");
        assert_eq!(FeiheTextService::drop_last_syllable("li"), "");
        // 分隔符先单独退掉，不连音节一起吞
        assert_eq!(FeiheTextService::drop_last_syllable("ni'hc"), "ni");
        assert_eq!(FeiheTextService::drop_last_syllable("ni'"), "ni");
        // 半截音节（还没打完）退一个字符，保证退格永远有反应
        assert_eq!(FeiheTextService::drop_last_syllable("limky"), "limk");
        assert_eq!(FeiheTextService::drop_last_syllable("l"), "");
    }

    /// 零声母词的可达性回归。
    ///
    /// 小鹤的零声母按韵母长度分三种，**双字母韵母保持全拼形式**：
    /// `an` → `an`（不是 `aj`）、`ai` → `ai`、`ou` → `ou`。
    /// 所以「按钮」= `annq`。
    ///
    /// 这条早期实现错了（一刀切按「首字母 + 韵母键」，把 `an` 算成 `aj`），
    /// 用户拿官方反查工具对出来才发现的。用测试把正确码钉死，别再漂回去。
    #[test]
    fn zero_initial_words_are_reachable() {
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);

        assert_eq!(FeiheTextService::syllables_ds("annq"), vec!["an", "nq"]);

        // 硬编码一个，把「零声母 an → an」这条用户可见规则钉死
        let list = dict::lookup("annq", 30);
        assert!(
            list.iter().any(|w| w.as_ref() == "按钮"),
            "annq 应出「按钮」，实际候选 {:?}",
            list.iter().take(6).collect::<Vec<_>>()
        );

        // 其余走编码器，顺便校验「编码器 ↔ 词库索引」是一致的
        for (py, word) in [
            ("an quan", "安全"),
            ("an shi", "按时"),
            ("ai qing", "爱情"),
            ("ou zhou", "欧洲"),
            ("e xin", "恶心"),
        ] {
            let code = shuangpin::encode_pinyin(Scheme::Xiaohe, py).expect(py);
            let list = dict::lookup(&code, 30);
            assert!(
                list.iter().any(|w| w.as_ref() == word),
                "{py} -> {code} 应出「{word}」，实际候选 {:?}",
                list.iter().take(6).collect::<Vec<_>>()
            );
        }
    }

    /// 用户核心诉求：**词库里没有这个词，也得让我自己一个字一个字组出来**。
    ///
    /// 机制是 `maybe_split` 的分词模式：整串零候选时把编码切成音节段，
    /// 每段单独给候选，用户 `→` 移段、数字换字。
    /// 这里用「词库确实没有整词」的组合验证切段路径成立。
    ///
    /// 码一律由 `encode_pinyin` 生成，不手写——手写双拼码太容易错
    /// （踩过：`宾` 是 `bb` 不是 `bv`，`bv` 其实是 `bui`，非法）。
    #[test]
    fn can_compose_char_by_char_without_the_whole_word() {
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);

        let has = |p: &str| !dict::lookup(p, 1).is_empty();
        let mut checked = 0;
        for py in [
            "an bin", "an ping", "an di", "niu an", "niu de", "niu ge", "e xin", "ou zhou",
        ] {
            let code = shuangpin::encode_pinyin(Scheme::Xiaohe, py).expect(py);
            if !dict::lookup(&code, 1).is_empty() {
                continue; // 词库里恰好有整词，跳过（本用例只关心「没有整词」的场景）
            }
            let units = FeiheTextService::syllables_ds(&code);
            assert_eq!(units.len(), 2, "{py} -> {code} 应切成 2 个音节");
            // 每个音节自己都得能出单字，否则「组词」无从谈起
            for u in &units {
                assert!(has(u), "{py} -> {code} 的音节 {u} 查不到单字");
            }
            let segs = FeiheTextService::split_segments_units(&units, has);
            assert_eq!(segs, units, "{py} -> {code} 应能逐字组词，实际切段 {segs:?}");
            checked += 1;
        }
        assert!(checked >= 3, "有效样本太少（{checked}），用例失去意义");
    }

    /// 常用词可达性抽查：编码器算出来的码，词库必须查得到。
    ///
    /// 这类问题最难自查——用户只会觉得「打不出来」，不会想到是词库缺词。
    /// 之前 `iuliqi` 出「处理器吧」就是词库缺「处理器」。词缺了就往
    /// `src/extra_dict.txt` 里补，这个用例负责把缺口暴露出来。
    #[test]
    fn common_words_are_reachable() {
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);

        const WORDS: &[(&str, &str)] = &[
            ("按钮", "an niu"),
            ("安全", "an quan"),
            ("按时", "an shi"),
            ("处理器", "chu li qi"),
            ("显示器", "xian shi qi"),
            ("笔记本", "bi ji ben"),
            ("输入法", "shu ru fa"),
            ("快捷键", "kuai jie jian"),
            ("文件夹", "wen jian jia"),
            ("浏览器", "liu lan qi"),
            ("内存条", "nei cun tiao"),
            ("摄像头", "she xiang tou"),
            ("二维码", "er wei ma"),
            ("验证码", "yan zheng ma"),
            ("数据库", "shu ju ku"),
            ("服务器", "fu wu qi"),
            ("客户端", "ke hu duan"),
            ("登录", "deng lu"),
            ("注销", "zhu xiao"),
            ("刷新", "shua xin"),
            ("重启", "chong qi"),
            ("截图", "jie tu"),
            ("复制", "fu zhi"),
            ("粘贴", "zhan tie"),
            ("搜索", "sou suo"),
            ("下载", "xia zai"),
            ("上传", "shang chuan"),
            ("安装", "an zhuang"),
            ("卸载", "xie zai"),
            ("更新", "geng xin"),
            ("配置", "pei zhi"),
            ("参数", "can shu"),
            ("编译", "bian yi"),
            ("调试", "tiao shi"),
            ("部署", "bu shu"),
            ("依赖", "yi lai"),
            ("兼容", "jian rong"),
            ("性能", "xing neng"),
            ("延迟", "yan chi"),
            ("体积", "ti ji"),
        ];

        let mut missing = Vec::new();
        for (word, py) in WORDS {
            let code = shuangpin::encode_pinyin(Scheme::Xiaohe, py).expect(py);
            let list = dict::lookup(&code, 30);
            if !list.iter().any(|w| w.as_ref() == *word) {
                missing.push(format!("{word}({py}) -> {code}"));
            }
        }
        assert!(
            missing.is_empty(),
            "以下常用词查不到，请补进 src/extra_dict.txt：\n  {}",
            missing.join("\n  ")
        );
    }

    /// 手动基准（`cargo test --release -- --ignored --nocapture candidate_lookup_timing`）。
    ///
    /// 候选不设上限之后，最坏情况是单键把几千条全排一遍。输入法的按键延迟是硬指标，
    /// 所以这里留一个能量化的入口：超过 2 ms 就该回头看 `top_by_rank` 的快路径了。
    #[test]
    #[ignore]
    fn candidate_lookup_timing() {
        use std::time::Instant;
        for code in ["n", "ni", "ji", "a", "xrji"] {
            let mut len = 0;
            let t = Instant::now();
            for _ in 0..100 {
                len = FeiheTextService::lookup_any(code, CANDIDATE_LIMIT).len();
            }
            println!("{code:5} len={len:5}  平均 {:?}", t.elapsed() / 100);
        }
    }

    #[test]
    fn rare_name_chars_are_reachable() {
        let _g = lock();
        dict::set_scheme(Scheme::Xiaohe);
        config::set_pinyin_mode(false);

        // 姓名 / 地名里的生僻字。它们词频很低，但**缺了就是打不出来**。
        //
        // 这是踩过的坑：早期 gen_dict.py 按词频把单字截断到 3500 个，某个生僻姓
        // 在 8105 字表里排 5402 名（词频 796，而第 3500 名的下限是 11418），被直接
        // 截掉，翻页也翻不到。现在单字全收（7896 个），这里钉死。
        const NAMES: &[(&str, &str)] = &[
            ("仝", "tong"),
            ("佟", "tong"),
            ("覃", "qin"),
            ("翟", "zhai"),
            ("邬", "wu"),
            ("阚", "kan"),
            ("亓", "qi"),
            ("郗", "xi"),
            ("禚", "zhuo"),
            ("仉", "zhang"),
        ];

        let mut missing = Vec::new();
        for (word, py) in NAMES {
            let code = shuangpin::encode_pinyin(Scheme::Xiaohe, py).expect(py);
            // 用 CANDIDATE_LIMIT（就是用户实际能翻到的范围），不是随手取 10
            let list = dict::lookup(&code, CANDIDATE_LIMIT);
            if !list.iter().any(|w| w.as_ref() == *word) {
                missing.push(format!("{word}({py}) -> {code}"));
            }
        }
        assert!(
            missing.is_empty(),
            "以下生僻姓名用字查不到（单字不该按词频截断）：\n  {}",
            missing.join("\n  ")
        );
    }

    #[test]
    fn is_shift_recognizes_all_variants() {
        assert!(FeiheTextService::is_shift(0x10));
        assert!(FeiheTextService::is_shift(0xA0));
        assert!(FeiheTextService::is_shift(0xA1));
        assert!(!FeiheTextService::is_shift(0x41));
        assert!(!FeiheTextService::is_shift(0x0D));
    }

    /// 词库里没有的长词：3 键直出猜错后必须并回，继续打完能进分词。
    ///
    /// **一律用假闭包，不碰真实词库。** `dict::lookup` 会读安装目录里的个人词库
    /// （用户可能刚导入搜狗词表），断「某个码查不到」必然随词库漂移——这条测试就
    /// 这么红过一次：用户导入 `lmhdi`（联海创智的简拼）之后，「`lmhdi` 查不到」
    /// 当场不成立。词库内容不是代码契约，不该拿来断言。
    #[test]
    fn unknown_four_char_word_folds_back_then_segments() {
        let _g = crate::config::test_guard();
        let mode = AssistMode::Xiaohe;

        // 第 3 键被自动拆开：`lm` + `h` 在假词库里命中
        let got = FeiheTextService::auto_assist_split("lmh", mode.max_keys(), |p, a| {
            p == "lm" && "h".starts_with(a)
        });
        assert_eq!(got, Some(("lm".into(), "h".into())));

        // 第 5 键筛空 → 必须并回，且**不要求**「整串查得到」（词库里没有的话永远不成立）
        assert!(FeiheTextService::assist_should_fold_back(
            true,
            "lm",
            "hdi",
            false,
            false
        ));

        // 并回后整串无候选，分词给出四段——这就是用户要的「单字模式」
        let units = FeiheTextService::syllables("lmhdilvi");
        let segs = FeiheTextService::split_segments_units(&units, |p| {
            matches!(p, "lm" | "hd" | "il" | "vi")
        });
        assert_eq!(segs, vec!["lm", "hd", "il", "vi"]);
    }

    /// 分词态的形码筛选：留下的每个字，形码都必须匹配输入的前缀。
    ///
    /// 只断言**不变量**，不断言「jp+tl 一定是劫」——候选来自词库，词库里还有
    /// 用户自己导入的词（见上一条测试的教训）。这条能抓住真正会出错的两种情形：
    /// 忘了带 mode（形码整套失效）、或者把全拼索引当双拼用（筛出不相干的字）。
    #[test]
    fn segment_assist_lookup_only_keeps_matching_chars() {
        let mode = AssistMode::Xiaohe;
        let list = dict::lookup_filtered("jp", "tl", mode, 50);
        assert!(!list.is_empty(), "jp + tl 至少该筛出一个字");
        for w in &list {
            let ch = w.chars().next().unwrap();
            let code = crate::assist::code_of(ch, mode).unwrap_or("");
            assert!(
                crate::assist::matches(code, "tl"),
                "{w} 的形码是 {code}，不该出现在 tl 的筛选结果里"
            );
        }
    }

    /// 自然码只有 1 键：`jp` + `l` 同样能筛，且筛出来的都匹配 `l`。
    #[test]
    fn segment_assist_ziranma_is_one_key() {
        let mode = AssistMode::Ziranma;
        assert_eq!(mode.max_keys(), 1, "自然码辅助码就一键，多打的不该进形码");
        let list = dict::lookup_filtered("jp", "l", mode, 50);
        assert!(!list.is_empty());
        for w in &list {
            let ch = w.chars().next().unwrap();
            let code = crate::assist::code_of(ch, mode).unwrap_or("");
            assert!(crate::assist::matches(code, "l"), "{w} 的形码是 {code}");
        }
    }

    /// 用户报的那条路：`jpyu` 两段，每段用形码直接定位「劫」「狱」。
    ///
    /// 这是分词态形码方案的目标场景，钉住它能防止「表里查得到、筛选查不到」——
    /// 那种失效在真机上只表现为「按了形码候选没变」，很难归因。
    #[test]
    fn jie_yu_can_be_built_with_segment_assist() {
        let units = FeiheTextService::syllables("jpyu");
        assert_eq!(units, vec!["jp", "yu"], "jpyu 就该切成两段");
        let xh = AssistMode::Xiaohe;
        assert!(
            dict::lookup_filtered("jp", "tl", xh, 50)
                .iter()
                .any(|w| w.as_ref() == "劫"),
            "jp + tl 应该能筛出劫"
        );
        assert!(
            dict::lookup_filtered("yu", "qq", xh, 50)
                .iter()
                .any(|w| w.as_ref() == "狱"),
            "yu + qq 应该能筛出狱"
        );
    }

    /// 形码是空串时，筛选查询必须**等于**普通查询。
    ///
    /// 分词态没开形码态走的就是这条路；一旦两者不等，用户看到的候选条和
    /// `confirm_segment` 取的字就会错位。
    #[test]
    fn empty_assist_filter_equals_plain_lookup() {
        let mode = AssistMode::Xiaohe;
        assert_eq!(
            dict::lookup("jp", 50),
            dict::lookup_filtered("jp", "", mode, 50)
        );
    }
}
