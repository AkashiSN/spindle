//! 取り込み・送信の間 Mac をスリープさせない（IOPMAssertion。`caffeinate` は起動しない）。
//! プロセスが落ちれば OS が解く。macOS 以外は何もしない

use crate::Result;

#[cfg(target_os = "macos")]
mod imp {
    use crate::{Error, Result};
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }

    /// kIOPMAssertionLevelOn
    const LEVEL_ON: u32 = 255;

    /// 保持している間スリープを止める。drop で解く
    #[derive(Debug)]
    pub struct PowerAssertion {
        id: u32,
    }

    pub fn hold(reason: &str) -> Result<PowerAssertion> {
        let kind = CFString::new("PreventUserIdleSystemSleep");
        let name = CFString::new(reason);
        let mut id: u32 = 0;
        // SAFETY: 引数の CFString は呼び出しの間生きている。id は有効な書き込み先
        let rc = unsafe {
            IOPMAssertionCreateWithName(
                kind.as_concrete_TypeRef(),
                LEVEL_ON,
                name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        if rc != 0 {
            return Err(Error::Stop(format!(
                "スリープの抑止を開始できません（IOReturn {rc:#x}）"
            )));
        }
        Ok(PowerAssertion { id })
    }

    impl Drop for PowerAssertion {
        fn drop(&mut self) {
            // SAFETY: hold が得た id を 1 度だけ解く
            let rc = unsafe { IOPMAssertionRelease(self.id) };
            if rc != 0 {
                eprintln!("スリープの抑止を解けませんでした（IOReturn {rc:#x}）");
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use crate::Result;

    #[derive(Debug)]
    pub struct PowerAssertion;

    pub fn hold(_reason: &str) -> Result<PowerAssertion> {
        Ok(PowerAssertion)
    }
}

pub use imp::PowerAssertion;

/// 理由つきでスリープの抑止を取る。返り値を持っている間有効
pub fn hold(reason: &str) -> Result<PowerAssertion> {
    imp::hold(reason)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn power_assertion_hold_and_release() {
        let a = super::hold("spindle-agent の試験").unwrap();
        drop(a);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn hold_is_noop() {
        assert!(super::hold("x").is_ok());
    }
}
