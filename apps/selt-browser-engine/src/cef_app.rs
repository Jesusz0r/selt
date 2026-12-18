//! CEF `App` flags and V8 render-process DOM bridge handler.

#![cfg(feature = "cef")]

use cef::rc::Rc;
use cef::{
    App, Browser, CommandLine, Frame, ImplApp, ImplCommandLine, ImplFrame, ImplListValue,
    ImplProcessMessage, ImplRenderProcessHandler, ImplV8Context, ImplV8Exception, ImplV8Value,
    ProcessId, ProcessMessage, RenderProcessHandler, V8Exception, V8Value, WrapApp,
    WrapRenderProcessHandler, wrap_app, wrap_render_process_handler,
};

use crate::cef_dom::{DOM_MSG_NAME, DOM_RESULT_MSG_NAME, PICK_MSG_NAME, PICK_RESULT_MSG_NAME};

wrap_render_process_handler! {
    pub(crate) struct SeltRenderProcessHandler;

    impl RenderProcessHandler {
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
            if rv.is_string() != 0 {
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
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("disable-features")),
                    Some(&cef::CefString::from("HistoryManipulationIntervention")),
                );
                cmd.append_switch_with_value(
                    Some(&cef::CefString::from("autoplay-policy")),
                    Some(&cef::CefString::from("no-user-gesture-required")),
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
