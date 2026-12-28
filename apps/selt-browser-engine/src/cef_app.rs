//! CEF `App` flags and V8 render-process DOM bridge handler.

#![cfg(feature = "cef")]

use std::cell::RefCell;

use cef::rc::Rc;
use cef::{
    App, Browser, CommandLine, Frame, ImplApp, ImplCommandLine, ImplFrame, ImplListValue,
    ImplProcessMessage, ImplRenderProcessHandler, ImplV8Context, ImplV8Exception, ImplV8Value,
    ProcessId, ProcessMessage, RenderProcessHandler, V8Context, V8Exception, V8Value, WrapApp,
    WrapRenderProcessHandler, wrap_app, wrap_render_process_handler,
};

use crate::cef_dom::{
    DOM_MSG_NAME, DOM_RESULT_MSG_NAME, PICK_MSG_NAME, PICK_RESULT_MSG_NAME, REF_STORE_INIT_JS,
};

thread_local! {
    /// Renderer-main-thread map of V8 context -> hidden `@ref` store object (plus captured intrinsics).
    /// Stored strictly in Rust so page JavaScript cannot inspect or tamper with it via `document`
    /// or `Symbol.for`. Entries are released in `on_context_released` before V8 teardown.
    static REF_STORES: RefCell<Vec<(V8Context, V8Value)>> = const { RefCell::new(Vec::new()) };
}

fn create_ref_store(v8: &V8Context) -> Option<V8Value> {
    let mut retval: Option<V8Value> = None;
    let mut exc: Option<V8Exception> = None;
    let ok = v8.eval(
        Some(&cef::CefString::from(REF_STORE_INIT_JS)),
        Some(&cef::CefString::from("selt://dom-bridge-init")),
        1,
        Some(&mut retval),
        Some(&mut exc),
    );
    if ok != 0 { retval } else { None }
}

fn get_or_create_ref_store(v8: &V8Context) -> Option<V8Value> {
    let mut ctx_clone = v8.clone();
    let existing = REF_STORES.with(|cell| {
        cell.borrow()
            .iter()
            .find(|(ctx, _)| ctx.is_same(Some(&mut ctx_clone)) != 0)
            .map(|(_, store)| store.clone())
    });
    if existing.is_some() {
        return existing;
    }
    let store = create_ref_store(v8)?;
    REF_STORES.with(|cell| {
        cell.borrow_mut().push((v8.clone(), store.clone()));
    });
    Some(store)
}

wrap_render_process_handler! {
    pub(crate) struct SeltRenderProcessHandler;

    impl RenderProcessHandler {
        fn on_context_created(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let Some(ctx) = context else {
                return;
            };
            if frame.as_ref().is_some_and(|f| f.is_main() != 0) && ctx.enter() != 0 {
                let _ = get_or_create_ref_store(ctx);
                let _ = ctx.exit();
            }
        }

        fn on_context_released(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let Some(released) = context else {
                return;
            };
            REF_STORES.with(|cell| {
                cell.borrow_mut()
                    .retain(|(ctx, _)| ctx.is_same(Some(released)) == 0);
            });
        }

        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let Some(msg) = message else {
                return 0;
            };
            let name = cef::CefString::from(&msg.name()).to_string();
            if name != DOM_MSG_NAME && name != PICK_MSG_NAME {
                return 0;
            }
            let Some(frame) = frame else {
                return 1;
            };
            let Some(args) = msg.argument_list() else {
                return 1;
            };
            let req_id = cef::CefString::from(&args.string(0)).to_string();
            let js_code = cef::CefString::from(&args.string(1)).to_string();

            let (ok, payload) = eval_in_frame(frame, &js_code);
            let reply_name = if name == PICK_MSG_NAME {
                PICK_RESULT_MSG_NAME
            } else {
                DOM_RESULT_MSG_NAME
            };
            if let Some(mut reply) =
                cef::process_message_create(Some(&cef::CefString::from(reply_name)))
            {
                if let Some(reply_args) = reply.argument_list() {
                    reply_args.set_string(0, Some(&cef::CefString::from(req_id.as_str())));
                    reply_args.set_bool(1, i32::from(ok));
                    reply_args.set_string(2, Some(&cef::CefString::from(payload.as_str())));
                }
                frame.send_process_message(ProcessId::BROWSER, Some(&mut reply));
            }
            1
        }
    }
}

fn eval_in_frame(frame: &Frame, js_code: &str) -> (bool, String) {
    let Some(v8) = frame.v8_context() else {
        return (false, "Page V8 context is not available".to_string());
    };
    if v8.enter() == 0 {
        return (false, "Failed to enter V8 context".to_string());
    }
    let mut retval: Option<V8Value> = None;
    let mut exception: Option<V8Exception> = None;
    let ok = v8.eval(
        Some(&cef::CefString::from(js_code)),
        Some(&cef::CefString::from("selt://dom-bridge")),
        1,
        Some(&mut retval),
        Some(&mut exception),
    );
    let out = if ok != 0 {
        if let Some(rv) = retval {
            if rv.is_function() != 0 {
                let store = get_or_create_ref_store(&v8);
                let call_args = [store];
                let res = rv.execute_function(None, Some(&call_args));
                if rv.has_exception() != 0 {
                    let msg = rv
                        .exception()
                        .map(|e| cef::CefString::from(&e.message()).to_string())
                        .unwrap_or_default();
                    let _ = rv.clear_exception();
                    (
                        false,
                        if msg.is_empty() {
                            "JS evaluation failed".to_string()
                        } else {
                            msg
                        },
                    )
                } else if let Some(val) = res {
                    if val.is_string() != 0 {
                        (true, cef::CefString::from(&val.string_value()).to_string())
                    } else {
                        (true, "{\"ok\":true,\"data\":null}".to_string())
                    }
                } else {
                    (false, "JS evaluation failed".to_string())
                }
            } else if rv.is_string() != 0 {
                (true, cef::CefString::from(&rv.string_value()).to_string())
            } else {
                (true, "{\"ok\":true,\"data\":null}".to_string())
            }
        } else {
            (true, "{\"ok\":true,\"data\":null}".to_string())
        }
    } else if let Some(exc) = exception {
        let msg = cef::CefString::from(&exc.message()).to_string();
        (
            false,
            if msg.is_empty() {
                "JS evaluation failed".to_string()
            } else {
                msg
            },
        )
    } else {
        (false, "JS evaluation failed".to_string())
    };
    let _ = v8.exit();
    out
}

wrap_app! {
    pub(crate) struct SeltCefApp {
        render_process_handler: RenderProcessHandler,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&cef::CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            if let Some(cmd) = command_line {
                cmd.append_switch(Some(&cef::CefString::from("use-mock-keychain")));
                cmd.append_switch(Some(&cef::CefString::from("disable-gpu-vsync")));
                // Prevent background Chromium component downloads (~130+ MB) and cap SSD cache wear.
                cmd.append_switch(Some(&cef::CefString::from("disable-component-update")));
                cmd.append_switch(Some(&cef::CefString::from("disable-background-networking")));
                cmd.append_switch(Some(&cef::CefString::from("disable-gpu-shader-disk-cache")));
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("disk-cache-size")),
                    Some(&cef::CefString::from("16777216")),
                );
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("media-cache-size")),
                    Some(&cef::CefString::from("4194304")),
                );
                // Chromium's 2-arg `BASE_FEATURE(kMacAppCodeSignClone, ...)` registers the
                // runtime feature name as `"MacAppCodeSignClone"` (without the leading `k`).
                // Disabling it stops `CodeSignCloneManager` from APFS-cloning
                // `SeltBrowserEngine.app` into `/private/var/folders/.../X/com.selt.browser-engine.code_sign_clone/`.
                //
                // Disabling `FedCm` (verified lowercase `m` in Chromium's `BASE_FEATURE(kFedCm, ...)`
                // and Blink's `RuntimeEnabledFeatures`) and `WebIdentityDigitalCredentials*` stops
                // `IdentityDialogController` from dereferencing a null `Browser*` (`0x8`) in CEF
                // windowless/OSR mode when sites invoke Google One Tap / FedCM on page load; sites
                // cleanly fall back to standard non-FedCM OAuth sign-in flows.
                #[cfg(target_os = "macos")]
                const DISABLED_FEATURES: &str = "HistoryManipulationIntervention,MacAppCodeSignClone,FedCm,WebIdentityDigitalCredentials,WebIdentityDigitalCredentialsCreation";
                #[cfg(not(target_os = "macos"))]
                const DISABLED_FEATURES: &str = "HistoryManipulationIntervention,FedCm,WebIdentityDigitalCredentials,WebIdentityDigitalCredentialsCreation";
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("disable-features")),
                    Some(&cef::CefString::from(DISABLED_FEATURES)),
                );
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("disable-blink-features")),
                    Some(&cef::CefString::from("FedCm")),
                );
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("autoplay-policy")),
                    Some(&cef::CefString::from("no-user-gesture-required")),
                );
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("force-webrtc-ip-handling-policy")),
                    Some(&cef::CefString::from("disable_non_proxied_udp")),
                );
            }
        }

        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(self.render_process_handler.clone())
        }
    }
}

pub(crate) fn create_cef_app() -> App {
    SeltCefApp::new(SeltRenderProcessHandler::new())
}
