//! Deterministic offline/CI `MockDesktopBackend` exercising all 5 breakthroughs:
//! MenuGraph, Dirty-Tile OCR, IconHash, 3-Plane Input, `expect`, and ProceduralReflex.

use std::collections::HashMap;

use selt_computer::{MenuCommand, MenuGraph, OcrTextSpan, ScreenRect, SemanticNode};
use selt_shared::desktop_use::{DesktopExecutionPlane, DesktopWindowInfo};
use selt_shared::web_preview::{PreviewMouseButton, PreviewScrollDirection};

use crate::backend::DesktopBackend;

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

    fn capture_window_rgba(&mut self, _window_id: u32) -> Result<(u32, u32, Vec<u8>), String> {
        Ok((self.frame_w, self.frame_h, self.rgba.clone()))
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
}
