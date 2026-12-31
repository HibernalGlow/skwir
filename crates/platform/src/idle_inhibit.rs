//! Display/system idle-sleep inhibition (ADR-062 / 0101), decoupled from GPUI.
//!
//! Only used by the standalone `desktop-host` profile; embedded hosts leave
//! sleep policy to the host shell.

#![allow(unsafe_code)]

/// RAII handle keeping the display and system awake while held.
pub struct IdleInhibit {
    #[cfg(target_os = "macos")]
    inner: Option<(
        String,
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
    )>,
    #[cfg(not(target_os = "macos"))]
    reason: Option<String>,
}

impl Default for IdleInhibit {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleInhibit {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            inner: None,
            #[cfg(not(target_os = "macos"))]
            reason: None,
        }
    }

    /// Update the active idle inhibition reason. Passing `None` releases any
    /// active assertion; passing the same reason is a no-op.
    pub fn set(&mut self, reason: Option<&str>) {
        #[cfg(target_os = "macos")]
        {
            if self.inner.as_ref().map(|(was, _)| was.as_str()) == reason {
                return;
            }
            let prev = self.inner.take();
            if let Some(reason) = reason {
                use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
                let process = NSProcessInfo::processInfo();
                let options = NSActivityOptions::IdleDisplaySleepDisabled
                    | NSActivityOptions::UserInitiated;
                let token = process
                    .beginActivityWithOptions_reason(options, &NSString::from_str(reason));
                self.inner = Some((reason.to_owned(), token));
            }
            if let Some((_, token)) = prev {
                let process = objc2_foundation::NSProcessInfo::processInfo();
                unsafe { process.endActivity(&token) };
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.reason = reason.map(ToOwned::to_owned);
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for IdleInhibit {
    fn drop(&mut self) {
        if let Some((_, token)) = self.inner.take() {
            let process = objc2_foundation::NSProcessInfo::processInfo();
            unsafe { process.endActivity(&token) };
        }
    }
}
