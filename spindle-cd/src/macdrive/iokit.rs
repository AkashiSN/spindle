//! IOKit のレジストリから光学ドライブとディスクの様子を引く（macOS のみ）。FFI はこのファイルに閉じ込める。
//!
//! ドライブは `IOCDBlockStorageDevice` に適合する最初のサービス（BD / DVD ドライブも適合する）。
//! 型番は祖先の `Device Characteristics`、ディスクは子孫の `IOCDMedia`（音楽 CD）か
//! `Whole = Yes` の `IOMedia`（それ以外のディスク）。状態は持たず、呼ぶたびに引き直す。

use std::ffi::{c_char, c_void, CStr};

use core_foundation::base::{kCFAllocatorDefault, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use io_kit_sys::keys::kIOServicePlane;
use io_kit_sys::ret::kIOReturnSuccess;
use io_kit_sys::types::{io_iterator_t, io_object_t, IO_OBJECT_NULL};
use io_kit_sys::{
    kIORegistryIterateParents, kIORegistryIterateRecursively, IOIteratorNext, IOObjectConformsTo,
    IOObjectRelease, IORegistryEntryCreateCFProperty, IORegistryEntryCreateIterator,
    IORegistryEntrySearchCFProperty, IOServiceGetMatchingServices, IOServiceMatching,
};

use super::{model_from_names, Media, Probe};
use crate::device::DriveError;

/// `kIOMainPortDefault`。値は `MACH_PORT_NULL`（0）と定められている。io-kit-sys は旧名
/// `kIOMasterPortDefault` しか持たないので、定数で渡す
const MAIN_PORT_DEFAULT: u32 = 0;

const DRIVE_CLASS: &CStr = c"IOCDBlockStorageDevice";
const CD_MEDIA_CLASS: &CStr = c"IOCDMedia";
const MEDIA_CLASS: &CStr = c"IOMedia";

/// io_object_t の所有。ドロップで `IOObjectRelease` する
struct Obj(io_object_t);

impl Drop for Obj {
    fn drop(&mut self) {
        if self.0 != IO_OBJECT_NULL {
            // SAFETY: self.0 はこの値が所有する（作成規則で受け取った）参照で、ここで 1 度だけ手放す
            unsafe {
                IOObjectRelease(self.0);
            }
        }
    }
}

impl Obj {
    /// イテレータから次のオブジェクト。尽きたら None
    fn next(&self) -> Option<Obj> {
        // SAFETY: self.0 は有効なイテレータ。返り値は呼び出し側が所有する参照（0 は終端）
        let o = unsafe { IOIteratorNext(self.0) };
        (o != IO_OBJECT_NULL).then_some(Obj(o))
    }

    fn conforms_to(&self, class: &CStr) -> bool {
        // SAFETY: self.0 は有効なオブジェクト、class は NUL 終端の文字列
        unsafe { IOObjectConformsTo(self.0, class.as_ptr()) != 0 }
    }

    /// このエントリ自身のプロパティ（作成規則。無ければ None）
    fn property(&self, key: &'static str) -> Option<CFType> {
        let key = CFString::from_static_string(key);
        // SAFETY: self.0 は有効なレジストリエントリ、key は生きている CFString。返り値は作成規則
        let r = unsafe {
            IORegistryEntryCreateCFProperty(
                self.0,
                key.as_concrete_TypeRef(),
                kCFAllocatorDefault,
                0,
            )
        };
        take_cf(r)
    }

    /// 祖先を遡って探すプロパティ（作成規則。無ければ None）
    fn search_parents(&self, key: &'static str) -> Option<CFType> {
        let key = CFString::from_static_string(key);
        // SAFETY: self.0 は有効なレジストリエントリ、プレーン名と key は生きている。返り値は作成規則
        let r = unsafe {
            IORegistryEntrySearchCFProperty(
                self.0,
                kIOServicePlane as *const c_char,
                key.as_concrete_TypeRef(),
                kCFAllocatorDefault,
                kIORegistryIterateRecursively | kIORegistryIterateParents,
            )
        };
        take_cf(r)
    }
}

/// 作成規則で受け取った CF オブジェクトを所有型に包む（ドロップで CFRelease）
fn take_cf(r: CFTypeRef) -> Option<CFType> {
    if r.is_null() {
        return None;
    }
    // SAFETY: r は null でなく、作成規則（+1）で受け取った参照。所有を CFType に移す
    Some(unsafe { CFType::wrap_under_create_rule(r) })
}

fn kern_error(call: &str, code: i32) -> DriveError {
    DriveError::Io {
        what: "IOKit",
        source: std::io::Error::other(format!("{call} が失敗（{code:#x}）")),
    }
}

fn string_of(v: Option<CFType>) -> Option<String> {
    v?.downcast_into::<CFString>().map(|s| s.to_string())
}

/// 辞書から文字列の値
fn dict_string(dict: &CFDictionary, key: &'static str) -> Option<String> {
    let key = CFString::from_static_string(key);
    let item = dict.find(key.as_CFTypeRef())?;
    let ptr: *const c_void = *item;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr は辞書が保持している CF オブジェクト。取得規則なので参照を 1 つ足して包む
    let v = unsafe { CFType::wrap_under_get_rule(ptr) };
    string_of(Some(v))
}

/// 型番。祖先の `Device Characteristics` の `Vendor Name` / `Product Name`
fn model_of(drive: &Obj) -> Option<String> {
    let dict = drive
        .search_parents("Device Characteristics")?
        .downcast_into::<CFDictionary>()?;
    let vendor = dict_string(&dict, "Vendor Name");
    let product = dict_string(&dict, "Product Name");
    model_from_names(vendor.as_deref(), product.as_deref())
}

/// 子孫を辿ってディスクの様子。`IOCDMedia` があれば音楽 CD 側、無く `Whole` の `IOMedia` があればそれ以外
fn media_of(drive: &Obj) -> Result<Media, DriveError> {
    let mut it: io_iterator_t = IO_OBJECT_NULL;
    // SAFETY: drive.0 は有効なサービス、プレーン名は静的な NUL 終端文字列、it は書き込み先
    let r = unsafe {
        IORegistryEntryCreateIterator(
            drive.0,
            kIOServicePlane as *const c_char,
            kIORegistryIterateRecursively,
            &mut it,
        )
    };
    if r != kIOReturnSuccess {
        return Err(kern_error("IORegistryEntryCreateIterator", r));
    }
    let it = Obj(it);
    let mut other: Option<String> = None;
    while let Some(obj) = it.next() {
        if obj.conforms_to(CD_MEDIA_CLASS) {
            let bsd_name = string_of(obj.property("BSD Name"));
            let toc = obj
                .property("TOC")
                .and_then(|v| v.downcast_into::<CFData>())
                .map(|d| d.bytes().to_vec());
            if let Some(bsd_name) = bsd_name {
                // TOC が無い（読み込み途中など）ときは空にして、解析の側で「TOC が不正」にする
                return Ok(Media::Cd {
                    bsd_name,
                    toc: toc.unwrap_or_default(),
                });
            }
        } else if other.is_none() && obj.conforms_to(MEDIA_CLASS) {
            let whole = obj
                .property("Whole")
                .and_then(|v| v.downcast_into::<CFBoolean>())
                .is_some_and(bool::from);
            if whole {
                other = string_of(obj.property("BSD Name"));
            }
        }
    }
    Ok(match other {
        Some(bsd_name) => Media::Other { bsd_name },
        None => Media::None,
    })
}

/// 最初の光学ドライブの型番とディスク。ドライブが無ければ `Ok(None)`
pub fn probe() -> Result<Option<Probe>, DriveError> {
    // SAFETY: クラス名は静的な NUL 終端文字列。返る辞書は下の呼び出しが消費する（ここでは解放しない）
    let matching = unsafe { IOServiceMatching(DRIVE_CLASS.as_ptr()) };
    if matching.is_null() {
        return Err(kern_error("IOServiceMatching", 0));
    }
    let mut it: io_iterator_t = IO_OBJECT_NULL;
    // SAFETY: matching は直前に作った辞書で、この呼び出しが参照を 1 つ消費する（成否によらず）。it は書き込み先
    let r = unsafe { IOServiceGetMatchingServices(MAIN_PORT_DEFAULT, matching, &mut it) };
    if r != kIOReturnSuccess {
        return Err(kern_error("IOServiceGetMatchingServices", r));
    }
    let it = Obj(it);
    let Some(drive) = it.next() else {
        return Ok(None);
    };
    Ok(Some(Probe {
        model: model_of(&drive),
        media: media_of(&drive)?,
    }))
}
