//! The recording indicator: a small dark capsule at the bottom center of the
//! screen with a live waveform. Bars follow your voice while listening, a
//! colored wave rolls through them while transcribing, and the pill fades and
//! slides in and out. A layered, click-through, topmost window that never
//! takes focus, rendered in software with per-pixel alpha at ~60 fps while
//! visible (and not at all while hidden).

use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, FF_DONTCARE, FW_SEMIBOLD, GetMonitorInfoW, GetTextExtentPoint32W, HBITMAP, HDC,
    HFONT, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, OUT_DEFAULT_PRECIS,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetForegroundWindow, HWND_TOPMOST, RegisterClassW, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow, ULW_ALPHA,
    UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::icon::Palette;

#[derive(Debug, Clone, PartialEq)]
pub enum Indicator {
    Hidden,
    Listening,
    Working,
    Error(String),
}

const BARS: usize = 15;

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// A cached 32-bit top-down DIB selected into a memory DC.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl Canvas {
    fn new(width: i32, height: i32) -> Option<Canvas> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Some(Canvas { dc, bitmap, old, bits: bits as *mut u8, width, height })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.width * self.height * 4) as usize) }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

pub struct Overlay {
    hwnd: HWND,
    /// What we are asked to show.
    target: Indicator,
    /// What is on screen (stays set while fading out).
    shown: Indicator,
    /// 0 = hidden, 1 = fully in.
    appear: f32,
    level_target: f32,
    level: f32,
    bars: [f32; BARS],
    start: Instant,
    last_frame: Instant,
    /// Work area and DPI scale of the monitor we appeared on.
    anchor: Option<(RECT, f32)>,
    canvas: Option<Canvas>,
    font: Option<(HFONT, i32)>,
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl Overlay {
    pub fn new() -> anyhow::Result<Overlay> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: w!("speakerss-indicator"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("speakerss-indicator"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            Ok(Overlay {
                hwnd,
                target: Indicator::Hidden,
                shown: Indicator::Hidden,
                appear: 0.0,
                level_target: 0.0,
                level: 0.0,
                bars: [0.0; BARS],
                start: Instant::now(),
                last_frame: Instant::now(),
                anchor: None,
                canvas: None,
                font: None,
            })
        }
    }

    pub fn set_state(&mut self, state: Indicator) {
        if state != Indicator::Hidden {
            if self.appear <= 0.0 {
                self.anchor = None; // pick the monitor the user is working on now
                self.bars = [0.0; BARS];
                self.level = 0.0;
            }
            self.shown = state.clone();
        }
        self.target = state;
        self.last_frame = Instant::now();
    }

    /// Microphone level 0..1.
    pub fn set_level(&mut self, level: f32) {
        self.level_target = level.clamp(0.0, 1.0);
    }

    /// Whether frames are needed (drive `frame()` at ~60 fps while true).
    pub fn animating(&self) -> bool {
        self.target != Indicator::Hidden || self.appear > 0.0
    }

    pub fn frame(&mut self) {
        if !self.animating() {
            return;
        }
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;
        let showing = self.target != Indicator::Hidden;
        self.appear = (self.appear + if showing { dt / 0.18 } else { -dt / 0.22 }).clamp(0.0, 1.0);
        if self.appear <= 0.0 {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = Indicator::Hidden;
            self.canvas = None;
            return;
        }
        self.animate(dt);
        self.render();
    }

    fn animate(&mut self, dt: f32) {
        let t = (Instant::now() - self.start).as_secs_f32();
        // Fast attack, slower release, like a VU meter.
        let rate = if self.level_target > self.level { 22.0 } else { 6.0 };
        self.level += (self.level_target - self.level) * (1.0 - (-dt * rate).exp());
        let mid = (BARS - 1) as f32 / 2.0;
        for i in 0..BARS {
            let fi = i as f32;
            let c = ((fi - mid) / mid).abs();
            let target = match self.shown {
                Indicator::Listening => {
                    // Taller in the middle, each bar wobbling at its own pace.
                    let shape = 1.0 - 0.6 * c * c;
                    let wobble = 0.55 + 0.45 * (t * (6.0 + fi * 1.7) + fi * 2.3).sin();
                    self.level.powf(0.8) * shape * wobble
                }
                Indicator::Working => 0.12 + 0.30 * (0.5 + 0.5 * (t * 6.5 - fi * 0.55).sin()),
                _ => 0.0,
            };
            let rate = if target > self.bars[i] { 28.0 } else { 9.0 };
            self.bars[i] += (target - self.bars[i]) * (1.0 - (-dt * rate).exp());
        }
    }

    fn monitor() -> (RECT, f32) {
        unsafe {
            let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(monitor, &mut info);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            (info.rcWork, dx as f32 / 96.0)
        }
    }

    fn font(&mut self, scale: f32) -> HFONT {
        let height = -((13.0 * scale).round() as i32);
        if let Some((font, h)) = self.font {
            if h == height {
                return font;
            }
            unsafe {
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }
        let font = unsafe {
            CreateFontW(
                height, 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, FF_DONTCARE.0 as u32, w!("Segoe UI"),
            )
        };
        self.font = Some((font, height));
        font
    }

    fn render(&mut self) {
        let (work, scale) = *self.anchor.get_or_insert_with(Self::monitor);
        let px = |v: f32| (v * scale).round() as i32;

        // Size: a compact capsule for the waveform; wider for an error message.
        let error_text: Option<Vec<u16>> = match &self.shown {
            Indicator::Error(m) => Some(m.chars().take(70).collect::<String>().encode_utf16().collect()),
            _ => None,
        };
        let height = px(38.0);
        let text_x = px(20.0) + px(10.0) + px(10.0);
        let (width, text_extent) = match &error_text {
            Some(text) => unsafe {
                let font = self.font(scale);
                let dc = CreateCompatibleDC(None);
                let old = SelectObject(dc, HGDIOBJ(font.0));
                let mut extent = SIZE::default();
                let _ = GetTextExtentPoint32W(dc, text, &mut extent);
                SelectObject(dc, old);
                let _ = DeleteDC(dc);
                (text_x + extent.cx + px(20.0), Some(extent))
            },
            None => (px(124.0), None),
        };
        // Margin around the capsule for the soft shadow.
        let margin = px(10.0);
        let (cw, ch) = (width + 2 * margin, height + 2 * margin);
        if self.canvas.as_ref().is_none_or(|c| c.width != cw || c.height != ch) {
            self.canvas = Canvas::new(cw, ch);
        }
        let font = error_text.as_ref().map(|_| self.font(scale));
        let bars = self.bars;
        let shown = self.shown.clone();
        let t = (Instant::now() - self.start).as_secs_f32();
        let appear = self.appear;
        let hwnd = self.hwnd;
        let Some(canvas) = self.canvas.as_mut() else { return };
        let (w_, h_) = (cw as usize, ch as usize);

        // Geometry in canvas pixels.
        let (x0, y0) = (margin as f32, margin as f32);
        let (pw, ph) = (width as f32, height as f32);
        let radius = ph / 2.0;
        let capsule = |fx: f32, fy: f32| {
            let cx = fx.clamp(x0 + radius, x0 + pw - radius);
            ((fx - cx).powi(2) + (fy - (y0 + radius)).powi(2)).sqrt() - radius
        };
        let bar_w = 3.0 * scale;
        let gap = 3.4 * scale;
        let total = BARS as f32 * bar_w + (BARS - 1) as f32 * gap;
        let bars_x = x0 + (pw - total) / 2.0;
        let min_h = bar_w; // a dot when silent
        let max_h = ph - 14.0 * scale;
        let (grad_a, grad_b) = Palette::Brand.colors();
        let red = Palette::Recording.colors().0;

        // Straight-alpha color + alpha per pixel.
        let mut rgb = vec![[0f32; 3]; w_ * h_];
        let mut alpha = vec![0f32; w_ * h_];
        for y in 0..h_ {
            for x in 0..w_ {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let d = capsule(fx, fy);
                let i = y * w_ + x;
                // Soft drop shadow, a little heavier below.
                let shadow_d = capsule(fx, fy - 2.0 * scale);
                let shadow = (1.0 - shadow_d.max(0.0) / (8.0 * scale)).clamp(0.0, 1.0).powi(2) * 0.30;
                if d >= 0.5 {
                    alpha[i] = shadow;
                    continue;
                }
                let cover = (0.5 - d).clamp(0.0, 1.0);
                // Body: near-black with a faint top sheen.
                let sheen = (1.0 - (fy - y0) / ph).clamp(0.0, 1.0) * 12.0;
                let mut c = [15.0 + sheen, 15.0 + sheen, 19.0 + sheen];
                // Hairline border.
                let edge = (1.0 - (d + 0.8 * scale).abs() / (0.8 * scale)).clamp(0.0, 1.0) * 0.16;
                for k in 0..3 {
                    c[k] += (255.0 - c[k]) * edge;
                }
                if text_extent.is_none() {
                    let slot = ((fx - bars_x) / (bar_w + gap)).floor();
                    if slot >= 0.0 && (slot as usize) < BARS {
                        let b = slot as usize;
                        let cx = bars_x + slot * (bar_w + gap) + bar_w / 2.0;
                        let h = min_h + (max_h - min_h) * bars[b].clamp(0.0, 1.0);
                        let dy = ((fy - (y0 + ph / 2.0)).abs() - (h - bar_w) / 2.0).max(0.0);
                        let dist = ((fx - cx).powi(2) + dy * dy).sqrt() - bar_w / 2.0;
                        let on = (0.5 - dist).clamp(0.0, 1.0);
                        if on > 0.0 {
                            let color = match shown {
                                Indicator::Working => {
                                    // Brand gradient across the bars, shimmering.
                                    let p = b as f32 / (BARS - 1) as f32;
                                    let shimmer = 0.5 + 0.5 * (t * 4.0 - p * 5.0).sin();
                                    let mut g = [0f32; 3];
                                    for k in 0..3 {
                                        g[k] = grad_a[k] + (grad_b[k] - grad_a[k]) * p;
                                        g[k] += (255.0 - g[k]) * shimmer * 0.25;
                                    }
                                    g
                                }
                                _ => {
                                    // White, a bit dimmer when quiet.
                                    let v = 165.0 + 90.0 * (bars[b] * 2.5).min(1.0);
                                    [v, v, v]
                                }
                            };
                            for k in 0..3 {
                                c[k] = c[k] * (1.0 - on) + color[k] * on;
                            }
                        }
                    }
                } else {
                    // Error: a red dot before the message.
                    let (dx, dy) = (x0 + px(20.0) as f32 + 4.5 * scale, y0 + ph / 2.0);
                    let dd = ((fx - dx).powi(2) + (fy - dy).powi(2)).sqrt() - 4.5 * scale;
                    let on = (0.5 - dd).clamp(0.0, 1.0);
                    for k in 0..3 {
                        c[k] = c[k] * (1.0 - on) + red[k] * on;
                    }
                }
                // The body over its own shadow at the anti-aliased edge.
                let a = cover * 0.95;
                let out_a = a + shadow * (1.0 - a);
                for k in 0..3 {
                    rgb[i][k] = if out_a > 0.0 { c[k] * a / out_a } else { 0.0 };
                }
                alpha[i] = out_a;
            }
        }

        let pixels = canvas.pixels();
        for i in 0..w_ * h_ {
            let o = i * 4;
            pixels[o] = rgb[i][2] as u8;
            pixels[o + 1] = rgb[i][1] as u8;
            pixels[o + 2] = rgb[i][0] as u8;
            pixels[o + 3] = 255;
        }
        if let (Some(text), Some(extent), Some(font)) = (&error_text, text_extent, font) {
            unsafe {
                let old = SelectObject(canvas.dc, HGDIOBJ(font.0));
                SetBkMode(canvas.dc, TRANSPARENT);
                SetTextColor(canvas.dc, COLORREF(0x00F2F2F2));
                let _ = TextOutW(canvas.dc, margin + text_x, margin + (height - extent.cy) / 2, text);
                SelectObject(canvas.dc, old);
            }
        }
        // Premultiply (GDI text wrote straight into the color channels).
        let pixels = canvas.pixels();
        for i in 0..w_ * h_ {
            let o = i * 4;
            let a = alpha[i];
            for k in 0..3 {
                pixels[o + k] = (pixels[o + k] as f32 * a) as u8;
            }
            pixels[o + 3] = (a * 255.0) as u8;
        }

        // Fade + slide up on the way in, down on the way out.
        let ease = smoothstep(appear);
        let slide = ((1.0 - ease) * 12.0 * scale) as i32;
        let position = POINT {
            x: work.left + (work.right - work.left - cw) / 2,
            y: work.bottom - ch - px(48.0) + slide,
        };
        let size = SIZE { cx: cw, cy: ch };
        let source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (ease * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&position),
                Some(&size),
                Some(canvas.dc),
                Some(&source),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}
