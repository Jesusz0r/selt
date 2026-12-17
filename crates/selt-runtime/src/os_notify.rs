//! Native OS desktop notifications with click-to-focus routing.
//!
//! - On macOS inside a `.app` bundle (`CFBundleIdentifier` present), uses Apple's
//!   `UserNotifications.framework` (`UNUserNotificationCenter`) so notifications
//!   display Selt's own icon/identity and clicking a notification activates Selt
//!   and focuses the exact project + terminal that raised it.
//! - On macOS outside a `.app` bundle (bare `cargo run` / CLI binary), avoids
//!   `osascript` (which attributes notifications to Script Editor and opens Script
//!   Editor on click) and requests subtle Dock attention instead.
//! - On Linux, invokes `notify-send --app-name=Selt` on a background thread.

use std::sync::{Arc, Mutex};

type WakeFn = Arc<dyn Fn() + Send + Sync>;

static WAKER: Mutex<Option<WakeFn>> = Mutex::new(None);
static CLICKED_TERMINALS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Register the UI event-loop waker and install the native notification delegate
/// (when running inside a macOS `.app` bundle). Safe to call multiple times.
pub fn init_os_notifications(waker: WakeFn) {
    if let Ok(mut guard) = WAKER.lock() {
        *guard = Some(waker);
    }
    #[cfg(target_os = "macos")]
    macos::install_delegate_if_bundled();
}

/// Record a clicked notification's `terminal_id` and wake the UI loop.
pub fn record_clicked_terminal(terminal_id: String) {
    if terminal_id.is_empty() {
        return;
    }
    if let Ok(mut queue) = CLICKED_TERMINALS.lock() {
        queue.push(terminal_id);
    }
    if let Ok(guard) = WAKER.lock()
        && let Some(wake) = guard.as_ref()
    {
        wake();
    }
}

/// Drain any `terminal_id` values whose OS notification was clicked by the user.
pub fn drain_clicked_notification_terminals() -> Vec<String> {
    CLICKED_TERMINALS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// Bring the running app and its windows to the foreground (must be called on the main UI thread).
pub fn activate_app_window() {
    #[cfg(target_os = "macos")]
    macos::activate_app_windows();
}

/// Send a non-blocking native OS notification associated with an optional `terminal_id`.
pub fn send_os_notification(title: &str, body: &str, terminal_id: Option<&str>) {
    #[cfg(target_os = "macos")]
    {
        macos::send_notification(title, body, terminal_id);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let title = title.to_string();
        let body = body.to_string();
        let _ = terminal_id;
        std::thread::spawn(move || {
            let _ = std::process::Command::new("notify-send")
                .args(["--app-name=Selt", &title, &body])
                .status();
        });
    }
}

/// Returns `true` when running inside a real macOS `.app` bundle with a
/// `CFBundleIdentifier` (required by `UNUserNotificationCenter`).
#[cfg(target_os = "macos")]
pub fn has_app_bundle() -> bool {
    macos::has_app_bundle()
}

#[cfg(not(target_os = "macos"))]
pub fn has_app_bundle() -> bool {
    false
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use block2::{DynBlock, RcBlock};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{ClassType, MainThreadMarker, define_class, msg_send};
    use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
    use objc2_foundation::{NSBundle, NSDictionary, NSObject, NSObjectProtocol, NSString};

    use super::record_clicked_terminal;

    #[link(name = "UserNotifications", kind = "framework")]
    unsafe extern "C" {}

    // UNAuthorizationOptionBadge (1<<0) | Sound (1<<1) | Alert (1<<2)
    const UN_AUTH_OPTIONS: usize = (1 << 0) | (1 << 1) | (1 << 2);
    // UNNotificationPresentationOptionSound (1<<1) | List (1<<3) | Banner (1<<4)
    const UN_PRESENT_OPTIONS: usize = (1 << 1) | (1 << 3) | (1 << 4);
    const DISMISS_ACTION_ID: &str = "com.apple.UNNotificationDismissActionIdentifier";
    const TERMINAL_ID_KEY: &str = "terminalId";

    static NOTIFY_SEQ: AtomicU64 = AtomicU64::new(1);

    struct DelegateHandle(#[allow(dead_code)] *const SeltNotificationDelegate);
    unsafe impl Send for DelegateHandle {}
    unsafe impl Sync for DelegateHandle {}

    static DELEGATE: OnceLock<DelegateHandle> = OnceLock::new();

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "SeltNotificationDelegate"]
        struct SeltNotificationDelegate;

        unsafe impl NSObjectProtocol for SeltNotificationDelegate {}

        impl SeltNotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &AnyObject,
                _notification: &AnyObject,
                completion_handler: &DynBlock<dyn Fn(usize)>,
            ) {
                completion_handler.call((UN_PRESENT_OPTIONS,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive_response(
                &self,
                _center: &AnyObject,
                response: &AnyObject,
                completion_handler: &DynBlock<dyn Fn()>,
            ) {
                // SAFETY: `response` is a valid `UNNotificationResponse` delivered by Apple's
                // UserNotifications framework.
                unsafe {
                    handle_notification_response(response);
                }
                completion_handler.call(());
            }
        }
    );

    pub(super) fn has_app_bundle() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    fn current_center() -> Option<Retained<AnyObject>> {
        if !has_app_bundle() {
            return None;
        }
        let cls = AnyClass::get(c"UNUserNotificationCenter")?;
        // SAFETY: `currentNotificationCenter` is safe to call once `CFBundleIdentifier` is verified.
        unsafe { msg_send![cls, currentNotificationCenter] }
    }

    pub(super) fn install_delegate_if_bundled() {
        if !has_app_bundle() {
            return;
        }
        DELEGATE.get_or_init(|| {
            // SAFETY: Allocates our `NSObject` subclass and sets it as the weak delegate on
            // `UNUserNotificationCenter`, retaining the object for the lifetime of the process.
            unsafe {
                let delegate: Retained<SeltNotificationDelegate> =
                    msg_send![SeltNotificationDelegate::class(), new];
                if let Some(center) = current_center() {
                    let _: () = msg_send![&*center, setDelegate: &*delegate];
                }
                DelegateHandle(Retained::into_raw(delegate))
            }
        });
    }

    unsafe fn handle_notification_response(response: &AnyObject) {
        let action_id: Option<Retained<NSString>> =
            unsafe { msg_send![response, actionIdentifier] };
        if action_id
            .as_deref()
            .is_some_and(|id| id.to_string() == DISMISS_ACTION_ID)
        {
            return;
        }

        let notification: Option<Retained<AnyObject>> =
            unsafe { msg_send![response, notification] };
        let request: Option<Retained<AnyObject>> = notification
            .as_deref()
            .and_then(|n| unsafe { msg_send![n, request] });
        let content: Option<Retained<AnyObject>> = request
            .as_deref()
            .and_then(|r| unsafe { msg_send![r, content] });
        let user_info: Option<Retained<NSDictionary<NSString, AnyObject>>> = content
            .as_deref()
            .and_then(|c| unsafe { msg_send![c, userInfo] });

        let terminal_id = user_info.and_then(|dict| {
            let key = NSString::from_str(TERMINAL_ID_KEY);
            let value = dict.objectForKey(&key)?;
            let is_str: Bool = unsafe { msg_send![&*value, isKindOfClass: NSString::class()] };
            if !is_str.as_bool() {
                return None;
            }
            // SAFETY: Verified `isKindOfClass: NSString` above.
            let ns_str: &NSString = unsafe { &*((&*value as *const AnyObject).cast::<NSString>()) };
            let text = ns_str.to_string();
            (!text.is_empty()).then_some(text)
        });

        activate_app_windows();

        if let Some(tid) = terminal_id {
            record_clicked_terminal(tid);
        }
    }

    pub(super) fn activate_app_windows() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        let windows = app.windows();
        for idx in 0..windows.count() {
            let win = windows.objectAtIndex(idx);
            if win.isMiniaturized() {
                win.deminiaturize(None);
            }
            win.makeKeyAndOrderFront(None);
        }
    }

    pub(super) fn send_notification(title: &str, body: &str, terminal_id: Option<&str>) {
        if !has_app_bundle() {
            // Bare binary (e.g. `./target/release/selt`): never spawn `osascript`
            // (which shows as Script Editor and opens Script Editor on click).
            if let Some(mtm) = MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(mtm);
                let _ = app.requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
            }
            return;
        }

        install_delegate_if_bundled();
        let Some(center) = current_center() else {
            return;
        };

        let title_owned = title.to_string();
        let body_owned = body.to_string();
        let tid_owned = terminal_id.map(ToOwned::to_owned);

        let block = RcBlock::new(move |granted: Bool, _err: *mut AnyObject| {
            if !granted.as_bool() {
                return;
            }
            // SAFETY: Creates `UNMutableNotificationContent` + `UNNotificationRequest` and
            // schedules immediate delivery on the shared `UNUserNotificationCenter`.
            unsafe {
                enqueue_un_request(&title_owned, &body_owned, tid_owned.as_deref());
            }
        });

        // SAFETY: `requestAuthorizationWithOptions:completionHandler:` is async and copies `block`.
        unsafe {
            let _: () = msg_send![
                &*center,
                requestAuthorizationWithOptions: UN_AUTH_OPTIONS,
                completionHandler: &*block
            ];
        }
    }

    unsafe fn enqueue_un_request(title: &str, body: &str, terminal_id: Option<&str>) {
        let Some(center) = current_center() else {
            return;
        };
        let Some(content_cls) = AnyClass::get(c"UNMutableNotificationContent") else {
            return;
        };
        let Some(req_cls) = AnyClass::get(c"UNNotificationRequest") else {
            return;
        };

        let content: Option<Retained<AnyObject>> = unsafe { msg_send![content_cls, new] };
        let Some(content) = content else {
            return;
        };

        let ns_title = NSString::from_str(title);
        let ns_body = NSString::from_str(body);
        unsafe {
            let _: () = msg_send![&*content, setTitle: &*ns_title];
            let _: () = msg_send![&*content, setBody: &*ns_body];
        }

        if let Some(sound_cls) = AnyClass::get(c"UNNotificationSound") {
            let sound: Option<Retained<AnyObject>> = unsafe { msg_send![sound_cls, defaultSound] };
            if let Some(sound) = sound {
                unsafe {
                    let _: () = msg_send![&*content, setSound: &*sound];
                }
            }
        }

        if let Some(tid) = terminal_id.filter(|t| !t.is_empty()) {
            let key = NSString::from_str(TERMINAL_ID_KEY);
            let val = NSString::from_str(tid);
            let keys: [&NSString; 1] = [&*key];
            let vals: [&NSString; 1] = [&*val];
            let dict = NSDictionary::from_slices(&keys, &vals);
            unsafe {
                let _: () = msg_send![&*content, setUserInfo: &*dict];
            }
        }

        let seq = NOTIFY_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = NSString::from_str(&format!("selt-notify-{seq}"));
        let nil_trigger: *const AnyObject = std::ptr::null();
        let request: Option<Retained<AnyObject>> = unsafe {
            msg_send![
                req_cls,
                requestWithIdentifier: &*id,
                content: &*content,
                trigger: nil_trigger
            ]
        };
        if let Some(request) = request {
            let nil_handler: *const AnyObject = std::ptr::null();
            unsafe {
                let _: () = msg_send![
                    &*center,
                    addNotificationRequest: &*request,
                    withCompletionHandler: nil_handler
                ];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn clicked_terminal_queue_wakes_and_drains_cleanly() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        init_os_notifications(Arc::new(move || {
            hits_clone.fetch_add(1, Ordering::Relaxed);
        }));

        // Empty ids are ignored.
        record_clicked_terminal(String::new());
        assert!(drain_clicked_notification_terminals().is_empty());

        record_clicked_terminal("term-42".to_string());
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert_eq!(
            drain_clicked_notification_terminals(),
            vec!["term-42".to_string()]
        );
        assert!(drain_clicked_notification_terminals().is_empty());
    }

    #[test]
    fn unbundled_test_process_never_panics_on_send() {
        assert!(!has_app_bundle());
        send_os_notification("Selt · Test", "Ready", Some("term-1"));
    }
}
