//! Yellowstone live in-game telemetry HUD (`FOXHUNT_HUD=1`, default MINI; F3 cycles Mini -> Expanded -> Off).
//!
//! Renders Yellowstone's dark-obsidian & amber-gold/electric-cyan telemetry dashboard
//! directly into an upload ring buffer and stamps it onto the presented swapchain backbuffer
//! via a single `CopyTextureRegion` (~0.01 ms GPU, <0.05 ms amortized CPU at 8 Hz).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes};

use crate::host::Host;
use crate::hostmem::{Place, Pool};

unsafe extern "system" {
    fn GetAsyncKeyState(vkey: i32) -> i16;
}

/// Virtual-key code for `F3` (cycles HUD: Mini -> Expanded -> Off -> Mini).
const VK_F3: i32 = 0x72;

/// Logical HUD dimensions (scaled 1x at <=1080p, 2x at 4K).
const HUD_W: u32 = 512;
const HUD_H: u32 = 238;
const MINI_H: u32 = 28;
const MARGIN: u32 = 16;
const HISTORY: usize = 180;
const REFRESH: Duration = Duration::from_millis(125);
const UPLOADS: usize = 6;
const RETIRE_AFTER: u64 = 64;
const TARGET_FPS: f64 = 60.0;

// Obsidian + Amber-Gold + Electric-Cyan palette (RGB).
const COL_BG_TOP: [u8; 3] = [13, 20, 32];
const COL_BG_BOT: [u8; 3] = [8, 12, 20];
const COL_BORDER: [u8; 3] = [36, 49, 70];
const COL_CARD: [u8; 3] = [16, 24, 38];
const COL_CARD_BORDER: [u8; 3] = [30, 45, 66];
const COL_WELL: [u8; 3] = [7, 11, 18];
const COL_WELL_BORDER: [u8; 3] = [26, 38, 56];
const COL_AMBER: [u8; 3] = [245, 158, 11];
const COL_CYAN: [u8; 3] = [56, 189, 248];
const COL_EMERALD: [u8; 3] = [34, 197, 94];
const COL_CORAL: [u8; 3] = [244, 63, 94];
const COL_TEXT: [u8; 3] = [236, 242, 250];
const COL_MUTED: [u8; 3] = [118, 138, 166];
const COL_TRACK: [u8; 3] = [26, 36, 54];
const COL_DARK: [u8; 3] = [10, 14, 22];

/// Telemetry HUD display modes.
pub const MODE_FULL: u8 = 0;
pub const MODE_MINI: u8 = 1;
pub const MODE_OFF: u8 = 2;

/// Display mode cycled with F3 (`MODE_MINI` -> `MODE_FULL` -> `MODE_OFF` -> `MODE_MINI`; `u8::MAX` = unread).
static MODE: AtomicU8 = AtomicU8::new(u8::MAX);
/// Edge-detection latch for the `F3` hotkey.
static F3_HELD: AtomicBool = AtomicBool::new(false);

fn current_mode() -> u8 {
    let m = MODE.load(Ordering::Relaxed);
    if m != u8::MAX {
        return m;
    }
    let init = match std::env::var("FOXHUNT_HUD") {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" => MODE_OFF,
            "full" | "expanded" | "2" => MODE_FULL,
            _ => MODE_MINI,
        },
        Err(_) => MODE_MINI,
    };
    let _ = MODE.compare_exchange(u8::MAX, init, Ordering::AcqRel, Ordering::Relaxed);
    MODE.load(Ordering::Relaxed)
}

fn mode_name(mode: u8) -> &'static str {
    match mode {
        MODE_FULL => "Expanded",
        MODE_MINI => "Mini",
        _ => "Off",
    }
}

/// Returns the current telemetry HUD mode (`MODE_FULL = 0`, `MODE_MINI = 1`, `MODE_OFF = 2`).
pub fn mode() -> u8 {
    current_mode()
}

/// Sets the telemetry HUD mode live (`MODE_FULL = 0`, `MODE_MINI = 1`, `MODE_OFF = 2`).
pub fn set_mode(mode: u8) {
    MODE.store(mode.min(MODE_OFF), Ordering::Release);
}

/// Per-second engine figures fed by `host`'s frame-rate meter (stored as f32 bits).
static BUSY_PCT: AtomicU32 = AtomicU32::new(0);
static SUBMIT_MS: AtomicU32 = AtomicU32::new(0);
static STALL_MS: AtomicU32 = AtomicU32::new(0);
static COPY_MB: AtomicU32 = AtomicU32::new(0);

static HUD: Mutex<Option<Overlay>> = Mutex::new(None);

/// Cycles the telemetry HUD: `Mini -> Expanded (Full) -> Off -> Mini` (bound to `F3`).
pub fn cycle_mode() -> u8 {
    let next = match current_mode() {
        MODE_MINI => MODE_FULL,
        MODE_FULL => MODE_OFF,
        _ => MODE_MINI,
    };
    MODE.store(next, Ordering::Release);
    next
}

/// Returns `true` when the active foreground window belongs to this game process.
fn process_is_foreground() -> bool {
    // SAFETY: plain Win32 foreground window query.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid == GetCurrentProcessId()
    }
}

/// Edge-triggered `F3` hotkey polling; called once per title frame even while the HUD is Off
/// so pressing `F3` can always re-enable it.
fn poll_f3_hotkey() {
    if !process_is_foreground() {
        F3_HELD.store(false, Ordering::Relaxed);
        return;
    }
    // SAFETY: plain Win32 key-state query.
    let down = (unsafe { GetAsyncKeyState(VK_F3) } & (0x8000u16 as i16)) != 0;
    let was_down = F3_HELD.swap(down, Ordering::Relaxed);
    if down && !was_down {
        let next = cycle_mode();
        tracing::info!(mode = mode_name(next), "Telemetry HUD mode cycled (F3)");
    }
}

/// Updates the per-second GPU/submission/upload counters from `host`'s frame meter.
pub(crate) fn second(busy_pct: f64, submit_ms: f64, stall_ms: f64, copy_mb: f64) {
    BUSY_PCT.store((busy_pct as f32).to_bits(), Ordering::Relaxed);
    SUBMIT_MS.store((submit_ms as f32).to_bits(), Ordering::Relaxed);
    STALL_MS.store((stall_ms as f32).to_bits(), Ordering::Relaxed);
    COPY_MB.store((copy_mb as f32).to_bits(), Ordering::Relaxed);
}

/// Called once per presented title frame to poll `F3` and record frametime telemetry.
pub(crate) fn frame() {
    poll_f3_hotkey();
    if current_mode() == MODE_OFF {
        return;
    }
    let mut guard = HUD.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(Overlay::new).frame();
}

/// Records the `CopyTextureRegion` that stamps the HUD onto `back` (which must be in `COPY_DEST`).
pub(crate) fn draw(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) {
    if current_mode() == MODE_OFF {
        return;
    }
    let mut guard = HUD.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(Overlay::new)
        .draw(host, list, back, (width, height), format);
}

fn scale(height: u32) -> u32 {
    if height >= 1800 { 2 } else { 1 }
}

fn pixel_bytes(format: DXGI_FORMAT) -> Option<u32> {
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_R10G10B10A2_UNORM => 4,
        DXGI_FORMAT_R16G16B16A16_FLOAT => 8,
        _ => return None,
    })
}

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32 - 127;
    let mant = bits & 0x007F_FFFF;
    if exp <= -15 {
        sign
    } else if exp >= 16 {
        sign | 0x7C00
    } else {
        sign | (((exp + 15) as u16) << 10) | ((mant >> 13) as u16)
    }
}

fn pack_rgb(format: DXGI_FORMAT, rgb: [u8; 3], out: &mut [u8]) {
    let [r, g, b] = rgb;
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => {
            out[0] = r;
            out[1] = g;
            out[2] = b;
            out[3] = 0xFF;
        }
        DXGI_FORMAT_B8G8R8A8_UNORM => {
            out[0] = b;
            out[1] = g;
            out[2] = r;
            out[3] = 0xFF;
        }
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            let r10 = (u32::from(r) * 1023 + 127) / 255;
            let g10 = (u32::from(g) * 1023 + 127) / 255;
            let b10 = (u32::from(b) * 1023 + 127) / 255;
            let packed = r10 | (g10 << 10) | (b10 << 20) | (3u32 << 30);
            out[..4].copy_from_slice(&packed.to_le_bytes());
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            let lin = |c: u8| {
                let x = f32::from(c) / 255.0;
                f32_to_f16(x * x)
            };
            out[0..2].copy_from_slice(&lin(r).to_le_bytes());
            out[2..4].copy_from_slice(&lin(g).to_le_bytes());
            out[4..6].copy_from_slice(&lin(b).to_le_bytes());
            out[6..8].copy_from_slice(&0x3C00u16.to_le_bytes());
        }
        _ => {}
    }
}

/// Crisp 5x7 pixel font supporting uppercase letters, digits, and punctuation.
#[rustfmt::skip]
const fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        b'1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        b'3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        b'4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        b'5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        b'6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        b'7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        b'8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        b'9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        b'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        b'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        b'C' => [0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111],
        b'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        b'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        b'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        b'G' => [0b01111, 0b10000, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        b'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        b'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        b'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        b'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        b'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        b'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        b'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        b'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        b'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        b'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        b'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        b'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        b'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        b'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        b'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        b'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        b'.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        b':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        b'/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        b'%' => [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
        b'+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        b'-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        b'(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        b')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        b'&' => [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
        b' ' => [0; 7],
        _ => [0b00000, 0b00000, 0b00100, 0b00000, 0b00100, 0b00000, 0b00000],
    }
}

/// Lightweight 2D RGB software canvas for crisp HUD rendering.
struct Canvas {
    w: usize,
    h: usize,
    rgb: Vec<[u8; 3]>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w: w as usize,
            h: h as usize,
            rgb: vec![COL_BG_BOT; (w * h) as usize],
        }
    }

    #[inline]
    fn set(&mut self, x: i32, y: i32, c: [u8; 3]) {
        if x >= 0 && y >= 0 && (x as usize) < self.w && (y as usize) < self.h {
            self.rgb[y as usize * self.w + x as usize] = c;
        }
    }

    #[inline]
    fn blend(&mut self, x: i32, y: i32, c: [u8; 3], alpha: u8) {
        if x < 0 || y < 0 || (x as usize) >= self.w || (y as usize) >= self.h {
            return;
        }
        let idx = y as usize * self.w + x as usize;
        let bg = self.rgb[idx];
        let a = u16::from(alpha);
        let inv = 255 - a;
        self.rgb[idx] = [
            ((u16::from(c[0]) * a + u16::from(bg[0]) * inv) / 255) as u8,
            ((u16::from(c[1]) * a + u16::from(bg[1]) * inv) / 255) as u8,
            ((u16::from(c[2]) * a + u16::from(bg[2]) * inv) / 255) as u8,
        ];
    }

    fn fill_vgrad(&mut self, x: i32, y: i32, w: i32, h: i32, top: [u8; 3], bot: [u8; 3]) {
        let denom = (h - 1).max(1);
        for dy in 0..h {
            let t = dy;
            let c = [
                (i32::from(top[0]) + (i32::from(bot[0]) - i32::from(top[0])) * t / denom) as u8,
                (i32::from(top[1]) + (i32::from(bot[1]) - i32::from(top[1])) * t / denom) as u8,
                (i32::from(top[2]) + (i32::from(bot[2]) - i32::from(top[2])) * t / denom) as u8,
            ];
            for dx in 0..w {
                self.set(x + dx, y + dy, c);
            }
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: [u8; 3]) {
        for dy in 0..h {
            for dx in 0..w {
                self.set(x + dx, y + dy, c);
            }
        }
    }

    /// Rounded rectangle with 2px clipped corners and a 1px crisp border.
    fn rounded_box(&mut self, x: i32, y: i32, w: i32, h: i32, fill: [u8; 3], border: [u8; 3]) {
        for dy in 0..h {
            for dx in 0..w {
                let corner = (dx == 0 || dx == w - 1) && (dy == 0 || dy == h - 1);
                if corner {
                    continue;
                }
                let is_edge = dx == 0
                    || dx == w - 1
                    || dy == 0
                    || dy == h - 1
                    || ((dx == 1 || dx == w - 2) && (dy == 1 || dy == h - 2));
                self.set(x + dx, y + dy, if is_edge { border } else { fill });
            }
        }
    }

    fn hline_dashed(&mut self, x0: i32, x1: i32, y: i32, c: [u8; 3], alpha: u8) {
        let mut x = x0;
        while x <= x1 {
            if ((x - x0) / 3) % 2 == 0 {
                self.blend(x, y, c, alpha);
            }
            x += 1;
        }
    }

    fn line_aa(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: [u8; 3]) {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let (mut x, mut y) = (x0, y0);
        loop {
            self.set(x, y, c);
            self.blend(x, y + 1, c, 90);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn circle(&mut self, cx: i32, cy: i32, r: i32, c: [u8; 3]) {
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r * r {
                    self.set(cx + dx, cy + dy, c);
                }
            }
        }
    }

    fn text(&mut self, x: i32, y: i32, s: &str, scale: i32, c: [u8; 3]) {
        let mut cx = x;
        for b in s.bytes() {
            let g = glyph(b.to_ascii_uppercase());
            for (row, &bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if (bits >> (4 - col)) & 1 != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                self.set(cx + col * scale + sx, y + row as i32 * scale + sy, c);
                            }
                        }
                    }
                }
            }
            cx += 6 * scale;
        }
    }

    fn text_right(&mut self, right_x: i32, y: i32, s: &str, scale: i32, c: [u8; 3]) {
        let w = (s.len() as i32) * 6 * scale - scale;
        self.text(right_x - w, y, s, scale, c);
    }

    fn progress_bar(&mut self, x: i32, y: i32, w: i32, h: i32, frac: f64, fill: [u8; 3]) {
        self.fill_rect(x, y, w, h, COL_TRACK);
        let filled = ((w as f64) * frac.clamp(0.0, 1.0)).round() as i32;
        if filled > 0 {
            self.fill_rect(x, y, filled, h, fill);
        }
    }

    fn encode(&self, format: DXGI_FORMAT, out_scale: u32, pitch: usize) -> Vec<u8> {
        let Some(pb) = pixel_bytes(format) else {
            return Vec::new();
        };
        let pb = pb as usize;
        let sc = out_scale as usize;
        let mut out = vec![0u8; pitch * self.h * sc];
        let mut pix = [0u8; 8];
        for y in 0..self.h {
            for x in 0..self.w {
                pack_rgb(format, self.rgb[y * self.w + x], &mut pix[..pb]);
                for sy in 0..sc {
                    let row = (y * sc + sy) * pitch;
                    for sx in 0..sc {
                        let at = row + (x * sc + sx) * pb;
                        out[at..at + pb].copy_from_slice(&pix[..pb]);
                    }
                }
            }
        }
        out
    }
}

/// Snapshot of live engine telemetry rendered by the HUD.
struct Snapshot {
    gpu_name: String,
    /// Real rendered engine FPS (always the true title frame rate).
    live_fps: f64,
    avg_fps: f64,
    low_1pct_fps: f64,
    /// Frame Generation telemetry (active when DLSS FG / FSR FG / MVFG / Streamline FG is running).
    fg_active: bool,
    fg_mult: u32,
    fg_label: &'static str,
    gen_fps: f64,
    output_fps: f64,
    frame_ms: f64,
    spike_ms: f64,
    stall_ms: f64,
    gpu_busy_pct: f64,
    draws_per_frame: f64,
    dropped_per_frame: f64,
    vram_used_gb: f64,
    vram_budget_gb: f64,
    vram_shared_gb: f64,
    ram_used_gb: f64,
    ram_total_gb: f64,
    ram_avail_gb: f64,
    submit_ms: f64,
    cpu_pct: f64,
    upl_mb_per_frame: f64,
    hw_rt_on: bool,
    pso_ready: u64,
    pso_waiting: u64,
    gpu_detile_on: bool,
    gpu_detile_gb: f64,
    streamed_tex_gb: f64,
    dlss_label: &'static str,
    history_ms: Vec<f32>,
}

fn target_fps() -> f64 {
    static TARGET: OnceLock<f64> = OnceLock::new();
    *TARGET.get_or_init(|| {
        std::env::var("FOXHUNT_FRAME_RATE")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|&f| (30.0..=240.0).contains(&f))
            .unwrap_or(TARGET_FPS)
    })
}

fn fps_color(fps: f64) -> [u8; 3] {
    let tgt = target_fps();
    if fps >= tgt * 0.90 {
        COL_EMERALD
    } else if fps >= 35.0 {
        COL_AMBER
    } else {
        COL_CORAL
    }
}

fn ms_color(ms: f64) -> [u8; 3] {
    let tgt = target_fps();
    if ms <= 1000.0 / (tgt * 0.90) {
        COL_EMERALD
    } else if ms <= 33.4 {
        COL_AMBER
    } else {
        COL_CORAL
    }
}

fn render_full(s: &Snapshot) -> Canvas {
    let mut c = Canvas::new(HUD_W, HUD_H);
    c.fill_vgrad(0, 0, HUD_W as i32, HUD_H as i32, COL_BG_TOP, COL_BG_BOT);
    // Crisp 1px outer border + 2px signature Foxhunt amber top rail.
    for x in 0..HUD_W as i32 {
        c.set(x, 0, COL_AMBER);
        c.set(x, 1, COL_AMBER);
        c.set(x, HUD_H as i32 - 1, COL_BORDER);
    }
    for y in 2..HUD_H as i32 {
        c.set(0, y, COL_BORDER);
        c.set(HUD_W as i32 - 1, y, COL_BORDER);
    }

    // ── Header Bar (y=7..23) ──────────────────────────────────────────────
    c.rounded_box(10, 7, 46, 14, COL_AMBER, COL_AMBER);
    c.text(15, 11, "YSTONE", 1, COL_DARK);
    c.text(64, 11, &s.gpu_name, 1, COL_CYAN);
    let badge_x = 64 + (s.gpu_name.len() as i32) * 6 + 8;
    let tech_str = if s.fg_active {
        format!("{} + {} {}X", s.dlss_label, s.fg_label, s.fg_mult)
    } else {
        s.dlss_label.to_owned()
    };
    c.text(badge_x, 11, &tech_str, 1, if s.fg_active { COL_AMBER } else { COL_MUTED });
    c.text(badge_x + (tech_str.len() as i32) * 6 + 10, 11, "F3:HIDE", 1, COL_MUTED);

    // Status pill top-right
    let (status_txt, status_col) = if s.dropped_per_frame >= 0.5 {
        ("PIPE DROP", COL_CORAL)
    } else if s.spike_ms > 55.0 {
        ("HITCH", COL_AMBER)
    } else {
        ("NOMINAL", COL_EMERALD)
    };
    let pill_w = (status_txt.len() as i32) * 6 + 20;
    let pill_x = HUD_W as i32 - 10 - pill_w;
    c.rounded_box(pill_x, 7, pill_w, 14, COL_WELL, status_col);
    c.circle(pill_x + 7, 14, 2, status_col);
    c.text(pill_x + 14, 11, status_txt, 1, status_col);

    // ── Hero Metrics Row (y=28..56) ───────────────────────────────────────
    if s.fg_active {
        let out_str = format!("{:>5.1}", s.output_fps.clamp(0.0, 999.9));
        c.text(10, 33, &out_str, 2, fps_color(s.output_fps));
        let unit_x = 10 + (out_str.len() as i32) * 12 + 4;
        c.text(unit_x, 31, "OUT", 1, COL_CYAN);
        c.text(unit_x, 41, "FPS", 1, COL_MUTED);

        let cols: [(&str, String, [u8; 3]); 5] = [
            ("REAL FPS", format!("{:.1}", s.live_fps.clamp(0.0, 999.9)), fps_color(s.live_fps)),
            ("GEN FPS", format!("+{:.1} {}X", s.gen_fps.clamp(0.0, 999.9), s.fg_mult), COL_CYAN),
            ("1% REAL", format!("{:.1}", s.low_1pct_fps.clamp(0.0, 999.9)), fps_color(s.low_1pct_fps)),
            ("REAL MS", format!("{:.1}MS", s.frame_ms.clamp(0.0, 999.9)), ms_color(s.frame_ms)),
            ("GPU STALL", format!("{:.1}MS", s.stall_ms.clamp(0.0, 999.9)), if s.stall_ms > 2.0 { COL_AMBER } else { COL_EMERALD }),
        ];
        for (i, (label, val, col)) in cols.iter().enumerate() {
            let cx = 112 + i as i32 * 78;
            c.text(cx, 30, label, 1, COL_MUTED);
            c.text(cx, 41, val, 1, *col);
        }
    } else {
        let fps_str = format!("{:>4.1}", s.live_fps.clamp(0.0, 999.9));
        c.text(12, 33, &fps_str, 2, fps_color(s.live_fps));
        c.text(12 + (fps_str.len() as i32) * 12 + 4, 40, "FPS", 1, COL_MUTED);

        let cols: [(&str, String, [u8; 3]); 5] = [
            ("AVG FPS", format!("{:.1}", s.avg_fps.clamp(0.0, 999.9)), fps_color(s.avg_fps)),
            ("1% LOW", format!("{:.1}", s.low_1pct_fps.clamp(0.0, 999.9)), fps_color(s.low_1pct_fps)),
            ("FRAME", format!("{:.1}MS", s.frame_ms.clamp(0.0, 999.9)), ms_color(s.frame_ms)),
            ("PEAK", format!("{:.0}MS", s.spike_ms.clamp(0.0, 9999.0)), ms_color(s.spike_ms)),
            ("GPU STALL", format!("{:.1}MS", s.stall_ms.clamp(0.0, 999.9)), if s.stall_ms > 2.0 { COL_AMBER } else { COL_EMERALD }),
        ];
        for (i, (label, val, col)) in cols.iter().enumerate() {
            let cx = 112 + i as i32 * 78;
            c.text(cx, 30, label, 1, COL_MUTED);
            c.text(cx, 41, val, 1, *col);
        }
    }

    // ── Live Frametime Telemetry Graph (y=58..124) ────────────────────────
    let (gx, gy, gw, gh) = (10, 58, HUD_W as i32 - 20, 66);
    c.rounded_box(gx, gy, gw, gh, COL_WELL, COL_WELL_BORDER);
    c.text(gx + 6, gy + 5, "FRAMETIME TELEMETRY (LIVE)", 1, COL_MUTED);

    let plot_x0 = gx + 6;
    let plot_x1 = gx + gw - 36;
    let plot_y0 = gy + 15;
    let plot_y1 = gy + gh - 5;
    let plot_h = (plot_y1 - plot_y0).max(1) as f64;
    let max_ms = 60.0f64;

    let y_for = |ms: f64| -> i32 {
        let norm = (ms / max_ms).clamp(0.0, 1.0);
        plot_y1 - (norm * plot_h).round() as i32
    };

    // Guide lines: 50ms (coral), 33.3ms (30fps amber), 22.2ms (45fps cyan), 16.6ms (60fps emerald target)
    for (ms, lbl, col) in [
        (50.0, Some("50MS"), COL_CORAL),
        (33.3, Some("33MS"), COL_AMBER),
        (22.2, None, COL_CYAN),
        (16.6, Some("16MS"), COL_EMERALD),
    ] {
        let ly = y_for(ms);
        c.hline_dashed(plot_x0, plot_x1, ly, col, if lbl.is_none() { 70 } else { 95 });
        if let Some(lbl) = lbl {
            c.text(plot_x1 + 4, (ly - 3).clamp(gy + 4, gy + gh - 9), lbl, 1, col);
        }
    }

    // Plot rolling frametime sparkline with smooth continuous area fill
    if s.history_ms.len() >= 2 {
        let n = s.history_ms.len();
        let span_x = (plot_x1 - plot_x0).max(1) as f64;
        let x_for = |idx: usize| -> i32 {
            plot_x0 + ((idx as f64 / (HISTORY - 1) as f64) * span_x).round() as i32
        };
        let start_slot = HISTORY.saturating_sub(n);
        let mut prev: Option<(i32, i32)> = None;
        for (i, &ms) in s.history_ms.iter().enumerate() {
            let px = x_for(start_slot + i);
            let py = y_for(f64::from(ms));
            let col = ms_color(f64::from(ms));
            if let Some((lx, ly)) = prev {
                let steps = (px - lx).max(1);
                for sx in lx..=px {
                    let t = (sx - lx) as f64 / steps as f64;
                    let sy = (ly as f64 + (py - ly) as f64 * t).round() as i32;
                    for fy in (sy + 1)..=plot_y1 {
                        let dist = (fy - sy) as f64 / (plot_y1 - sy).max(1) as f64;
                        let a = ((1.0 - dist) * 48.0) as u8;
                        c.blend(sx, fy, col, a);
                    }
                }
                c.line_aa(lx, ly, px, py, col);
            }
            prev = Some((px, py));
        }
        if let Some((hx, hy)) = prev {
            let hc = ms_color(f64::from(*s.history_ms.last().unwrap_or(&16.7)));
            c.circle(hx, hy, 2, hc);
        }
    }

    // ── 2x3 Telemetry Module Cards (y=130..230) ───────────────────────────
    let card_w = 158;
    let card_h = 46;
    let gap = 9;
    let row1_y = 130;
    let row2_y = row1_y + card_h + 7;

    // Card 1: GPU PIPELINE
    let c1x = 10;
    c.rounded_box(c1x, row1_y, card_w, card_h, COL_CARD, COL_CARD_BORDER);
    c.text(c1x + 7, row1_y + 6, "GPU PIPELINE", 1, COL_CYAN);
    let busy_col = if s.gpu_busy_pct >= 80.0 {
        COL_EMERALD
    } else if s.gpu_busy_pct >= 55.0 {
        COL_AMBER
    } else {
        COL_CORAL
    };
    c.text(c1x + 7, row1_y + 18, &format!("{:.0}% BUSY", s.gpu_busy_pct.clamp(0.0, 100.0)), 1, busy_col);
    c.text(c1x + 7, row1_y + 32, &format!("DRAWS {:.0}", s.draws_per_frame), 1, COL_TEXT);
    c.text_right(
        c1x + card_w - 7,
        row1_y + 32,
        &format!("DROP {:.0}", s.dropped_per_frame),
        1,
        if s.dropped_per_frame >= 0.5 { COL_CORAL } else { COL_MUTED },
    );

    // Card 2: VRAM LOCAL
    let c2x = c1x + card_w + gap;
    c.rounded_box(c2x, row1_y, card_w, card_h, COL_CARD, COL_CARD_BORDER);
    c.text(c2x + 7, row1_y + 6, "VRAM LOCAL", 1, COL_CYAN);
    let vram_col = if s.vram_used_gb <= 14.5 {
        COL_EMERALD
    } else if s.vram_used_gb <= 16.0 {
        COL_AMBER
    } else {
        COL_CORAL
    };
    c.text(c2x + 7, row1_y + 17, &format!("{:.1}/{:.1}G", s.vram_used_gb, s.vram_budget_gb), 1, vram_col);
    c.text_right(c2x + card_w - 7, row1_y + 17, &format!("SHRD {:.1}G", s.vram_shared_gb), 1, COL_MUTED);
    c.text(c2x + 7, row1_y + 28, &format!("TEX {:.1}G", s.streamed_tex_gb), 1, COL_TEXT);
    let vram_free = (s.vram_budget_gb - s.vram_used_gb).max(0.0);
    c.text_right(c2x + card_w - 7, row1_y + 28, &format!("FREE {:.1}G", vram_free), 1, COL_MUTED);
    c.progress_bar(c2x + 7, row1_y + 39, card_w - 14, 3, s.vram_used_gb / s.vram_budget_gb.max(0.1), vram_col);

    // Card 3: DXR 1.1 RT & GPU DETILE / PSOS
    let c3x = c2x + card_w + gap;
    c.rounded_box(c3x, row1_y, card_w, card_h, COL_CARD, COL_CARD_BORDER);
    c.text(c3x + 7, row1_y + 6, "RT CORES & DETILE", 1, COL_AMBER);
    c.text(
        c3x + 7,
        row1_y + 18,
        if s.hw_rt_on { "DXR 1.1 RT" } else { "SW BVH" },
        1,
        if s.hw_rt_on { COL_EMERALD } else { COL_MUTED },
    );
    c.text_right(
        c3x + card_w - 7,
        row1_y + 18,
        &if s.pso_waiting > 0 {
            format!("PSO +{}", s.pso_waiting)
        } else {
            format!("PSO {}", s.pso_ready)
        },
        1,
        if s.pso_waiting > 0 { COL_AMBER } else { COL_EMERALD },
    );
    let detile_txt = if s.gpu_detile_on {
        format!("HYBRID {:.1}G", s.gpu_detile_gb)
    } else {
        "CPU DETILE".to_owned()
    };
    c.text(
        c3x + 7,
        row1_y + 32,
        &detile_txt,
        1,
        if s.gpu_detile_on { COL_CYAN } else { COL_AMBER },
    );

    // Card 4: CPU & SUBMIT
    c.rounded_box(c1x, row2_y, card_w, card_h, COL_CARD, COL_CARD_BORDER);
    c.text(c1x + 7, row2_y + 6, "CPU & SUBMIT", 1, COL_CYAN);
    c.text_right(c1x + card_w - 7, row2_y + 6, &format!("CPU {:.0}%", s.cpu_pct.clamp(0.0, 100.0)), 1, COL_TEXT);
    let sub_col = if s.submit_ms <= 8.0 {
        COL_EMERALD
    } else if s.submit_ms <= 14.0 {
        COL_AMBER
    } else {
        COL_CORAL
    };
    c.text(c1x + 7, row2_y + 18, &format!("SUB {:.1}MS", s.submit_ms), 1, sub_col);
    c.text(c1x + 7, row2_y + 32, &format!("UPL {:.0}M/F", s.upl_mb_per_frame), 1, COL_TEXT);

    // Card 5: SYSTEM RAM
    c.rounded_box(c2x, row2_y, card_w, card_h, COL_CARD, COL_CARD_BORDER);
    c.text(c2x + 7, row2_y + 6, "SYSTEM RAM", 1, COL_CYAN);
    let ram_col = if s.ram_used_gb <= 18.0 {
        COL_EMERALD
    } else if s.ram_used_gb <= 28.0 {
        COL_AMBER
    } else {
        COL_CORAL
    };
    c.text(c2x + 7, row2_y + 17, &format!("{:.1}/{:.0}G", s.ram_used_gb, s.ram_total_gb), 1, ram_col);
    c.text(c2x + 7, row2_y + 28, &format!("AVAIL {:.1}G", s.ram_avail_gb), 1, COL_TEXT);
    c.progress_bar(c2x + 7, row2_y + 39, card_w - 14, 3, s.ram_used_gb / s.ram_total_gb.max(1.0), ram_col);

    // Card 6: TARGET FPS (dynamic from FOXHUNT_FRAME_RATE, default 60)
    let tgt_fps = target_fps();
    let cmp_fps = if s.fg_active { s.output_fps } else { s.live_fps };
    c.rounded_box(c3x, row2_y, card_w, card_h, COL_CARD, COL_CARD_BORDER);
    let tgt_hdr = if s.fg_active {
        format!("{:.0} FPS TARGET (OUT)", tgt_fps)
    } else {
        format!("{:.0} FPS TARGET", tgt_fps)
    };
    c.text(c3x + 7, row2_y + 6, &tgt_hdr, 1, COL_AMBER);
    let pct = (cmp_fps / tgt_fps * 100.0).clamp(0.0, 200.0);
    let delta = cmp_fps - tgt_fps;
    let tgt_col = fps_color(cmp_fps);
    c.text(c3x + 7, row2_y + 19, &format!("{:.0}%", pct), 1, tgt_col);
    c.text_right(c3x + card_w - 7, row2_y + 19, &format!("{:+.1} FPS", delta), 1, tgt_col);
    c.progress_bar(c3x + 7, row2_y + 34, card_w - 14, 5, cmp_fps / tgt_fps, tgt_col);

    c
}

fn render_mini(s: &Snapshot) -> Canvas {
    let mut c = Canvas::new(HUD_W, MINI_H);
    c.fill_vgrad(0, 0, HUD_W as i32, MINI_H as i32, COL_BG_TOP, COL_BG_BOT);
    for x in 0..HUD_W as i32 {
        c.set(x, 0, COL_AMBER);
        c.set(x, 1, COL_AMBER);
        c.set(x, MINI_H as i32 - 1, COL_BORDER);
    }
    for y in 2..MINI_H as i32 {
        c.set(0, y, COL_BORDER);
        c.set(HUD_W as i32 - 1, y, COL_BORDER);
    }
    c.rounded_box(8, 7, 44, 14, COL_AMBER, COL_AMBER);
    c.text(12, 11, "YSTONE", 1, COL_DARK);
    if s.fg_active {
        c.text(60, 11, &format!("{:>5.1} FPS", s.output_fps.clamp(0.0, 999.9)), 1, fps_color(s.output_fps));
        c.text(122, 11, &format!("REAL:{:>5.1}", s.live_fps.clamp(0.0, 999.9)), 1, fps_color(s.live_fps));
        c.text(190, 11, &format!("GEN:+{:>5.1}", s.gen_fps.clamp(0.0, 999.9)), 1, COL_CYAN);
        c.text(258, 11, &format!("{}X", s.fg_mult), 1, COL_AMBER);
        c.text(278, 11, &format!("{:>4.1}MS", s.frame_ms.clamp(0.0, 999.9)), 1, ms_color(s.frame_ms));
        c.text(324, 11, &format!("VRAM {:.1}G", s.vram_used_gb), 1, COL_TEXT);
    } else {
        c.text(60, 11, &format!("{:>5.1} FPS", s.live_fps.clamp(0.0, 999.9)), 1, fps_color(s.live_fps));
        c.text(122, 11, &format!("1%:{:>4.1}", s.low_1pct_fps.clamp(0.0, 999.9)), 1, fps_color(s.low_1pct_fps));
        c.text(174, 11, &format!("{:>4.1}MS", s.frame_ms.clamp(0.0, 999.9)), 1, ms_color(s.frame_ms));
        c.text(220, 11, &format!("VRAM {:.1}G", s.vram_used_gb), 1, COL_CYAN);
        c.text(290, 11, &format!("RAM {:.1}G", s.ram_used_gb), 1, COL_TEXT);
        c.text(354, 11, s.dlss_label, 1, COL_MUTED);
    }
    c.text_right(HUD_W as i32 - 10, 11, "F3:EXPAND", 1, COL_MUTED);
    c
}

struct Buffers {
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    turn: usize,
}

// SAFETY: mapped upload buffers written only under HUD mutex; rotated across 4 slots.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, scale: u32) -> Option<Self> {
        let pb = pixel_bytes(format)?;
        let pitch = (HUD_W * scale * pb).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(HUD_H * scale);
        let uploads = (0..UPLOADS)
            .map(|_| host.upload_buffer(Pool::Diagnostics, bytes))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            format,
            scale,
            pitch,
            uploads,
            turn: 0,
        })
    }

    fn write(&mut self, canvas: &Canvas) {
        let encoded = canvas.encode(self.format, self.scale, self.pitch as usize);
        if encoded.is_empty() {
            return;
        }
        self.turn = (self.turn + 1) % UPLOADS;
        // SAFETY: slot rotated across 4 updates (~500 ms), GPU done reading it.
        unsafe {
            std::ptr::copy_nonoverlapping(
                encoded.as_ptr(),
                self.uploads[self.turn].1,
                encoded.len(),
            );
        }
    }
}

fn process_cpu_100ns() -> u64 {
    let mut c = Default::default();
    let mut e = Default::default();
    let mut k = Default::default();
    let mut u = Default::default();
    // SAFETY: plain query for current process CPU times.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } == 0 {
        return 0;
    }
    let to_u64 = |ft: windows_sys::Win32::Foundation::FILETIME| {
        (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
    };
    to_u64(k) + to_u64(u)
}

fn system_ram_gb() -> (f64, f64) {
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: plain system memory query.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (64.0, 0.0);
    }
    let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
    (gb(m.ullTotalPhys), gb(m.ullAvailPhys))
}

struct Overlay {
    last_frame: Instant,
    last_refresh: Instant,
    frames_in_window: u32,
    history_ms: VecDeque<f32>,
    prev_draws: u64,
    prev_dropped: u64,
    prev_fg_generated: u64,
    fg_gen_ratio_ema: f64,
    prev_cpu_100ns: u64,
    prev_cpu_at: Instant,
    cpu_pct: f64,
    gpu_name: Option<String>,
    last_mode: u8,
    needs_paint: bool,
    buffers: Option<Buffers>,
    failed: bool,
    retired: Vec<(u64, Buffers)>,
    draws: u64,
    cached_snapshot: Option<Snapshot>,
}

impl Overlay {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            last_frame: now,
            last_refresh: now,
            frames_in_window: 0,
            history_ms: VecDeque::with_capacity(HISTORY + 1),
            prev_draws: crate::draw::drawn(),
            prev_dropped: crate::draw::dropped_now(),
            prev_fg_generated: 0,
            fg_gen_ratio_ema: 0.0,
            prev_cpu_100ns: process_cpu_100ns(),
            prev_cpu_at: now,
            cpu_pct: 0.0,
            gpu_name: None,
            last_mode: u8::MAX,
            needs_paint: true,
            buffers: None,
            failed: false,
            retired: Vec::new(),
            draws: 0,
            cached_snapshot: None,
        }
    }

    fn frame(&mut self) {
        let now = Instant::now();
        let dt_ms = (now - self.last_frame).as_secs_f64() * 1000.0;
        self.last_frame = now;
        if dt_ms > 0.1 && dt_ms < 2000.0 {
            if self.history_ms.len() >= HISTORY {
                self.history_ms.pop_front();
            }
            self.history_ms.push_back(dt_ms as f32);
        }
        self.frames_in_window += 1;
        let mode = current_mode();
        if mode != self.last_mode {
            self.last_mode = mode;
            self.needs_paint = true;
        }
        if now - self.last_refresh >= REFRESH {
            self.needs_paint = true;
        }
    }

    fn build_snapshot(&mut self, host: &Host) -> Snapshot {
        let now = Instant::now();
        let elapsed = (now - self.last_refresh).as_secs_f64().max(0.001);
        let frames = f64::from(self.frames_in_window.max(1));
        self.frames_in_window = 0;
        self.last_refresh = now;

        let cur_draws = crate::draw::drawn();
        let cur_dropped = crate::draw::dropped_now();
        let draws_per_frame = cur_draws.saturating_sub(self.prev_draws) as f64 / frames;
        let dropped_per_frame = cur_dropped.saturating_sub(self.prev_dropped) as f64 / frames;
        self.prev_draws = cur_draws;
        self.prev_dropped = cur_dropped;

        let gpu_busy_pct = f64::from(f32::from_bits(BUSY_PCT.load(Ordering::Relaxed))).clamp(0.0, 100.0);
        let submit_ms = f64::from(f32::from_bits(SUBMIT_MS.load(Ordering::Relaxed))).max(0.0);
        let stall_ms = f64::from(f32::from_bits(STALL_MS.load(Ordering::Relaxed))).max(0.0);
        let upl_mb = f64::from(f32::from_bits(COPY_MB.load(Ordering::Relaxed))).max(0.0);

        let (avg_ms, low_1pct_fps, spike_ms, recent_ms) = if self.history_ms.is_empty() {
            (elapsed * 1000.0 / frames, 0.0, 0.0, elapsed * 1000.0 / frames)
        } else {
            let sum: f64 = self.history_ms.iter().map(|&v| f64::from(v)).sum();
            let avg = sum / self.history_ms.len() as f64;
            let mut sorted: Vec<f32> = self.history_ms.iter().copied().collect();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let p99_idx = ((sorted.len() as f64 * 0.99).floor() as usize).min(sorted.len() - 1);
            let p99_ms = f64::from(sorted[p99_idx]).max(0.1);
            let peak = f64::from(*sorted.last().unwrap_or(&0.0));
            let tail_n = self.history_ms.len().min(12);
            let recent: f64 = self.history_ms.iter().rev().take(tail_n).map(|&v| f64::from(v)).sum::<f64>()
                / tail_n as f64;
            (avg, 1000.0 / p99_ms, peak, recent)
        };
        let live_fps = 1000.0 / recent_ms.max(0.1);
        let avg_fps = 1000.0 / avg_ms.max(0.1);

        let cpu_dt = (now - self.prev_cpu_at).as_secs_f64();
        if cpu_dt >= 0.5 {
            let cpu_now = process_cpu_100ns();
            let cores = std::thread::available_parallelism().map_or(16.0, |n| n.get() as f64);
            let cpu_sec = cpu_now.saturating_sub(self.prev_cpu_100ns) as f64 * 1e-7;
            self.cpu_pct = (cpu_sec / (cpu_dt * cores) * 100.0).clamp(0.0, 100.0);
            self.prev_cpu_100ns = cpu_now;
            self.prev_cpu_at = now;
        }

        let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
        let [budget, used, _, shared] = host.video_memory().unwrap_or_default();
        let ram_used_gb = gb(crate::host::private_resident());
        let (ram_total_gb, ram_avail_gb) = system_ram_gb();
        let [made, loaded, _making, waiting] = crate::pipeline::host_counts();
        let (_, detile_bytes) = crate::gpu_detile::stats();
        let tex_bytes: u64 = crate::hostmem::now()
            .largest(Place::Card)
            .into_iter()
            .filter(|(p, _)| matches!(p, Pool::Textures | Pool::Streamed))
            .map(|(_, b)| b)
            .sum();
        let gpu_name = self
            .gpu_name
            .get_or_insert_with(|| host.adapter_short_name())
            .clone();
        let dlss_label = if crate::dlss::on() {
            match crate::dlss::upscaler() {
                crate::dlss::DLSS => "DLSS 4",
                crate::dlss::FSR => "FSR",
                crate::dlss::DITTO => "DITTO",
                _ => "NATIVE",
            }
        } else {
            "NATIVE"
        };

        let (fg_active, fg_mult, fg_label, gen_fps, output_fps) =
            if let Some((label, mult, total_gen)) = crate::dlssfg::hud_info() {
                let nominal_extra = f64::from(mult.saturating_sub(1));
                let ratio = if total_gen > 0 && self.prev_fg_generated > 0 {
                    let delta_gen = total_gen.saturating_sub(self.prev_fg_generated) as f64;
                    let inst_ratio = (delta_gen / frames).clamp(0.0, nominal_extra);
                    if self.fg_gen_ratio_ema <= 0.01 {
                        self.fg_gen_ratio_ema = inst_ratio;
                    } else {
                        self.fg_gen_ratio_ema = self.fg_gen_ratio_ema * 0.75 + inst_ratio * 0.25;
                    }
                    self.fg_gen_ratio_ema
                } else {
                    self.fg_gen_ratio_ema = nominal_extra;
                    nominal_extra
                };
                self.prev_fg_generated = total_gen;
                let g_fps = live_fps * ratio;
                (true, mult, label, g_fps, live_fps + g_fps)
            } else {
                self.prev_fg_generated = 0;
                self.fg_gen_ratio_ema = 0.0;
                (false, 1, "", 0.0, live_fps)
            };

        Snapshot {
            gpu_name,
            live_fps,
            avg_fps,
            low_1pct_fps,
            fg_active,
            fg_mult,
            fg_label,
            gen_fps,
            output_fps,
            frame_ms: recent_ms,
            spike_ms,
            stall_ms,
            gpu_busy_pct,
            draws_per_frame,
            dropped_per_frame,
            vram_used_gb: gb(used),
            vram_budget_gb: gb(budget),
            vram_shared_gb: gb(shared),
            ram_used_gb,
            ram_total_gb,
            ram_avail_gb,
            submit_ms,
            cpu_pct: self.cpu_pct,
            upl_mb_per_frame: upl_mb,
            hw_rt_on: crate::bvh::hooked(),
            pso_ready: made + loaded,
            pso_waiting: waiting,
            gpu_detile_on: crate::gpu_detile::on(),
            gpu_detile_gb: gb(detile_bytes),
            streamed_tex_gb: gb(tex_bytes),
            dlss_label,
            history_ms: self.history_ms.iter().copied().collect(),
        }
    }

    fn draw(
        &mut self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        if self.failed {
            return;
        }
        let mode = current_mode();
        if mode == MODE_OFF {
            return;
        }
        if mode != self.last_mode {
            self.last_mode = mode;
            self.needs_paint = true;
        }
        self.draws += 1;
        let now = self.draws;
        self.retired.retain(|(at, _)| now < at + RETIRE_AFTER);
        let sc = scale(height);
        if self
            .buffers
            .as_ref()
            .is_none_or(|b| (b.format, b.scale) != (format, sc))
        {
            if let Some(buffers) = self.buffers.take() {
                self.retired.push((self.draws, buffers));
            }
            if pixel_bytes(format).is_none() {
                tracing::warn!(format = format.0, "Foxhunt HUD cannot draw into this display format: not shown");
                self.failed = true;
                return;
            }
            self.buffers = Buffers::new(host, format, sc);
            if self.buffers.is_none() {
                tracing::warn!(format = format.0, "could not allocate Foxhunt HUD upload buffers: not shown");
                self.failed = true;
                return;
            }
            self.needs_paint = true;
        }
        if self.needs_paint || self.cached_snapshot.is_none() {
            let snap = self.build_snapshot(host);
            let canvas = if mode == MODE_MINI {
                render_mini(&snap)
            } else {
                render_full(&snap)
            };
            if let Some(buffers) = &mut self.buffers {
                buffers.write(&canvas);
            }
            self.cached_snapshot = Some(snap);
            self.needs_paint = false;
        }
        let Some(buffers) = &self.buffers else {
            return;
        };
        let logical_h = if mode == MODE_MINI { MINI_H } else { HUD_H };
        let ow = HUD_W * sc;
        let oh = logical_h * sc;
        if ow >= width || oh >= height {
            return;
        }
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: upload resource lives in `buffers` through submission.
            pResource: unsafe { std::mem::transmute_copy(&buffers.uploads[buffers.turn].0) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: ow,
                        Height: oh,
                        Depth: 1,
                        RowPitch: buffers.pitch,
                    },
                },
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: backbuffer lives through submission.
            pResource: unsafe { std::mem::transmute_copy(back) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let part = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: ow.min(width),
            bottom: oh.min(height),
            back: 1,
        };
        let pad = MARGIN * sc;
        let x = if crate::overlay::corner_shown() {
            width.saturating_sub(ow + pad)
        } else {
            pad.min(width.saturating_sub(ow))
        };
        let y = pad.min(height.saturating_sub(oh));
        // SAFETY: destination is in COPY_DEST during presentation.
        unsafe {
            list.CopyTextureRegion(&to, x, y, 0, &from, Some(&part));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(fg_active: bool, fg_mult: u32) -> Snapshot {
        let mut hist = Vec::with_capacity(HISTORY);
        for i in 0..HISTORY {
            let base = 14.6 + (i as f32 * 0.25).sin() * 1.2;
            let ms = if i == 110 { 24.5 } else if i == 155 { 19.2 } else { base };
            hist.push(ms);
        }
        let real = 68.5;
        let gen_fps = if fg_active { real * f64::from(fg_mult - 1) } else { 0.0 };
        Snapshot {
            gpu_name: "RTX 5090".to_owned(),
            live_fps: real,
            avg_fps: 67.8,
            low_1pct_fps: 58.2,
            fg_active,
            fg_mult: if fg_active { fg_mult } else { 1 },
            fg_label: if fg_active { "DLSS FG" } else { "" },
            gen_fps,
            output_fps: real + gen_fps,
            frame_ms: 14.6,
            spike_ms: 24.5,
            stall_ms: 0.1,
            gpu_busy_pct: 96.0,
            draws_per_frame: 3920.0,
            dropped_per_frame: 0.0,
            vram_used_gb: 12.6,
            vram_budget_gb: 30.7,
            vram_shared_gb: 0.1,
            ram_used_gb: 11.4,
            ram_total_gb: 64.0,
            ram_avail_gb: 44.2,
            submit_ms: 1.5,
            cpu_pct: 22.0,
            upl_mb_per_frame: 0.4,
            hw_rt_on: true,
            pso_ready: 4222,
            pso_waiting: 0,
            gpu_detile_on: true,
            gpu_detile_gb: 3.8,
            streamed_tex_gb: 4.5,
            dlss_label: "DLSS 4",
            history_ms: hist,
        }
    }

    #[test]
    fn foxhunt_hud_renders_all_formats_and_modes_cleanly() {
        for (fg_on, mult) in [(false, 1), (true, 2), (true, 3), (true, 4)] {
            let snap = sample_snapshot(fg_on, mult);
            let full = render_full(&snap);
            assert_eq!(full.w, HUD_W as usize);
            assert_eq!(full.h, HUD_H as usize);
            for fmt in [
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_FORMAT_R10G10B10A2_UNORM,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            ] {
                let pb = pixel_bytes(fmt).unwrap() as usize;
                let pitch = (HUD_W as usize * pb).next_multiple_of(256);
                let encoded = full.encode(fmt, 1, pitch);
                assert_eq!(encoded.len(), pitch * HUD_H as usize);
            }
            let mini = render_mini(&snap);
            assert_eq!(mini.w, HUD_W as usize);
            assert_eq!(mini.h, MINI_H as usize);
        }
    }

    #[test]
    fn f3_cycle_starts_mini_then_expanded_then_off_then_mini() {
        MODE.store(u8::MAX, Ordering::Release);
        assert_eq!(mode(), MODE_MINI);
        assert_eq!(cycle_mode(), MODE_FULL);
        assert_eq!(mode(), MODE_FULL);
        assert_eq!(cycle_mode(), MODE_OFF);
        assert_eq!(mode(), MODE_OFF);
        assert_eq!(cycle_mode(), MODE_MINI);
        assert_eq!(mode(), MODE_MINI);
    }
}
