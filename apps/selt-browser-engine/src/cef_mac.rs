//! macOS `NSApplication` protocol conformance and dynamic CEF framework loading.

#![cfg(all(feature = "cef", target_os = "macos"))]

use std::cell::Cell;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use cef::application_mac::{CefAppProtocol, CrAppControlProtocol, CrAppProtocol};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::Bool;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEvent};
use objc2_foundation::NSObjectProtocol;

#[derive(Default)]
pub struct SeltNsAppIvars {
    handling_send_event: Cell<bool>,
}

struct ScopedSendEvent<'a> {
    flag: &'a Cell<bool>,
    prev: bool,
}

impl Drop for ScopedSendEvent<'_> {
    fn drop(&mut self) {
        self.flag.set(self.prev);
    }
}

define_class!(
    #[unsafe(super(NSApplication))]
    #[thread_kind = MainThreadOnly]
    #[ivars = SeltNsAppIvars]
    pub struct SeltCefNsApplication;

    unsafe impl NSObjectProtocol for SeltCefNsApplication {}

    unsafe impl CrAppProtocol for SeltCefNsApplication {
        #[unsafe(method(isHandlingSendEvent))]
        unsafe fn is_handling_send_event(&self) -> Bool {
            Bool::new(self.ivars().handling_send_event.get())
        }
    }

    unsafe impl CrAppControlProtocol for SeltCefNsApplication {
        #[unsafe(method(setHandlingSendEvent:))]
        unsafe fn set_handling_send_event(&self, handling_send_event: Bool) {
            self.ivars()
                .handling_send_event
                .set(handling_send_event.as_bool());
        }
    }

    unsafe impl CefAppProtocol for SeltCefNsApplication {}

    impl SeltCefNsApplication {
        #[unsafe(method_id(init))]
        fn init(this: Allocated<Self>) -> Option<Retained<Self>> {
            let this = this.set_ivars(SeltNsAppIvars::default());
            unsafe { msg_send![super(this), init] }
        }

        #[unsafe(method(sendEvent:))]
        unsafe fn send_event(&self, event: Option<&NSEvent>) {
            let flag = &self.ivars().handling_send_event;
            let _guard = ScopedSendEvent {
                prev: flag.replace(true),
                flag,
            };
            let _: () = unsafe { msg_send![super(self), sendEvent: event] };
        }
    }
);

pub(crate) fn init_ns_application() {
    let cls = <SeltCefNsApplication as objc2::ClassType>::class();
    let app: Option<Retained<SeltCefNsApplication>> = unsafe {
        let ptr: *mut SeltCefNsApplication = msg_send![cls, sharedApplication];
        Retained::retain(ptr)
    };
    if let Some(app) = app {
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    }
}

pub(crate) struct FrameworkGuard {
    loaded: bool,
}

impl FrameworkGuard {
    pub(crate) fn load(exe: &Path, is_helper: bool) -> Result<(Self, Option<PathBuf>), String> {
        const FW_NAME: &str = "Chromium Embedded Framework.framework";
        const FW_BIN: &str = "Chromium Embedded Framework.framework/Chromium Embedded Framework";

        let parent = exe
            .parent()
            .ok_or_else(|| "Missing executable parent directory".to_string())?;
        let rel_fw_dir = if is_helper {
            parent.join("../../..")
        } else {
            parent.join("../Frameworks")
        };
        let canonical_fw_dir = rel_fw_dir.join(FW_NAME).canonicalize().ok();
        let fw_binary = rel_fw_dir
            .join(FW_BIN)
            .canonicalize()
            .ok()
            .or_else(|| {
                std::env::var_os("CEF_PATH")
                    .map(PathBuf::from)
                    .and_then(|p| p.join(FW_BIN).canonicalize().ok())
            })
            .ok_or_else(|| {
                "Could not locate Chromium Embedded Framework.framework (run scripts/bundle-browser-engine.sh)"
                    .to_string()
            })?;

        let c_path = CString::new(fw_binary.as_os_str().as_bytes())
            .map_err(|_| "Framework path contains interior NUL".to_string())?;
        let ok = unsafe { cef::load_library(Some(&*c_path.as_ptr().cast())) };
        if ok != 1 {
            return Err(format!(
                "cef::load_library failed for {}",
                fw_binary.display()
            ));
        }
        let fw_dir = canonical_fw_dir.or_else(|| fw_binary.parent().map(Path::to_path_buf));
        Ok((Self { loaded: true }, fw_dir))
    }
}

impl Drop for FrameworkGuard {
    fn drop(&mut self) {
        if self.loaded {
            let _ = cef::unload_library();
        }
    }
}

pub(crate) fn detect_bundle_paths(
    exe: &Path,
    fallback_fw_dir: Option<&Path>,
) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
    // Expect `.../SeltBrowserEngine.app/Contents/MacOS/selt-browser-engine`
    let contents_dir = exe.parent().and_then(Path::parent);
    let main_bundle = contents_dir
        .and_then(Path::parent)
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .and_then(|p| p.canonicalize().ok());
    let helper_path = contents_dir
        .map(|c| {
            c.join(
                "Frameworks/SeltBrowserEngine Helper.app/Contents/MacOS/SeltBrowserEngine Helper",
            )
        })
        .filter(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok());
    let fw_dir = contents_dir
        .map(|c| c.join("Frameworks/Chromium Embedded Framework.framework"))
        .and_then(|p| p.canonicalize().ok())
        .or_else(|| fallback_fw_dir.map(Path::to_path_buf));
    (main_bundle, helper_path, fw_dir)
}
