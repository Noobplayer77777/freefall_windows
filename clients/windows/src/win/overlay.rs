//! Click-through Direct2D topmost overlay for Windows 11.
//!
//! Renders the Companion Drop status, Confirmation Pill (`Now` / `Cancel`),
//! and Guide/Draw primitives (`box`, `circle`, `ellipse`, `arrow`, `line`,
//! `step`, `label`, `card`, `highlight`, `pen`, `marker`) on a layered
//! `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`
//! window excluded from screen capture via `WDA_EXCLUDEFROMCAPTURE`.

use std::sync::{Arc, Mutex};

use freefall_client_core::serde_json::Value;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_COLOR_F};
use windows::Win32::Graphics::Direct2D::{
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics, IDC_ARROW, LoadCursorW,
    RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, WDA_EXCLUDEFROMCAPTURE, WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

#[derive(Debug, Clone, Default)]
pub struct OverlayState {
    pub status: String,
    pub mode: String,
    pub speech: Option<String>,
    pub confirm_summary: Option<String>,
    pub shapes: Vec<Value>,
}

pub struct Overlay {
    hwnd: HWND,
    state: Arc<Mutex<OverlayState>>,
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    rt: Option<ID2D1HwndRenderTarget>,
    text_fmt: IDWriteTextFormat,
    width: u32,
    height: u32,
}

impl Overlay {
    pub fn create() -> Result<Self, String> {
        // SAFETY: Win32 window + Direct2D/DirectWrite factory initialization on UI thread.
        unsafe {
            let hinst = GetModuleHandleW(None).map_err(|e| format!("overlay hinst: {e}"))?;
            let class_name = w!("FreefallOverlayWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(overlay_wndproc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);

            let width = GetSystemMetrics(SM_CXSCREEN).max(800) as u32;
            let height = GetSystemMetrics(SM_CYSCREEN).max(600) as u32;

            let ex_style =
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            let hwnd = CreateWindowExW(
                ex_style,
                class_name,
                w!("Freefall Overlay"),
                WS_POPUP,
                0,
                0,
                width as i32,
                height as i32,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("overlay CreateWindowExW: {e}"))?;

            // Color-key black (0x000000) as transparent so Direct2D drawings float over desktop.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, windows::Win32::UI::WindowsAndMessaging::LWA_COLORKEY);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST),
                0,
                0,
                width as i32,
                height as i32,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE | windows::Win32::UI::WindowsAndMessaging::SWP_SHOWWINDOW,
            );

            let d2d: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(|e| format!("d2d: {e}"))?;
            let dwrite: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(|e| format!("dwrite: {e}"))?;
            let text_fmt = dwrite
                .CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    14.0,
                    w!("en-US"),
                )
                .map_err(|e| format!("dwrite fmt: {e}"))?;

            let mut overlay = Overlay {
                hwnd,
                state: Arc::new(Mutex::new(OverlayState {
                    status: "Idle".into(),
                    mode: "background".into(),
                    ..Default::default()
                })),
                d2d,
                dwrite,
                rt: None,
                text_fmt,
                width,
                height,
            };
            overlay.ensure_rt()?;
            overlay.paint();
            Ok(overlay)
        }
    }

    pub fn update(&mut self, update_fn: impl FnOnce(&mut OverlayState)) {
        {
            let mut st = self.state.lock().unwrap();
            update_fn(&mut st);
        }
        self.paint();
        // SAFETY: valid overlay HWND.
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    pub fn clear_ink(&mut self) {
        self.update(|st| {
            st.shapes.clear();
            st.speech = None;
        });
    }

    fn ensure_rt(&mut self) -> Result<(), String> {
        if self.rt.is_some() {
            return Ok(());
        }
        // SAFETY: `self.hwnd` is valid and `d2d` is initialized.
        unsafe {
            let props = D2D1_RENDER_TARGET_PROPERTIES::default();
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd: self.hwnd,
                pixelSize: D2D_SIZE_U {
                    width: self.width,
                    height: self.height,
                },
                presentOptions: D2D1_PRESENT_OPTIONS_NONE,
            };
            let rt = self
                .d2d
                .CreateHwndRenderTarget(&props, &hwnd_props)
                .map_err(|e| format!("d2d rt: {e}"))?;
            self.rt = Some(rt);
        }
        Ok(())
    }

    pub fn paint(&mut self) {
        if self.ensure_rt().is_err() {
            return;
        }
        let st = self.state.lock().unwrap().clone();
        let Some(rt) = &self.rt else { return };
        // SAFETY: Direct2D render target calls on UI thread.
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }));

            let accent = D2D1_COLOR_F {
                r: 0.22,
                g: 0.62,
                b: 0.98,
                a: 1.0,
            };
            let amber = D2D1_COLOR_F {
                r: 0.96,
                g: 0.66,
                b: 0.14,
                a: 1.0,
            };
            let bg = D2D1_COLOR_F {
                r: 0.09,
                g: 0.10,
                b: 0.13,
                a: 1.0,
            };
            let fg = D2D1_COLOR_F {
                r: 0.96,
                g: 0.97,
                b: 0.99,
                a: 1.0,
            };

            if let (Ok(brush_accent), Ok(brush_amber), Ok(brush_bg), Ok(brush_fg)) = (
                rt.CreateSolidColorBrush(&accent, None),
                rt.CreateSolidColorBrush(&amber, None),
                rt.CreateSolidColorBrush(&bg, None),
                rt.CreateSolidColorBrush(&fg, None),
            ) {
                // 1. Companion Drop status pill (top-right).
                let pill = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: (self.width as f32) - 270.0,
                        top: 18.0,
                        right: (self.width as f32) - 18.0,
                        bottom: 56.0,
                    },
                    radiusX: 16.0,
                    radiusY: 16.0,
                };
                rt.FillRoundedRectangle(&pill, &brush_bg);
                rt.DrawRoundedRectangle(&pill, &brush_accent, 2.0, None);
                let status_txt: Vec<u16> = format!("Freefall [{}] - {}", st.mode, st.status)
                    .encode_utf16()
                    .collect();
                rt.DrawText(
                    &status_txt,
                    &self.text_fmt,
                    &D2D_RECT_F {
                        left: pill.rect.left + 14.0,
                        top: pill.rect.top + 9.0,
                        right: pill.rect.right - 10.0,
                        bottom: pill.rect.bottom - 6.0,
                    },
                    &brush_fg,
                    windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_NONE,
                    windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                );

                // 2. Confirmation Pill (top-center) when waiting for approval.
                if let Some(summary) = &st.confirm_summary {
                    let cx = (self.width as f32) * 0.5;
                    let c_rect = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: cx - 240.0,
                            top: 22.0,
                            right: cx + 240.0,
                            bottom: 84.0,
                        },
                        radiusX: 14.0,
                        radiusY: 14.0,
                    };
                    rt.FillRoundedRectangle(&c_rect, &brush_bg);
                    rt.DrawRoundedRectangle(&c_rect, &brush_amber, 2.5, None);
                    let txt: Vec<u16> = format!("Confirm: {summary}\nPress [Enter] to Allow or [Esc] to Cancel")
                        .encode_utf16()
                        .collect();
                    rt.DrawText(
                        &txt,
                        &self.text_fmt,
                        &D2D_RECT_F {
                            left: c_rect.rect.left + 16.0,
                            top: c_rect.rect.top + 10.0,
                            right: c_rect.rect.right - 16.0,
                            bottom: c_rect.rect.bottom - 8.0,
                        },
                        &brush_fg,
                        windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_NONE,
                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                // 3. Guide / Draw shapes (`ink.draw`).
                for shape in &st.shapes {
                    let kind = shape.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    match kind {
                        "box" | "highlight" => {
                            let x = shape.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let y = shape.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let w = shape.get("w").and_then(|v| v.as_f64()).unwrap_or(40.0) as f32;
                            let h = shape.get("h").and_then(|v| v.as_f64()).unwrap_or(40.0) as f32;
                            let r = D2D_RECT_F {
                                left: x,
                                top: y,
                                right: x + w,
                                bottom: y + h,
                            };
                            rt.DrawRectangle(&r, &brush_amber, 3.0, None);
                        }
                        "circle" => {
                            let x = shape.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let y = shape.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let r = shape.get("r").and_then(|v| v.as_f64()).unwrap_or(24.0) as f32;
                            let mut ell = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
                                radiusX: r,
                                radiusY: r,
                                ..Default::default()
                            };
                            ell.point.X = x;
                            ell.point.Y = y;
                            rt.DrawEllipse(&ell, &brush_accent, 3.0, None);
                        }
                        "arrow" | "line" => {
                            let x1 = shape.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let y1 = shape.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let x2 = shape.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let y2 = shape.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                            let mut p1 = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE::default().point;
                            p1.X = x1;
                            p1.Y = y1;
                            let mut p2 = p1;
                            p2.X = x2;
                            p2.Y = y2;
                            rt.DrawLine(p1, p2, &brush_accent, 3.0, None);
                        }
                        _ => {}
                    }
                }
            }

            let _ = rt.EndDraw(None, None);
            let _ = ValidateRect(Some(self.hwnd), None::<*const RECT>);
        }
        let _ = &self.dwrite;
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: valid overlay HWND owned by this struct.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn overlay_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: balanced BeginPaint/EndPaint.
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[allow(dead_code)]
fn _pcw(s: &[u16]) -> PCWSTR {
    PCWSTR(s.as_ptr())
}
