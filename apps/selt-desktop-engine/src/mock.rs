//! Deterministic offline/CI `MockDesktopBackend` exercising all 5 breakthroughs:
//! MenuGraph, Dirty-Tile OCR, IconHash, 3-Plane Input, `expect`, and ProceduralReflex.

use std::collections::HashMap;

use selt_computer::{MenuCommand, MenuGraph, OcrTextSpan, ScreenRect, SemanticNode};
use selt_shared::desktop_use::{DesktopExecutionPlane, DesktopWindowInfo};
use selt_shared::web_preview::{PreviewMouseButton, PreviewScrollDirection};

use crate::backend::{CapturedWindowFrame, DesktopBackend};

pub struct MockDesktopBackend {
    stub_mode: bool,
    window: DesktopWindowInfo,
    fields: HashMap<String, String>,
    sheet_open: bool,
    status_text: String,
    frame_w: u32,
    frame_h: u32,
    rgba: Vec<u8>,
    icon_rect: ScreenRect,
    ocr_only_button: (String, ScreenRect),
    scroll_offset: i32,
}

impl MockDesktopBackend {
    pub fn new() -> Self {
        Self::build(false)
    }

    #[allow(dead_code)]
    pub fn new_stub() -> Self {
        Self::build(true)
    }

    fn build(stub_mode: bool) -> Self {
        let (w, h) = (1280u32, 800u32);
        let mut backend = Self {
            stub_mode,
            window: DesktopWindowInfo {
                window_id: 101,
                pid: 4242,
                bundle_id: "com.selt.fixture.studio".into(),
                app_name: "SeltStudioFixture".into(),
                title: "Untitled Document".into(),
                bounds: ScreenRect::new(100, 100, w, h),
                scale_factor: 1.0,
                is_on_screen: true,
                is_minimized: false,
            },
            fields: HashMap::from([
                ("ax:email".into(), String::new()),
                ("ax:name".into(), String::new()),
            ]),
            sheet_open: false,
            status_text: "READY".into(),
            frame_w: w,
            frame_h: h,
            rgba: vec![240u8; (w * h * 4) as usize],
            icon_rect: ScreenRect::new(1180, 24, 24, 24),
            ocr_only_button: ("Render Canvas".into(), ScreenRect::new(420, 360, 160, 40)),
            scroll_offset: 0,
        };
        backend.repaint_frame();
        backend
    }

    fn repaint_frame(&mut self) {
        self.rgba.fill(240);
        // Draw asymmetric icon sprite at `self.icon_rect` (simulating an icon-only toolbar button).
        let (ox, oy) = (self.icon_rect.x as u32, self.icon_rect.y as u32);
        for dy in 0..self.icon_rect.height {
            for dx in 0..self.icon_rect.width {
                let x = ox + dx;
                let y = oy + dy;
                let idx = ((y * self.frame_w + x) * 4) as usize;
                let cx = dx as i32 - 12;
                let cy = dy as i32 - 12;
                let r2 = cx * cx + cy * cy;
                let is_fg = (36..=81).contains(&r2)
                    || ((10..=14).contains(&dx) && dy <= 5)
                    || (dx >= 16 && (14..=18).contains(&dy));
                if is_fg && idx + 3 < self.rgba.len() {
                    self.rgba[idx..idx + 4].copy_from_slice(&[24, 24, 30, 255]);
                }
            }
        }
        // Paint status badge region uniquely based on `self.status_text` so TileGrid detects changes!
        let mut h = 0u32;
        for b in self.status_text.bytes() {
            h = h.wrapping_mul(31).wrapping_add(u32::from(b));
        }
        let color = [
            ((h >> 16) & 0xff) as u8,
            ((h >> 8) & 0xff) as u8,
            (h & 0xff) as u8,
            255,
        ];
        for y in 700..740u32 {
            for x in 40..240u32 {
                let idx = ((y * self.frame_w + x) * 4) as usize;
                self.rgba[idx..idx + 4].copy_from_slice(&color);
            }
        }
    }
}

impl DesktopBackend for MockDesktopBackend {
    fn backend_name(&self) -> &'static str {
        if self.stub_mode {
            "desktop-stub"
        } else {
            "desktop-mock"
        }
    }

    fn list_windows(&mut self) -> Result<Vec<DesktopWindowInfo>, String> {
        if self.stub_mode {
            return Err("Desktop Computer Use requires macOS".into());
        }
        Ok(vec![
            self.window.clone(),
            DesktopWindowInfo {
                window_id: 999,
                pid: 9999,
                bundle_id: "com.1password.1password".into(),
                app_name: "1Password".into(),
                title: "Vault".into(),
                bounds: ScreenRect::new(0, 0, 800, 600),
                scale_factor: 1.0,
                is_on_screen: true,
                is_minimized: false,
            },
        ])
    }

    fn is_secure_input_enabled(&self) -> bool {
        false
    }

    fn frontmost_bundle_id(&self) -> Option<String> {
        Some(self.window.bundle_id.clone())
    }

    fn extract_menu_graph(&mut self, _pid: i32, bundle_id: &str) -> Result<MenuGraph, String> {
        Ok(MenuGraph {
            app_scope: bundle_id.to_string(),
            commands: vec![
                MenuCommand {
                    path: vec!["File".into(), "Export".into(), "Export as PDF...".into()],
                    title: "Export as PDF...".into(),
                    shortcut: Some("Cmd+Shift+E".into()),
                    enabled: true,
                    checked: false,
                    ax_index_path: vec![1, 4, 2],
                },
                MenuCommand {
                    path: vec!["Edit".into(), "Find".into(), "Find in Files...".into()],
                    title: "Find in Files...".into(),
                    shortcut: Some("Cmd+Shift+F".into()),
                    enabled: true,
                    checked: false,
                    ax_index_path: vec![2, 3, 1],
                },
            ],
        })
    }

    fn invoke_menu_command(&mut self, _pid: i32, ax_index_path: &[u16]) -> Result<(), String> {
        if ax_index_path == [1, 4, 2] {
            self.sheet_open = true;
            self.status_text = "EXPORT_SHEET_OPEN".into();
            self.repaint_frame();
            Ok(())
        } else {
            self.status_text = format!("MENU:{ax_index_path:?}");
            self.repaint_frame();
            Ok(())
        }
    }

    fn scan_ax_nodes(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _window_bounds: ScreenRect,
        _interactive_only: bool,
        _timeout_ms: u64,
    ) -> Result<(Vec<SemanticNode>, bool), String> {
        let mut nodes = vec![
            SemanticNode {
                ref_id: "@d1".into(),
                role: "textbox".into(),
                tag: "AXTextField".into(),
                name: "Email".into(),
                text: self.fields.get("ax:email").cloned().unwrap_or_default(),
                selector: "ax:email".into(),
                rect: ScreenRect::new(40, 80, 260, 32),
                interactive: true,
                disabled: false,
                ancestor_text: "Profile Form".into(),
            },
            SemanticNode {
                ref_id: "@d2".into(),
                role: "textbox".into(),
                tag: "AXTextField".into(),
                name: "Full Name".into(),
                text: self.fields.get("ax:name").cloned().unwrap_or_default(),
                selector: "ax:name".into(),
                rect: ScreenRect::new(40, 128, 260, 32),
                interactive: true,
                disabled: false,
                ancestor_text: "Profile Form".into(),
            },
            SemanticNode {
                ref_id: "@d3".into(),
                role: "button".into(),
                tag: "AXButton".into(),
                name: "Save Profile".into(),
                text: "Save Profile".into(),
                selector: "ax:save".into(),
                rect: ScreenRect::new(40, 180, 140, 36),
                interactive: true,
                disabled: false,
                ancestor_text: "Profile Form".into(),
            },
            SemanticNode {
                ref_id: "@d4".into(),
                role: "statictext".into(),
                tag: "AXStaticText".into(),
                name: self.status_text.clone(),
                text: self.status_text.clone(),
                selector: "ax:status".into(),
                rect: ScreenRect::new(40, 700, 200, 30),
                interactive: false,
                disabled: false,
                ancestor_text: String::new(),
            },
        ];
        if self.sheet_open {
            nodes.push(SemanticNode {
                ref_id: "@d5".into(),
                role: "button".into(),
                tag: "AXButton".into(),
                name: "Confirm Export".into(),
                text: "Confirm Export".into(),
                selector: "ax:confirm-export".into(),
                rect: ScreenRect::new(500, 220, 160, 36),
                interactive: true,
                disabled: false,
                ancestor_text: "Export Sheet".into(),
            });
        }
        if self.scroll_offset >= 1000 {
            nodes.push(SemanticNode {
                ref_id: "@d6".into(),
                role: "button".into(),
                tag: "AXButton".into(),
                name: "Confirm Billing".into(),
                text: "Confirm Billing".into(),
                selector: "ax:billing".into(),
                rect: ScreenRect::new(80, 620, 160, 36),
                interactive: true,
                disabled: false,
                ancestor_text: "Billing Row 90".into(),
            });
        }
        Ok((nodes, self.sheet_open))
    }

    fn ax_press(&mut self, _pid: i32, _window_id: u32, ax_selector: &str) -> Result<bool, String> {
        match ax_selector {
            "ax:save" => {
                let email = self.fields.get("ax:email").cloned().unwrap_or_default();
                let name = self.fields.get("ax:name").cloned().unwrap_or_default();
                self.status_text = format!("SAVED:{email}:{name}");
                self.repaint_frame();
                Ok(true)
            }
            "ax:confirm-export" => {
                self.sheet_open = false;
                self.status_text = "EXPORTED_PDF".into();
                self.repaint_frame();
                Ok(true)
            }
            "ax:billing" => {
                self.status_text = "BILLING_CONFIRMED".into();
                self.repaint_frame();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn ax_set_value(
        &mut self,
        _pid: i32,
        _window_id: u32,
        ax_selector: &str,
        value: &str,
    ) -> Result<bool, String> {
        if self.fields.contains_key(ax_selector) {
            self.fields
                .insert(ax_selector.to_string(), value.to_string());
            self.repaint_frame();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn ax_scroll(
        &mut self,
        _pid: i32,
        _window_id: u32,
        _window_bounds: ScreenRect,
        direction: PreviewScrollDirection,
        amount: i32,
        _allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        match direction {
            PreviewScrollDirection::Down => self.scroll_offset += amount,
            PreviewScrollDirection::Up => self.scroll_offset = (self.scroll_offset - amount).max(0),
            _ => {}
        }
        self.repaint_frame();
        Ok(DesktopExecutionPlane::ShadowAx)
    }

    fn capture_window_rgba(&mut self, _window_id: u32) -> Result<CapturedWindowFrame, String> {
        Ok(CapturedWindowFrame {
            width: self.frame_w,
            height: self.frame_h,
            rgba: self.rgba.clone(),
            logical_bounds: None,
        })
    }

    fn ocr_rgba_region(
        &mut self,
        _rgba: &[u8],
        _frame_w: u32,
        _frame_h: u32,
        crop_rect_px: ScreenRect,
        _logical_w: u32,
        _logical_h: u32,
    ) -> Result<Vec<OcrTextSpan>, String> {
        let mut spans = Vec::new();
        let (lbl, rect) = &self.ocr_only_button;
        let (cx, cy) = rect.center();
        if crop_rect_px.contains(cx, cy) {
            spans.push(OcrTextSpan {
                text: lbl.clone(),
                rect: *rect,
                confidence: 0.96,
            });
        }
        Ok(spans)
    }

    fn post_targeted_click(
        &mut self,
        _pid: i32,
        _window_bounds: ScreenRect,
        x: i32,
        y: i32,
        _button: PreviewMouseButton,
        _clicks: u32,
        _allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        if self.icon_rect.contains(x, y) {
            self.status_text = "ICON_SHARE_CLICKED".into();
            self.repaint_frame();
            return Ok(DesktopExecutionPlane::TargetedPid);
        }
        if self.ocr_only_button.1.contains(x, y) {
            self.status_text = "CANVAS_RENDERED".into();
            self.repaint_frame();
            return Ok(DesktopExecutionPlane::TargetedPid);
        }
        Ok(DesktopExecutionPlane::TargetedPid)
    }

    fn post_targeted_key(
        &mut self,
        _pid: i32,
        _key: &str,
        _allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        Ok(DesktopExecutionPlane::TargetedPid)
    }

    fn post_targeted_text(
        &mut self,
        _pid: i32,
        _text: &str,
        _allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        Ok(DesktopExecutionPlane::TargetedPid)
    }

    fn post_drag(
        &mut self,
        _pid: i32,
        _window_bounds: ScreenRect,
        _from_x: i32,
        _from_y: i32,
        _to_x: i32,
        _to_y: i32,
        _steps: u8,
        _allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        self.status_text = "DRAGGED".into();
        self.repaint_frame();
        Ok(DesktopExecutionPlane::TargetedPid)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use selt_computer::{ComputerObserveMode, IntentQuery, ScreenRect};
    use selt_shared::desktop_use::{
        DesktopBatchStep, DesktopEngineCommand, DesktopEngineEvent, DesktopExpect,
    };

    use super::*;
    use crate::engine::DesktopEngine;

    fn unwrap_ok(ev: DesktopEngineEvent) -> serde_json::Value {
        match ev {
            DesktopEngineEvent::Result {
                ok: true,
                data: Some(d),
                ..
            } => d,
            other => panic!("expected ok Result, got {other:?}"),
        }
    }

    #[test]
    fn mock_engine_proves_all_five_breakthroughs_end_to_end() {
        let mut engine = DesktopEngine::new(MockDesktopBackend::new());

        // 0. Denylist filters out 1Password from ListWindows.
        let list = unwrap_ok(engine.handle_command(DesktopEngineCommand::ListWindows {
            request_id: "r0".into(),
        }));
        let wins = list["windows"].as_array().unwrap();
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0]["bundleId"], "com.selt.fixture.studio");

        // 1. Attach warms TileGrid + MenuGraph.
        let att = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "r1".into(),
            session_id: "s1".into(),
            app: Some("SeltStudioFixture".into()),
            bundle_id: None,
            window_id: None,
        }));
        assert_eq!(att["menuCommands"], 2);

        // 2. Breakthrough #1 (MenuGraph Plane 0) + #4 (expect sheet_opened) + #5 (save_reflex)!
        let b1 = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "r2".into(),
            session_id: "s1".into(),
            steps: vec![
                DesktopBatchStep::Command {
                    command: "Export PDF".into(),
                    menu: Some("File".into()),
                    shortcut: None,
                    expect: Some(DesktopExpect {
                        sheet_opened: Some(true),
                        ..Default::default()
                    }),
                },
                DesktopBatchStep::Click {
                    selector: None,
                    intent: Some(IntentQuery {
                        role: Some("button".into()),
                        name: Some("Confirm Export".into()),
                        ..Default::default()
                    }),
                    icon: None,
                    x: None,
                    y: None,
                    button: None,
                    clicks: None,
                    snap: None,
                    expect: Some(DesktopExpect {
                        text_contains: Some("EXPORTED_PDF".into()),
                        ..Default::default()
                    }),
                },
            ],
            observe: ComputerObserveMode::Foveated,
            expected_bundle_id: Some("com.selt.fixture.studio".into()),
            allow_foreground: false,
            stop_on_app_switch: true,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: Some("export_pdf".into()),
        }));
        assert_eq!(b1["completed"], true);
        assert_eq!(b1["focusStolen"], false);
        assert_eq!(b1["steps"][0]["plane"], "menu_graph");
        assert_eq!(b1["steps"][1]["plane"], "shadow_ax");
        assert!(b1.get("savedReflex").is_some());

        // 3. Breakthrough #2 (Zero-AX OCR fallback + 64-bit IconHash click)!
        let b2 = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "r3".into(),
            session_id: "s1".into(),
            steps: vec![
                DesktopBatchStep::LearnIcon {
                    label: "Share".into(),
                    rect: ScreenRect::new(1180, 24, 24, 24),
                },
                DesktopBatchStep::Click {
                    selector: None,
                    intent: None,
                    icon: Some("Share".into()),
                    x: None,
                    y: None,
                    button: None,
                    clicks: None,
                    snap: None,
                    expect: Some(DesktopExpect {
                        text_contains: Some("ICON_SHARE_CLICKED".into()),
                        ..Default::default()
                    }),
                },
                DesktopBatchStep::Click {
                    selector: None,
                    intent: Some(IntentQuery {
                        name: Some("Render Canvas".into()),
                        ..Default::default()
                    }),
                    icon: None,
                    x: None,
                    y: None,
                    button: None,
                    clicks: None,
                    snap: None,
                    expect: Some(DesktopExpect {
                        text_contains: Some("CANVAS_RENDERED".into()),
                        ..Default::default()
                    }),
                },
            ],
            observe: ComputerObserveMode::Foveated,
            expected_bundle_id: Some("com.selt.fixture.studio".into()),
            allow_foreground: false,
            stop_on_app_switch: true,
            stop_on_sheet: true,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(b2["completed"], true);
        assert_eq!(b2["focusStolen"], false);
        for payload in [&b1, &b2] {
            if let Some(path) = payload.get("imagePath").and_then(|v| v.as_str()) {
                let _ = std::fs::remove_file(path);
            }
        }

        // 4. Breakthrough #5: Replay compiled ProceduralReflex in 1 call!
        let replay = unwrap_ok(engine.handle_command(DesktopEngineCommand::RunReflex {
            request_id: "r4".into(),
            session_id: "s1".into(),
            name: "export_pdf".into(),
            params: HashMap::new(),
            observe: ComputerObserveMode::Delta,
        }));
        assert_eq!(replay["completed"], true);
        assert_eq!(replay["completedSteps"], 2);
    }

    fn assert_png_file(path: &str) -> Vec<u8> {
        let bytes = std::fs::read(path).unwrap();
        assert!(
            bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "expected PNG header, got {:?}",
            &bytes[..bytes.len().min(8)]
        );
        bytes
    }

    #[test]
    fn screenshot_and_batch_observe_return_real_png_files() {
        let mut engine = DesktopEngine::new(MockDesktopBackend::new());
        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "r1".into(),
            session_id: "s1".into(),
            app: Some("SeltStudioFixture".into()),
            bundle_id: None,
            window_id: None,
        }));

        // Standalone screenshot returns a real PNG temp file.
        let shot = unwrap_ok(engine.handle_command(DesktopEngineCommand::Screenshot {
            request_id: "r2".into(),
            session_id: "s1".into(),
            rect: None,
        }));
        assert_eq!(shot["mediaType"], "image/png");
        assert_eq!(shot["imageWidth"], 1280);
        assert_eq!(shot["imageHeight"], 800);
        let shot_path = shot["imagePath"].as_str().unwrap().to_string();
        let _ = assert_png_file(&shot_path);
        std::fs::remove_file(&shot_path).unwrap();

        // Cropped screenshot honors the logical rect.
        let crop = unwrap_ok(engine.handle_command(DesktopEngineCommand::Screenshot {
            request_id: "r3".into(),
            session_id: "s1".into(),
            rect: Some(ScreenRect::new(40, 80, 260, 32)),
        }));
        assert_eq!(crop["imageWidth"], 260);
        assert_eq!(crop["imageHeight"], 32);
        let crop_path = crop["imagePath"].as_str().unwrap().to_string();
        let _ = assert_png_file(&crop_path);
        std::fs::remove_file(&crop_path).unwrap();

        // Batch observe=screenshot attaches a full-frame PNG.
        let batch = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "r4".into(),
            session_id: "s1".into(),
            steps: vec![DesktopBatchStep::Wait {
                ms: Some(1),
                text_contains: None,
                title_contains: None,
                visual_stable_ms: None,
                timeout_ms: None,
            }],
            observe: ComputerObserveMode::Screenshot,
            expected_bundle_id: None,
            allow_foreground: false,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(batch["mediaType"], "image/png");
        let batch_path = batch["imagePath"].as_str().unwrap().to_string();
        let _ = assert_png_file(&batch_path);
        std::fs::remove_file(&batch_path).unwrap();
    }

    struct RegressionBackend {
        windows: Vec<DesktopWindowInfo>,
        frontmost: String,
        frontmost_after_key: Option<String>,
        windows_after_key: Option<Vec<DesktopWindowInfo>>,
        secure_input: bool,
        secure_holder: Option<String>,
        fail_captures_remaining: usize,
        fail_captures_when_offscreen: bool,
        capture_logical_bounds: Option<ScreenRect>,
        capture_bounds_after_key: Option<ScreenRect>,
        settle_bounds_on_wait: Option<ScreenRect>,
        ax_nodes: Vec<SemanticNode>,
        wait_settled_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        clicked_screen_points: std::sync::Arc<std::sync::Mutex<Vec<(i32, i32)>>>,
        typed_texts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl RegressionBackend {
        fn new(windows: Vec<DesktopWindowInfo>) -> Self {
            Self {
                windows,
                frontmost: "com.selt.app".into(),
                frontmost_after_key: None,
                windows_after_key: None,
                secure_input: false,
                secure_holder: None,
                fail_captures_remaining: 0,
                fail_captures_when_offscreen: false,
                capture_logical_bounds: None,
                capture_bounds_after_key: None,
                settle_bounds_on_wait: None,
                ax_nodes: Vec::new(),
                wait_settled_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                clicked_screen_points: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                typed_texts: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    impl DesktopBackend for RegressionBackend {
        fn backend_name(&self) -> &'static str {
            "regression-mock"
        }

        fn list_windows(&mut self) -> Result<Vec<DesktopWindowInfo>, String> {
            Ok(self.windows.clone())
        }

        fn launch_or_activate_app(
            &mut self,
            app: Option<&str>,
            bundle_id: Option<&str>,
        ) -> Result<bool, String> {
            if let Some(existing) = self.windows.iter_mut().find(|w| {
                bundle_id.is_some_and(|b| w.bundle_id.eq_ignore_ascii_case(b))
                    || app.is_some_and(|a| w.app_name.eq_ignore_ascii_case(a))
            }) {
                existing.is_on_screen = true;
                existing.is_minimized = false;
                self.frontmost = existing.bundle_id.clone();
                return Ok(true);
            }
            self.windows.push(DesktopWindowInfo {
                window_id: 777,
                pid: 7777,
                bundle_id: bundle_id.unwrap_or("com.google.Chrome").into(),
                app_name: app.unwrap_or("Google Chrome").into(),
                title: "Google".into(),
                bounds: ScreenRect::new(0, 33, 1470, 801),
                scale_factor: 2.0,
                is_on_screen: true,
                is_minimized: false,
            });
            Ok(true)
        }

        fn wait_window_settled(&mut self, _pid: i32, window_id: u32) {
            self.wait_settled_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(settled) = self.settle_bounds_on_wait
                && let Some(w) = self.windows.iter_mut().find(|w| w.window_id == window_id)
            {
                w.bounds = settled;
                w.is_on_screen = true;
            }
        }

        fn is_secure_input_enabled(&self) -> bool {
            self.secure_input
        }

        fn secure_input_holder(&self) -> Option<String> {
            self.secure_holder.clone()
        }

        fn frontmost_bundle_id(&self) -> Option<String> {
            Some(self.frontmost.clone())
        }

        fn extract_menu_graph(&mut self, _pid: i32, bundle_id: &str) -> Result<MenuGraph, String> {
            Ok(MenuGraph {
                app_scope: bundle_id.to_string(),
                commands: Vec::new(),
            })
        }

        fn invoke_menu_command(&mut self, _pid: i32, _ax_index_path: &[u16]) -> Result<(), String> {
            Ok(())
        }

        fn scan_ax_nodes(
            &mut self,
            _pid: i32,
            _window_id: u32,
            _window_bounds: ScreenRect,
            interactive_only: bool,
            _timeout_ms: u64,
        ) -> Result<(Vec<SemanticNode>, bool), String> {
            let mut out = Vec::new();
            for node in &self.ax_nodes {
                if interactive_only && !node.interactive {
                    continue;
                }
                let mut cloned = node.clone();
                cloned.ref_id = format!("@d{}", out.len() + 1);
                out.push(cloned);
            }
            Ok((out, false))
        }

        fn ax_press(
            &mut self,
            _pid: i32,
            _window_id: u32,
            _ax_selector: &str,
        ) -> Result<bool, String> {
            Ok(false)
        }

        fn ax_set_value(
            &mut self,
            _pid: i32,
            _window_id: u32,
            _ax_selector: &str,
            _value: &str,
        ) -> Result<bool, String> {
            Ok(false)
        }

        fn ax_scroll(
            &mut self,
            _pid: i32,
            _window_id: u32,
            _window_bounds: ScreenRect,
            _direction: PreviewScrollDirection,
            _amount: i32,
            _allow_foreground: bool,
        ) -> Result<DesktopExecutionPlane, String> {
            Ok(DesktopExecutionPlane::TargetedPid)
        }

        fn capture_window_rgba(&mut self, window_id: u32) -> Result<CapturedWindowFrame, String> {
            if self.fail_captures_remaining > 0 {
                self.fail_captures_remaining -= 1;
                return Err("transient capture failure".into());
            }
            let Some(win) = self.windows.iter().find(|w| w.window_id == window_id) else {
                return Err("ScreenCaptureKit capture failed".into());
            };
            if self.fail_captures_when_offscreen && !win.is_on_screen {
                return Err("ScreenCaptureKit off-screen capture failed".into());
            }
            Ok(CapturedWindowFrame {
                width: 64,
                height: 64,
                rgba: vec![200u8; 64 * 64 * 4],
                logical_bounds: self.capture_logical_bounds,
            })
        }

        fn ocr_rgba_region(
            &mut self,
            _rgba: &[u8],
            _frame_w: u32,
            _frame_h: u32,
            _crop_rect_px: ScreenRect,
            _logical_w: u32,
            _logical_h: u32,
        ) -> Result<Vec<OcrTextSpan>, String> {
            Ok(vec![OcrTextSpan {
                text: "Uso".into(),
                rect: ScreenRect::new(10, 10, 40, 20),
                confidence: 0.95,
            }])
        }

        fn post_targeted_click(
            &mut self,
            _pid: i32,
            window_bounds: ScreenRect,
            x: i32,
            y: i32,
            _button: PreviewMouseButton,
            _clicks: u32,
            _allow_foreground: bool,
        ) -> Result<DesktopExecutionPlane, String> {
            self.clicked_screen_points.lock().unwrap().push((
                window_bounds.x.saturating_add(x),
                window_bounds.y.saturating_add(y),
            ));
            Ok(DesktopExecutionPlane::MicroLeaseTeleport)
        }

        fn post_targeted_key(
            &mut self,
            _pid: i32,
            _key: &str,
            _allow_foreground: bool,
        ) -> Result<DesktopExecutionPlane, String> {
            if let Some(next) = self.frontmost_after_key.take() {
                self.frontmost = next;
            }
            if let Some(next_wins) = self.windows_after_key.take() {
                self.windows = next_wins;
            }
            if let Some(next_cap) = self.capture_bounds_after_key.take() {
                self.capture_logical_bounds = Some(next_cap);
            }
            Ok(DesktopExecutionPlane::MicroLeaseTeleport)
        }

        fn post_targeted_text(
            &mut self,
            _pid: i32,
            text: &str,
            _allow_foreground: bool,
        ) -> Result<DesktopExecutionPlane, String> {
            self.typed_texts.lock().unwrap().push(text.to_string());
            Ok(DesktopExecutionPlane::MicroLeaseTeleport)
        }

        fn post_drag(
            &mut self,
            _pid: i32,
            _window_bounds: ScreenRect,
            _from_x: i32,
            _from_y: i32,
            _to_x: i32,
            _to_y: i32,
            _steps: u8,
            _allow_foreground: bool,
        ) -> Result<DesktopExecutionPlane, String> {
            Ok(DesktopExecutionPlane::MicroLeaseTeleport)
        }
    }

    #[test]
    fn find_window_prefers_main_titled_window_over_thin_chrome_strips() {
        let mut backend = RegressionBackend::new(vec![
            DesktopWindowInfo {
                window_id: 20962,
                pid: 41616,
                bundle_id: "com.google.Chrome".into(),
                app_name: "Google Chrome".into(),
                title: String::new(),
                bounds: ScreenRect::new(0, 33, 1470, 41),
                scale_factor: 2.0,
                is_on_screen: true,
                is_minimized: false,
            },
            DesktopWindowInfo {
                window_id: 20961,
                pid: 41616,
                bundle_id: "com.google.Chrome".into(),
                app_name: "Google Chrome".into(),
                title: String::new(),
                bounds: ScreenRect::new(0, 74, 1470, 81),
                scale_factor: 2.0,
                is_on_screen: true,
                is_minimized: false,
            },
            DesktopWindowInfo {
                window_id: 20960,
                pid: 41616,
                bundle_id: "com.google.Chrome".into(),
                app_name: "Google Chrome".into(),
                title: "Google".into(),
                bounds: ScreenRect::new(0, 155, 1470, 801),
                scale_factor: 2.0,
                is_on_screen: false,
                is_minimized: false,
            },
        ]);
        let win = backend
            .find_window(Some("Google Chrome"), None, None)
            .unwrap();
        assert_eq!(win.window_id, 20960);
        assert_eq!(win.title, "Google");
    }

    #[test]
    fn attach_launches_app_and_batch_allows_focused_type_and_guards_real_app_switch() {
        let backend = RegressionBackend::new(Vec::new());
        let typed = backend.typed_texts.clone();
        let mut engine = DesktopEngine::new(backend);
        let att = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "chrome".into(),
            app: Some("Google Chrome".into()),
            bundle_id: Some("com.google.Chrome".into()),
            window_id: None,
        }));
        assert_eq!(att["window"]["windowId"], 777);

        let batch = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "chrome".into(),
            steps: vec![
                DesktopBatchStep::Press {
                    key: "Cmd+L".into(),
                    selector: None,
                    intent: None,
                    expect: None,
                },
                DesktopBatchStep::Type {
                    selector: None,
                    intent: None,
                    text: "https://www.google.com".into(),
                    expect: None,
                },
                DesktopBatchStep::Press {
                    key: "Enter".into(),
                    selector: None,
                    intent: None,
                    expect: None,
                },
            ],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: true,
            stop_on_sheet: true,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(batch["completed"], true);
        assert_eq!(batch["completedSteps"], 3);
        assert_eq!(*typed.lock().unwrap(), vec!["https://www.google.com"]);

        // Genuine mid-batch switch to an unrelated third-party app still aborts cleanly.
        let mut switch_backend = RegressionBackend::new(vec![DesktopWindowInfo {
            window_id: 777,
            pid: 7777,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "Google".into(),
            bounds: ScreenRect::new(0, 33, 1470, 801),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        }]);
        switch_backend.frontmost = "com.google.Chrome".into();
        switch_backend.frontmost_after_key = Some("com.apple.Safari".into());
        let mut switch_engine = DesktopEngine::new(switch_backend);
        let _ = unwrap_ok(switch_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a2".into(),
            session_id: "chrome".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: None,
        }));
        let aborted = unwrap_ok(switch_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b2".into(),
            session_id: "chrome".into(),
            steps: vec![
                DesktopBatchStep::Press {
                    key: "Cmd+L".into(),
                    selector: None,
                    intent: None,
                    expect: None,
                },
                DesktopBatchStep::Press {
                    key: "Enter".into(),
                    selector: None,
                    intent: None,
                    expect: None,
                },
            ],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: true,
            stop_on_sheet: true,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(aborted["aborted"], true);
        assert_eq!(aborted["abortReason"], "navigation");
        assert_eq!(aborted["abortDetail"]["frontmost"], "com.apple.Safari");
    }

    #[test]
    fn snapshot_auto_ocr_fallback_recovers_from_transient_capture_and_reports_secure_input_holder()
    {
        let mut backend = RegressionBackend::new(vec![DesktopWindowInfo {
            window_id: 25541,
            pid: 59767,
            bundle_id: "com.openai.codex".into(),
            app_name: "ChatGPT".into(),
            title: "Configuración".into(),
            bounds: ScreenRect::new(0, 34, 1470, 835),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        }]);
        // Fail attach warm-up (attempt + retry = 2) and first snapshot attempt (1) so
        // refresh_frame's retry path is exercised on snapshot.
        backend.fail_captures_remaining = 3;
        backend.secure_input = true;
        backend.secure_holder = Some("Terminal (com.apple.Terminal, pid 1234)".into());

        let mut engine = DesktopEngine::new(backend);
        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "gpt".into(),
            app: Some("ChatGPT".into()),
            bundle_id: None,
            window_id: None,
        }));

        // First snapshot with defaults (`interactive: true, compact: true`) automatically falls back to OCR.
        let snap = unwrap_ok(engine.handle_command(DesktopEngineCommand::Snapshot {
            request_id: "s1".into(),
            session_id: "gpt".into(),
            interactive: true,
            compact: true,
            delta_since_last: false,
        }));
        assert_eq!(snap["total"], 1);
        assert!(snap["snapshot"].as_str().unwrap().contains("Uso"));

        // Clicking an `@ocr1` ref returned by snapshot resolves via OCR in batch too.
        let ocr_click = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b_ocr".into(),
            session_id: "gpt".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: Some("@ocr1".into()),
                intent: None,
                icon: None,
                x: None,
                y: None,
                button: None,
                clicks: None,
                snap: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(ocr_click["completed"], true);

        // SecureInputActive error reports the exact holding process.
        let batch = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "gpt".into(),
            steps: vec![DesktopBatchStep::Type {
                selector: None,
                intent: None,
                text: "Uso".into(),
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: true,
            stop_on_sheet: true,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(batch["aborted"], true);
        let err = batch["error"].as_str().unwrap();
        assert!(err.contains("SecureInputActive"));
        assert!(err.contains("Terminal (com.apple.Terminal, pid 1234)"));
    }

    #[test]
    fn find_window_matches_localized_macos_apps_by_bundle_id_and_activates_offscreen_on_attach() {
        let backend = RegressionBackend::new(vec![
            DesktopWindowInfo {
                window_id: 40246,
                pid: 26340,
                bundle_id: "com.apple.calculator".into(),
                app_name: "Calculadora".into(),
                title: "Calculadora".into(),
                bounds: ScreenRect::new(285, 402, 230, 408),
                scale_factor: 2.0,
                is_on_screen: false,
                is_minimized: false,
            },
            DesktopWindowInfo {
                window_id: 40339,
                pid: 26476,
                bundle_id: "com.apple.TextEdit".into(),
                app_name: "Editor de Texto".into(),
                title: "Sin título".into(),
                bounds: ScreenRect::new(146, 72, 586, 488),
                scale_factor: 2.0,
                is_on_screen: false,
                is_minimized: false,
            },
        ]);
        let mut engine = DesktopEngine::new(backend);

        let calc = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "calc".into(),
            app: Some("Calculator".into()),
            bundle_id: None,
            window_id: None,
        }));
        assert_eq!(calc["window"]["windowId"], 40246);
        assert_eq!(calc["window"]["isOnScreen"], true);

        let edit = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a2".into(),
            session_id: "edit".into(),
            app: Some("Text Edit".into()),
            bundle_id: None,
            window_id: None,
        }));
        assert_eq!(edit["window"]["windowId"], 40339);
        assert_eq!(edit["window"]["isOnScreen"], true);
    }

    #[test]
    fn batch_follows_newly_opened_window_and_rejects_retina_out_of_bounds_clicks() {
        let win1 = DesktopWindowInfo {
            window_id: 40339,
            pid: 26476,
            bundle_id: "com.apple.TextEdit".into(),
            app_name: "Editor de Texto".into(),
            title: "Sin título".into(),
            bounds: ScreenRect::new(146, 72, 230, 408),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let win2 = DesktopWindowInfo {
            window_id: 40613,
            pid: 26476,
            bundle_id: "com.apple.TextEdit".into(),
            app_name: "Editor de Texto".into(),
            title: "Sin título 2".into(),
            bounds: ScreenRect::new(175, 101, 586, 488),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let mut backend = RegressionBackend::new(vec![win1.clone()]);
        backend.windows_after_key = Some(vec![win1, win2]);
        let mut engine = DesktopEngine::new(backend);

        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "te".into(),
            app: Some("TextEdit".into()),
            bundle_id: None,
            window_id: None,
        }));

        // Out-of-bounds Retina 2x pixel click on 230x408 logical window fails with clear guidance.
        let oob = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b0".into(),
            session_id: "te".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: None,
                x: Some(400),
                y: Some(424),
                button: None,
                clicks: None,
                snap: Some(false),
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(oob["aborted"], true);
        let oob_err = oob["error"].as_str().unwrap();
        assert!(oob_err.contains("230x408"));
        assert!(oob_err.contains("logicalWidth"));

        // Cmd+N opens "Sin título 2" (40613); batch automatically rebinds and emits logical coords.
        let batch = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "te".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Cmd+N".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::Screenshot,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(batch["completed"], true);
        assert_eq!(batch["reboundWindow"]["windowId"], 40613);
        assert_eq!(batch["title"], "Sin título 2");
        assert_eq!(batch["logicalWidth"], 586);
        assert_eq!(batch["logicalHeight"], 488);
        assert_eq!(batch["coordinateSpace"], "logical");
        if let Some(path) = batch["imagePath"].as_str() {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn screenshot_reports_closed_window_cleanly_and_rebinds_replaced_dialog() {
        let open_dialog = DesktopWindowInfo {
            window_id: 40300,
            pid: 26476,
            bundle_id: "com.apple.TextEdit".into(),
            app_name: "Editor de Texto".into(),
            title: "Abrir".into(),
            bounds: ScreenRect::new(300, 134, 869, 442),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let new_doc = DesktopWindowInfo {
            window_id: 40339,
            pid: 26476,
            bundle_id: "com.apple.TextEdit".into(),
            app_name: "Editor de Texto".into(),
            title: "Sin título".into(),
            bounds: ScreenRect::new(146, 72, 586, 488),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let mut backend = RegressionBackend::new(vec![open_dialog]);
        // Simulate closing "Abrir" and replacing it with "Sin título" after pressing Enter.
        backend.windows_after_key = Some(vec![new_doc]);
        let mut engine = DesktopEngine::new(backend);

        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "te".into(),
            app: Some("TextEdit".into()),
            bundle_id: None,
            window_id: None,
        }));
        let b = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "te".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Enter".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(b["reboundWindow"]["windowId"], 40339);

        let shot = unwrap_ok(engine.handle_command(DesktopEngineCommand::Screenshot {
            request_id: "s1".into(),
            session_id: "te".into(),
            rect: None,
        }));
        assert_eq!(shot["logicalWidth"], 586);
        assert_eq!(shot["logicalHeight"], 488);
        assert_eq!(shot["coordinateSpace"], "logical");
        if let Some(path) = shot["imagePath"].as_str() {
            let _ = std::fs::remove_file(path);
        }

        // Now close all windows of the app and verify screenshot returns a clear closed-window error.
        let mut closed_backend = RegressionBackend::new(vec![DesktopWindowInfo {
            window_id: 99001,
            pid: 999,
            bundle_id: "com.apple.TextEdit".into(),
            app_name: "Editor de Texto".into(),
            title: "Temp".into(),
            bounds: ScreenRect::new(0, 0, 400, 300),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        }]);
        closed_backend.windows_after_key = Some(Vec::new());
        let mut closed_engine = DesktopEngine::new(closed_backend);
        let _ = unwrap_ok(closed_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a2".into(),
            session_id: "te2".into(),
            app: Some("TextEdit".into()),
            bundle_id: None,
            window_id: None,
        }));
        let _ = unwrap_ok(closed_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b2".into(),
            session_id: "te2".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Cmd+W".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        match closed_engine.handle_command(DesktopEngineCommand::Screenshot {
            request_id: "s2".into(),
            session_id: "te2".into(),
            rect: None,
        }) {
            DesktopEngineEvent::Result {
                ok: false,
                error: Some(err),
                ..
            } => {
                assert!(err.contains("is no longer open"), "got: {err}");
            }
            other => panic!("expected closed-window error, got {other:?}"),
        }
    }

    #[test]
    fn fullscreen_and_large_external_display_capture_bounds_align_clicks_and_screenshots() {
        // Case 1: Chrome Immersive Fullscreen on a 1470x956 MacBook where CGWindowBounds
        // reports only the content sub-frame (y=155, h=801) while SCContentFilter captures
        // the full composited window (y=33, h=923).
        let chrome_macbook = DesktopWindowInfo {
            window_id: 37601,
            pid: 14322,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "Voztro: Company Page Admin | LinkedIn".into(),
            bounds: ScreenRect::new(0, 155, 1470, 801),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let mut mb_backend = RegressionBackend::new(vec![chrome_macbook]);
        mb_backend.frontmost = "com.google.Chrome".into();
        mb_backend.capture_logical_bounds = Some(ScreenRect::new(0, 33, 1470, 923));
        let mb_clicks = mb_backend.clicked_screen_points.clone();
        let mut mb_engine = DesktopEngine::new(mb_backend);

        let att = unwrap_ok(mb_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "chrome".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(37601),
        }));
        assert_eq!(att["window"]["bounds"]["y"], 33);
        assert_eq!(att["window"]["bounds"]["height"], 923);

        let shot = unwrap_ok(mb_engine.handle_command(DesktopEngineCommand::Screenshot {
            request_id: "s1".into(),
            session_id: "chrome".into(),
            rect: None,
        }));
        assert_eq!(shot["logicalWidth"], 1470);
        assert_eq!(shot["logicalHeight"], 923);
        if let Some(p) = shot["imagePath"].as_str() {
            let _ = std::fs::remove_file(p);
        }

        let _ = unwrap_ok(mb_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "chrome".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: None,
                x: Some(437),
                y: Some(458),
                button: None,
                clicks: None,
                snap: Some(false),
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: Some("com.google.Chrome".into()),
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(
            *mb_clicks.lock().unwrap(),
            vec![(437, 33 + 458)],
            "click must map via composited capture_bounds origin (y=33), not raw CGWindow y=155"
        );

        // Case 2: Chrome Immersive Fullscreen on a larger 2560x1440 external monitor positioned
        // to the right of the built-in display (x=1470, y=25).
        let chrome_external = DesktopWindowInfo {
            window_id: 48801,
            pid: 14322,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "LinkedIn".into(),
            bounds: ScreenRect::new(1470, 147, 2560, 1293),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let mut ext_backend = RegressionBackend::new(vec![chrome_external]);
        ext_backend.frontmost = "com.google.Chrome".into();
        ext_backend.capture_logical_bounds = Some(ScreenRect::new(1470, 25, 2560, 1415));
        let ext_clicks = ext_backend.clicked_screen_points.clone();
        let mut ext_engine = DesktopEngine::new(ext_backend);

        let _ = unwrap_ok(ext_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a2".into(),
            session_id: "ext".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(48801),
        }));
        let _ = unwrap_ok(ext_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b2".into(),
            session_id: "ext".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: None,
                x: Some(1200),
                y: Some(1350),
                button: None,
                clicks: None,
                snap: Some(false),
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(
            *ext_clicks.lock().unwrap(),
            vec![(1470 + 1200, 25 + 1350)],
            "clicks on large external monitors must allow coords up to 2560x1415 and use monitor origin"
        );
    }

    #[test]
    fn space_switch_settle_prevents_mid_animation_negative_bounds() {
        let chrome_other_space = DesktopWindowInfo {
            window_id: 37601,
            pid: 14322,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "Feed | LinkedIn".into(),
            bounds: ScreenRect::new(-1106, 155, 1470, 801),
            scale_factor: 2.0,
            is_on_screen: false,
            is_minimized: false,
        };
        let mut backend = RegressionBackend::new(vec![chrome_other_space]);
        backend.settle_bounds_on_wait = Some(ScreenRect::new(0, 155, 1470, 801));
        let waits = backend.wait_settled_calls.clone();
        let clicks = backend.clicked_screen_points.clone();
        let mut engine = DesktopEngine::new(backend);

        let att = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "sp".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(37601),
        }));
        assert!(waits.load(std::sync::atomic::Ordering::Relaxed) >= 1);
        assert_eq!(
            att["window"]["bounds"]["x"], 0,
            "attach must wait for Space-slide settle before reporting bounds"
        );

        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "sp".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: None,
                x: Some(437),
                y: Some(458),
                button: None,
                clicks: None,
                snap: Some(false),
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(*clicks.lock().unwrap(), vec![(437, 155 + 458)]);
    }

    #[test]
    fn transient_capture_retry_and_persistent_screenshot_error_surfacing() {
        let win = DesktopWindowInfo {
            window_id: 505,
            pid: 5050,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "LinkedIn".into(),
            bounds: ScreenRect::new(0, 33, 1470, 923),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };

        // Verify repeated transient failures during plain `screenshot` recover via multi-step retry.
        let mut retry_backend = RegressionBackend::new(vec![win.clone()]);
        retry_backend.frontmost = "com.google.Chrome".into();
        // Attach warm-up consumes 3 (initial + 2 retries); screenshot fails twice then succeeds on 3rd.
        retry_backend.fail_captures_remaining = 5;
        let mut retry_engine = DesktopEngine::new(retry_backend);
        let _ = unwrap_ok(retry_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a2".into(),
            session_id: "s2".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(505),
        }));
        let shot = unwrap_ok(
            retry_engine.handle_command(DesktopEngineCommand::Screenshot {
                request_id: "sh".into(),
                session_id: "s2".into(),
                rect: None,
            }),
        );
        assert_eq!(shot["mediaType"], "image/png");
        if let Some(p) = shot["imagePath"].as_str() {
            let _ = std::fs::remove_file(p);
        }

        // Verify persistent capture failure on `batch(observe="screenshot")` surfaces `screenshotError`.
        let mut fail_backend = RegressionBackend::new(vec![win]);
        fail_backend.frontmost = "com.google.Chrome".into();
        fail_backend.fail_captures_remaining = 20;
        let mut fail_engine = DesktopEngine::new(fail_backend);
        let _ = unwrap_ok(fail_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a3".into(),
            session_id: "s3".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(505),
        }));
        let batch = unwrap_ok(fail_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b3".into(),
            session_id: "s3".into(),
            steps: vec![DesktopBatchStep::Wait {
                ms: Some(1),
                text_contains: None,
                title_contains: None,
                visual_stable_ms: None,
                timeout_ms: None,
            }],
            observe: ComputerObserveMode::Screenshot,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert!(
            batch.get("imagePath").is_none(),
            "failed capture must not emit bogus imagePath"
        );
        let err = batch["screenshotError"]
            .as_str()
            .expect("persistent failure must surface screenshotError");
        assert!(err.contains("transient capture failure"), "got: {err}");
    }

    #[test]
    fn reconcile_capture_bounds_tracks_translation_and_resets_on_resize() {
        use crate::backend::reconcile_capture_bounds;

        let old_raw = ScreenRect::new(-962, 155, 1470, 801);
        let new_raw = ScreenRect::new(0, 155, 1470, 801);
        let prev_cap = Some(ScreenRect::new(-962, 33, 1470, 923));
        assert_eq!(
            reconcile_capture_bounds(old_raw, new_raw, prev_cap),
            Some(ScreenRect::new(0, 33, 1470, 923))
        );

        // Moving to a larger display changes dimensions -> invalidate so next capture refreshes.
        let resized_raw = ScreenRect::new(1470, 147, 2560, 1293);
        assert_eq!(
            reconcile_capture_bounds(
                new_raw,
                resized_raw,
                Some(ScreenRect::new(0, 33, 1470, 923))
            ),
            None
        );

        // End-to-end: move Chrome from 14" MacBook (1470x923) to 27" monitor (2560x1415 @ x=1470)
        // between batches; handle_batch must sync raw bounds BEFORE refresh_frame so the fresh
        // capture_bounds survives into the click step.
        let mb_win = DesktopWindowInfo {
            window_id: 37601,
            pid: 14322,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "LinkedIn".into(),
            bounds: ScreenRect::new(0, 155, 1470, 801),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let ext_win = DesktopWindowInfo {
            bounds: ScreenRect::new(1470, 147, 2560, 1293),
            ..mb_win.clone()
        };
        let mut backend = RegressionBackend::new(vec![mb_win]);
        backend.frontmost = "com.google.Chrome".into();
        backend.capture_logical_bounds = Some(ScreenRect::new(0, 33, 1470, 923));
        backend.windows_after_key = Some(vec![ext_win]);
        backend.capture_bounds_after_key = Some(ScreenRect::new(1470, 25, 2560, 1415));
        let clicks = backend.clicked_screen_points.clone();
        let mut engine = DesktopEngine::new(backend);

        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "move".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(37601),
        }));
        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "move".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Tab".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b2".into(),
            session_id: "move".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: None,
                x: Some(1800),
                y: Some(1100),
                button: None,
                clicks: None,
                snap: Some(false),
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(
            *clicks.lock().unwrap(),
            vec![(1470 + 1800, 25 + 1100)],
            "moving to a larger display mid-session must preserve fresh composited capture_bounds"
        );
    }

    #[test]
    fn snapshot_non_interactive_refs_remain_aligned_in_subsequent_batch() {
        let win = DesktopWindowInfo {
            window_id: 601,
            pid: 6010,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "Launch Assistant".into(),
            bounds: ScreenRect::new(0, 33, 1470, 801),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };
        let mut backend = RegressionBackend::new(vec![win]);
        backend.frontmost = "com.google.Chrome".into();
        backend.ax_nodes = vec![
            SemanticNode {
                ref_id: "@d1".into(),
                role: "button".into(),
                tag: "AXButton".into(),
                name: "Back".into(),
                text: "Back".into(),
                selector: "ax:0/0".into(),
                rect: ScreenRect::new(20, 40, 80, 30),
                interactive: true,
                disabled: false,
                ancestor_text: String::new(),
            },
            SemanticNode {
                ref_id: "@d2".into(),
                role: "statictext".into(),
                tag: "AXStaticText".into(),
                name: "Optional add-ons".into(),
                text: "Optional add-ons".into(),
                selector: "ax:0/1".into(),
                rect: ScreenRect::new(20, 90, 200, 20),
                interactive: false,
                disabled: false,
                ancestor_text: String::new(),
            },
            SemanticNode {
                ref_id: "@d3".into(),
                role: "checkbox".into(),
                tag: "AXCheckBox".into(),
                name: "PostgreSQL".into(),
                text: "0".into(),
                selector: "ax:0/2".into(),
                rect: ScreenRect::new(20, 130, 160, 24),
                interactive: true,
                disabled: false,
                ancestor_text: String::new(),
            },
            SemanticNode {
                ref_id: "@d4".into(),
                role: "button".into(),
                tag: "AXButton".into(),
                name: "Review launch plan".into(),
                text: "Review launch plan".into(),
                selector: "ax:0/3".into(),
                rect: ScreenRect::new(400, 700, 180, 36),
                interactive: true,
                disabled: false,
                ancestor_text: String::new(),
            },
        ];
        let clicks = backend.clicked_screen_points.clone();
        let mut engine = DesktopEngine::new(backend);

        let _ = unwrap_ok(engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "rwy".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(601),
        }));

        // Non-interactive snapshot includes `@d2` statictext, placing Review launch plan at `@d4`.
        let snap = unwrap_ok(engine.handle_command(DesktopEngineCommand::Snapshot {
            request_id: "s1".into(),
            session_id: "rwy".into(),
            interactive: false,
            compact: true,
            delta_since_last: false,
        }));
        let snap_text = snap["snapshot"].as_str().unwrap();
        assert!(snap_text.contains("[@d2] statictext \"Optional add-ons\""));
        assert!(snap_text.contains("[@d4] button \"Review launch plan\""));

        // Clicking `@d4` in batch must resolve the exact button instead of failing or shifting refs.
        let batch = unwrap_ok(engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "rwy".into(),
            steps: vec![DesktopBatchStep::Click {
                selector: Some("@d4".into()),
                intent: None,
                icon: None,
                x: None,
                y: None,
                button: None,
                clicks: None,
                snap: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(batch["completed"], true);
        // Center of (400, 700, 180, 36) is (490, 718) + window origin (0, 33) = (490, 751).
        assert_eq!(*clicks.lock().unwrap(), vec![(490, 751)]);
    }

    #[test]
    fn focus_stolen_reflects_actual_app_switch_and_offscreen_capture_recovers() {
        let win = DesktopWindowInfo {
            window_id: 701,
            pid: 7010,
            bundle_id: "com.google.Chrome".into(),
            app_name: "Google Chrome".into(),
            title: "Search Console".into(),
            bounds: ScreenRect::new(0, 33, 1470, 801),
            scale_factor: 2.0,
            is_on_screen: true,
            is_minimized: false,
        };

        // 1. When another app (`com.selt.app`) is frontmost, foreground batch steals focus.
        let mut switch_backend = RegressionBackend::new(vec![win.clone()]);
        switch_backend.frontmost = "com.selt.app".into();
        let mut switch_engine = DesktopEngine::new(switch_backend);
        let _ = unwrap_ok(switch_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a1".into(),
            session_id: "s1".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(701),
        }));
        let b_switched = unwrap_ok(switch_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b1".into(),
            session_id: "s1".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Tab".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(b_switched["focusStolen"], true);
        assert_eq!(b_switched["usedForeground"], true);

        // 2. When Chrome is already frontmost, foreground batch does NOT report focusStolen.
        let mut stay_backend = RegressionBackend::new(vec![win.clone()]);
        stay_backend.frontmost = "com.google.Chrome".into();
        let mut stay_engine = DesktopEngine::new(stay_backend);
        let _ = unwrap_ok(stay_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a2".into(),
            session_id: "s2".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(701),
        }));
        let b_stayed = unwrap_ok(stay_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b2".into(),
            session_id: "s2".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Tab".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::None,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(b_stayed["focusStolen"], false);
        assert_eq!(b_stayed["usedForeground"], true);

        // 3. Off-screen window failing capture on `batch(observe="screenshot", allow_foreground=true)`
        //    activates the window and recovers cleanly with a PNG screenshot.
        let mut offscreen_win = win;
        offscreen_win.is_on_screen = false;
        let mut off_backend = RegressionBackend::new(vec![offscreen_win.clone()]);
        off_backend.frontmost = "com.google.Chrome".into();
        // Attach warms up (activates offscreen window, capture succeeds); Press("Tab") then puts
        // the window off-screen again so final observe fails capture once, activates it, and recovers.
        let mut off_again = offscreen_win;
        off_again.is_on_screen = false;
        off_backend.windows_after_key = Some(vec![off_again]);
        off_backend.fail_captures_when_offscreen = true;
        let waits = off_backend.wait_settled_calls.clone();
        let mut off_engine = DesktopEngine::new(off_backend);
        let _ = unwrap_ok(off_engine.handle_command(DesktopEngineCommand::Attach {
            request_id: "a3".into(),
            session_id: "s3".into(),
            app: Some("Google Chrome".into()),
            bundle_id: None,
            window_id: Some(701),
        }));
        let before_waits = waits.load(std::sync::atomic::Ordering::Relaxed);
        let b_off = unwrap_ok(off_engine.handle_command(DesktopEngineCommand::Batch {
            request_id: "b3".into(),
            session_id: "s3".into(),
            steps: vec![DesktopBatchStep::Press {
                key: "Tab".into(),
                selector: None,
                intent: None,
                expect: None,
            }],
            observe: ComputerObserveMode::Screenshot,
            expected_bundle_id: None,
            allow_foreground: true,
            stop_on_app_switch: false,
            stop_on_sheet: false,
            abort_on_no_effect: false,
            save_reflex: None,
        }));
        assert_eq!(b_off["completed"], true);
        assert!(b_off.get("screenshotError").is_none());
        assert_eq!(b_off["mediaType"], "image/png");
        assert!(
            waits.load(std::sync::atomic::Ordering::Relaxed) > before_waits,
            "off-screen capture failure must trigger activation + settle recovery"
        );
        if let Some(p) = b_off["imagePath"].as_str() {
            let _ = std::fs::remove_file(p);
        }
    }
}
