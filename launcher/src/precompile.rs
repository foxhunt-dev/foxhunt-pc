use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use foxhunt_game::sgd5;
use foxhunt_shader::Container;

/// Files above 2 GiB are skipped when scanning for shader containers.
const MAX_FILE_BYTES: u64 = 2 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    ProbingGpu,
    ScanningFiles,
    Compiling,
    Done,
    Cancelled,
    Error,
}

#[derive(Clone, Debug)]
pub struct ProgressSnapshot {
    pub phase: Phase,
    pub files_total: u64,
    pub files_done: u64,
    pub containers_total: u64,
    pub containers_done: u64,
    pub compiled: u64,
    pub cached: u64,
    pub skipped: u64,
    pub current_file: String,
    pub status_line: String,
    pub elapsed_secs: f32,
}

pub struct PrecompileHandle {
    phase: Mutex<Phase>,
    files_total: AtomicU64,
    files_done: AtomicU64,
    containers_total: AtomicU64,
    containers_done: AtomicU64,
    compiled: AtomicU64,
    cached: AtomicU64,
    skipped: AtomicU64,
    current_file: Mutex<String>,
    status_line: Mutex<String>,
    started: Instant,
    finished_secs: Mutex<Option<f32>>,
    cancel: AtomicBool,
}

impl PrecompileHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        let p = *self.phase.lock().unwrap_or_else(|e| e.into_inner());
        matches!(p, Phase::ProbingGpu | Phase::ScanningFiles | Phase::Compiling)
    }

    pub fn snapshot(&self) -> ProgressSnapshot {
        let phase = *self.phase.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_secs = self
            .finished_secs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or_else(|| self.started.elapsed().as_secs_f32());
        ProgressSnapshot {
            phase,
            files_total: self.files_total.load(Ordering::Relaxed),
            files_done: self.files_done.load(Ordering::Relaxed),
            containers_total: self.containers_total.load(Ordering::Relaxed),
            containers_done: self.containers_done.load(Ordering::Relaxed),
            compiled: self.compiled.load(Ordering::Relaxed),
            cached: self.cached.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            current_file: self.current_file.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            status_line: self.status_line.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            elapsed_secs,
        }
    }

    fn set_phase(&self, phase: Phase, msg: impl Into<String>) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = phase;
        *self.status_line.lock().unwrap_or_else(|e| e.into_inner()) = msg.into();
        if matches!(phase, Phase::Done | Phase::Cancelled | Phase::Error) {
            let mut fin = self.finished_secs.lock().unwrap_or_else(|e| e.into_inner());
            if fin.is_none() {
                *fin = Some(self.started.elapsed().as_secs_f32());
            }
        }
    }
}

/// Counts cached shader files currently on disk inside `cache_dir`.
pub fn count_cached_files(cache_dir: &Path) -> usize {
    if !cache_dir.is_dir() {
        return 0;
    }
    walkdir::WalkDir::new(cache_dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .count()
}

/// Clears cached shader files inside `cache_dir` (and optionally `pipelines_dir`).
pub fn clear_cache(shaders_dir: &Path, pipelines_dir: &Path) -> Result<usize, String> {
    let mut removed = 0usize;
    for dir in [shaders_dir, pipelines_dir] {
        if !dir.is_dir() {
            continue;
        }
        for entry in walkdir::WalkDir::new(dir).into_iter().filter_map(Result::ok) {
            if entry.file_type().is_file() && std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

enum Source<'a> {
    Raw(&'a [u8]),
    Packed(sgd5::Record<'a>),
}

impl Source<'_> {
    fn bytes(&self) -> Option<Cow<'_, [u8]>> {
        match self {
            Source::Raw(data) => Some(Cow::Borrowed(data)),
            Source::Packed(r) => r.unpack().map(Cow::Owned),
        }
    }
}

fn find_sources(data: &[u8]) -> Vec<Source<'_>> {
    let mut out = Vec::new();
    if sgd5::is_sgd5(data) {
        out.extend(sgd5::records(data).map(Source::Packed));
    }
    for offset in memchr::memmem::find_iter(data, b"DXBC") {
        if let Ok(c) = Container::parse(&data[offset..]) {
            let end = offset.saturating_add(c.size);
            if end <= data.len() {
                out.push(Source::Raw(&data[offset..end]));
            }
        }
    }
    out
}

/// Starts offline shader precompilation on a background coordinator thread
/// fanning out across CPU workers (read-only on `game_dir`).
pub fn start(
    game_dir: PathBuf,
    cache_dir: PathBuf,
    shader_replace_dir: Option<PathBuf>,
    max_containers: Option<usize>,
) -> Arc<PrecompileHandle> {
    let handle = Arc::new(PrecompileHandle {
        phase: Mutex::new(Phase::ProbingGpu),
        files_total: AtomicU64::new(0),
        files_done: AtomicU64::new(0),
        containers_total: AtomicU64::new(0),
        containers_done: AtomicU64::new(0),
        compiled: AtomicU64::new(0),
        cached: AtomicU64::new(0),
        skipped: AtomicU64::new(0),
        current_file: Mutex::new(String::new()),
        status_line: Mutex::new("Probing GPU capabilities for exact shader cache keys...".to_owned()),
        started: Instant::now(),
        finished_secs: Mutex::new(None),
        cancel: AtomicBool::new(false),
    });

    let h = Arc::clone(&handle);
    std::thread::Builder::new()
        .name("yellowstone-precompile".into())
        .spawn(move || {
            run_precompile(&h, &game_dir, &cache_dir, shader_replace_dir.as_deref(), max_containers);
        })
        .ok();

    handle
}

fn run_precompile(
    h: &PrecompileHandle,
    game_dir: &Path,
    cache_dir: &Path,
    shader_replace_dir: Option<&Path>,
    max_containers: Option<usize>,
) {
    let gpu = match foxhunt_gpu::precompile::init(cache_dir, shader_replace_dir) {
        Ok(info) => info,
        Err(e) => {
            h.set_phase(Phase::Error, format!("GPU probe failed: {e}"));
            return;
        }
    };

    h.set_phase(
        Phase::ScanningFiles,
        format!(
            "Scanning {} (GPU: {}, Wave{}, {} views)...",
            game_dir.display(),
            gpu.name,
            gpu.wave_max,
            gpu.view_heap_size
        ),
    );

    // Collect candidate files from the retail game folder (strictly read-only).
    // Prioritize shader archives and executables so the heaviest shader packs run first.
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in walkdir::WalkDir::new(game_dir).into_iter().filter_map(Result::ok) {
        if h.cancel.load(Ordering::Relaxed) {
            h.set_phase(Phase::Cancelled, "Cancelled during file scan.");
            return;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let len = entry.metadata().map_or(0, |m| m.len());
        if len < 32 || len > MAX_FILE_BYTES {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        // Skip media/audio/video/texture-pack/text files that never contain GFX10 shader containers.
        if matches!(
            ext.as_str(),
            "ttpf"
                | "awc"
                | "bnk"
                | "bik"
                | "bk2"
                | "mp4"
                | "wav"
                | "ogg"
                | "txt"
                | "xml"
                | "json"
                | "ini"
                | "log"
                | "png"
                | "jpg"
                | "ico"
                | "pdb"
        ) {
            continue;
        }
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            fname.as_str(),
            "audio.rpf" | "movies.rpf" | "anim.rpf" | "navmeshes.rpf" | "levels.rpf" | "core_bvh4.rpf"
        ) {
            continue;
        }
        files.push(path.to_path_buf());
    }

    // Put shader files & exe first for fast visible progress.
    files.sort_by_key(|p| {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let priority = if name.contains("shader") {
            0u8
        } else if name.ends_with(".exe") {
            1u8
        } else {
            2u8
        };
        (priority, name)
    });

    h.files_total.store(files.len() as u64, Ordering::Relaxed);
    if files.is_empty() {
        h.set_phase(Phase::Error, "No readable files found in the selected game folder.");
        return;
    }

    // Leave 2 cores free for smooth UI responsiveness while saturating the rest.
    let total_cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    let workers = total_cpus.saturating_sub(2).clamp(2, 24);
    let seen: Mutex<HashSet<[u8; 32]>> = Mutex::new(HashSet::with_capacity(8192));
    let (hits_start, misses_start) = foxhunt_gpu::precompile::cache_counts();
    let global_limit = max_containers.unwrap_or(usize::MAX);

    h.set_phase(
        Phase::Compiling,
        format!("Precompiling shaders on {workers} CPU threads for {}...", gpu.name),
    );

    for path in &files {
        if h.cancel.load(Ordering::Relaxed) {
            h.set_phase(Phase::Cancelled, "Shader precompilation cancelled by user.");
            return;
        }
        if h.containers_done.load(Ordering::Relaxed) as usize >= global_limit {
            break;
        }
        let rel = path
            .strip_prefix(game_dir)
            .unwrap_or(path)
            .display()
            .to_string();
        *h.current_file.lock().unwrap_or_else(|e| e.into_inner()) = rel;

        let Ok(data) = std::fs::read(path) else {
            h.files_done.fetch_add(1, Ordering::Relaxed);
            continue;
        };

        let sources = find_sources(&data);
        if sources.is_empty() {
            h.files_done.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        // Deduplicate unique containers in this file before fanning out.
        let mut unique: Vec<Vec<u8>> = Vec::new();
        {
            let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
            for src in &sources {
                if let Some(bytes) = src.bytes() {
                    let digest = *blake3::hash(&bytes).as_bytes();
                    if guard.insert(digest) {
                        unique.push(bytes.into_owned());
                        if unique.len() + h.containers_done.load(Ordering::Relaxed) as usize >= global_limit {
                            break;
                        }
                    }
                }
            }
        }

        if !unique.is_empty() {
            h.containers_total
                .fetch_add(unique.len() as u64, Ordering::Relaxed);
            let next = std::sync::atomic::AtomicUsize::new(0);
            let n_threads = workers.min(unique.len());
            std::thread::scope(|s| {
                for _ in 0..n_threads {
                    s.spawn(|| {
                        while !h.cancel.load(Ordering::Relaxed) {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            let Some(container) = unique.get(idx) else {
                                break;
                            };
                            let outcome = foxhunt_gpu::precompile::compile_container(container);
                            if outcome == foxhunt_gpu::precompile::ContainerOutcome::Skipped {
                                h.skipped.fetch_add(1, Ordering::Relaxed);
                            }
                            let (hits_now, misses_now) = foxhunt_gpu::precompile::cache_counts();
                            h.cached
                                .store(hits_now.saturating_sub(hits_start), Ordering::Relaxed);
                            h.compiled
                                .store(misses_now.saturating_sub(misses_start), Ordering::Relaxed);
                            h.containers_done.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
        }

        h.files_done.fetch_add(1, Ordering::Relaxed);
    }

    if h.cancel.load(Ordering::Relaxed) {
        h.set_phase(Phase::Cancelled, "Shader precompilation cancelled by user.");
        return;
    }

    let compiled = h.compiled.load(Ordering::Relaxed);
    let cached = h.cached.load(Ordering::Relaxed);
    let skipped = h.skipped.load(Ordering::Relaxed);
    let secs = h.started.elapsed().as_secs_f32();
    h.set_phase(
        Phase::Done,
        format!(
            "Done in {:.1}s — {compiled} newly compiled, {cached} already cached ({skipped} skipped).",
            secs
        ),
    );
}
