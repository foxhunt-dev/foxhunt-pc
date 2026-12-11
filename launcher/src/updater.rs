//! Manual Check-for-Updates & In-Place Runtime Updater (`foxhunt-dev/foxhunt-pc`).
//!
//! Strictly user-initiated — never checks or downloads automatically on startup.
//! When the user clicks `UPDATE NOW`, downloads the latest release archive (preferring
//! a lightweight `Yellowstone-Hotfix-Update.zip` if attached, otherwise falling back
//! to `Yellowstone-PC-Portable.zip` / `Yellowstone-PC-RTX3090.zip`) and updates ONLY
//! runtime components (`yellowstone_pc.dll`, `YellowstoneLauncher.exe`,
//! `yellowstone_recomp_cli.exe`, `mods\`, `shader-replace\`, `D3D12\`, `fsr\`, `dlss\`,
//! `README_*.txt`) while preserving `game_pc_native.exe`, `Bink2Scarlett.dll`,
//! `XboxBvhBuilder.dll`, `yellowstone_launcher.json`, `yellowstone_pc.ini`, and
//! `pc_storage\` (saves & shader cache).

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Current shipped launcher/runtime release tag.
pub const APP_VERSION: &str = "v0.26.8";

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/foxhunt-dev/foxhunt-pc/releases/latest";

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub tag: String,
    pub title: String,
    pub html_url: String,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size_mb: f64,
    pub is_newer: bool,
}

#[derive(Clone, Debug)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate { latest_tag: String },
    Available(ReleaseInfo),
    Updating(String),
    ReadyToRestart(String),
    Failed(String),
}

/// Compares semantic tags like `"v0.26.2"` vs `"v0.26.3"`.
pub fn is_tag_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split(['.', '-', '_'])
            .filter_map(|p| p.parse::<u32>().ok())
            .collect()
    };
    let a = parse(latest);
    let b = parse(current);
    if a.is_empty() || b.is_empty() {
        return latest.trim() != current.trim();
    }
    let len = a.len().max(b.len());
    for i in 0..len {
        let va = *a.get(i).unwrap_or(&0);
        let vb = *b.get(i).unwrap_or(&0);
        if va != vb {
            return va > vb;
        }
    }
    false
}

/// Fetches raw UTF-8 JSON bytes from GitHub's public `releases/latest` endpoint
/// using built-in Windows `curl.exe` first (avoids Windows PowerShell 5.1
/// `ConvertTo-Json` OEM-encoding/control-character corruption on long release notes),
/// falling back to UTF-8 PowerShell `Invoke-WebRequest` if `curl.exe` is unavailable.
fn fetch_latest_release_json() -> Result<String, String> {
    if let Ok(out) = Command::new("curl.exe")
        .args([
            "-fsSL",
            "--max-time",
            "15",
            "-H",
            "User-Agent: YellowstoneLauncher",
            "-H",
            "Accept: application/vnd.github+json",
            LATEST_RELEASE_API,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        && out.status.success()
        && !out.stdout.is_empty()
    {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }

    // Fallback: PowerShell raw HTTP body (no ConvertTo-Json re-encoding) with explicit UTF-8 stdout.
    let ps = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         $ProgressPreference='SilentlyContinue'; \
         [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         $r = Invoke-WebRequest -Uri '{LATEST_RELEASE_API}' -Headers @{{'User-Agent'='YellowstoneLauncher';'Accept'='application/vnd.github+json'}} -TimeoutSec 15 -UseBasicParsing; \
         [Console]::Out.Write($r.Content)"
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Could not fetch update metadata: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let msg = err.trim().lines().next().unwrap_or("Network error");
        return Err(format!("Update check failed: {msg}"));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Queries GitHub's public `releases/latest` endpoint (read-only, no auth required).
pub fn check_latest_release(prefer_3090: bool) -> Result<ReleaseInfo, String> {
    let raw = fetch_latest_release_json()?;
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    let v: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("Invalid GitHub API response: {e}"))?;

    let tag = v["tag_name"]
        .as_str()
        .ok_or_else(|| "Latest release has no tag_name".to_owned())?
        .to_owned();
    let title = v["name"].as_str().unwrap_or(&tag).to_owned();
    let html_url = v["html_url"]
        .as_str()
        .unwrap_or("https://github.com/foxhunt-dev/foxhunt-pc/releases/latest")
        .to_owned();

    let assets = v["assets"]
        .as_array()
        .ok_or_else(|| "Release has no downloadable assets yet.".to_owned())?;

    // Prefer lightweight hotfix update archive if present (~12 MB), else matching full portable zip.
    let preferred_names: [&str; 3] = if prefer_3090 {
        [
            "Yellowstone-Hotfix-Update.zip",
            "Yellowstone-PC-RTX3090.zip",
            "Yellowstone-PC-Portable.zip",
        ]
    } else {
        [
            "Yellowstone-Hotfix-Update.zip",
            "Yellowstone-PC-Portable.zip",
            "Yellowstone-PC-RTX3090.zip",
        ]
    };

    let chosen = preferred_names
        .iter()
        .find_map(|want| {
            assets.iter().find(|a| {
                a["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(want))
            })
        })
        .or_else(|| {
            assets.iter().find(|a| {
                a["name"]
                    .as_str()
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".zip"))
            })
        })
        .ok_or_else(|| format!("Release {tag} has no .zip asset attached yet."))?;

    let asset_name = chosen["name"].as_str().unwrap_or("update.zip").to_owned();
    let asset_url = chosen["browser_download_url"]
        .as_str()
        .ok_or_else(|| "Selected release asset has no download URL.".to_owned())?
        .to_owned();
    let asset_size_mb = chosen["size"].as_u64().unwrap_or(0) as f64 / (1024.0 * 1024.0);
    let is_newer = is_tag_newer(&tag, APP_VERSION);

    Ok(ReleaseInfo {
        tag,
        title,
        html_url,
        asset_name,
        asset_url,
        asset_size_mb,
        is_newer,
    })
}

fn copy_tree_overwrite(src: &Path, dst: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("create_dir_all {}: {e}", dst.display()))?;
    let mut count = 0usize;
    let rd = std::fs::read_dir(src).map_err(|e| format!("read_dir {}: {e}", src.display()))?;
    for entry in rd.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            count += copy_tree_overwrite(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to)
                .map_err(|e| format!("Failed to update {}: {e}", to.display()))?;
            count += 1;
        }
    }
    Ok(count)
}

/// Downloads and applies `release` in-place into `runtime_dir` without touching
/// `game_pc_native.exe`, `Bink2Scarlett.dll`, `XboxBvhBuilder.dll`, user configs,
/// saves, or shader caches. Returns `Some(staged_launcher_exe)` when
/// `YellowstoneLauncher.exe` itself needs a post-exit self-swap.
pub fn download_and_apply_update(
    runtime_dir: &Path,
    release: &ReleaseInfo,
    on_progress: impl Fn(&str),
) -> Result<Option<PathBuf>, String> {
    let work_dir = runtime_dir.join("pc_storage").join("_update");
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Failed to create {}: {e}", work_dir.display()))?;

    let zip_path = work_dir.join("update.zip");
    let stage_dir = work_dir.join("stage");

    on_progress(&format!(
        "Downloading {} ({:.1} MB)...",
        release.asset_name, release.asset_size_mb
    ));
    let curl_ok = Command::new("curl.exe")
        .args([
            "-fsSL",
            "--max-time",
            "300",
            "-H",
            "User-Agent: YellowstoneLauncher",
            "-o",
            &zip_path.display().to_string(),
            &release.asset_url,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .is_ok_and(|o| o.status.success() && zip_path.is_file());

    let extract_ps = if curl_ok {
        format!(
            "$ProgressPreference='SilentlyContinue'; \
             Add-Type -AssemblyName System.IO.Compression.FileSystem; \
             [System.IO.Compression.ZipFile]::ExtractToDirectory('{}', '{}')",
            zip_path.display().to_string().replace('\'', "''"),
            stage_dir.display().to_string().replace('\'', "''"),
        )
    } else {
        format!(
            "$ProgressPreference='SilentlyContinue'; \
             [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
             Invoke-WebRequest -Uri '{}' -OutFile '{}' -Headers @{{'User-Agent'='YellowstoneLauncher'}} -UseBasicParsing; \
             Add-Type -AssemblyName System.IO.Compression.FileSystem; \
             [System.IO.Compression.ZipFile]::ExtractToDirectory('{}', '{}')",
            release.asset_url.replace('\'', "''"),
            zip_path.display().to_string().replace('\'', "''"),
            zip_path.display().to_string().replace('\'', "''"),
            stage_dir.display().to_string().replace('\'', "''"),
        )
    };

    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &extract_ps])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Download/extract failed to launch: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim().lines().next().unwrap_or("Download or extract failed");
        return Err(format!("Update failed: {msg}"));
    }

    // Handle archives that either extract directly or wrap contents in a single subfolder.
    let payload_root = if stage_dir.join("yellowstone_pc.dll").is_file() {
        stage_dir.clone()
    } else {
        std::fs::read_dir(&stage_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_dir() && p.join("yellowstone_pc.dll").is_file())
            .ok_or_else(|| "Downloaded archive does not contain yellowstone_pc.dll.".to_owned())?
    };

    on_progress("Applying runtime files (keeping game_pc_native.exe, saves & shaders)...");

    // 1. Update core runtime binaries (excluding YellowstoneLauncher.exe which is running).
    for file in [
        "yellowstone_pc.dll",
        "yellowstone_recomp_cli.exe",
        "README_INSTALL.txt",
        "README_PORTABLE.txt",
        "README_RTX3090.txt",
    ] {
        let src = payload_root.join(file);
        if src.is_file() {
            let dst = runtime_dir.join(file);
            std::fs::copy(&src, &dst).map_err(|e| {
                format!(
                    "Could not replace {file} (is game_pc_native.exe still running?): {e}"
                )
            })?;
        }
    }

    // 2. Update runtime subdirectories (never touches pc_storage/ or user configs).
    for dir in ["mods", "shader-replace", "D3D12", "fsr", "dlss", "sdk"] {
        let src = payload_root.join(dir);
        if src.is_dir() {
            copy_tree_overwrite(&src, &runtime_dir.join(dir))?;
        }
    }

    // 3. Stage the new YellowstoneLauncher.exe for post-exit self-swap if included.
    let staged_launcher = payload_root.join("YellowstoneLauncher.exe");
    let _ = std::fs::remove_file(&zip_path);
    if staged_launcher.is_file() {
        let pending = work_dir.join("YellowstoneLauncher.new.exe");
        std::fs::copy(&staged_launcher, &pending)
            .map_err(|e| format!("Failed to stage new launcher binary: {e}"))?;
        let _ = std::fs::remove_dir_all(&stage_dir);
        Ok(Some(pending))
    } else {
        let _ = std::fs::remove_dir_all(&work_dir);
        Ok(None)
    }
}

/// Spawns a tiny hidden PowerShell helper that waits for the current launcher PID
/// to exit, swaps `staged_exe` over `YellowstoneLauncher.exe`, cleans `_update`,
/// and relaunches the updated launcher.
pub fn spawn_launcher_self_swap(runtime_dir: &Path, staged_exe: &Path) -> Result<(), String> {
    let cur_exe = std::env::current_exe()
        .unwrap_or_else(|_| runtime_dir.join("YellowstoneLauncher.exe"));
    let work_dir = runtime_dir.join("pc_storage").join("_update");
    let pid = std::process::id();

    let ps = format!(
        "for ($i = 0; $i -lt 50; $i++) {{ \
           if (-not (Get-Process -Id {pid} -ErrorAction SilentlyContinue)) {{ break }}; \
           Start-Sleep -Milliseconds 150 \
         }}; \
         Copy-Item -Force '{}' '{}'; \
         Remove-Item -Recurse -Force '{}' -ErrorAction SilentlyContinue; \
         Start-Process -FilePath '{}'",
        staged_exe.display().to_string().replace('\'', "''"),
        cur_exe.display().to_string().replace('\'', "''"),
        work_dir.display().to_string().replace('\'', "''"),
        cur_exe.display().to_string().replace('\'', "''"),
    );

    Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Failed to launch updater self-swap: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_tag_newer;

    #[test]
    fn semver_tag_comparison() {
        assert!(is_tag_newer("v0.26.3", "v0.26.2"));
        assert!(is_tag_newer("v0.27.0", "v0.26.9"));
        assert!(is_tag_newer("v1.0.0", "v0.26.3"));
        assert!(!is_tag_newer("v0.26.2", "v0.26.2"));
        assert!(!is_tag_newer("v0.26.1", "v0.26.2"));
    }
}
