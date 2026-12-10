//! FoxHunt Native Pre-Title Cinematic Intro (`FOXHUNT_INTRO=1`, default ON).
//!
//! Plays the 12-second FoxHunt animated Vice sunset + contracting copper reticle
//! + staggered 10-facet low-poly Fox reveal + metallic `FOXHUNT` wordmark +
//! synthesized stereo 48 kHz soundtrack directly on the host D3D12 swapchain
//! BEFORE the title's Rockstar intro video begins.
//!
//! - Runs natively at full swapchain resolution (up to 4K @ 120 FPS) in a single
//!   analytical HLSL shader (`vs_5_0` + `ps_5_0`) with zero texture assets.
//! - Synthesizes the exact 12-second stereo score in pure Rust and plays it via
//!   `winmm.dll` (`PlaySoundW` with `SND_MEMORY | SND_ASYNC`) in lockstep with
//!   the visual animation.
//! - Press `Space`, `Enter`, or `Escape` (after 0.5 s) to skip cleanly into the
//!   title; set `FOXHUNT_INTRO=0` or `FOXHUNT_SKIP_INTRO=1` to bypass.

use std::collections::HashMap;
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::host::{Host, compile, transition};

type PlaySoundWFn = unsafe extern "system" fn(*const u8, usize, u32) -> i32;
type GetAsyncKeyStateFn = unsafe extern "system" fn(i32) -> i16;

/// Dynamically resolves `winmm.dll!PlaySoundW` without a static `/DELAYLOAD:winmm.dll`
/// import thunk (which faults inside `__delayLoadHelper2` after the title loader runs).
fn resolve_play_sound_w() -> Option<PlaySoundWFn> {
    static FN: OnceLock<Option<PlaySoundWFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let hmod = LoadLibraryW(windows::core::w!("winmm.dll")).ok()?;
        let proc = GetProcAddress(hmod, windows::core::s!("PlaySoundW"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, PlaySoundWFn>(proc))
    })
}

/// Dynamically resolves `user32.dll!GetAsyncKeyState` without static import thunks.
fn resolve_get_async_key_state() -> Option<GetAsyncKeyStateFn> {
    static FN: OnceLock<Option<GetAsyncKeyStateFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let hmod = LoadLibraryW(windows::core::w!("user32.dll")).ok()?;
        let proc = GetProcAddress(hmod, windows::core::s!("GetAsyncKeyState"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, GetAsyncKeyStateFn>(proc))
    })
}

const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;
const SND_MEMORY: u32 = 0x0004;

/// Whether the pre-title FoxHunt intro plays (`FOXHUNT_INTRO`, default ON;
/// disabled by `FOXHUNT_INTRO=0` or `FOXHUNT_SKIP_INTRO=1`).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var("FOXHUNT_SKIP_INTRO")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "on"))
        {
            return false;
        }
        std::env::var("FOXHUNT_INTRO")
            .map(|v| !matches!(v.trim(), "0" | "false" | "off"))
            .unwrap_or(true)
    })
}

/// Full-fidelity HLSL port of the FoxHunt cinematic pre-title intro & seamless
/// fullscreen shader-compilation loading screen (1280x720 logical coordinate
/// space, scaled analytically to native 4K/any resolution).
const INTRO_HLSL: &str = r#"
#define RS "RootFlags(0), RootConstants(num32BitConstants=8, b0)"

cbuffer Params : register(b0) {
    float Time;      // continuous clock (drives live water/palms/embers/sheen)
    float Width;
    float Height;
    float LinearOut; // 1.0 for R16G16B16A16_FLOAT HDR swapchains, 0.0 for UNORM sRGB
    float FadeOut;   // 0.0 = visible, 0.0..1.0 = seamless fade to black into Rockstar logo
    float BarAlpha;  // 0.0 = hidden (warm cache), 0.0..1.0 = copper shader-compile progress bar
    float Progress;  // 0.0..1.0 smoothed pipeline completion progress
    float PctInt;    // 0..100 integer percentage for crisp SDF readout
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

[RootSignature(RS)]
VsOut vs_main(uint vid : SV_VertexID) {
    VsOut o;
    float x = float((vid << 1) & 2);
    float y = float(vid & 2);
    o.pos = float4(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = float2(x, y);
    return o;
}

float clamp01(float v) { return saturate(v); }
float sm(float v) { v = saturate(v); return v * v * (3.0 - 2.0 * v); }
float hash11(float n) { return frac(sin(n * 127.1 + 311.7) * 43758.5453); }
float hash21(float2 p) { return frac(sin(dot(p, float2(127.1, 311.7))) * 43758.5453); }

float sdSegment(float2 p, float2 a, float2 b) {
    float2 pa = p - a, ba = b - a;
    float h = saturate(dot(pa, ba) / max(dot(ba, ba), 1e-6));
    return length(pa - ba * h);
}

float sdBox(float2 p, float2 b) {
    float2 d = abs(p) - b;
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
}

// Signed distance to triangle (negative inside)
float sdTri(float2 p, float2 p0, float2 p1, float2 p2) {
    float2 e0 = p1 - p0, e1 = p2 - p1, e2 = p0 - p2;
    float2 v0 = p - p0,  v1 = p - p1,  v2 = p - p2;
    float2 pq0 = v0 - e0 * saturate(dot(v0, e0) / max(dot(e0, e0), 1e-6));
    float2 pq1 = v1 - e1 * saturate(dot(v1, e1) / max(dot(e1, e1), 1e-6));
    float2 pq2 = v2 - e2 * saturate(dot(v2, e2) / max(dot(e2, e2), 1e-6));
    float s = sign(e0.x * e2.y - e0.y * e2.x);
    float2 d = min(min(
        float2(dot(pq0, pq0), s * (v0.x * e0.y - v0.y * e0.x)),
        float2(dot(pq1, pq1), s * (v1.x * e1.y - v1.y * e1.x))),
        float2(dot(pq2, pq2), s * (v2.x * e2.y - v2.y * e2.x)));
    return -sqrt(d.x) * sign(d.y);
}

float sdQuad(float2 p, float2 a, float2 b, float2 c, float2 d) {
    return min(sdTri(p, a, b, c), sdTri(p, a, c, d));
}

float sdQuadBezier(float2 p, float2 a, float2 b, float2 c) {
    float best = 1e9;
    float2 prev = a;
    [unroll]
    for (int i = 1; i <= 6; i++) {
        float t = float(i) / 6.0;
        float2 q = (1.0 - t) * (1.0 - t) * a + 2.0 * (1.0 - t) * t * b + t * t * c;
        best = min(best, sdSegment(p, prev, q));
        prev = q;
    }
    return best;
}

float palmMask(float2 p, float px, float py, float sc, float t) {
    float2 local = (p - float2(px, py)) / sc;
    if (abs(local.x) > 165.0 || local.y < -390.0 || local.y > 30.0) return 0.0;
    float2 a = float2(0.0, 0.0);
    float2 b = float2(-23.0, -120.0);
    float2 top = float2(22.0, -240.0);
    float m = smoothstep(6.2, 4.4, sdQuadBezier(local, a, b, top));

    float2 rel = local - top;
    float rotBase = sin(t * 0.6 + px) * 0.018;
    [loop]
    for (int i = 0; i < 8; i++) {
        float ang = float(i) * 0.78539816 + rotBase;
        float cs = cos(-ang), sn = sin(-ang);
        float2 r = float2(rel.x * cs - rel.y * sn, rel.x * sn + rel.y * cs);
        if (r.x >= -2.0 && r.x <= 128.0) {
            float u = saturate(r.x / 125.0);
            // Upper curve: quadratic (0,0)->(48,-32)->(125,12)
            float yTop = 2.0 * (1.0 - u) * u * (-32.0) + u * u * 12.0;
            // Lower curve: quadratic (0,8)->(55,0)->(125,12)
            float yBot = (1.0 - u) * (1.0 - u) * 8.0 + u * u * 12.0;
            float mid = 0.5 * (yTop + yBot);
            float hw = max(0.5 * abs(yBot - yTop), 1.5);
            m = max(m, smoothstep(hw + 1.5, hw - 0.5, abs(r.y - mid)));
            // Frond hanging leaflets (j = 1..9)
            float cell = floor(r.x / 11.0);
            if (cell >= 1.0 && cell <= 9.0 && r.y >= yTop && r.y <= yBot + (26.0 - cell)) {
                float lx = r.x - cell * 11.0;
                float lh = max(26.0 - cell, 4.0);
                float tip = (r.y - yBot) / lh;
                if (tip >= 0.0 && tip <= 1.0) {
                    float w = (1.0 - tip) * 6.5;
                    float cx = tip * 14.0 + 3.0;
                    m = max(m, smoothstep(w + 1.0, w - 0.8, abs(lx - cx)));
                }
            }
        }
    }
    return m;
}

// Crisp analytical SDF for uppercase bold letters: F O X H U N T
// Coordinate space: centered on glyph, half-width ~ 0.36, half-height = 0.50
float sdGlyph(int ch, float2 p) {
    float sw = 0.115; // thick Arial Black stroke half-width
    if (ch == 0) { // F
        float v = sdBox(p - float2(-0.22, 0.0), float2(sw, 0.50));
        float t = sdBox(p - float2(0.03, -0.39), float2(0.35, sw));
        float m = sdBox(p - float2(-0.02, -0.02), float2(0.28, sw * 0.92));
        return min(v, min(t, m));
    } else if (ch == 1) { // O
        float2 q = p * float2(1.06, 1.0);
        float outer = length(max(abs(q) - float2(0.06, 0.14), 0.0)) - 0.36;
        float inner = length(max(abs(q) - float2(0.04, 0.12), 0.0)) - 0.15;
        return max(outer, -inner);
    } else if (ch == 2) { // X
        float d1 = sdSegment(p, float2(-0.28, -0.44), float2(0.28, 0.44)) - sw;
        float d2 = sdSegment(p, float2(0.28, -0.44), float2(-0.28, 0.44)) - sw;
        return max(min(d1, d2), abs(p.y) - 0.50);
    } else if (ch == 3) { // H
        float l = sdBox(p - float2(-0.25, 0.0), float2(sw, 0.50));
        float r = sdBox(p - float2(0.25, 0.0), float2(sw, 0.50));
        float m = sdBox(p - float2(0.0, -0.02), float2(0.25, sw * 0.92));
        return min(min(l, r), m);
    } else if (ch == 4) { // U
        float l = sdBox(p - float2(-0.24, -0.10), float2(sw, 0.40));
        float r = sdBox(p - float2(0.24, -0.10), float2(sw, 0.40));
        float2 b = p - float2(0.0, 0.15);
        float arc = abs(length(b * float2(1.0, 1.0)) - 0.24) - sw;
        arc = max(arc, -b.y);
        return min(min(l, r), arc);
    } else if (ch == 5) { // N
        float l = sdBox(p - float2(-0.25, 0.0), float2(sw, 0.50));
        float r = sdBox(p - float2(0.25, 0.0), float2(sw, 0.50));
        float d = sdSegment(p, float2(-0.23, -0.42), float2(0.23, 0.42)) - sw * 0.95;
        d = max(d, abs(p.y) - 0.50);
        return min(min(l, r), d);
    } else { // T (6)
        float t = sdBox(p - float2(0.0, -0.39), float2(0.36, sw));
        float v = sdBox(p - float2(0.0, 0.02), float2(sw, 0.48));
        return min(t, v);
    }
}

float sdWordmark(float2 p, float t) {
    // Wordmark baseline at (640, 485), glyph height ~ 82px (matching 108px CSS cap height)
    float h = 84.0;
    float space = 10.0 + (1.0 - sm((t - 4.0) / 2.0)) * 8.0;
    float gw = 68.0;
    float stepX = gw + space;
    float totalW = 6.0 * stepX;
    float x0 = 640.0 - totalW * 0.5;
    float cy = 456.0;

    int letters[7] = { 0, 1, 2, 3, 4, 5, 6 }; // F O X H U N T
    float best = 1e9;
    [unroll]
    for (int i = 0; i < 7; i++) {
        float cx = x0 + float(i) * stepX;
        float2 lp = (p - float2(cx, cy)) / h;
        if (abs(lp.x) < 0.75 && abs(lp.y) < 0.85) {
            best = min(best, sdGlyph(letters[i], lp) * h);
        }
    }
    return best;
}

float sdDigit(int d, float2 p) {
    // Crisp geometric 7-segment-inspired SDF digits in [-0.34..0.34] x [-0.5..0.5]
    float w = 0.28;
    float h = 0.44;
    float th = 0.068;
    float best = 1e9;
    // Bitmask: 0=top, 1=topL, 2=topR, 3=mid, 4=botL, 5=botR, 6=bot
    int masks[10] = { 119, 36, 93, 109, 46, 107, 123, 37, 127, 111 };
    int m = masks[clamp(d, 0, 9)];
    if ((m & 1)  != 0) best = min(best, sdSegment(p, float2(-w, -h), float2( w, -h)) - th);
    if ((m & 2)  != 0) best = min(best, sdSegment(p, float2(-w, -h), float2(-w,  0)) - th);
    if ((m & 4)  != 0) best = min(best, sdSegment(p, float2( w, -h), float2( w,  0)) - th);
    if ((m & 8)  != 0) best = min(best, sdSegment(p, float2(-w,  0), float2( w,  0)) - th);
    if ((m & 16) != 0) best = min(best, sdSegment(p, float2(-w,  0), float2(-w,  h)) - th);
    if ((m & 32) != 0) best = min(best, sdSegment(p, float2( w,  0), float2( w,  h)) - th);
    if ((m & 64) != 0) best = min(best, sdSegment(p, float2(-w,  h), float2( w,  h)) - th);
    return best;
}

float sdPercent(float2 p) {
    float s = sdSegment(p, float2(-0.24, 0.42), float2(0.24, -0.42)) - 0.055;
    float c1 = abs(length(p - float2(-0.20, -0.26)) - 0.11) - 0.045;
    float c2 = abs(length(p - float2( 0.20,  0.26)) - 0.11) - 0.045;
    return min(s, min(c1, c2));
}

float sdPctReadout(float2 p, float pctVal) {
    int pct = clamp((int)(pctVal + 0.5), 0, 100);
    float h = 13.0;
    float stepX = 11.5;
    float cy = 558.0;
    int count = (pct >= 100) ? 4 : ((pct >= 10) ? 3 : 2);
    float x0 = 640.0 - float(count - 1) * stepX * 0.5;
    float best = 1e9;
    int idx = 0;
    if (pct >= 100) {
        best = min(best, sdDigit(1, (p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
        idx++;
        best = min(best, sdDigit(0, (p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
        idx++;
        best = min(best, sdDigit(0, (p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
        idx++;
    } else if (pct >= 10) {
        best = min(best, sdDigit(pct / 10, (p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
        idx++;
        best = min(best, sdDigit(pct % 10, (p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
        idx++;
    } else {
        best = min(best, sdDigit(pct, (p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
        idx++;
    }
    best = min(best, sdPercent((p - float2(x0 + float(idx) * stepX, cy)) / h) * h);
    return best;
}

float3 renderScene(float2 p, float t) {
    // 1. 5-stop Vice twilight sky gradient (0..550)
    float sy = saturate(p.y / 550.0);
    float3 s0 = float3(0.020, 0.027, 0.055); // #05070e
    float3 s1 = float3(0.082, 0.071, 0.118); // #15121e
    float3 s2 = float3(0.278, 0.137, 0.169); // #47232b
    float3 s3 = float3(0.627, 0.282, 0.188); // #a04830
    float3 s4 = float3(0.859, 0.494, 0.294); // #db7e4b
    float3 col;
    if (sy < 0.38)      col = lerp(s0, s1, sy / 0.38);
    else if (sy < 0.70) col = lerp(s1, s2, (sy - 0.38) / 0.32);
    else if (sy < 0.90) col = lerp(s2, s3, (sy - 0.70) / 0.20);
    else                col = lerp(s3, s4, (sy - 0.90) / 0.10);

    // 2. Radial solar bloom around (670, 455), r=15..450
    float sunDist = length(p - float2(670.0, 455.0));
    float bloom = saturate(1.0 - (sunDist - 15.0) / 435.0);
    col = lerp(col, float3(1.0, 0.549, 0.255), bloom * bloom * 0.23);

    // 3. Twilight stars (upper sky 0..280)
    if (p.y < 285.0) {
        float2 cell = floor(p / float2(18.0, 14.0));
        float r = hash21(cell + 40.0);
        if (r > 0.91) {
            float2 sc = (cell + float2(hash21(cell + 17.0), hash21(cell + 91.0))) * float2(18.0, 14.0);
            float d = length((p - sc) * float2(0.8, 1.4));
            float tw = 0.7 + 0.3 * sin(t * 2.5 + r * 60.0);
            col += float3(0.922, 0.820, 0.784) * smoothstep(1.3, 0.0, d) * (0.28 * tw) * (1.0 - p.y / 285.0);
        }
    }

    // 4. Burnt-copper sun disc at (670, 457), r=90
    float disc = smoothstep(91.0, 89.2, length(p - float2(670.0, 457.0)));
    col = lerp(col, float3(0.741, 0.341, 0.239), disc); // #bd573d

    // 5. 60-tower skyline (y <= 493) with warm amber & cool steel windows
    if (p.y <= 493.0) {
        float bi = floor((p.x + 20.0) / 23.0);
        float bx = bi * 23.0 - 20.0;
        float bw = 19.0 + (bi - floor(bi / 7.0) * 7.0);
        float bh = 15.0 + hash11(bi + 12.0) * 120.0;
        float lx = p.x - bx;
        float ly = p.y - (493.0 - bh);
        if (bi >= 0.0 && bi < 60.0 && lx >= 0.0 && lx <= bw && ly >= 0.0) {
            bool oddB = (fmod(bi, 2.0) >= 1.0);
            col = oddB ? float3(0.098, 0.082, 0.118) : float3(0.125, 0.094, 0.125);
            if (ly >= 7.0 && ly < bh - 7.0 && lx >= 3.0 && lx < 16.0) {
                float wy = floor((ly - 7.0) / 11.0);
                float wx = floor((lx - 3.0) / 7.0);
                float fx = fmod(lx - 3.0, 7.0);
                float fy = fmod(ly - 7.0, 11.0);
                if (fx < 3.0 && fy < 2.0 && hash11(bi * 100.0 + (7.0 + wy * 11.0) + (3.0 + wx * 7.0)) > 0.65) {
                    bool amber = (fmod(bi, 4.0) >= 1.0);
                    float3 wc = amber ? float3(0.780, 0.506, 0.282) : float3(0.584, 0.663, 0.722);
                    col = lerp(col, wc, amber ? 0.24 : 0.36);
                }
            }
        }
    } else {
        // 6. Water gradient (#432931 -> #070b12) + drifting shimmers + solar reflection column
        float wt = saturate((p.y - 493.0) / 227.0);
        col = lerp(float3(0.263, 0.161, 0.192), float3(0.027, 0.043, 0.071), wt);

        float row = floor((p.y - 493.0) / 1.22);
        float drift = (fmod(row, 2.0) >= 1.0) ? 12.0 : -9.0;
        float rx = fmod(hash11(row + 70.0) * 1280.0 + t * drift + 12800.0, 1280.0);
        float rw = 15.0 + hash11(row + 800.0) * 100.0;
        float dx = abs(p.x - rx);
        dx = min(dx, 1280.0 - dx);
        if (dx < rw * 0.5) {
            bool bright = (fmod(row, 4.0) < 1.0);
            float3 rc = bright ? float3(0.933, 0.529, 0.267) : float3(0.914, 0.573, 0.275);
            col = lerp(col, rc, bright ? 0.21 : 0.09);
        }

        // Solar reflection column
        float colX = 670.0 + sin(row * 49.0 + t) * (8.0 + row * 0.95);
        float colW = 10.0 + row * 0.30;
        float rcMask = smoothstep(colW, colW * 0.2, abs(p.x - colX));
        col = lerp(col, float3(0.933, 0.529, 0.267), rcMask * 0.22);
    }

    // 7. Four swaying palm silhouettes (2 left, 2 right)
    float pm = 0.0;
    pm = max(pm, palmMask(p, 65.0,   758.0, 2.05, t));
    pm = max(pm, palmMask(p, 210.0,  755.0, 1.30, t));
    pm = max(pm, palmMask(p, 1230.0, 760.0, 2.35, t));
    pm = max(pm, palmMask(p, 1100.0, 750.0, 1.20, t));
    col = lerp(col, float3(0.027, 0.035, 0.047), pm);

    // 8. Dark coastal foreground banks
    float bankL = smoothstep(1.5, -0.5, min(
        sdTri(p, float2(0, 680), float2(100, 660), float2(0, 720)),
        min(sdTri(p, float2(100, 660), float2(220, 703), float2(0, 720)),
            sdTri(p, float2(220, 703), float2(330, 720), float2(0, 720)))));
    float bankR = smoothstep(1.5, -0.5, min(
        sdTri(p, float2(1280, 650), float2(1170, 675), float2(1280, 720)),
        sdTri(p, float2(1170, 675), float2(1050, 720), float2(1280, 720))));
    col = lerp(col, float3(0.024, 0.031, 0.043), max(bankL, bankR));

    // 9. Cinematic radial vignette around (640, 330), r=80..700
    float vd = length(p - float2(640.0, 330.0));
    float vig = saturate((vd - 80.0) / 620.0);
    col = lerp(col, float3(0.008, 0.012, 0.024), lerp(0.06, 0.86, vig * vig));

    return col;
}

[RootSignature(RS)]
float4 ps_main(VsOut i) : SV_Target {
    float tLive = max(Time, 0.0);
    float t = min(tLive, 9.2);
    float fadeVis = 1.0 - sm(FadeOut);
    // Aspect-correct 16:9 letterbox/pillarbox mapping into 1280x720 logical canvas
    float targetAspect = 16.0 / 9.0;
    float viewAspect = Width / max(Height, 1.0);
    float2 uv = i.uv;
    if (viewAspect > targetAspect) {
        float scale = viewAspect / targetAspect;
        uv.x = (uv.x - 0.5) * scale + 0.5;
    } else {
        float scale = targetAspect / viewAspect;
        uv.y = (uv.y - 0.5) * scale + 0.5;
    }
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
        return float4(0.0, 0.0, 0.0, 1.0);
    }
    float2 p = uv * float2(1280.0, 720.0);

    // Master scene fade: 0..1.7s in, smooth FadeOut to black into Rockstar logo
    float sceneAlpha = sm(tLive / 1.7) * fadeVis;
    float3 col = renderScene(p, tLive) * sceneAlpha;

    // 1. Contracting copper targeting reticle (0.7..4.5s) around (640, 310)
    float retAlpha = sm((tLive - 0.7) / 0.7) * (1.0 - sm((tLive - 3.4) / 1.1)) * 0.60 * fadeVis;
    if (retAlpha > 0.001) {
        float2 rp = p - float2(640.0, 310.0);
        float r = 165.0 - 50.0 * sm(t / 3.2);
        float2 ap = abs(rp);
        float b1 = sdSegment(ap, float2(r, r - 28.0), float2(r, r));
        float b2 = sdSegment(ap, float2(r - 28.0, r), float2(r, r));
        float brk = smoothstep(1.8, 0.6, min(b1, b2));

        // Dashed circle at r * 0.8
        float cr = r * 0.8;
        float cd = abs(length(rp) - cr);
        float ang = atan2(rp.y, rp.x) + 3.14159265;
        float arcLen = ang * cr;
        float dash = step(fmod(arcLen, 11.0), 2.8);
        float ring = smoothstep(1.6, 0.5, cd) * dash;
        col = lerp(col, float3(0.949, 0.643, 0.404), max(brk, ring) * retAlpha);
    }

    // 2. Faceted Low-Poly Fox Emblem Assembly (3.1s+) centered at (640, 303)
    float rev = sm((t - 3.1) / 1.4);
    float foxAlpha = rev * fadeVis;
    if (foxAlpha > 0.001) {
        float breath = sin(tLive * 1.4) * 0.004;
        float sc = 0.91 + 0.09 * rev + 0.025 * sm((t - 4.0) / 5.0) + breath;
        float2 fp = (p - float2(640.0, 303.0)) / sc;

        // Soft copper shadow bloom behind fox emblem
        float halo = exp(-dot(fp, fp) / 16000.0) * 0.30 * foxAlpha;
        col += float3(1.0, 0.455, 0.235) * halo;

        float3 shades[5] = {
            float3(1.000, 0.808, 0.580), // #ffce94
            float3(0.953, 0.576, 0.314), // #f39350
            float3(0.847, 0.380, 0.196), // #d86132
            float3(0.639, 0.239, 0.157), // #a33d28
            float3(0.965, 0.725, 0.475)  // #f6b979
        };

        // Evaluate all 10 staggered sliding facets in exact HTML order
        float f0 = sm((t - 3.1 - 0.000) / 0.85);
        float2 q0 = fp - float2((1.0 - f0) * -18.0, -12.0 * (1.0 - f0));
        col = lerp(col, shades[0], smoothstep(1.0, -0.5, sdTri(q0, float2(-105,-115), float2(-91,16), float2(-49,-50))) * foxAlpha * f0);

        float f1 = sm((t - 3.1 - 0.045) / 0.85);
        float2 q1 = fp - float2((1.0 - f1) * 18.0, -12.0 * (1.0 - f1));
        col = lerp(col, shades[1], smoothstep(1.0, -0.5, sdTri(q1, float2(-105,-115), float2(-49,-50), float2(-18,-47))) * foxAlpha * f1);

        float f2 = sm((t - 3.1 - 0.090) / 0.85);
        float2 q2 = fp - float2((1.0 - f2) * -18.0, -12.0 * (1.0 - f2));
        col = lerp(col, shades[2], smoothstep(1.0, -0.5, sdTri(q2, float2(105,-115), float2(91,16), float2(49,-50))) * foxAlpha * f2);

        float f3 = sm((t - 3.1 - 0.135) / 0.85);
        float2 q3 = fp - float2((1.0 - f3) * 18.0, -12.0 * (1.0 - f3));
        col = lerp(col, shades[3], smoothstep(1.0, -0.5, sdTri(q3, float2(105,-115), float2(49,-50), float2(18,-47))) * foxAlpha * f3);

        float f4 = sm((t - 3.1 - 0.180) / 0.85);
        float2 q4 = fp - float2((1.0 - f4) * -18.0, -12.0 * (1.0 - f4));
        col = lerp(col, shades[1], smoothstep(1.0, -0.5, sdQuad(q4, float2(-91,16), float2(-49,-50), float2(0,-4), float2(-43,42))) * foxAlpha * f4);

        float f5 = sm((t - 3.1 - 0.225) / 0.85);
        float2 q5 = fp - float2((1.0 - f5) * 18.0, -12.0 * (1.0 - f5));
        col = lerp(col, shades[2], smoothstep(1.0, -0.5, sdQuad(q5, float2(91,16), float2(49,-50), float2(0,-4), float2(43,42))) * foxAlpha * f5);

        float f6 = sm((t - 3.1 - 0.270) / 0.85);
        float2 q6 = fp - float2((1.0 - f6) * -18.0, -12.0 * (1.0 - f6));
        col = lerp(col, shades[0], smoothstep(1.0, -0.5, sdQuad(q6, float2(-49,-50), float2(0,-67), float2(49,-50), float2(0,-4))) * foxAlpha * f6);

        float f7 = sm((t - 3.1 - 0.315) / 0.85);
        float2 q7 = fp - float2((1.0 - f7) * 18.0, -12.0 * (1.0 - f7));
        col = lerp(col, shades[3], smoothstep(1.0, -0.5, sdQuad(q7, float2(-91,16), float2(-43,42), float2(0,103), float2(-71,52))) * foxAlpha * f7);

        float f8 = sm((t - 3.1 - 0.360) / 0.85);
        float2 q8 = fp - float2((1.0 - f8) * -18.0, -12.0 * (1.0 - f8));
        col = lerp(col, shades[1], smoothstep(1.0, -0.5, sdQuad(q8, float2(91,16), float2(43,42), float2(0,103), float2(71,52))) * foxAlpha * f8);

        float f9 = sm((t - 3.1 - 0.405) / 0.85);
        float2 q9 = fp - float2((1.0 - f9) * 18.0, -12.0 * (1.0 - f9));
        col = lerp(col, shades[4], smoothstep(1.0, -0.5, sdQuad(q9, float2(-43,42), float2(0,-4), float2(43,42), float2(0,103))) * foxAlpha * f9);

        // Dark eye sockets, glowing amber eyes, and nose
        float eL = smoothstep(1.0, -0.5, sdTri(fp, float2(-77,3), float2(-28,15), float2(-38,34)));
        float eR = smoothstep(1.0, -0.5, sdTri(fp, float2(77,3), float2(28,15), float2(38,34)));
        col = lerp(col, float3(0.047, 0.051, 0.071), max(eL, eR) * foxAlpha);

        float gL = smoothstep(0.9, -0.4, sdTri(fp, float2(-68,10), float2(-34,19), float2(-42,24)));
        float gR = smoothstep(0.9, -0.4, sdTri(fp, float2(68,10), float2(34,19), float2(42,24)));
        col = lerp(col, float3(1.0, 0.898, 0.682), max(gL, gR) * foxAlpha);

        float nose = smoothstep(1.0, -0.5, sdTri(fp, float2(-13,78), float2(13,78), float2(0,94)));
        col = lerp(col, float3(0.090, 0.063, 0.090), nose * foxAlpha);
    }

    // 3. Bold Metallic `FOXHUNT` Wordmark (4.0s+)
    float textAlpha = sm((t - 4.0) / 1.3) * fadeVis;
    if (textAlpha > 0.001 && p.y > 388.0 && p.y < 535.0) {
        float d = sdWordmark(p, t);
        // Soft black drop shadow
        float shadow = exp(-max(d, 0.0) * 0.14) * 0.78 * textAlpha;
        col *= (1.0 - shadow);

        // Cream -> Gold -> Copper vertical metallic gradient (#fff1da -> #ffc281 -> #d76938)
        float gt = saturate((p.y - 414.0) / 84.0);
        float3 g0 = float3(1.000, 0.945, 0.855);
        float3 g1 = float3(1.000, 0.761, 0.506);
        float3 g2 = float3(0.843, 0.412, 0.220);
        float3 textCol = (gt < 0.45) ? lerp(g0, g1, gt / 0.45) : lerp(g1, g2, (gt - 0.45) / 0.55);
        float fill = smoothstep(1.0, -0.6, d);
        col = lerp(col, textCol, fill * textAlpha);
    }

    // 3b. Sleek Sharp-Edged Copper Shader-Compilation Progress Bar (below FOXHUNT)
    float barVis = saturate(BarAlpha) * fadeVis;
    if (barVis > 0.001 && p.y > 515.0 && p.y < 580.0 && p.x > 420.0 && p.x < 860.0) {
        float bx0 = 450.0;
        float bx1 = 830.0;
        float bw  = bx1 - bx0;
        float by0 = 533.0;
        float by1 = 538.0;
        float prog = saturate(Progress);
        float fillX = bx0 + bw * prog;

        // Soft dark backdrop shadow for clean legibility over water reflections
        float2 barCenter = float2(640.0, 535.5);
        float2 barDist = max(abs(p - barCenter) - float2(bw * 0.5, 2.5), 0.0);
        float backdrop = exp(-length(barDist) * 0.12) * 0.55 * barVis;
        col *= (1.0 - backdrop);

        // Sharp 1px recessed track & hairline border
        bool inOuter = (p.x >= bx0 - 1.0 && p.x <= bx1 + 1.0 && p.y >= by0 - 1.0 && p.y <= by1 + 1.0);
        bool inTrack = (p.x >= bx0 && p.x <= bx1 && p.y >= by0 && p.y <= by1);
        if (inOuter && !inTrack) {
            col = lerp(col, float3(0.24, 0.25, 0.32), 0.85 * barVis);
        } else if (inTrack) {
            col = lerp(col, float3(0.045, 0.052, 0.082), 0.86 * barVis);
            if (p.x <= fillX && prog > 0.001) {
                float u = saturate((p.x - bx0) / max(bw, 1.0));
                float3 c0 = float3(0.718, 0.337, 0.192); // #b75631
                float3 c1 = float3(0.906, 0.525, 0.275); // #e78646
                float3 c2 = float3(1.000, 0.820, 0.592); // #ffd197
                float3 fillCol = (u < 0.65) ? lerp(c0, c1, u / 0.65) : lerp(c1, c2, (u - 0.65) / 0.35);
                // Subtle travelling sheen across the filled portion
                float sweepPos = fmod(tLive * 0.55, 1.4) - 0.2;
                float sheen = exp(-pow((u - sweepPos) * 7.5, 2.0)) * 0.35;
                fillCol = saturate(fillCol + float3(1.0, 0.90, 0.72) * sheen);
                col = lerp(col, fillCol, barVis);
            }
        }
        // Soft copper glow at leading edge of the fill
        if (prog > 0.005 && prog < 0.999) {
            float tipD = length((p - float2(fillX, 535.5)) * float2(0.45, 1.2));
            col += float3(1.0, 0.68, 0.36) * exp(-tipD * 0.24) * 0.36 * barVis;
        }
        // Crisp minimalist SDF percentage readout centered beneath the bar
        if (p.y >= 546.0 && p.y <= 570.0) {
            float pd = sdPctReadout(p, PctInt);
            float pShadow = exp(-max(pd, 0.0) * 0.45) * 0.65 * barVis;
            col *= (1.0 - pShadow);
            float pFill = smoothstep(0.9, -0.4, pd);
            col = lerp(col, float3(0.85, 0.77, 0.69), pFill * 0.85 * barVis);
        }
    }

    // 4. 37 Rising Glowing Ember Particles
    if (sceneAlpha > 0.001) {
        [loop]
        for (int e = 0; e < 37; e++) {
            float fi = float(e);
            float ex = fmod(hash11(fi + 80.0) * 1280.0 + sin(tLive * 0.5 + fi) * 30.0 + 12800.0, 1280.0);
            float ey = fmod(hash11(fi + 300.0) * 720.0 - tLive * (8.0 + hash11(fi) * 12.0) + 7200.0, 720.0);
            float er = 0.7 + hash11(fi + 20.0) * 1.6;
            float ed = length(p - float2(ex, ey));
            if (ed < er * 3.0) {
                float ea = (0.12 + hash11(fi + 34.0) * 0.34) * sceneAlpha;
                float3 ec = float3(1.0, (100.0 + hash11(fi) * 90.0) / 255.0, 55.0 / 255.0);
                col += ec * smoothstep(er * 2.2, 0.0, ed) * ea;
            }
        }
    }

    // 5. Subtle cinematic film grain
    float grain = hash21(floor(p * 0.5) + floor(tLive * 60.0) * 17.3);
    col += (grain - 0.5) * 0.032 * sceneAlpha;

    col = saturate(col);
    if (LinearOut > 0.5) {
        col = pow(col, 2.2);
    }
    return float4(col, 1.0);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    psos: HashMap<i32, ID3D12PipelineState>,
    vs: Vec<u8>,
    ps: Vec<u8>,
}

// SAFETY: D3D12 immutable root signatures and PSOs are free-threaded.
unsafe impl Send for Pass {}

static PASS: Mutex<Option<Pass>> = Mutex::new(None);

fn pipeline_for(host: &Host, format: DXGI_FORMAT) -> Option<(ID3D12RootSignature, ID3D12PipelineState)> {
    let mut guard = PASS.lock().unwrap_or_else(|e| e.into_inner());
    let pass = if let Some(p) = guard.as_mut() {
        p
    } else {
        let vs = compile(INTRO_HLSL, windows::core::s!("vs_main"), windows::core::s!("vs_5_0"))
            .map_err(|e| tracing::warn!(error = %e, "foxhunt intro: VS compile failed"))
            .ok()?;
        let ps = compile(INTRO_HLSL, windows::core::s!("ps_main"), windows::core::s!("ps_5_0"))
            .map_err(|e| tracing::warn!(error = %e, "foxhunt intro: PS compile failed"))
            .ok()?;
        // SAFETY: valid compiled bytecode with embedded RootSignature.
        let root: ID3D12RootSignature = unsafe { host.device.CreateRootSignature(0, &vs).ok()? };
        guard.insert(Pass {
            root,
            psos: HashMap::new(),
            vs,
            ps,
        })
    };

    if let Some(pso) = pass.psos.get(&format.0) {
        return Some((pass.root.clone(), pso.clone()));
    }

    let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: unsafe { std::mem::transmute_copy(&pass.root) },
        VS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: pass.vs.as_ptr().cast(),
            BytecodeLength: pass.vs.len(),
        },
        PS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: pass.ps.as_ptr().cast(),
            BytecodeLength: pass.ps.len(),
        },
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: false.into(),
            ..Default::default()
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
    desc.RTVFormats[0] = format;

    // SAFETY: valid PSO description matching our root signature and swapchain RTV format.
    let pso: ID3D12PipelineState = unsafe { host.device.CreateGraphicsPipelineState(&desc).ok()? };
    pass.psos.insert(format.0, pso.clone());
    Some((pass.root.clone(), pso))
}

/// Synthesizes the exact 12-second FoxHunt cinematic intro soundtrack as an
/// in-memory stereo 48 kHz 16-bit PCM WAV buffer matching `FoxHunt (2).html`.
fn synthesize_intro_wav() -> Vec<u8> {
    const SR: usize = 48_000;
    const TOTAL_SECS: f64 = 12.1;
    let total_samples = (SR as f64 * TOTAL_SECS) as usize;
    let mut mono = vec![0.0_f64; total_samples];

    #[derive(Clone, Copy)]
    enum Wave {
        Sine,
        Triangle,
        Sawtooth,
    }

    let mut add_note = |f0: f64, start_s: f64, dur_s: f64, vol: f64, wave: Wave, attack_s: f64, cut_hz: f64, f1: f64| {
        let i0 = (start_s * SR as f64) as usize;
        let len = (dur_s * SR as f64) as usize;
        let i1 = (i0 + len).min(total_samples);
        if i0 >= i1 {
            return;
        }
        let att = (attack_s * SR as f64).max(1.0);
        let rc = 1.0 / (2.0 * std::f64::consts::PI * cut_hz.max(20.0));
        let dt = 1.0 / SR as f64;
        let alpha = dt / (rc + dt);
        let mut phase = 0.0_f64;
        let mut lp = 0.0_f64;
        let ratio = (f1 / f0).max(1e-4);

        for (k, slot) in mono[i0..i1].iter_mut().enumerate() {
            let u = k as f64 / len.max(1) as f64;
            let freq = f0 * ratio.powf(u);
            phase = (phase + freq * dt) % 1.0;

            let raw = match wave {
                Wave::Sine => (phase * std::f64::consts::TAU).sin(),
                Wave::Triangle => 4.0 * (phase - 0.5).abs() - 1.0,
                Wave::Sawtooth => 2.0 * phase - 1.0,
            };

            // One-pole lowpass filter
            lp += alpha * (raw - lp);

            // Exponential attack & decay envelope
            let env = if (k as f64) < att {
                let a = k as f64 / att;
                (1e-5_f64).powf(1.0 - a) * vol.powf(a)
            } else {
                let d = (k as f64 - att) / (len as f64 - att).max(1.0);
                vol * (1e-5_f64 / vol.max(1e-5)).powf(d)
            };

            *slot += lp * env;
        }
    };

    // 4 detuned lush synth-pad chord swells (Am -> F -> Cm -> G)
    let chords: [[f64; 4]; 4] = [
        [55.0, 110.0, 164.81, 261.63],
        [43.65, 87.31, 130.81, 220.0],
        [65.41, 130.81, 155.56, 261.63],
        [49.0, 98.0, 146.83, 246.94],
    ];
    for (ci, ch) in chords.iter().enumerate() {
        let t = ci as f64 * 2.4;
        for &f in ch {
            add_note(f, t, 4.2, 0.085, Wave::Triangle, 1.1, 650.0, f);
            add_note(f * 1.004, t, 4.0, 0.035, Wave::Sine, 1.4, 1000.0, f * 1.004);
        }
    }

    // 16-note shimmering triangle arpeggio
    let arp: [f64; 16] = [
        440.0, 523.25, 659.25, 523.25, 392.0, 440.0, 587.33, 440.0,
        349.23, 523.25, 622.25, 523.25, 392.0, 493.88, 587.33, 493.88,
    ];
    for (i, &f) in arp.iter().enumerate() {
        add_note(f, 1.1 + i as f64 * 0.42, 1.6, 0.075, Wave::Triangle, 0.035, 1800.0, f);
    }

    // 14 deep cinematic heartbeat pulses (76 Hz -> 37 Hz)
    for i in 0..14 {
        add_note(76.0, 1.4 + i as f64 * 0.58, 0.30, 0.14, Wave::Sine, 0.012, 250.0, 37.0);
    }

    // 3.35s Fox reveal bass drop + filtered sawtooth brass swell
    add_note(100.0, 3.35, 2.7, 0.40, Wave::Sine, 0.035, 400.0, 29.0);
    add_note(220.0, 3.35, 2.4, 0.09, Wave::Sawtooth, 0.07, 240.0, 55.0);

    // 6.6s final ethereal A-chord shimmer
    for &f in &[110.0, 164.81, 220.0, 329.63, 440.0] {
        add_note(f, 6.6, 4.9, 0.055, Wave::Sine, 0.85, 1800.0, f);
    }

    // 375 ms stereo ping-pong feedback delay (fb=0.38, wet=0.24) + master fade (9.2..11.8s)
    let delay_l = (0.375 * SR as f64) as usize;
    let delay_r = (0.388 * SR as f64) as usize;
    let mut dl = vec![0.0_f64; delay_l];
    let mut dr = vec![0.0_f64; delay_r];
    let (mut pl, mut pr) = (0usize, 0usize);

    let data_bytes = (total_samples * 4) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&2u16.to_le_bytes()); // Stereo
    wav.extend_from_slice(&(SR as u32).to_le_bytes());
    wav.extend_from_slice(&((SR * 4) as u32).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    for (i, &dry) in mono.iter().enumerate() {
        let t = i as f64 / SR as f64;
        let master = if t < 9.2 {
            0.36
        } else if t < 11.8 {
            let u = (t - 9.2) / 2.6;
            0.36 * (1e-5_f64 / 0.36).powf(u)
        } else {
            0.0
        };

        let wl = dl[pl];
        let wr = dr[pr];
        dl[pl] = dry + wr * 0.38;
        dr[pr] = dry + wl * 0.38;
        pl = (pl + 1) % delay_l;
        pr = (pr + 1) % delay_r;

        let out_l = ((dry + wl * 0.24) * master * 1.45).tanh();
        let out_r = ((dry + wr * 0.24) * master * 1.45).tanh();
        let sl = (out_l * 32767.0).clamp(-32768.0, 32767.0) as i16;
        let sr = (out_r * 32767.0).clamp(-32768.0, 32767.0) as i16;
        wav.extend_from_slice(&sl.to_le_bytes());
        wav.extend_from_slice(&sr.to_le_bytes());
    }
    wav
}

fn skip_key_pressed() -> bool {
    let Some(get_key) = resolve_get_async_key_state() else {
        return false;
    };
    // SAFETY: plain Win32 async key polling for Escape (0x1B), Space (0x20), Enter (0x0D).
    unsafe {
        for vk in [0x1B, 0x20, 0x0D] {
            if (get_key(vk) as u16 & 0x8000) != 0 {
                return true;
            }
        }
    }
    false
}

/// Records one frame of the FoxHunt intro / fullscreen shader-loading screen
/// into `target` (must be in `D3D12_RESOURCE_STATE_RENDER_TARGET`).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn record_frame(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    target: &ID3D12Resource,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    time_secs: f32,
    fade_out: f32,
    bar_alpha: f32,
    progress: f32,
) -> bool {
    let Some((root, pso)) = pipeline_for(host, format) else {
        return false;
    };
    let rtv = host.rtv(0, Some(target), None);
    let vp = D3D12_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width as f32,
        Height: height as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let sc = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    let linear_out = if format == DXGI_FORMAT_R16G16B16A16_FLOAT { 1.0_f32 } else { 0.0_f32 };
    let pct_int = (progress.clamp(0.0, 1.0) * 100.0).round();
    let constants: [f32; 8] = [
        time_secs,
        width as f32,
        height as f32,
        linear_out,
        fade_out.clamp(0.0, 1.0),
        bar_alpha.clamp(0.0, 1.0),
        progress.clamp(0.0, 1.0),
        pct_int,
    ];
    unsafe {
        list.OMSetRenderTargets(1, Some(&rtv), false, None);
        list.RSSetViewports(&[vp]);
        list.RSSetScissorRects(&[sc]);
        list.SetGraphicsRootSignature(&root);
        list.SetPipelineState(&pso);
        list.SetGraphicsRoot32BitConstants(0, 8, constants.as_ptr().cast(), 0);
        list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list.DrawInstanced(3, 1, 0, 0);
    }
    true
}

/// Plays the fullscreen FoxHunt pre-title intro once on the live host swapchain
/// right before the title's very first frame (Rockstar logo). If startup
/// pipelines are still compiling, seamlessly displays a sleek copper progress
/// bar beneath `FOXHUNT` until compilation reaches 100%, then fades cleanly
/// straight into the Rockstar logo with zero loading stall.
pub(crate) fn play_once(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) {
    static PLAYED: Once = Once::new();
    if !enabled() {
        return;
    }
    PLAYED.call_once(|| {
        if pipeline_for(host, format).is_none() {
            return;
        }
        let Ok(copy) = host.new_closed_list() else {
            return;
        };
        tracing::info!(width, height, "foxhunt intro: playing fullscreen pre-title sequence before Rockstar logo");

        let wav = synthesize_intro_wav();
        let play_sound = resolve_play_sound_w();
        // SAFETY: `wav` stays alive and pinned on the stack for the entire playback duration.
        if let Some(play) = play_sound {
            unsafe {
                let _ = play(wav.as_ptr(), 0, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
            }
        }

        let started = Instant::now();
        let mut last_frame = started;
        let mut skipped = false;
        let mut peak_waiting: u64 = 0;
        let mut display_progress: f32 = 0.0;
        let mut bar_alpha: f32 = 0.0;
        let mut fade_started: Option<Instant> = None;
        let mut ready_since: Option<Instant> = None;

        loop {
            let now = Instant::now();
            let dt = (now - last_frame).as_secs_f32().clamp(0.001, 0.1);
            last_frame = now;
            let t = (now - started).as_secs_f32();

            if t > 0.6 && skip_key_pressed() {
                skipped = true;
                break;
            }

            let waiting = crate::pipeline::waiting();
            if waiting > peak_waiting {
                peak_waiting = waiting;
            }
            let has_compile_work = peak_waiting > 0;
            let target_progress = if peak_waiting > 0 {
                (peak_waiting.saturating_sub(waiting)) as f32 / peak_waiting as f32
            } else {
                1.0
            };
            display_progress += (target_progress - display_progress) * (1.0 - (-dt * 8.0).exp());
            if waiting == 0 && has_compile_work && display_progress > 0.992 {
                display_progress = 1.0;
            }

            // Show sleek progress bar right below FOXHUNT once revealed if pipelines are compiling
            let want_bar = has_compile_work && t >= 4.6;
            let target_bar = if want_bar { 1.0 } else { 0.0 };
            bar_alpha += (target_bar - bar_alpha) * (1.0 - (-dt * 4.5).exp());

            // Begin seamless fade-out once the main reveal has played (>= 9.3s) AND all startup
            // pipelines are compiled (holding 0.45s at 100% if the bar was visible).
            if fade_started.is_none() && t >= 9.3 {
                if !has_compile_work {
                    fade_started = Some(now);
                } else if waiting == 0 {
                    let rs = *ready_since.get_or_insert(now);
                    if rs.elapsed().as_secs_f32() >= 0.45 {
                        fade_started = Some(now);
                    }
                } else {
                    ready_since = None;
                }
            }

            let fade_dur = if has_compile_work { 2.0 } else { 2.6 };
            let fade_out = match fade_started {
                Some(fs) => {
                    let f = fs.elapsed().as_secs_f32() / fade_dur;
                    if f >= 1.0 {
                        break;
                    }
                    f
                }
                None => 0.0,
            };

            // SAFETY: valid swapchain back buffer and synchronous host list execution.
            unsafe {
                let idx = swap_chain.GetCurrentBackBufferIndex();
                let Ok(back) = swap_chain.GetBuffer::<ID3D12Resource>(idx) else {
                    break;
                };
                copy.reset();
                let list = copy.direct_list();
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )]);
                let ok = record_frame(
                    host,
                    list,
                    &back,
                    format,
                    width,
                    height,
                    t,
                    fade_out,
                    bar_alpha,
                    display_progress,
                );
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
                copy.close();
                if !ok {
                    break;
                }
                host.execute(&[&copy]);
                if swap_chain.Present(1, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0)).is_err() {
                    break;
                }
            }
            // Yield gently so background pipeline workers run at full throughput during the intro
            std::thread::sleep(Duration::from_millis(1));
        }

        // Stop audio cleanly before dropping `wav` buffer
        if let Some(play) = play_sound {
            unsafe {
                let _ = play(std::ptr::null(), 0, 0);
            }
        }
        tracing::info!(
            elapsed_s = format_args!("{:.2}", started.elapsed().as_secs_f32()),
            peak_waiting,
            skipped,
            "foxhunt intro: finished, handing off to Rockstar logo"
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foxhunt_intro_synthesizes_valid_wav_and_renders_cleanly_on_gpu() {
        let wav = synthesize_intro_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert!(wav.len() > 2_000_000, "12s 48kHz stereo PCM WAV should exceed 2 MB");

        let Some(host) = crate::host::host() else {
            return;
        };
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let (w, h) = (1280u32, 720u32);
        assert!(pipeline_for(host, format).is_some(), "intro HLSL PSO must compile cleanly");

        let tex_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: w as u64,
            Height: h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let def_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let rb_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };

        let mut rt: Option<ID3D12Resource> = None;
        let mut rb: Option<ID3D12Resource> = None;
        let row_pitch = (w * 4).next_multiple_of(256);
        let rb_size = u64::from(row_pitch) * u64::from(h);
        let rb_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: rb_size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        unsafe {
            host.device
                .CreateCommittedResource(&def_heap, D3D12_HEAP_FLAG_NONE, &tex_desc, D3D12_RESOURCE_STATE_RENDER_TARGET, None, &mut rt)
                .unwrap();
            host.device
                .CreateCommittedResource(&rb_heap, D3D12_HEAP_FLAG_NONE, &rb_desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut rb)
                .unwrap();
        }
        let rt = rt.unwrap();
        let rb = rb.unwrap();
        let list = host.new_closed_list().unwrap();
        let dump_dir = std::env::var("FOXHUNT_INTRO_TEST_DUMP").ok();

        for (tag, t, bar_a, prog) in [
            ("t2_reticle", 2.0_f32, 0.0_f32, 0.0_f32),
            ("t5_reveal", 5.8_f32, 0.0_f32, 0.0_f32),
            ("t7_loading", 7.2_f32, 1.0_f32, 0.64_f32),
        ] {
            unsafe {
                list.reset();
                list.mark_gpu_op();
                assert!(record_frame(host, list.direct_list(), &rt, format, w, h, t, 0.0, bar_a, prog));
                list.direct_list().ResourceBarrier(&[transition(&rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&rb),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: format,
                                Width: w,
                                Height: h,
                                Depth: 1,
                                RowPitch: row_pitch,
                            },
                        },
                    },
                };
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&rt),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.direct_list().CopyTextureRegion(&dst, 0, 0, 0, &src, None);
                list.direct_list().ResourceBarrier(&[transition(&rt, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                list.close();
                host.execute(&[&list]);

                let mut ptr = std::ptr::null_mut();
                rb.Map(0, Some(&D3D12_RANGE { Begin: 0, End: rb_size as usize }), Some(&mut ptr)).unwrap();
                let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), rb_size as usize);
                let non_black = bytes.chunks_exact(4).filter(|p| p[0] > 20 || p[1] > 20 || p[2] > 20).count();
                assert!(non_black > 50_000, "intro frame {tag} should render bright sunset + fox");

                if let Some(ref dir) = dump_dir {
                    let bmp_path = std::path::Path::new(dir).join(format!("foxhunt_intro_{tag}.bmp"));
                    let mut bmp = Vec::with_capacity(54 + (w * h * 4) as usize);
                    let fsz = 54 + w * h * 4;
                    bmp.extend_from_slice(b"BM");
                    bmp.extend_from_slice(&fsz.to_le_bytes());
                    bmp.extend_from_slice(&0u32.to_le_bytes());
                    bmp.extend_from_slice(&54u32.to_le_bytes());
                    bmp.extend_from_slice(&40u32.to_le_bytes());
                    bmp.extend_from_slice(&(w as i32).to_le_bytes());
                    bmp.extend_from_slice(&(-(h as i32)).to_le_bytes());
                    bmp.extend_from_slice(&1u16.to_le_bytes());
                    bmp.extend_from_slice(&32u16.to_le_bytes());
                    bmp.extend_from_slice(&0u32.to_le_bytes());
                    bmp.extend_from_slice(&(w * h * 4).to_le_bytes());
                    bmp.extend_from_slice(&2835u32.to_le_bytes());
                    bmp.extend_from_slice(&2835u32.to_le_bytes());
                    bmp.extend_from_slice(&0u32.to_le_bytes());
                    bmp.extend_from_slice(&0u32.to_le_bytes());
                    for y in 0..h as usize {
                        let row = &bytes[y * row_pitch as usize..y * row_pitch as usize + (w as usize * 4)];
                        for px in row.chunks_exact(4) {
                            bmp.extend_from_slice(&[px[2], px[1], px[0], 255]);
                        }
                    }
                    let _ = std::fs::write(bmp_path, bmp);
                }
                rb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            }
        }
    }
}
