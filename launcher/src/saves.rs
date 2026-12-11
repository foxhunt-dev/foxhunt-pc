//! Save Migrator & Backup utility for Yellowstone Native PC.
//!
//! Imports and normalizes XGameSave containers from:
//! - Foxhunt / LARP / VIctory versioned `v<N>/manifest` + numbered blob (`0`, `1`, ...) folders
//! - Yellowstone / plain XGameSave container folders (`<container>/Save Game Data` or `Save%20Game%20Data`)
//!
//! Always writes an automatic timestamped backup of any existing `pc_storage/saves`
//! into `pc_storage/saves_backup/before_migrate_<unix>` before importing, and never
//! modifies the source folder (strictly read-only).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveSourceFormat {
    /// Foxhunt / LARP versioned `v<N>/manifest` + numbered blob files (`0`, `1`, ...).
    FoxhuntManifest,
    /// Yellowstone / plain `<container>/<blob>` directory layout.
    PlainContainers,
}

impl SaveSourceFormat {
    pub fn label(&self) -> &'static str {
        match self {
            Self::FoxhuntManifest => "Foxhunt / LARP (manifest)",
            Self::PlainContainers => "Yellowstone / XGameSave",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveredSaveSource {
    pub path: PathBuf,
    pub format: SaveSourceFormat,
    pub containers: Vec<String>,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct MigrationReport {
    pub format: SaveSourceFormat,
    pub containers_imported: usize,
    pub blobs_imported: usize,
    pub bytes_copied: u64,
    pub backup_dir: Option<PathBuf>,
}

/// Encodes a container or blob name identically to `pc_platform.cpp::save_encode_name`.
pub fn encode_save_name(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if s.is_empty() || s == "." || s == ".." {
        return "%5F".to_owned();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for &b in s.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
        if safe {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Decodes `%XX` percent-escapes identically to `pc_platform.cpp::save_decode_name`.
pub fn decode_save_name(s: &str) -> String {
    fn hex_val(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'A'..=b'F' => Some(10 + (b - b'A')),
            b'a'..=b'f' => Some(10 + (b - b'a')),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct FoundContainer {
    display_name: Option<String>,
    blobs: Vec<(String, PathBuf)>,
}

fn parse_foxhunt_manifest(bytes: &[u8]) -> Option<(String, String, Vec<String>)> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len_bytes, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len_bytes) as usize;
        let text = tail.get(..len)?;
        out.push(String::from_utf8(text.to_vec()).ok()?);
        rest = &tail[len..];
    }
    if out.len() < 2 {
        return None;
    }
    let blobs = out.split_off(2);
    let display = out.remove(1);
    let cname = out.remove(0);
    Some((cname, display, blobs))
}

fn version_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn read_foxhunt_version_dir(vdir: &Path) -> Option<(String, FoundContainer)> {
    let bytes = std::fs::read(vdir.join("manifest")).ok()?;
    let (cname, display, blob_names) = parse_foxhunt_manifest(&bytes)?;
    let mut blobs = Vec::with_capacity(blob_names.len());
    for (idx, bname) in blob_names.into_iter().enumerate() {
        let p = vdir.join(idx.to_string());
        if !p.is_file() {
            return None;
        }
        blobs.push((bname, p));
    }
    if blobs.is_empty() {
        return None;
    }
    Some((
        cname,
        FoundContainer {
            display_name: (!display.is_empty()).then_some(display),
            blobs,
        },
    ))
}

/// Checks if `dir` is a single Foxhunt/LARP versioned container (`v<N>/manifest` + `0..k`),
/// or directly a `v<N>` folder containing `manifest` + `0..k`.
fn read_foxhunt_container(dir: &Path) -> Option<(String, FoundContainer)> {
    if dir.join("manifest").is_file()
        && let Some(found) = read_foxhunt_version_dir(dir)
    {
        return Some(found);
    }
    let mut versions: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if !ft.is_dir() {
                return None;
            }
            let n = version_number(&e.file_name().to_string_lossy())?;
            Some((n, e.path()))
        })
        .collect();
    versions.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (_, vdir) in versions {
        if let Some(found) = read_foxhunt_version_dir(&vdir) {
            return Some(found);
        }
    }
    None
}

fn is_ignored_non_save_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.is_empty()
        || lower == "manifest"
        || lower == "desktop.ini"
        || lower == "thumbs.db"
        || lower.starts_with('.')
        || lower.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    matches!(
        Path::new(&lower).extension().and_then(|e| e.to_str()),
        Some("tmp" | "bak" | "json" | "txt" | "log" | "ini" | "xml" | "db" | "zip" | "png" | "jpg" | "bmp")
    )
}

fn is_plain_save_blob(file_name: &str) -> bool {
    if is_ignored_non_save_file(file_name) {
        return false;
    }
    let decoded = decode_save_name(file_name).to_ascii_lowercase();
    decoded.contains("save game")
        || decoded.contains("header")
        || decoded.contains("data")
        || decoded.contains("profile")
        || decoded.contains("sgta")
        || decoded.contains("settings")
}

fn has_rage_save_magic(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 8];
    use std::io::Read as _;
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    if n < 4 {
        return false;
    }
    // `Save Game Data` starts with `ASAV`; `Save Game Header` starts with version u32 == 6 (296 bytes).
    &head[..4] == b"ASAV" || (&head[..4] == &[6, 0, 0, 0] && std::fs::metadata(path).is_ok_and(|m| m.len() >= 64))
}

fn is_known_container_name(dir_name: &str) -> bool {
    let u = decode_save_name(dir_name).to_ascii_uppercase();
    u == "PLAYER"
        || u.starts_with("SARC")
        || u.starts_with("SGTA")
        || u.contains("SETTINGSPROFILE")
        || u.contains("PROFILE")
}

/// Checks if `dir` is a single plain XGameSave container (`<container>/Save%20Game%20Data` etc.).
fn read_plain_container(dir: &Path) -> Option<(String, FoundContainer)> {
    let raw_name = dir.file_name()?.to_string_lossy().into_owned();
    let cname = decode_save_name(&raw_name);
    let known_dir = is_known_container_name(&raw_name);
    let mut blobs = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if is_ignored_non_save_file(&fname) {
            continue;
        }
        if is_plain_save_blob(&fname) || (known_dir && has_rage_save_magic(&path)) {
            blobs.push((decode_save_name(&fname), path));
        }
    }
    if blobs.is_empty() {
        return None;
    }
    if !known_dir && !blobs.iter().any(|(b, _)| is_plain_save_blob(b)) {
        return None;
    }
    let display_name = std::fs::read_to_string(dir.join(".display"))
        .ok()
        .filter(|s| !s.is_empty());
    Some((cname, FoundContainer { display_name, blobs }))
}

/// Inspects a directory (walking up to `max_depth` levels) for Foxhunt/LARP or
/// Yellowstone/XGameSave containers.
fn collect_containers_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    found_manifest: &mut BTreeMap<String, FoundContainer>,
    found_plain: &mut BTreeMap<String, FoundContainer>,
) {
    if !dir.is_dir() {
        return;
    }
    if let Some((cname, found)) = read_foxhunt_container(dir) {
        found_manifest.entry(cname).or_insert(found);
        return;
    }
    if let Some((cname, found)) = read_plain_container(dir) {
        found_plain.entry(cname).or_insert(found);
        return;
    }
    if depth >= max_depth {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        // Skip huge non-save directories when scanning AppData/install roots.
        if matches!(
            name.as_str(),
            "cache"
                | "temp"
                | "storage"
                | "dstorage"
                | "images"
                | "cloudcache"
                | "cloudpers"
                | "shaders"
                | "pipelines"
                | "shader-replace"
                | "dlss"
                | "fsr"
                | "d3d12"
                | "mods"
                | "saves_backup"
                | "_update"
                | "target"
                | "build"
                | ".git"
        ) {
            continue;
        }
        collect_containers_recursive(&p, depth + 1, max_depth, found_manifest, found_plain);
    }
}

/// Inspects `path` (which can be an install root, `pc_storage`, `saves`, or a
/// Foxhunt/LARP provider directory — including 6-level AppData trees like
/// `%LOCALAPPDATA%\foxhunt\data\<title>\saves\<xuid>\<scid>\<container~hash>`).
pub fn inspect_source(path: &Path) -> Option<DiscoveredSaveSource> {
    let mut found_manifest = BTreeMap::new();
    let mut found_plain = BTreeMap::new();
    collect_containers_recursive(path, 0, 8, &mut found_manifest, &mut found_plain);

    let (format, map) = if !found_manifest.is_empty() {
        (SaveSourceFormat::FoxhuntManifest, found_manifest)
    } else if !found_plain.is_empty() {
        (SaveSourceFormat::PlainContainers, found_plain)
    } else {
        return None;
    };

    let mut total_bytes = 0u64;
    for found in map.values() {
        for (_, p) in &found.blobs {
            total_bytes += std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        }
    }
    Some(DiscoveredSaveSource {
        path: path.to_path_buf(),
        format,
        containers: map.into_keys().collect(),
        total_bytes,
    })
}

/// Summarizes the local Yellowstone saves currently stored in `<runtime_dir>/pc_storage/saves`.
pub fn local_saves_summary(runtime_dir: &Path) -> (usize, Vec<String>, u64) {
    let saves_dir = runtime_dir.join("pc_storage").join("saves");
    match inspect_source(&saves_dir) {
        Some(s) => (s.containers.len(), s.containers, s.total_bytes),
        None => (0, Vec::new(), 0),
    }
}

/// Auto-scans common Foxhunt, LARP, VIctory, and sibling Yellowstone folders (strictly read-only).
pub fn auto_detect_sources(runtime_dir: &Path) -> Vec<DiscoveredSaveSource> {
    let local_saves = std::fs::canonicalize(runtime_dir.join("pc_storage").join("saves")).ok();
    let local_rt = std::fs::canonicalize(runtime_dir).ok();
    let mut candidates: Vec<PathBuf> = Vec::new();

    for var in ["LOCALAPPDATA", "APPDATA", "USERPROFILE"] {
        if let Ok(base) = std::env::var(var) {
            let b = PathBuf::from(base);
            if var == "USERPROFILE" {
                candidates.push(b.join("Saved Games").join("foxhunt"));
                candidates.push(b.join("Saved Games").join("Yellowstone"));
                candidates.push(b.join("Saved Games").join("LARP"));
                candidates.push(b.join("Documents").join("Rockstar Games"));
            } else {
                candidates.push(b.join("foxhunt").join("data"));
                candidates.push(b.join("foxhunt"));
                candidates.push(b.join("Foxhunt").join("data"));
                candidates.push(b.join("Foxhunt"));
                candidates.push(b.join("LARP"));
                candidates.push(b.join("LarpCity"));
                candidates.push(b.join("VIctory"));
                candidates.push(b.join("Yellowstone"));
            }
        }
    }

    // Sibling folders next to YellowstoneLauncher.exe's parent folder (e.g. an older extracted zip).
    if let Some(parent) = runtime_dir.parent()
        && let Ok(rd) = std::fs::read_dir(parent)
    {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            if local_rt
                .as_ref()
                .zip(std::fs::canonicalize(&p).ok().as_ref())
                .is_some_and(|(a, b)| a == b)
            {
                continue;
            }
            let pc_saves = p.join("pc_storage").join("saves");
            if pc_saves.is_dir() {
                candidates.push(pc_saves);
            } else if p.join("saves").is_dir() {
                candidates.push(p.join("saves"));
            }
        }
    }

    let mut seen_canon = Vec::new();
    let mut out = Vec::new();
    for cand in candidates {
        if !cand.is_dir() {
            continue;
        }
        let canon = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
        if local_saves.as_ref().is_some_and(|ls| ls == &canon) {
            continue;
        }
        if seen_canon.contains(&canon) {
            continue;
        }
        if let Some(found) = inspect_source(&cand) {
            seen_canon.push(canon);
            out.push(found);
        }
    }
    out
}

/// Copies a directory tree recursively (used for pre-migration backups).
fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create_dir_all {}: {e}", dst.display()))?;
    let rd = std::fs::read_dir(src).map_err(|e| format!("read_dir {}: {e}", src.display()))?;
    for entry in rd.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

/// Creates a manual timestamped backup of `<runtime_dir>/pc_storage/saves`.
pub fn backup_local_saves(runtime_dir: &Path, prefix: &str) -> Result<Option<PathBuf>, String> {
    let saves_dir = runtime_dir.join("pc_storage").join("saves");
    if !saves_dir.is_dir() {
        return Ok(None);
    }
    let has_any = std::fs::read_dir(&saves_dir)
        .ok()
        .is_some_and(|mut rd| rd.next().is_some());
    if !has_any {
        return Ok(None);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = runtime_dir
        .join("pc_storage")
        .join("saves_backup")
        .join(format!("{prefix}_{ts}"));
    copy_dir_all(&saves_dir, &dst)?;
    Ok(Some(dst))
}

/// Imports saves from `source_dir` into `<runtime_dir>/pc_storage/saves`,
/// normalizing all container & blob names to Yellowstone's `%XX` encoding.
pub fn migrate_from_folder(source_dir: &Path, runtime_dir: &Path) -> Result<MigrationReport, String> {
    let saves_dst = runtime_dir.join("pc_storage").join("saves");
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(source_dir), std::fs::canonicalize(&saves_dst))
        && a == b
    {
        return Err("Source folder is already your active pc_storage\\saves folder.".to_owned());
    }

    let mut found_manifest = BTreeMap::new();
    let mut found_plain = BTreeMap::new();
    collect_containers_recursive(source_dir, 0, 8, &mut found_manifest, &mut found_plain);

    let (format, map) = if !found_manifest.is_empty() {
        (SaveSourceFormat::FoxhuntManifest, found_manifest)
    } else if !found_plain.is_empty() {
        (SaveSourceFormat::PlainContainers, found_plain)
    } else {
        return Err(
            "No GTA VI / XGameSave containers found in that folder (expected Foxhunt/LARP v<N>/manifest or Player/SARC* folders)."
                .to_owned(),
        );
    };

    let backup_dir = backup_local_saves(runtime_dir, "before_migrate")?;
    // Clear stale local containers AFTER backing up so prior autosaves/profiles
    // never collide with the newly imported save set.
    if saves_dst.is_dir()
        && let Ok(rd) = std::fs::read_dir(&saves_dst)
    {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    std::fs::create_dir_all(&saves_dst)
        .map_err(|e| format!("Failed to create {}: {e}", saves_dst.display()))?;

    let mut containers_imported = 0usize;
    let mut blobs_imported = 0usize;
    let mut bytes_copied = 0u64;

    for (cname, found) in map {
        let cdir = saves_dst.join(encode_save_name(&cname));
        std::fs::create_dir_all(&cdir)
            .map_err(|e| format!("Failed to create container dir {}: {e}", cdir.display()))?;
        if let Some(disp) = found.display_name {
            let _ = std::fs::write(cdir.join(".display"), disp.as_bytes());
        }
        for (bname, src_file) in found.blobs {
            let dst_file = cdir.join(encode_save_name(&bname));
            let n = std::fs::copy(&src_file, &dst_file).map_err(|e| {
                format!("Failed to copy {} -> {}: {e}", src_file.display(), dst_file.display())
            })?;
            blobs_imported += 1;
            bytes_copied += n;
        }
        containers_imported += 1;
    }

    Ok(MigrationReport {
        format,
        containers_imported,
        blobs_imported,
        bytes_copied,
        backup_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_matches_pc_platform() {
        assert_eq!(encode_save_name("Save Game Data"), "Save%20Game%20Data");
        assert_eq!(encode_save_name("Save Game Header"), "Save%20Game%20Header");
        assert_eq!(decode_save_name("Save%20Game%20Data"), "Save Game Data");
        assert_eq!(decode_save_name("Save Game Data"), "Save Game Data");
    }

    #[test]
    fn migrates_foxhunt_manifest_and_plain_saves() {
        let root = std::env::temp_dir().join(format!("ys_save_mig_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src_fh = root.join("src_foxhunt").join("SARC0000_abcd").join("v3");
        let dst_rt = root.join("dst_yellowstone");
        std::fs::create_dir_all(&src_fh).unwrap();

        let mut man = Vec::new();
        for s in ["SARC0000", "Slot 0", "Save Game Header", "Save Game Data"] {
            man.extend_from_slice(&(s.len() as u32).to_le_bytes());
            man.extend_from_slice(s.as_bytes());
        }
        std::fs::write(src_fh.join("manifest"), &man).unwrap();
        std::fs::write(src_fh.join("0"), b"HDR_BYTES").unwrap();
        std::fs::write(src_fh.join("1"), b"SAVE_PAYLOAD_1234").unwrap();

        let rep = migrate_from_folder(&root.join("src_foxhunt"), &dst_rt).unwrap();
        assert_eq!(rep.format, SaveSourceFormat::FoxhuntManifest);
        assert_eq!(rep.containers_imported, 1);
        assert_eq!(rep.blobs_imported, 2);
        let out_c = dst_rt.join("pc_storage").join("saves").join("SARC0000");
        assert_eq!(std::fs::read(out_c.join("Save%20Game%20Header")).unwrap(), b"HDR_BYTES");
        assert_eq!(std::fs::read(out_c.join("Save%20Game%20Data")).unwrap(), b"SAVE_PAYLOAD_1234");

        // Verify broken newest v4 falls back to valid v3, stale local SARC0015 is cleared,
        // and non-save junk files in plain folders are ignored.
        std::fs::create_dir_all(root.join("src_foxhunt").join("SARC0000_abcd").join("v4")).unwrap();
        let stale = dst_rt.join("pc_storage").join("saves").join("SARC0015");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("Save%20Game%20Data"), b"OLD_STALE").unwrap();
        let rep2 = migrate_from_folder(&root.join("src_foxhunt"), &dst_rt).unwrap();
        assert_eq!(rep2.containers_imported, 1);
        assert!(rep2.backup_dir.is_some());
        assert!(!stale.exists());

        let plain_src = root.join("src_plain").join("Player");
        std::fs::create_dir_all(&plain_src).unwrap();
        std::fs::write(plain_src.join("Save Game Data"), b"ASAV_PLAIN").unwrap();
        std::fs::write(plain_src.join("meta.json"), b"{}").unwrap();
        std::fs::write(plain_src.join("0"), b"junk").unwrap();
        let rep3 = migrate_from_folder(&root.join("src_plain"), &dst_rt).unwrap();
        assert_eq!(rep3.blobs_imported, 1);
        assert!(!dst_rt.join("pc_storage").join("saves").join("Player").join("meta.json").exists());
        assert!(!dst_rt.join("pc_storage").join("saves").join("Player").join("0").exists());

        // Verify exact 6-level real Foxhunt AppData layout:
        // foxhunt/data/<title>/saves/<xuid>/<scid>/<container~hash>/v1/manifest
        let deep_root = root.join("foxhunt_appdata");
        let deep_c = deep_root
            .join("data")
            .join("7952987A")
            .join("saves")
            .join("0009000000000001")
            .join("00000000-0000-0000-0000-00007952987a")
            .join("SARC0015~deadbeefcafebabe")
            .join("v2");
        std::fs::create_dir_all(&deep_c).unwrap();
        std::fs::create_dir_all(deep_root.join("cache").join("shaders")).unwrap();
        let mut man2 = Vec::new();
        for s in ["SARC0015", "(Autosave) Pipework", "Save Game Header", "Save Game Data"] {
            man2.extend_from_slice(&(s.len() as u32).to_le_bytes());
            man2.extend_from_slice(s.as_bytes());
        }
        std::fs::write(deep_c.join("manifest"), &man2).unwrap();
        std::fs::write(deep_c.join("0"), b"HDR296").unwrap();
        std::fs::write(deep_c.join("1"), b"ASAV_DEEP").unwrap();

        let inspected = inspect_source(&deep_root).expect("depth-6 Foxhunt AppData layout must be detected");
        assert_eq!(inspected.format, SaveSourceFormat::FoxhuntManifest);
        assert_eq!(inspected.containers, vec!["SARC0015".to_owned()]);
        let rep4 = migrate_from_folder(&deep_root, &dst_rt).unwrap();
        assert_eq!(rep4.containers_imported, 1);
        assert_eq!(rep4.blobs_imported, 2);
        let deep_out = dst_rt.join("pc_storage").join("saves").join("SARC0015");
        assert_eq!(std::fs::read_to_string(deep_out.join(".display")).unwrap(), "(Autosave) Pipework");
        assert_eq!(std::fs::read(deep_out.join("Save%20Game%20Data")).unwrap(), b"ASAV_DEEP");

        let _ = std::fs::remove_dir_all(&root);
    }
}
