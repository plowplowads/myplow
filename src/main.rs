//! Hitodama-style ambient desktop companion. No AI, no network.
//! A floating "dynamic island" with a procedural ghost flame, rendered on the
//! CPU into a per-pixel-alpha layered window. Ctrl+Alt+H or a click expands it
//! into a small control centre (dark mode, mute, volume down/up, quit).
//!
//! Run with `--mem` to append working-set / private-bytes samples to
//! `hitodama-mem.log` every 5 seconds.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::ffi::c_void;
use std::io::Write;
use std::mem::size_of;
use std::time::Instant;

use windows::core::{w, Error, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const W: i32 = 400;
const H: i32 = 140;
const BUTTONS: usize = 5;
// Defined locally: this constant lives in a feature I don't import, and without it
// the `match` arm below silently becomes a catch-all pattern.
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy, PartialEq)]
enum Action {
    None,
    Dark,
    Mute,
    VolDown,
    VolUp,
    Quit,
}

struct App {
    hwnd: HWND,
    mem_dc: HDC,
    bits: *mut u32,
    screen_x: i32,
    expanded: bool,
    t_expand: f32,
    hover: i32,
    tracking: bool,
    start: Instant,
    last: Instant,
    interval: u32,
    mem_log: bool,
    last_mem: Instant,
    logged_err: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Appends a line to hitodama-log.txt next to the exe (diagnostics only).
fn log(msg: &str) {
    let path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("hitodama-log.txt")))
        .unwrap_or_else(|| std::path::PathBuf::from("hitodama-log.txt"));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

// ---------------------------------------------------------------- math ----

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (pax, pay, bax, bay) = (px - ax, py - ay, bx - ax, by - ay);
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    let (dx, dy) = (pax - bax * h, pay - bay * h);
    (dx * dx + dy * dy).sqrt()
}

/// Source-over blend of a straight-alpha colour (0..255) onto a premultiplied BGRA pixel.
fn blend(p: &mut u32, r: f32, g: f32, b: f32, a: f32) {
    let a = a.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let d = *p;
    let da = ((d >> 24) & 255) as f32 / 255.0;
    let dr = ((d >> 16) & 255) as f32 / 255.0;
    let dg = ((d >> 8) & 255) as f32 / 255.0;
    let db = (d & 255) as f32 / 255.0;
    let k = 1.0 - a;
    let oa = a + da * k;
    let or = r / 255.0 * a + dr * k;
    let og = g / 255.0 * a + dg * k;
    let ob = b / 255.0 * a + db * k;
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    *p = (q(oa) << 24) | (q(or) << 16) | (q(og) << 8) | q(ob);
}

fn button_center(i: usize) -> (f32, f32) {
    (60.0 + 70.0 * i as f32, 84.0)
}

fn island_rect(es: f32) -> (f32, f32, f32, f32) {
    let w = lerp(96.0, 380.0, es);
    let h = lerp(44.0, 112.0, es);
    let l = (W as f32 - w) / 2.0;
    (l, 6.0, l + w, 6.0 + h)
}

fn icon_d(i: usize, dx: f32, dy: f32) -> f32 {
    match i {
        // Dark mode: circle outline with the right half filled.
        0 => {
            let l = (dx * dx + dy * dy).sqrt();
            let outline = (l - 7.0).abs() - 1.1;
            let half = if dx > 0.0 { l - 7.0 } else { 99.0 };
            outline.min(half)
        }
        // Speaker.
        1 => {
            let s = 1.1;
            (seg(dx, dy, -7.0, 0.0, -4.0, 0.0) - 2.2)
                .min(seg(dx, dy, -4.0, -3.0, 1.0, -7.0) - s)
                .min(seg(dx, dy, 1.0, -7.0, 1.0, 7.0) - s)
                .min(seg(dx, dy, 1.0, 7.0, -4.0, 3.0) - s)
                .min(seg(dx, dy, -4.0, 3.0, -4.0, -3.0) - s)
                .min(seg(dx, dy, 5.0, -3.0, 5.0, 3.0) - s)
        }
        // Minus.
        2 => seg(dx, dy, -7.0, 0.0, 7.0, 0.0) - 1.2,
        // Plus.
        3 => (seg(dx, dy, -7.0, 0.0, 7.0, 0.0)).min(seg(dx, dy, 0.0, -7.0, 0.0, 7.0)) - 1.2,
        // Quit (x).
        _ => (seg(dx, dy, -6.0, -6.0, 6.0, 6.0)).min(seg(dx, dy, -6.0, 6.0, 6.0, -6.0)) - 1.2,
    }
}

// ----------------------------------------------------------------- app ----

impl App {
    fn hit(&self, x: i32, y: i32) -> i32 {
        if !self.expanded || self.t_expand < 0.9 {
            return -1;
        }
        for i in 0..BUTTONS {
            let (bx, by) = button_center(i);
            let (dx, dy) = (x as f32 - bx, y as f32 - by);
            if dx * dx + dy * dy <= 16.0 * 16.0 {
                return i as i32;
            }
        }
        -1
    }

    fn inside_island(&self, x: i32, y: i32) -> bool {
        let es = self.t_expand * self.t_expand * (3.0 - 2.0 * self.t_expand);
        let (l, t, r, b) = island_rect(es);
        let (x, y) = (x as f32, y as f32);
        x >= l && x <= r && y >= t && y <= b
    }

    fn click(&mut self, x: i32, y: i32) -> Action {
        if !self.expanded {
            if self.inside_island(x, y) {
                self.expanded = true;
            }
            return Action::None;
        }
        match self.hit(x, y) {
            0 => Action::Dark,
            1 => Action::Mute,
            2 => Action::VolDown,
            3 => Action::VolUp,
            4 => Action::Quit,
            _ => {
                if self.inside_island(x, y) {
                    self.expanded = false;
                }
                Action::None
            }
        }
    }

    unsafe fn tick(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last).as_secs_f32().min(0.1);
        self.last = now;

        let target = if self.expanded { 1.0 } else { 0.0 };
        let animating = (self.t_expand - target).abs() > 0.001;
        if animating {
            let step = dt / 0.18;
            if self.t_expand < target {
                self.t_expand = (self.t_expand + step).min(target);
            } else {
                self.t_expand = (self.t_expand - step).max(target);
            }
        }

        self.render();
        self.present();

        // 60 fps while animating, 20 fps otherwise.
        let want = if animating { 16 } else { 50 };
        if want != self.interval {
            SetTimer(self.hwnd, 1, want, None);
            self.interval = want;
        }

        if self.mem_log && self.last_mem.elapsed().as_secs() >= 5 {
            self.last_mem = Instant::now();
            let mut c = PROCESS_MEMORY_COUNTERS::default();
            let cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            c.cb = cb;
            if GetProcessMemoryInfo(GetCurrentProcess(), &mut c, cb).is_ok() {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open("hitodama-mem.log")
                {
                    let _ = writeln!(
                        f,
                        "t={:>6.0}s working_set={:.1} MB pagefile={:.1} MB",
                        self.start.elapsed().as_secs_f32(),
                        c.WorkingSetSize as f64 / 1_048_576.0,
                        c.PagefileUsage as f64 / 1_048_576.0
                    );
                }
            }
        }
    }

    unsafe fn present(&mut self) {
        let pos = POINT { x: self.screen_x, y: 0 };
        let size = SIZE { cx: W, cy: H };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        if let Err(e) = UpdateLayeredWindow(
            self.hwnd,
            HDC::default(),
            Some(&pos as *const POINT),
            Some(&size as *const SIZE),
            self.mem_dc,
            Some(&src as *const POINT),
            COLORREF(0),
            Some(&blend as *const BLENDFUNCTION),
            ULW_ALPHA,
        ) {
            if !self.logged_err {
                self.logged_err = true;
                log(&format!("UpdateLayeredWindow failed: {e}"));
            }
        }
    }

    unsafe fn render(&mut self) {
        let buf = std::slice::from_raw_parts_mut(self.bits, (W * H) as usize);
        buf.fill(0);

        let t = self.start.elapsed().as_secs_f32();
        let e = self.t_expand;
        let es = e * e * (3.0 - 2.0 * e);
        let (l, tp, r, b) = island_rect(es);

        // --- island body (rounded-rect SDF) ---
        let rad = ((b - tp) / 2.0).min(24.0);
        let (cxi, cyi) = ((l + r) / 2.0, (tp + b) / 2.0);
        let (hw, hh) = ((r - l) / 2.0, (b - tp) / 2.0);
        for y in (tp as i32 - 2).max(0)..((b as i32) + 3).min(H) {
            for x in (l as i32 - 2).max(0)..((r as i32) + 3).min(W) {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let qx = (px - cxi).abs() - (hw - rad);
                let qy = (py - cyi).abs() - (hh - rad);
                let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt()
                    + qx.max(qy).min(0.0)
                    - rad;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend(&mut buf[(y * W + x) as usize], 14.0, 14.0, 22.0, 0.92 * cov);
                    // faint rim
                    let rim = (1.0 - (d + 1.0).abs()).clamp(0.0, 1.0) * 0.10 * cov;
                    blend(&mut buf[(y * W + x) as usize], 200.0, 215.0, 255.0, rim);
                }
            }
        }

        // --- flame ---
        let rr = lerp(15.0, 20.0, es) * (1.0 + 0.03 * (t * 2.0).sin());
        let cx = W as f32 / 2.0;
        let cy = tp + lerp(24.0, 30.0, es);
        let intensity = lerp(0.78, 1.0, es);
        let y0 = (cy - 2.0 * rr) as i32;
        let y1 = (cy + 1.2 * rr) as i32;
        let x0 = (cx - 2.0 * rr) as i32;
        let x1 = (cx + 2.0 * rr) as i32;
        for y in y0.max(0)..y1.min(H) {
            for x in x0.max(0)..x1.min(W) {
                let u = (x as f32 + 0.5 - cx) / rr;
                let v = (cy - (y as f32 + 0.5)) / rr;
                let s = (v + 0.6) / 1.8;
                let sway = (t * 2.6 + v * 2.5).sin() * 0.14 * s.clamp(0.0, 1.0);
                let (edge, width) = if s > 0.0 && s < 1.0 {
                    let wv = 1.7
                        * 0.62
                        * s.powf(0.45)
                        * (1.0 - s).powf(0.9)
                        * (1.0 + 0.06 * (t * 7.0 + v * 5.0).sin());
                    (wv - (u - sway).abs(), wv)
                } else {
                    let vc = v.clamp(-0.6, 1.2);
                    (-((u - sway) * (u - sway) + (v - vc) * (v - vc)).sqrt(), 0.05)
                };
                let core = (edge / width.max(0.05)).clamp(0.0, 1.0);
                let body = smoothstep(0.0, 0.08, edge);
                let outside = (-edge).max(0.0);
                let glow = (-outside * 6.0).exp() * 0.25;
                let a = body.max(glow) * intensity;
                if a > 0.003 {
                    let cr = lerp(70.0, 215.0, core);
                    let cg = lerp(120.0, 245.0, core);
                    let cb = lerp(255.0, 255.0, core);
                    blend(&mut buf[(y * W + x) as usize], cr, cg, cb, a);
                }
            }
        }

        // --- orbiting sakura petals ---
        for i in 0..3 {
            let ang = t * 0.9 + i as f32 * 2.094;
            let px = cx + ang.cos() * rr * 1.6;
            let py = cy - 0.2 * rr + ang.sin() * rr * 0.5;
            let depth = 0.55 + 0.45 * ang.sin();
            for y in (py as i32 - 3)..(py as i32 + 4) {
                for x in (px as i32 - 3)..(px as i32 + 4) {
                    if x < 0 || y < 0 || x >= W || y >= H {
                        continue;
                    }
                    let (dx, dy) = (x as f32 + 0.5 - px, y as f32 + 0.5 - py);
                    let d = (dx * dx + dy * dy).sqrt() - 2.0;
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    blend(&mut buf[(y * W + x) as usize], 255.0, 183.0, 197.0, 0.9 * cov * depth);
                }
            }
        }

        // --- control buttons ---
        if es > 0.02 {
            let fade = ((es - 0.3) / 0.7).clamp(0.0, 1.0);
            for i in 0..BUTTONS {
                let (bx, by) = button_center(i);
                let hovered = self.hover == i as i32;
                for y in (by as i32 - 17)..(by as i32 + 18) {
                    for x in (bx as i32 - 17)..(bx as i32 + 18) {
                        if x < 0 || y < 0 || x >= W || y >= H {
                            continue;
                        }
                        let (dx, dy) = (x as f32 + 0.5 - bx, y as f32 + 0.5 - by);
                        let ring = (dx * dx + dy * dy).sqrt() - 14.0;
                        let bg = (0.5 - ring).clamp(0.0, 1.0);
                        let bga = if hovered { 0.28 } else { 0.10 };
                        let p = &mut buf[(y * W + x) as usize];
                        blend(p, 255.0, 255.0, 255.0, bg * bga * fade);
                        let ic = (0.5 - icon_d(i, dx, dy)).clamp(0.0, 1.0);
                        blend(p, 235.0, 245.0, 255.0, ic * 0.92 * fade);
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------ Windows -----

fn lo(lp: LPARAM) -> i32 {
    (lp.0 & 0xFFFF) as u16 as i16 as i32
}
fn hi(lp: LPARAM) -> i32 {
    ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32
}

unsafe fn tap_key(vk: VIRTUAL_KEY) {
    keybd_event(vk.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
    keybd_event(vk.0 as u8, 0, KEYEVENTF_KEYUP, 0);
}

unsafe fn toggle_dark_mode() {
    let mut key = HKEY::default();
    if RegOpenKeyExW(
        HKEY_CURRENT_USER,
        w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
        0,
        KEY_READ | KEY_WRITE,
        &mut key,
    ) != ERROR_SUCCESS
    {
        return;
    }
    let mut val: u32 = 1;
    let mut size: u32 = 4;
    let _ = RegQueryValueExW(
        key,
        w!("AppsUseLightTheme"),
        None,
        None,
        Some(&mut val as *mut u32 as *mut u8),
        Some(&mut size as *mut u32),
    );
    let new: u32 = if val == 0 { 1 } else { 0 };
    let bytes = new.to_le_bytes();
    let _ = RegSetValueExW(key, w!("AppsUseLightTheme"), 0, REG_DWORD, Some(&bytes[..]));
    let _ = RegSetValueExW(key, w!("SystemUsesLightTheme"), 0, REG_DWORD, Some(&bytes[..]));
    let _ = RegCloseKey(key);

    let _ = SendMessageTimeoutW(
        HWND_BROADCAST,
        WM_SETTINGCHANGE,
        WPARAM(0),
        LPARAM(w!("ImmersiveColorSet").as_ptr() as isize),
        SMTO_ABORTIFHUNG,
        200,
        None,
    );
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let mut action = Action::None;
    match msg {
        WM_TIMER => {
            with_app(|a| a.tick());
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let (x, y) = (lo(lp), hi(lp));
            with_app(|a| {
                a.hover = a.hit(x, y);
                if !a.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    a.tracking = true;
                }
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            with_app(|a| {
                a.hover = -1;
                a.tracking = false;
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = (lo(lp), hi(lp));
            action = with_app(|a| a.click(x, y)).unwrap_or(Action::None);
        }
        WM_HOTKEY => {
            with_app(|a| a.expanded = !a.expanded);
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = UnregisterHotKey(hwnd, 1);
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }

    // Side effects happen outside the RefCell borrow, so any re-entrant
    // messages they cause cannot hit a borrowed App.
    match action {
        Action::Dark => toggle_dark_mode(),
        Action::Mute => tap_key(VK_VOLUME_MUTE),
        Action::VolDown => tap_key(VK_VOLUME_DOWN),
        Action::VolUp => tap_key(VK_VOLUME_UP),
        Action::Quit => {
            let _ = DestroyWindow(hwnd);
        }
        Action::None => {}
    }
    LRESULT(0)
}

unsafe fn run() -> Result<()> {
    log("run: start");
    let hmod = GetModuleHandleW(None)?;
    let hinst = HINSTANCE(hmod.0);
    let class = w!("HitodamaRs");

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW)?,
        lpszClassName: class,
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        return Err(Error::from_win32());
    }

    let screen_w = GetSystemMetrics(SM_CXSCREEN);
    let screen_x = (screen_w - W) / 2;

    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        class,
        w!("Hitodama"),
        WS_POPUP,
        screen_x,
        0,
        W,
        H,
        HWND::default(),
        HMENU::default(),
        hinst,
        None,
    )?;

    log("window created");
    // 32-bit top-down DIB we draw into and hand to UpdateLayeredWindow.
    let screen_dc = GetDC(HWND::default());
    let mem_dc = CreateCompatibleDC(screen_dc);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: W,
            biHeight: -H,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(
        mem_dc,
        &bmi,
        DIB_RGB_COLORS,
        &mut bits,
        HANDLE::default(),
        0,
    )?;
    SelectObject(mem_dc, HGDIOBJ(bmp.0));
    ReleaseDC(HWND::default(), screen_dc);

    let mem_log = std::env::args().any(|a| a == "--mem");
    let now = Instant::now();
    APP.with(|c| {
        *c.borrow_mut() = Some(App {
            hwnd,
            mem_dc,
            bits: bits as *mut u32,
            screen_x,
            expanded: false,
            t_expand: 0.0,
            hover: -1,
            tracking: false,
            start: now,
            last: now,
            interval: 50,
            mem_log,
            last_mem: now,
            logged_err: false,
        });
    });

    // Ctrl+Alt+H toggles the control centre. Failure (key already taken) is non-fatal.
    let _ = RegisterHotKey(hwnd, 1, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 0x48);

    SetTimer(hwnd, 1, 50, None);
    with_app(|a| a.tick());
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

    log("entering message loop");
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    let _ = DeleteObject(HGDIOBJ(bmp.0));
    let _ = DeleteDC(mem_dc);
    Ok(())
}

fn main() {
    std::panic::set_hook(Box::new(|info| log(&format!("PANIC: {info}"))));
    if let Err(e) = unsafe { run() } {
        log(&format!("run failed: {e}"));
    }
    log("exited");
}
