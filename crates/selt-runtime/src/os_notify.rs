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
#[cfg(target_os = "macos")]
static AUTH_STATUS: Mutex<OsNotificationStatus> = Mutex::new(OsNotificationStatus {
    permission: OsNotificationPermission::Unknown,
    last_error: None,
});

/// Authorization state of native OS desktop notifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OsNotificationPermission {
    #[default]
    Unknown,
    NotDetermined,
    Authorized,
    Denied,
    Unbundled,
}

/// Snapshot of native OS notification permission and the most recent delivery/auth error.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsNotificationStatus {
    pub permission: OsNotificationPermission,
    pub last_error: Option<String>,
}

fn wake_ui() {
    if let Ok(guard) = WAKER.lock()
        && let Some(wake) = guard.as_ref()
    {
        wake();
    }
}

#[cfg(target_os = "macos")]
fn update_auth_status(permission: OsNotificationPermission, last_error: Option<String>) {
    let changed = if let Ok(mut guard) = AUTH_STATUS.lock() {
        let next = OsNotificationStatus {
            permission,
            last_error,
        };
        if *guard != next {
            *guard = next;
            true
        } else {
            false
        }
    } else {
        false
    };
    if changed {
        wake_ui();
    }
}

#[cfg(target_os = "macos")]
fn update_auth_permission_preserving_error(permission: OsNotificationPermission) {
    let changed = if let Ok(mut guard) = AUTH_STATUS.lock() {
        if guard.permission != permission {
            guard.permission = permission;
            if permission == OsNotificationPermission::Authorized {
                guard.last_error = None;
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    if changed {
        wake_ui();
    }
}

#[cfg(target_os = "macos")]
fn set_last_error(last_error: Option<String>) {
    let changed = if let Ok(mut guard) = AUTH_STATUS.lock() {
        if guard.last_error != last_error {
            guard.last_error = last_error;
            true
        } else {
            false
        }
    } else {
        false
    };
    if changed {
        wake_ui();
    }
}

/// Read the latest cached OS notification permission status and error.
pub fn os_notification_status() -> OsNotificationStatus {
    #[cfg(target_os = "macos")]
    {
        if !has_app_bundle() {
            return OsNotificationStatus {
                permission: OsNotificationPermission::Unbundled,
                last_error: None,
            };
        }
        AUTH_STATUS.lock().map(|g| g.clone()).unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        OsNotificationStatus {
            permission: OsNotificationPermission::Authorized,
            last_error: None,
        }
    }
}

/// Asynchronously refresh OS notification authorization status without prompting.
pub fn refresh_os_notification_status() {
    #[cfg(target_os = "macos")]
    macos::refresh_authorization_status(false);
}

/// Explicitly ask the OS for notification permission (when not yet determined).
pub fn request_os_notification_permission() {
    #[cfg(target_os = "macos")]
    macos::request_authorization_only();
}

/// Open the OS notification settings pane for Selt on a background thread.
pub fn open_os_notification_settings() {
    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(|| {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg("x-apple.systempreferences:com.apple.Notifications-Settings.extension")
                .status();
        });
    }
}

/// Register the UI event-loop waker and install the native notification delegate
/// (when running inside a macOS `.app` bundle). Safe to call multiple times.
pub fn init_os_notifications(waker: WakeFn) {
    if let Ok(mut guard) = WAKER.lock() {
        *guard = Some(waker);
    }
    #[cfg(target_os = "macos")]
    {
        macos::install_delegate_if_bundled();
        macos::refresh_authorization_status(true);
    }
}

/// Record a clicked notification's `terminal_id` and wake the UI loop.
pub fn record_clicked_terminal(terminal_id: String) {
    if terminal_id.is_empty() {
        return;
    }
    if let Ok(mut queue) = CLICKED_TERMINALS.lock() {
        queue.push(terminal_id);
    }
    wake_ui();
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

/// Build a stable, sanitized `UNNotificationRequest` identifier for coalescing.
#[cfg(any(target_os = "macos", test))]
fn request_identifier(replace_id: Option<&str>, seq: u64) -> String {
    if let Some(raw) = replace_id.map(str::trim).filter(|s| !s.is_empty()) {
        let sanitized: String = raw
            .chars()
            .take(120)
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        return format!("selt-{sanitized}");
    }
    format!("selt-notify-{seq}")
}

/// Send a non-blocking native OS notification associated with an optional click `target`
/// (such as `"term-2"`, `"preview:<id>"`, or `"schedule:<id>"`) and optional stable
/// `replace_id` for coalescing in the OS notification center.
pub fn send_os_notification(
    title: &str,
    body: &str,
    target: Option<&str>,
    replace_id: Option<&str>,
) {
    #[cfg(target_os = "macos")]
    {
        macos::send_notification(title, body, target, replace_id);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let title = title.to_string();
        let body = body.to_string();
        let _ = (target, replace_id);
        std::thread::spawn(move || {
            let _ = std::process::Command::new("notify-send")
                .args(["--app-name=Selt", &title, &body])
                .status();
        });
    }
}

/// Remove delivered native OS notifications matching the given `replace_id` values.
pub fn remove_delivered_os_notifications(replace_ids: &[String]) {
    #[cfg(target_os = "macos")]
    {
        macos::remove_delivered(replace_ids);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = replace_ids;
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
    use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSObject, NSObjectProtocol, NSString};

    use super::{
        OsNotificationPermission, record_clicked_terminal, request_identifier, set_last_error,
        update_auth_permission_preserving_error, update_auth_status,
    };

    #[link(name = "UserNotifications", kind = "framework")]
    unsafe extern "C" {}

    // UNAuthorizationOptionBadge (1<<0) | Sound (1<<1) | Alert (1<<2)
    const UN_AUTH_OPTIONS: usize = (1 << 0) | (1 << 1) | (1 << 2);
    // UNNotificationPresentationOptionList (1<<3) | Banner (1<<4).
    // Alert sounds are owned solely by `selt_runtime::sound`.
    const UN_PRESENT_OPTIONS: usize = (1 << 3) | (1 << 4);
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

    fn permission_from_un_status(status: isize) -> OsNotificationPermission {
        match status {
            0 => OsNotificationPermission::NotDetermined,
            1 => OsNotificationPermission::Denied,
            2..=4 => OsNotificationPermission::Authorized,
            _ => OsNotificationPermission::Unknown,
        }
    }

    unsafe fn describe_ns_error(err: *mut AnyObject) -> Option<String> {
        if err.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `err` is either null (checked above) or a valid `NSError`.
        let err_ref = unsafe { &*err };
        let desc: Option<Retained<NSString>> = unsafe { msg_send![err_ref, localizedDescription] };
        let domain: Option<Retained<NSString>> = unsafe { msg_send![err_ref, domain] };
        let code: isize = unsafe { msg_send![err_ref, code] };
        let desc_text = desc
            .as_deref()
            .map(ToString::to_string)
            .filter(|s| !s.is_empty());
        match (desc_text, domain.as_deref().map(ToString::to_string)) {
            (Some(msg), Some(dom)) if !dom.is_empty() => Some(format!("{msg} ({dom} {code})")),
            (Some(msg), _) => Some(msg),
            (None, Some(dom)) if !dom.is_empty() => Some(format!("{dom} error {code}")),
            _ => Some(format!("Notification error {code}")),
        }
    }

    pub(super) fn refresh_authorization_status(request_if_not_determined: bool) {
        if !has_app_bundle() {
            return;
        }
        let Some(center) = current_center() else {
            return;
        };

        let block = RcBlock::new(move |settings: *mut AnyObject| {
            if settings.is_null() {
                return;
            }
            // SAFETY: Checked non-null; `UNNotificationSettings.authorizationStatus` returns `NSInteger`.
            let raw_status: isize = unsafe { msg_send![&*settings, authorizationStatus] };
            let permission = permission_from_un_status(raw_status);
            update_auth_permission_preserving_error(permission);
            if request_if_not_determined && permission == OsNotificationPermission::NotDetermined {
                request_authorization_only();
            }
        });

        // SAFETY: `getNotificationSettingsWithCompletionHandler:` is async and copies `block`.
        unsafe {
            let _: () = msg_send![
                &*center,
                getNotificationSettingsWithCompletionHandler: &*block
            ];
        }
    }

    pub(super) fn request_authorization_only() {
        if !has_app_bundle() {
            return;
        }
        install_delegate_if_bundled();
        let Some(center) = current_center() else {
            return;
        };

        let block = RcBlock::new(move |granted: Bool, err: *mut AnyObject| {
            // SAFETY: `err` is either null or a valid `NSError` for the duration of the callback.
            let err_msg = unsafe { describe_ns_error(err) };
            let permission = if granted.as_bool() {
                OsNotificationPermission::Authorized
            } else {
                OsNotificationPermission::Denied
            };
            update_auth_status(permission, err_msg);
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

    pub(super) fn remove_delivered(replace_ids: &[String]) {
        if replace_ids.is_empty() || !has_app_bundle() {
            return;
        }
        let Some(center) = current_center() else {
            return;
        };
        let ns_ids: Vec<Retained<NSString>> = replace_ids
            .iter()
            .filter(|id| !id.trim().is_empty())
            .map(|id| NSString::from_str(&request_identifier(Some(id), 0)))
            .collect();
        if ns_ids.is_empty() {
            return;
        }
        let arr = NSArray::from_retained_slice(&ns_ids);
        // SAFETY: `center` is a valid `UNUserNotificationCenter` and `arr` holds `NSString` identifiers.
        unsafe {
            let _: () = msg_send![&*center, removeDeliveredNotificationsWithIdentifiers: &*arr];
        }
    }

    pub(super) fn send_notification(
        title: &str,
        body: &str,
        target: Option<&str>,
        replace_id: Option<&str>,
    ) {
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
        let target_owned = target.map(ToOwned::to_owned);
        let replace_owned = replace_id.map(ToOwned::to_owned);

        let block = RcBlock::new(move |settings: *mut AnyObject| {
            if settings.is_null() {
                return;
            }
            // SAFETY: Checked non-null; `UNNotificationSettings.authorizationStatus` returns `NSInteger`.
            let raw_status: isize = unsafe { msg_send![&*settings, authorizationStatus] };
            let permission = permission_from_un_status(raw_status);
            update_auth_permission_preserving_error(permission);

            match permission {
                OsNotificationPermission::Authorized => {
                    // SAFETY: Creates `UNMutableNotificationContent` + `UNNotificationRequest` and
                    // schedules immediate delivery on the shared `UNUserNotificationCenter`.
                    unsafe {
                        enqueue_un_request(
                            &title_owned,
                            &body_owned,
                            target_owned.as_deref(),
                            replace_owned.as_deref(),
                        );
                    }
                }
                OsNotificationPermission::Denied | OsNotificationPermission::Unbundled => {
                    // Do not spam `requestAuthorization` once denied.
                }
                OsNotificationPermission::NotDetermined | OsNotificationPermission::Unknown => {
                    let Some(center) = current_center() else {
                        return;
                    };
                    let title_req = title_owned.clone();
                    let body_req = body_owned.clone();
                    let target_req = target_owned.clone();
                    let replace_req = replace_owned.clone();
                    let auth_block = RcBlock::new(move |granted: Bool, err: *mut AnyObject| {
                        // SAFETY: `err` is either null or a valid `NSError` for the duration of the callback.
                        let err_msg = unsafe { describe_ns_error(err) };
                        if !granted.as_bool() {
                            update_auth_status(OsNotificationPermission::Denied, err_msg);
                            return;
                        }
                        update_auth_status(OsNotificationPermission::Authorized, None);
                        // SAFETY: Authorized above; enqueue immediate delivery.
                        unsafe {
                            enqueue_un_request(
                                &title_req,
                                &body_req,
                                target_req.as_deref(),
                                replace_req.as_deref(),
                            );
                        }
                    });
                    // SAFETY: `requestAuthorizationWithOptions:completionHandler:` is async and copies `auth_block`.
                    unsafe {
                        let _: () = msg_send![
                            &*center,
                            requestAuthorizationWithOptions: UN_AUTH_OPTIONS,
                            completionHandler: &*auth_block
                        ];
                    }
                }
            }
        });

        // SAFETY: `getNotificationSettingsWithCompletionHandler:` is async and copies `block`.
        unsafe {
            let _: () = msg_send![
                &*center,
                getNotificationSettingsWithCompletionHandler: &*block
            ];
        }
    }

    unsafe fn enqueue_un_request(
        title: &str,
        body: &str,
        target: Option<&str>,
        replace_id: Option<&str>,
    ) {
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

        if let Some(tid) = target.filter(|t| !t.is_empty()) {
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
        let id = NSString::from_str(&request_identifier(replace_id, seq));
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
            let handler = RcBlock::new(move |err: *mut AnyObject| {
                // SAFETY: `err` is either null or a valid `NSError` for the duration of the callback.
                let err_msg = unsafe { describe_ns_error(err) };
                set_last_error(err_msg);
            });
            unsafe {
                let _: () = msg_send![
                    &*center,
                    addNotificationRequest: &*request,
                    withCompletionHandler: &*handler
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
    fn request_identifier_is_deterministic_and_sanitized() {
        assert_eq!(
            request_identifier(Some("blocked::term-1"), 7),
            "selt-blocked::term-1"
        );
        assert_eq!(
            request_identifier(Some("preview handoff/a b"), 7),
            "selt-preview-handoff-a-b"
        );
        assert_eq!(request_identifier(Some("   "), 7), "selt-notify-7");
        assert_eq!(request_identifier(None, 42), "selt-notify-42");
    }

    #[test]
    fn unbundled_test_process_never_panics_on_send() {
        assert!(!has_app_bundle());
        refresh_os_notification_status();
        request_os_notification_permission();
        let expected = if cfg!(target_os = "macos") {
            OsNotificationPermission::Unbundled
        } else {
            OsNotificationPermission::Authorized
        };
        assert_eq!(os_notification_status().permission, expected);
        send_os_notification("Selt · Test", "Ready", Some("term-1"), Some("test::1"));
        remove_delivered_os_notifications(&[]);
        remove_delivered_os_notifications(&["blocked::term-1".into()]);
    }
}
