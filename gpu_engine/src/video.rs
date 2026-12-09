//! Zero-stall asynchronous swapchain video recorder (`FOXHUNT_VIDEO=<out.mp4>`).
//!
//! Completely dormant unless `FOXHUNT_VIDEO` is set (one `OnceLock` load per
//! present). When active, copies the post-HUD swapchain backbuffer into a
//! 4-slot persistently mapped D3D12 `READBACK` ring on the existing present
//! command list (zero extra submits, zero GPU waits) and pipes finished frames
//! to `ffmpeg` (`h264_nvenc` with automatic `libx264` fallback) at real-time
//! wall-clock cadence. Works even on a locked or unfocused Windows desktop.
//!
//! Environment variables:
//! - `FOXHUNT_VIDEO=<path.mp4>` — output MP4 path (enables recording).
//! - `FOXHUNT_VIDEO_SECS=<u64>` — duration in seconds (default `35`).
//! - `FOXHUNT_VIDEO_DELAY=<u64>` — settle seconds after world entry (default `6`).

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const SLOTS: usize = 4;
const OUT_FPS: u64 = 60;

struct Config {
    path: PathBuf,
    secs: u64,
    delay_secs: u64,
}

fn config() -> Option<&'static Config> {
    static CFG: OnceLock<Option<Config>> = OnceLock::new();
    CFG.get_or_init(|| {
        let raw = std::env::var_os("FOXHUNT_VIDEO")?;
        if raw.is_empty() {
            return None;
        }
        let secs = std::env::var("FOXHUNT_VIDEO_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
            .unwrap_or(35);
        let delay_secs = std::env::var("FOXHUNT_VIDEO_DELAY")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(6);
        Some(Config {
            path: PathBuf::from(raw),
            secs,
            delay_secs,
        })
    })
    .as_ref()
}

/// Fast check: true only when `FOXHUNT_VIDEO` is configured and not yet finished.
#[inline]
pub(crate) fn active() -> bool {
    config().is_some() && !FINISHED_REC.load(Ordering::Relaxed)
}

static FINISHED_REC: AtomicBool = AtomicBool::new(false);

struct Slot {
    buffer: ID3D12Resource,
    mapped: *mut u8,
    /// `0` = free, `1` = completed synchronously, `>1` = flight number to wait for.
    flown: u64,
    captured_at: Instant,
}

// SAFETY: `Slot` is only touched under `RECORDER`'s mutex; the D3D12 readback
// buffer stays persistently mapped until the process exits or recording stops.
unsafe impl Send for Slot {}

struct EncoderMsg {
    bytes: Vec<u8>,
    captured_at: Instant,
}

struct Recorder {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    slots: Vec<Slot>,
    next_slot: usize,
    tx: Option<SyncSender<EncoderMsg>>,
    recycle_rx: Receiver<Vec<u8>>,
    worker: Option<JoinHandle<()>>,
    prev_draws: u64,
    world_at: Option<Instant>,
    rec_started: Option<Instant>,
    done: bool,
}

static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

fn spawn_ffmpeg(path: &PathBuf, width: u32, height: u32, pix_fmt: &str) -> Option<(Child, ChildStdin)> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let size = format!("{width}x{height}");
    let out = path.to_string_lossy().into_owned();
    let base_args = [
        "-y",
        "-hide_banner",
        "-loglevel",
        "warning",
        "-f",
        "rawvideo",
        "-pix_fmt",
        pix_fmt,
        "-s",
        &size,
        "-r",
        "60",
        "-i",
        "pipe:0",
    ];
    let profiles: &[&[&str]] = &[
        &["-c:v", "h264_nvenc", "-preset", "p5", "-cq", "19", "-pix_fmt", "yuv420p", "-movflags", "+faststart"],
        &["-c:v", "libx264", "-preset", "veryfast", "-crf", "19", "-pix_fmt", "yuv420p", "-movflags", "+faststart"],
    ];
    for enc in profiles {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(base_args)
            .args(*enc)
            .arg(&out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if let Ok(mut child) = cmd.spawn()
            && let Some(stdin) = child.stdin.take()
        {
            tracing::info!(
                path = %out,
                width,
                height,
                pix_fmt,
                encoder = enc[1],
                "video: started ffmpeg async swapchain recorder"
            );
            return Some((child, stdin));
        }
    }
    tracing::warn!("video: failed to spawn ffmpeg (not on PATH?)");
    None
}

fn encoder_loop(
    path: PathBuf,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    rx: Receiver<EncoderMsg>,
    recycle_tx: SyncSender<Vec<u8>>,
) {
    let (pix_fmt, unpack_10bit) = match format {
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => ("bgra", false),
        DXGI_FORMAT_R10G10B10A2_UNORM => ("rgba", true),
        _ => ("rgba", false),
    };
    let Some((mut child, mut stdin)) = spawn_ffmpeg(&path, width, height, pix_fmt) else {
        return;
    };
    let mut first_ts: Option<Instant> = None;
    let mut written_60hz: u64 = 0;
    let mut unique_frames: u64 = 0;
    let mut write_failed = false;

    for mut msg in rx {
        if unpack_10bit {
            for px in msg.bytes.chunks_exact_mut(4) {
                let w = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                px[0] = ((w & 0x3FF) >> 2) as u8;
                px[1] = (((w >> 10) & 0x3FF) >> 2) as u8;
                px[2] = (((w >> 20) & 0x3FF) >> 2) as u8;
                px[3] = 255;
            }
        }
        let start = *first_ts.get_or_insert(msg.captured_at);
        let elapsed_secs = msg.captured_at.saturating_duration_since(start).as_secs_f64();
        let target_frames = (elapsed_secs * OUT_FPS as f64).round() as u64 + 1;
        let repeats = target_frames.saturating_sub(written_60hz).clamp(1, 15);
        for _ in 0..repeats {
            if stdin.write_all(&msg.bytes).is_err() {
                write_failed = true;
                break;
            }
            written_60hz += 1;
        }
        unique_frames += 1;
        let _ = recycle_tx.try_send(msg.bytes);
        if write_failed {
            break;
        }
    }
    drop(stdin);
    let status = child.wait().ok();
    let mb = std::fs::metadata(&path).map_or(0.0, |m| m.len() as f64 / (1024.0 * 1024.0));
    tracing::info!(
        path = %path.display(),
        unique_frames,
        written_60hz,
        video_secs = format_args!("{:.1}", written_60hz as f64 / OUT_FPS as f64),
        mb = format_args!("{mb:.2}"),
        status = ?status,
        "video: finalized mp4"
    );
}

impl Recorder {
    fn new(device: &ID3D12Device, back: &ID3D12Resource, cfg: &Config) -> Option<Self> {
        // SAFETY: live swapchain backbuffer & device.
        let (width, height, format, footprint, bytes) = unsafe {
            let desc = back.GetDesc();
            let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut total = 0u64;
            device.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut fp), None, None, Some(&mut total));
            (desc.Width as u32, desc.Height, desc.Format, fp, total)
        };
        if width == 0 || height == 0 || bytes == 0 {
            return None;
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut slots = Vec::with_capacity(SLOTS);
        for _ in 0..SLOTS {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: standard D3D12 readback buffer allocation and persistent map.
            unsafe {
                device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &buf_desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut res,
                    )
                    .ok()?;
                let buffer = res?;
                let mut ptr = std::ptr::null_mut();
                buffer.Map(0, None, Some(&mut ptr)).ok()?;
                slots.push(Slot {
                    buffer,
                    mapped: ptr.cast::<u8>(),
                    flown: 0,
                    captured_at: Instant::now(),
                });
            }
        }
        let (tx, rx) = mpsc::sync_channel::<EncoderMsg>(SLOTS);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(SLOTS + 2);
        let frame_bytes = (width as usize) * (height as usize) * 4;
        for _ in 0..SLOTS {
            let _ = recycle_tx.try_send(vec![0u8; frame_bytes]);
        }
        let path = cfg.path.clone();
        let worker = std::thread::Builder::new()
            .name("foxhunt-video".to_owned())
            .spawn(move || encoder_loop(path, width, height, format, rx, recycle_tx))
            .ok()?;
        Some(Self {
            width,
            height,
            format,
            footprint,
            slots,
            next_slot: 0,
            tx: Some(tx),
            recycle_rx,
            worker: Some(worker),
            prev_draws: crate::draw::total_drawn(),
            world_at: None,
            rec_started: None,
            done: false,
        })
    }

    fn drain_ready(&mut self, finished: u64) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let row_bytes = (self.width as usize) * 4;
        let row_pitch = self.footprint.Footprint.RowPitch as usize;
        let height = self.height as usize;
        let frame_bytes = row_bytes * height;

        // Drain in chronological capture order so frames arrive monotonically.
        let mut ready_indices: Vec<(Instant, usize)> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.flown != 0 && (s.flown == 1 || s.flown <= finished))
            .map(|(i, s)| (s.captured_at, i))
            .collect();
        ready_indices.sort_by_key(|&(t, _)| t);

        for (_, idx) in ready_indices {
            let slot = &mut self.slots[idx];
            let mut buf = self.recycle_rx.try_recv().unwrap_or_else(|_| vec![0u8; frame_bytes]);
            if buf.len() != frame_bytes {
                buf.resize(frame_bytes, 0);
            }
            // SAFETY: GPU copy into `slot.buffer` has finished (`flown <= finished`).
            unsafe {
                if row_pitch == row_bytes {
                    std::ptr::copy_nonoverlapping(slot.mapped, buf.as_mut_ptr(), frame_bytes);
                } else {
                    for y in 0..height {
                        std::ptr::copy_nonoverlapping(
                            slot.mapped.add(y * row_pitch),
                            buf.as_mut_ptr().add(y * row_bytes),
                            row_bytes,
                        );
                    }
                }
            }
            let captured_at = slot.captured_at;
            slot.flown = 0;
            let _ = tx.try_send(EncoderMsg { bytes: buf, captured_at });
        }
    }

    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        FINISHED_REC.store(true, Ordering::Release);
    }
}

/// Called on the present command list right after `foxhunt_hud::draw` while
/// `back` is in `D3D12_RESOURCE_STATE_COPY_DEST`. Returns a slot token to pass
/// to [`sent`] after the present command list executes.
pub(crate) fn record(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    finished: u64,
) -> Option<usize> {
    let cfg = config()?;
    if FINISHED_REC.load(Ordering::Relaxed) {
        return None;
    }
    let mut guard = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    let rec = match guard.as_mut() {
        Some(r) => r,
        None => {
            let created = Recorder::new(device, back, cfg)?;
            guard.insert(created)
        }
    };
    if rec.done {
        return None;
    }
    rec.drain_ready(finished);

    // Wait for 3D world gameplay (>= 500 draws in a frame) + settle delay.
    let now = Instant::now();
    let draws = crate::draw::total_drawn();
    let delta_draws = draws.saturating_sub(rec.prev_draws);
    rec.prev_draws = draws;
    if rec.world_at.is_none() {
        if delta_draws >= 500 {
            rec.world_at = Some(now);
            tracing::info!(
                delay_secs = cfg.delay_secs,
                secs = cfg.secs,
                "video: 3D world detected; settling before recording"
            );
        }
        return None;
    }
    let world_at = rec.world_at.unwrap();
    if now.saturating_duration_since(world_at) < Duration::from_secs(cfg.delay_secs) {
        return None;
    }
    let rec_started = *rec.rec_started.get_or_insert_with(|| {
        tracing::info!(secs = cfg.secs, path = %cfg.path.display(), "video: recording started");
        now
    });
    if now.saturating_duration_since(rec_started) >= Duration::from_secs(cfg.secs) {
        // Wait for any already-queued slots to finish draining before finalizing.
        if rec.slots.iter().all(|s| s.flown == 0) {
            rec.finish();
        }
        return None;
    }

    // Check swapchain resolution/format match.
    // SAFETY: live backbuffer.
    let desc = unsafe { back.GetDesc() };
    if desc.Width as u32 != rec.width || desc.Height != rec.height || desc.Format != rec.format {
        return None;
    }

    // Pick next free slot (never stall if ring is momentarily full).
    let mut chosen = None;
    for offset in 0..rec.slots.len() {
        let idx = (rec.next_slot + offset) % rec.slots.len();
        if rec.slots[idx].flown == 0 {
            chosen = Some(idx);
            rec.next_slot = (idx + 1) % rec.slots.len();
            break;
        }
    }
    let idx = chosen?;
    let slot = &mut rec.slots[idx];
    slot.captured_at = now;
    // Mark in-flight placeholder until `sent()` records the real flight id.
    slot.flown = u64::MAX;

    // SAFETY: open present list; `back` is in `COPY_DEST` before and restored after.
    unsafe {
        list.ResourceBarrier(&[crate::host::transition(
            back,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&slot.buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: rec.footprint,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(back),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.ResourceBarrier(&[crate::host::transition(
            back,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
    }
    Some(idx)
}

/// Stamps the flight number `flown` (`0` = already completed synchronously) onto
/// the slot returned by [`record`].
pub(crate) fn sent(slot: Option<usize>, flown: u64) {
    let Some(idx) = slot else {
        return;
    };
    let mut guard = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rec) = guard.as_mut()
        && let Some(s) = rec.slots.get_mut(idx)
    {
        s.flown = if flown == 0 { 1 } else { flown };
    }
}
