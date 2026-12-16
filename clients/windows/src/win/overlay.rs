//! Click-through Direct2D topmost overlay for Windows 11.
//!
//! Uses `ID2D1DCRenderTarget` + a 32-bit `CreateDIBSection` + `UpdateLayeredWindow`
//! (`ULW_ALPHA` / `AC_SRC_ALPHA`) so per-pixel alpha transparency renders
//! reliably under Windows 11 DWM on a `WS_EX_TOPMOST | WS_EX_LAYERED |
//! WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` window excluded from screen capture
//! via `WDA_EXCLUDEFROMCAPTURE`.

use std::sync::{Arc, Mutex};

use freefall_client_core::serde_json::Value;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics, HWND_TOPMOST, IDC_ARROW, LoadCursorW,
    RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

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
    rt: ID2D1DCRenderTarget,
    _dwrite: IDWriteFactory,
    text_fmt: IDWriteTextFormat,
    width: i32,
    height: i32,
}

impl Overlay {
    pub fn create() -> Result<Self, String> {
        // SAFETY: Win32 layered window + Direct2D DC render target on UI thread.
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

            let width = GetSystemMetrics(SM_CXSCREEN).max(800);
            let height = GetSystemMetrics(SM_CYSCREEN).max(600);

            let ex_style =
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            let hwnd = CreateWindowExW(
                ex_style,
                class_name,
                w!("Freefall Overlay"),
                WS_POPUP,
                0,
                0,
                width,
                height,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("overlay CreateWindowExW: {e}"))?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );

            let d2d: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(|e| format!("d2d: {e}"))?;
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = d2d.CreateDCRenderTarget(&rt_props).map_err(|e| format!("d2d dc rt: {e}"))?;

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
                rt,
                _dwrite: dwrite,
                text_fmt,
                width,
                height,
            };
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
    }

    pub fn clear_ink(&mut self) {
        self.update(|st| {
            st.shapes.clear();
            st.speech = None;
        });
    }

    pub fn paint(&mut self) {
        let st = self.state.lock().unwrap().clone();
        // SAFETY: allocates a 32-bit DIB, binds it to ID2D1DCRenderTarget, and
        // commits via UpdateLayeredWindow with AC_SRC_ALPHA.
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: self.width,
                    biHeight: -self.height, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(dib) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                return;
            };
            let old_bmp = SelectObject(mem_dc, dib.into());
            let rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: self.width,
                bottom: self.height,
            };

            if self.rt.BindDC(mem_dc, &rect).is_ok() {
                self.rt.BeginDraw();
                self.rt.Clear(Some(&D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                }));

                let listening = st.status.eq_ignore_ascii_case("listening");
                let accent = if listening {
                    D2D1_COLOR_F { r: 0.94, g: 0.27, b: 0.27, a: 1.0 }
                } else {
                    D2D1_COLOR_F { r: 0.22, g: 0.62, b: 0.98, a: 1.0 }
                };
                let amber = D2D1_COLOR_F { r: 0.96, g: 0.66, b: 0.14, a: 1.0 };
                let bg = D2D1_COLOR_F { r: 0.08, g: 0.09, b: 0.12, a: 0.92 };
                let fg = D2D1_COLOR_F { r: 0.97, g: 0.98, b: 1.0, a: 1.0 };

                if let (Ok(brush_accent), Ok(brush_amber), Ok(brush_bg), Ok(brush_fg)) = (
                    self.rt.CreateSolidColorBrush(&accent, None),
                    self.rt.CreateSolidColorBrush(&amber, None),
                    self.rt.CreateSolidColorBrush(&bg, None),
                    self.rt.CreateSolidColorBrush(&fg, None),
                ) {
                    // 1. Companion status pill (top-right).
                    let pill = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: (self.width as f32) - 420.0,
                            top: 18.0,
                            right: (self.width as f32) - 18.0,
                            bottom: 58.0,
                        },
                        radiusX: 18.0,
                        radiusY: 18.0,
                    };
                    self.rt.FillRoundedRectangle(&pill, &brush_bg);
                    self.rt.DrawRoundedRectangle(&pill, &brush_accent, 2.2, None);

                    // Recording/status dot inside the pill.
                    let mut dot = D2D1_ELLIPSE {
                        radiusX: 6.0,
                        radiusY: 6.0,
                        ..Default::default()
                    };
                    dot.point.X = pill.rect.left + 18.0;
                    dot.point.Y = (pill.rect.top + pill.rect.bottom) * 0.5;
                    self.rt.FillEllipse(&dot, &brush_accent);

                    let status_txt: Vec<u16> = format!("Freefall [{}] - {}", st.mode, st.status)
                        .encode_utf16()
                        .collect();
                    self.rt.DrawText(
                        &status_txt,
                        &self.text_fmt,
                        &D2D_RECT_F {
                            left: pill.rect.left + 32.0,
                            top: pill.rect.top + 10.0,
                            right: pill.rect.right - 12.0,
                            bottom: pill.rect.bottom - 8.0,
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
                                left: cx - 250.0,
                                top: 22.0,
                                right: cx + 250.0,
                                bottom: 86.0,
                            },
                            radiusX: 14.0,
                            radiusY: 14.0,
                        };
                        self.rt.FillRoundedRectangle(&c_rect, &brush_bg);
                        self.rt.DrawRoundedRectangle(&c_rect, &brush_amber, 2.5, None);
                        let txt: Vec<u16> = format!("Confirm: {summary}\nPress [Enter] to Allow or [Esc] to Cancel")
                            .encode_utf16()
                            .collect();
                        self.rt.DrawText(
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
                                self.rt.DrawRectangle(&r, &brush_amber, 3.0, None);
                            }
                            "circle" => {
                                let x = shape.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let y = shape.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let r = shape.get("r").and_then(|v| v.as_f64()).unwrap_or(24.0) as f32;
                                let mut ell = D2D1_ELLIPSE {
                                    radiusX: r,
                                    radiusY: r,
                                    ..Default::default()
                                };
                                ell.point.X = x;
                                ell.point.Y = y;
                                self.rt.DrawEllipse(&ell, &brush_accent, 3.0, None);
                            }
                            "arrow" | "line" => {
                                let x1 = shape.get("x1").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let y1 = shape.get("y1").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let x2 = shape.get("x2").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let y2 = shape.get("y2").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let mut p1 = D2D1_ELLIPSE::default().point;
                                p1.X = x1;
                                p1.Y = y1;
                                let mut p2 = p1;
                                p2.X = x2;
                                p2.Y = y2;
                                self.rt.DrawLine(p1, p2, &brush_accent, 3.0, None);
                            }
                            _ => {}
                        }
                    }
                }
                let _ = self.rt.EndDraw(None, None);
            }

            let dst_pt = POINT { x: 0, y: 0 };
            let size = SIZE {
                cx: self.width,
                cy: self.height,
            };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                Some(screen_dc),
                Some(&dst_pt),
                Some(&size),
                Some(mem_dc),
                Some(&src_pt),
                Default::default(),
                Some(&blend),
                ULW_ALPHA,
            );

            SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }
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
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
