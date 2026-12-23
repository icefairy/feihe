//! 组合串下划线：TSF 显示属性（`ITfDisplayAttributeProvider`）
//!
//! TSF 里给组合串画下划线，不是自己画窗口，而是往文档的
//! `GUID_PROP_ATTRIBUTE` 属性上写一个 **TfGuidAtom**：
//!
//! 1. `Activate` 时用 `ITfCategoryMgr::RegisterGUID(GUID_DISPLAY_FEIHE)` 拿到原子
//!    （`register_guid_atom`）。TSF 借这个原子知道「这个 GUID 归哪个 TIP 管」。
//! 2. 每次写组合串（`begin_composition` / `EditOp::Update`）之后，把原子写进
//!    该 range 的 `GUID_PROP_ATTRIBUTE` 属性（`apply`）。宿主读这个属性来画下划线。
//! 3. 上屏 / 取消之前把属性清掉（`clear`），否则下划线会留在已上屏的正文上。
//! 4. TSF 需要样式时回来 QI 本 TIP 的 `ITfDisplayAttributeProvider`
//!    （实现在 `textservice.rs`），由那里的 `GetDisplayAttributeInfo` 给出
//!    `DisplayAttributeInfo`（`TF_DISPLAYATTRIBUTE`：实线下划线）。
//!
//! 所有颜色都是 `TF_CT_NONE` = 交给宿主用默认前景/背景色，我们只改线型。
//! 这是 Weasel（rime for Windows）的同款做法：不写死颜色，深色/浅色主题都好看。
//!
//! 失败一律静默降级：注册不到原子、拿不到属性，都只是「没下划线」，打字照常。

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::*;
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::{VariantInit, VT_I4};
use windows::Win32::UI::TextServices::*;
use windows_core::implement;

use crate::clsid::GUID_DISPLAY_FEIHE;

/// 进程内的 TfGuidAtom。0 = 还没注册成功（此时不写属性，只是没下划线）。
static ATOM: AtomicU32 = AtomicU32::new(0);

/// 注册显示属性 GUID，拿到进程内原子。必须在 TIP 的 UI 线程（`Activate`）里调：
/// `ITfCategoryMgr` 按当前线程的 client id 记「这个 GUID 属于哪个 TIP」，换线程就不是
/// 我们这个输入法了。失败只返回 false，不拦激活。
pub fn register_guid_atom() -> bool {
    unsafe {
        let Ok(mgr) = CoCreateInstance::<_, ITfCategoryMgr>(
            &CLSID_TF_CategoryMgr,
            None,
            CLSCTX_INPROC_SERVER,
        ) else {
            return false;
        };
        match mgr.RegisterGUID(&GUID_DISPLAY_FEIHE) {
            Ok(atom) => {
                ATOM.store(atom, Ordering::Release);
                true
            }
            Err(_) => false,
        }
    }
}

/// 给 range 打上「组合串」显示属性（下划线）。
///
/// 要在 `SetText` **之后**、`Collapse` 之前调：range 此刻覆盖整串组合码，
/// 属性才落得到所有字上；Collapse 之后 range 缩成空点，标了也看不见。
/// 任何一步失败都只是没下划线，不影响输入。
pub unsafe fn apply(context: &ITfContext, ec: u32, range: &ITfRange) {
    let atom = ATOM.load(Ordering::Acquire);
    if atom == 0 {
        return;
    }
    let Ok(prop) = context.GetProperty(&GUID_PROP_ATTRIBUTE) else {
        return;
    };
    let mut var = VariantInit();
    {
        // VARIANT_0.Anonymous 是 ManuallyDrop，必须显式解引用
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_I4; // GUID_PROP_ATTRIBUTE 的值类型是 VT_I4（TfGuidAtom）
        inner.Anonymous.lVal = atom as i32;
    }
    let _ = prop.SetValue(ec, range, &var);
    // VT_I4 不含需要释放的字段，无需 VariantClear
}

/// 清掉 range 上的显示属性。上屏 / 取消组合之前调，避免下划线残留在正文上。
pub unsafe fn clear(context: &ITfContext, ec: u32, range: &ITfRange) {
    if let Ok(prop) = context.GetProperty(&GUID_PROP_ATTRIBUTE) {
        let _ = prop.Clear(ec, range);
    }
}

/// 组合串的显示样式：实线下划线，颜色全交给宿主（`TF_CT_NONE`）。
///
/// 抽成纯函数是为了单测能直接断言样式字段（`DisplayAttributeInfo` 在测试进程里
/// 构造不出来 COM 对象，但结构体值可以）。
pub fn display_attribute() -> TF_DISPLAYATTRIBUTE {
    let none = TF_DA_COLOR {
        r#type: TF_CT_NONE,
        Anonymous: TF_DA_COLOR_0 { nIndex: 0 },
    };
    TF_DISPLAYATTRIBUTE {
        crText: none,
        crBk: none,
        lsStyle: TF_LS_SOLID,
        fBoldLine: BOOL::from(false),
        crLine: none,
        bAttr: TF_ATTR_INPUT,
    }
}

/// `ITfDisplayAttributeInfo`：告诉 TSF「这个 GUID 的下划线长什么样」。
/// 无状态——样式写死在 `display_attribute()` 里。
#[implement(ITfDisplayAttributeInfo)]
pub struct DisplayAttributeInfo;

impl ITfDisplayAttributeInfo_Impl for DisplayAttributeInfo_Impl {
    fn GetGUID(&self) -> Result<GUID> {
        Ok(GUID_DISPLAY_FEIHE)
    }

    fn GetDescription(&self) -> Result<BSTR> {
        Ok(BSTR::from("飞鹤拼音组合串"))
    }

    fn GetAttributeInfo(&self, pda: *mut TF_DISPLAYATTRIBUTE) -> Result<()> {
        if pda.is_null() {
            return Err(Error::from(E_INVALIDARG));
        }
        unsafe { pda.write(display_attribute()) };
        Ok(())
    }

    /// 系统/应用想改样式——不支持（样式是内置的）。
    fn SetAttributeInfo(&self, _pda: *const TF_DISPLAYATTRIBUTE) -> Result<()> {
        Err(Error::from(E_NOTIMPL))
    }

    /// 回到默认样式：本来就是内置常量，无需动作。
    fn Reset(&self) -> Result<()> {
        Ok(())
    }
}

/// `IEnumTfDisplayAttributeInfo`：本 TIP 只提供一条显示属性。
#[implement(IEnumTfDisplayAttributeInfo)]
pub struct DisplayAttributeEnum {
    /// 0 = 还有一条没取；1 = 取完了
    index: Cell<usize>,
}

impl DisplayAttributeEnum {
    pub fn new() -> Self {
        Self { index: Cell::new(0) }
    }
}

impl Default for DisplayAttributeEnum {
    fn default() -> Self {
        Self::new()
    }
}

impl IEnumTfDisplayAttributeInfo_Impl for DisplayAttributeEnum_Impl {
    fn Clone(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        Ok(DisplayAttributeEnum {
            index: Cell::new(self.index.get()),
        }
        .into())
    }

    fn Next(
        &self,
        ulcount: u32,
        rginfo: *mut Option<ITfDisplayAttributeInfo>,
        pcfetched: *mut u32,
    ) -> Result<()> {
        if pcfetched.is_null() || (ulcount > 0 && rginfo.is_null()) {
            return Err(Error::from(E_INVALIDARG));
        }
        unsafe {
            let mut fetched = 0u32;
            while fetched < ulcount && self.index.get() == 0 {
                *rginfo.add(fetched as usize) = Some(DisplayAttributeInfo.into());
                fetched += 1;
                self.index.set(1);
            }
            *pcfetched = fetched;
        }
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        self.index.set(0);
        Ok(())
    }

    fn Skip(&self, ulcount: u32) -> Result<()> {
        self.index.set((self.index.get() + ulcount as usize).min(1));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 样式必须是「实线下划线 + 组合输入」且不写死颜色——颜色写死会在深色主题下
    /// 变成看不见的黑线。这几个字段名抄错不会编译报错（都是不同枚举类型），
    /// 所以用断言钉住。
    #[test]
    fn display_attribute_is_solid_underline_input() {
        let da = display_attribute();
        assert_eq!(da.lsStyle, TF_LS_SOLID);
        assert_eq!(da.bAttr, TF_ATTR_INPUT);
        assert_eq!(da.crText.r#type, TF_CT_NONE);
        assert_eq!(da.crBk.r#type, TF_CT_NONE);
        assert_eq!(da.crLine.r#type, TF_CT_NONE);
        assert!(!da.fBoldLine.as_bool());
    }

    /// 不经过 TSF，直接按 COM 调一遍 `ITfDisplayAttributeInfo` / 枚举器：
    /// vtable 接线错、GUID 对不上、`Next` 计数错都会在这里红。
    #[test]
    fn display_attribute_info_com_roundtrip() {
        let info: ITfDisplayAttributeInfo = DisplayAttributeInfo.into();
        let guid = unsafe { info.GetGUID().unwrap() };
        assert_eq!(guid, GUID_DISPLAY_FEIHE);

        let mut da = TF_DISPLAYATTRIBUTE::default();
        unsafe { info.GetAttributeInfo(&mut da).unwrap() };
        assert_eq!(da.lsStyle, TF_LS_SOLID);
        assert_eq!(da.bAttr, TF_ATTR_INPUT);

        let desc = unsafe { info.GetDescription().unwrap() };
        assert!(desc.to_string().contains("飞鹤"));

        assert!(unsafe { info.Reset() }.is_ok());
        // SetAttributeInfo 不支持（E_NOTIMPL）——不要静默 Ok 假装改成功了
        assert!(unsafe { info.SetAttributeInfo(&da) }.is_err());

        // 枚举器只有一条：第一次 Next 取到 1 条，第二次 0 条；Reset 后可再取
        let en: IEnumTfDisplayAttributeInfo = DisplayAttributeEnum::new().into();
        let mut out: [Option<ITfDisplayAttributeInfo>; 1] = [None];
        let mut fetched = 0u32;
        unsafe { en.Next(&mut out, &mut fetched).unwrap() };
        assert_eq!(fetched, 1);
        assert!(out[0].is_some());
        let mut fetched = 99u32;
        unsafe { en.Next(&mut out, &mut fetched).unwrap() };
        assert_eq!(fetched, 0);
        unsafe { en.Reset().unwrap() };
        unsafe { en.Next(&mut out, &mut fetched).unwrap() };
        assert_eq!(fetched, 1);
    }

    /// GUID 必须和 `clsid.rs` 里那个一致（`GetDisplayAttributeInfo` 拿它比对）。
    #[test]
    fn display_guid_is_feih_display_guid() {
        assert_eq!(
            GUID_DISPLAY_FEIHE,
            GUID::from_u128(0xaabcddaf_01f1_4d7a_9326_cc4fafa5f652)
        );
    }
}
