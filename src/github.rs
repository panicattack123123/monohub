use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Duration;

use mono_core::replace::{
    enqueue_pending_delete, is_same_path, remove_temp_file_explicit, safe_delete_exe_with_retries,
    update_monopress_context_menu_if_matches, DeleteOutcome, DeleteSkipReason,
};
use windows_sys::Win32::Networking::WinInet::{
    HttpQueryInfoW, InternetCloseHandle, InternetOpenUrlW, InternetOpenW, InternetQueryOptionW,
    InternetReadFile, InternetSetOptionW, HTTP_QUERY_CONTENT_LENGTH, HTTP_QUERY_FLAG_NUMBER,
    HTTP_QUERY_STATUS_CODE, INTERNET_FLAG_NO_CACHE_WRITE, INTERNET_FLAG_RELOAD,
    INTERNET_FLAG_SECURE, INTERNET_OPEN_TYPE_PRECONFIG, INTERNET_OPTION_CONNECT_TIMEOUT,
    INTERNET_OPTION_RECEIVE_TIMEOUT, INTERNET_OPTION_SEND_TIMEOUT, INTERNET_OPTION_URL,
};

use crate::catalog::{HubConfig, SuiteAppSpec};
use crate::i18n::Lang;
use crate::win_api::{
    launch_app, pids_matching_exe_path, stop_pids_gracefully, to_wide,
    update_app_autostart_if_needed,
};

const USER_AGENT: &str = concat!("monohub/", env!("CARGO_PKG_VERSION"));
const MIN_VALID_EXE_BYTES: u64 = 512 * 1024; // 512 KB sanity floor for production PE binaries

struct InternetHandle(*mut core::ffi::c_void);

impl InternetHandle {
    fn new(raw: *mut core::ffi::c_void) -> Option<Self> {
        if raw.is_null() { None } else { Some(Self(raw)) }
    }

    fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.0
    }
}

impl Drop for InternetHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                InternetCloseHandle(self.0);
            }
        }
    }
}

unsafe fn set_wininet_timeouts(h_inet: *mut core::ffi::c_void, recv_ms: u32) {
    let connect_ms: u32 = 10_000;
    let send_ms: u32 = 15_000;
    let _ = InternetSetOptionW(
        h_inet,
        INTERNET_OPTION_CONNECT_TIMEOUT,
        &connect_ms as *const u32 as *const _,
        std::mem::size_of::<u32>() as u32,
    );
    let _ = InternetSetOptionW(
        h_inet,
        INTERNET_OPTION_SEND_TIMEOUT,
        &send_ms as *const u32 as *const _,
        std::mem::size_of::<u32>() as u32,
    );
    let _ = InternetSetOptionW(
        h_inet,
        INTERNET_OPTION_RECEIVE_TIMEOUT,
        &recv_ms as *const u32 as *const _,
        std::mem::size_of::<u32>() as u32,
    );
}

unsafe fn verify_final_https_url(h_url: *mut core::ffi::c_void) -> Result<(), String> {
    let mut buf = vec![0u16; 2048];
    let mut byte_len = (buf.len() * 2) as u32;
    if InternetQueryOptionW(
        h_url,
        INTERNET_OPTION_URL,
        buf.as_mut_ptr() as *mut _,
        &mut byte_len,
    ) != 0
    {
        let chars = (byte_len as usize / 2).min(buf.len());
        let final_url = String::from_utf16_lossy(&buf[..chars])
            .trim_end_matches('\0')
            .to_string();
        if !final_url.is_empty() && !final_url.starts_with("https://") {
            return Err(format!("Blocked non-HTTPS redirect target: {}", final_url));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag_name: String,
    #[allow(dead_code)]
    pub html_url: String,
    #[allow(dead_code)]
    pub published_at: Option<String>,
    pub exe_download_url: Option<String>,
    pub exe_size: u64,
    pub exe_sha256: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub downloaded: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
}

impl DownloadProgress {
    pub fn new(expected_total: u64) -> Self {
        Self {
            downloaded: Arc::new(AtomicU64::new(0)),
            total: Arc::new(AtomicU64::new(expected_total)),
        }
    }

    pub fn fraction(&self) -> f32 {
        let d = self.downloaded.load(AtomicOrdering::Relaxed);
        let t = self.total.load(AtomicOrdering::Relaxed);
        if t == 0 {
            0.0
        } else {
            (d as f32 / t as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallWarning {
    OldLockedQueued(PathBuf),
    DevBuildSkipped(PathBuf),
    SystemLinkNote(String),
}

impl InstallWarning {
    pub fn user_message(&self, lang: Lang) -> String {
        match self {
            InstallWarning::OldLockedQueued(path) => match lang {
                Lang::Ru => format!(
                    "Старая копия занята и добавлена в очередь очистки: {}",
                    path.display()
                ),
                Lang::En => format!(
                    "Old copy is locked and queued for cleanup on next start: {}",
                    path.display()
                ),
            },
            InstallWarning::DevBuildSkipped(path) => match lang {
                Lang::Ru => format!(
                    "Dev-билд не удалён (новой основной стала managed-копия): {}",
                    path.display()
                ),
                Lang::En => format!(
                    "Dev build kept untouched (managed copy is now primary): {}",
                    path.display()
                ),
            },
            InstallWarning::SystemLinkNote(msg) => msg.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallOutcome {
    pub managed_path: PathBuf,
    pub tag: String,
    pub warnings: Vec<InstallWarning>,
    pub restarted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Network(String),
    InvalidBinary(String),
    Sha256Failed(String),
    CouldNotStopRunning { full_name: String },
    SwapFailedRolledBack(String),
    Io(String),
}

impl InstallError {
    pub fn user_message(&self, lang: Lang) -> String {
        match self {
            InstallError::Network(d) => match lang {
                Lang::Ru => format!("Ошибка сети: {}", d),
                Lang::En => format!("Network error: {}", d),
            },
            InstallError::InvalidBinary(d) => match lang {
                Lang::Ru => format!("Некорректный .exe: {}", d),
                Lang::En => format!("Invalid .exe: {}", d),
            },
            InstallError::Sha256Failed(_) => match lang {
                Lang::Ru => "Ошибка проверки SHA-256 — установка отменена".into(),
                Lang::En => "SHA-256 verification failed — install aborted".into(),
            },
            InstallError::CouldNotStopRunning { full_name } => match lang {
                Lang::Ru => format!("Закройте {} вручную и повторите", full_name),
                Lang::En => format!("Close {} manually and retry", full_name),
            },
            InstallError::SwapFailedRolledBack(d) => match lang {
                Lang::Ru => format!("Не удалось заменить файл (выполнен откат): {}", d),
                Lang::En => format!("File swap failed (rolled back): {}", d),
            },
            InstallError::Io(d) => match lang {
                Lang::Ru => format!("Ошибка записи: {}", d),
                Lang::En => format!("File error: {}", d),
            },
        }
    }
}

// Delegate the base and custom suffix ordering to mono-core. The existing
// Cargo.lock points to the older core; until the fixed core is published and
// the lockfile is updated, the fallback handles prerelease ties there too.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    mono_core::updater::compare_semver(version_without_build(a), version_without_build(b))
        .then_with(|| compare_prerelease(prerelease_part(a), prerelease_part(b)))
}


fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            for (a, b) in a.split('.').zip(b.split('.')) {
                let numeric = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
                let ord = match (numeric(a), numeric(b)) {
                    (true, true) => {
                        let a = a.trim_start_matches('0');
                        let b = b.trim_start_matches('0');
                        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
                    }
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => a.cmp(b),
                };
                if ord != Ordering::Equal { return ord; }
            }
            a.split('.').count().cmp(&b.split('.').count())
        }
    }
}

fn version_without_build(tag: &str) -> &str {
    tag.trim().split('+').next().unwrap_or("")
}
fn prerelease_part(tag: &str) -> Option<&str> {
    version_without_build(tag).split_once('-').map(|(_, suffix)| suffix)
}

pub fn is_newer_version(latest: &str, installed: &str) -> bool {
    compare_versions(latest, installed) == Ordering::Greater
}

pub fn parse_release_json(body: &str, spec: &SuiteAppSpec) -> Result<ReleaseInfo, String> {
    let val: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid GitHub JSON: {}", e))?;

    let tag_name = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Release has no tag_name".to_string())?
        .trim()
        .to_string();

    let html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}/releases/latest", spec.repo_url()));

    let published_at = val
        .get("published_at")
        .and_then(|v| v.as_str())
        .map(|s| s.chars().take(10).collect::<String>());

    let mut exe_download_url = None;
    let mut exe_size = 0u64;
    let mut exe_sha256 = None;

    if let Some(assets) = val.get("assets").and_then(|v| v.as_array()) {
        let exact = assets.iter().find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .map(|n| n.eq_ignore_ascii_case(spec.exe_name))
                .unwrap_or(false)
        });
        let chosen = exact.or_else(|| {
            assets.iter().find(|a| {
                a.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.to_lowercase().ends_with(".exe"))
                    .unwrap_or(false)
            })
        });
        if let Some(asset) = chosen {
            exe_download_url = asset
                .get("browser_download_url")
                .and_then(|u| u.as_str())
                .map(|s| s.to_string());
            exe_size = asset.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
            exe_sha256 = asset
                .get("digest")
                .and_then(|d| d.as_str())
                .and_then(mono_core::updater::normalize_sha256_hex);
        }
    }

    Ok(ReleaseInfo {
        tag_name,
        html_url,
        published_at,
        exe_download_url,
        exe_size,
        exe_sha256,
    })
}

pub fn fetch_latest_release(spec: &SuiteAppSpec) -> Result<ReleaseInfo, String> {
    let url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        spec.full_repo()
    );
    let body = wininet_get_text(&url)?;
    parse_release_json(&body, spec)
}

pub fn validate_pe_header_with_floor(
    first_bytes: &[u8],
    total_size: u64,
    min_bytes: u64,
) -> Result<(), String> {
    if first_bytes.len() < 2 || first_bytes[0] != b'M' || first_bytes[1] != b'Z' {
        return Err("Missing MZ header".into());
    }
    if total_size < min_bytes {
        return Err(format!("Binary too small ({} bytes)", total_size));
    }
    Ok(())
}

#[cfg(test)]
pub fn validate_pe_header(first_bytes: &[u8], total_size: u64) -> Result<(), String> {
    validate_pe_header_with_floor(first_bytes, total_size, MIN_VALID_EXE_BYTES)
}

/// Ensures companion sidecar binaries (`sing-box.exe` for `monovpn`, `ffmpeg.exe`/`ffprobe.exe`
/// for `monocap`/`monopress`) remain available when migrating from an external folder into
/// the managed directory — without ever deleting the user's original sidecars.
fn preserve_sidecars_if_needed(spec: &SuiteAppSpec, old_exe: &Path, managed_dir: &Path) {
    let Some(old_dir) = old_exe.parent() else {
        return;
    };
    if is_same_path(old_dir, managed_dir) {
        return;
    }

    match spec.id {
        "monovpn" => {
            let old_sb = old_dir.join("sing-box.exe");
            if old_sb.is_file() {
                if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                    let dst_dir = PathBuf::from(local).join("monovpn");
                    let dst_sb = dst_dir.join("sing-box.exe");
                    if !dst_sb.is_file() && fs::create_dir_all(&dst_dir).is_ok() {
                        let _ = fs::copy(&old_sb, &dst_sb);
                    }
                }
            }
        }
        "monocap" | "monopress" => {
            for sidecar in ["ffmpeg.exe", "ffprobe.exe"] {
                let src = old_dir.join(sidecar);
                let dst = managed_dir.join(sidecar);
                if src.is_file() && !dst.is_file() {
                    let _ = fs::copy(&src, &dst);
                }
            }
        }
        _ => {}
    }
}

/// Validates a staged `.tmp` file (PE `MZ` header + mandatory SHA-256), atomically swaps it into
/// `managed_exe` (with `.old` backup and full rollback on failure), cleans `.old`, and safely
/// removes `old_path` (with dev-build protection, same-path guard, and `pending_delete` fallback).
///
/// Extracted so both production installs and unit tests exercise the exact same state machine.
#[allow(clippy::too_many_arguments)]
pub fn finalize_staged_replacement(
    staged_tmp: &Path,
    expected_sha256: Option<&str>,
    min_pe_bytes: u64,
    managed_exe: &Path,
    old_path: Option<&Path>,
    expected_exe_name: &str,
    pending_queue_override: Option<&Path>,
    before_swap: impl FnOnce() -> Result<(), InstallError>,
) -> Result<Vec<InstallWarning>, InstallError> {
    // 1. Validate PE header & minimum size before touching anything
    let meta = fs::metadata(staged_tmp).map_err(|e| {
        let _ = remove_temp_file_explicit(staged_tmp);
        InstallError::InvalidBinary(format!("Stat failed: {}", e))
    })?;
    let head = {
        let mut f = File::open(staged_tmp).map_err(|e| {
            let _ = remove_temp_file_explicit(staged_tmp);
            InstallError::InvalidBinary(format!("Open failed: {}", e))
        })?;
        let mut buf = [0u8; 4];
        let n = f.read(&mut buf).map_err(|e| {
            let _ = remove_temp_file_explicit(staged_tmp);
            InstallError::InvalidBinary(format!("Read failed: {}", e))
        })?;
        buf[..n].to_vec()
    };
    if let Err(err) = validate_pe_header_with_floor(&head, meta.len(), min_pe_bytes) {
        let _ = remove_temp_file_explicit(staged_tmp);
        return Err(InstallError::InvalidBinary(err));
    }

    // 2. Mandatory SHA-256 verification before stopping the old app or modifying disk
    let Some(expected_sha) = expected_sha256 else {
        let _ = remove_temp_file_explicit(staged_tmp);
        return Err(InstallError::Sha256Failed(
            "Release metadata missing required SHA-256 digest".into(),
        ));
    };
    let actual_sha = mono_core::updater::compute_file_sha256(staged_tmp).map_err(|e| {
        let _ = remove_temp_file_explicit(staged_tmp);
        InstallError::Sha256Failed(e)
    })?;
    if !actual_sha.eq_ignore_ascii_case(expected_sha) {
        let _ = remove_temp_file_explicit(staged_tmp);
        return Err(InstallError::Sha256Failed(format!(
            "SHA-256 mismatch: expected {}, got {}",
            expected_sha, actual_sha
        )));
    }

    // 3. Stop running old/managed process (caller-supplied hook)
    if let Err(err) = before_swap() {
        let _ = remove_temp_file_explicit(staged_tmp);
        return Err(err);
    }

    // 4. Atomic swap into `managed_exe` via sibling `<exe>.old` with rollback on error
    let managed_dir = managed_exe
        .parent()
        .ok_or_else(|| InstallError::Io("Invalid managed target path".into()))?;
    let backup_old = managed_dir.join(format!("{}.old", expected_exe_name));

    if backup_old.exists() {
        let _ = safe_delete_exe_with_retries(&backup_old, Some(managed_exe), expected_exe_name);
    }

    let mut swapped = false;
    let mut last_err = String::new();
    let mut created_backup = false;

    for _ in 0..8 {
        if managed_exe.exists() {
            match fs::rename(managed_exe, &backup_old) {
                Ok(()) => created_backup = true,
                Err(e) => {
                    last_err = format!("Target binary locked: {}", e);
                    std::thread::sleep(Duration::from_millis(180));
                    continue;
                }
            }
        }
        match fs::rename(staged_tmp, managed_exe) {
            Ok(()) => {
                swapped = true;
                break;
            }
            Err(e) => {
                last_err = format!("Swap rename failed: {}", e);
                if created_backup && backup_old.exists() && !managed_exe.exists() {
                    if let Err(rb_err) = fs::rename(&backup_old, managed_exe) {
                        last_err.push_str(&format!("; rollback failed: {}", rb_err));
                    } else {
                        created_backup = false;
                    }
                }
                std::thread::sleep(Duration::from_millis(180));
            }
        }
    }

    if !swapped {
        let _ = remove_temp_file_explicit(staged_tmp);
        return Err(InstallError::SwapFailedRolledBack(last_err));
    }

    let mut warnings = Vec::new();
    let enqueue_locked = |locked_path: &Path| {
        if let Some(qpath) = pending_queue_override {
            let mut q = mono_core::replace::PendingDeleteQueue::load_from(qpath);
            if q.push(locked_path, expected_exe_name) {
                let _ = q.save_to(qpath);
            }
        } else {
            let _ = enqueue_pending_delete(locked_path, expected_exe_name);
        }
    };

    // 5. Remove `<managed_exe>.old` if created during swap
    if created_backup && backup_old.exists() {
        match safe_delete_exe_with_retries(&backup_old, Some(managed_exe), expected_exe_name) {
            DeleteOutcome::Deleted | DeleteOutcome::AlreadyGone | DeleteOutcome::Skipped(_) => {}
            DeleteOutcome::Locked { path, .. } => {
                enqueue_locked(&path);
                warnings.push(InstallWarning::OldLockedQueued(path));
            }
        }
    }

    // 6. Remove previous primary copy `old_path` when distinct from `managed_exe`
    if let Some(old_p) = old_path {
        if !is_same_path(old_p, managed_exe) {
            match safe_delete_exe_with_retries(old_p, Some(managed_exe), expected_exe_name) {
                DeleteOutcome::Deleted => {
                    // Clean directly associated `.old`/`.tmp` next to `old_p` (strict filename check)
                    if let Some(old_dir) = old_p.parent() {
                        for suffix in [".old", ".tmp", ".part"] {
                            let assoc = old_dir.join(format!("{}{}", expected_exe_name, suffix));
                            if assoc.exists() {
                                if let DeleteOutcome::Locked { path, .. } =
                                    safe_delete_exe_with_retries(
                                        &assoc,
                                        Some(managed_exe),
                                        expected_exe_name,
                                    )
                                {
                                    enqueue_locked(&path);
                                }
                            }
                        }
                    }
                }
                DeleteOutcome::AlreadyGone => {}
                DeleteOutcome::Skipped(DeleteSkipReason::DevBuildSkipped) => {
                    warnings.push(InstallWarning::DevBuildSkipped(old_p.to_path_buf()));
                }
                DeleteOutcome::Skipped(_) => {}
                DeleteOutcome::Locked { path, .. } => {
                    enqueue_locked(&path);
                    warnings.push(InstallWarning::OldLockedQueued(path));
                }
            }
        }
    }

    Ok(warnings)
}

/// Guaranteed replace-on-install/update pipeline (Scenarios A & B):
/// 1. Records `old_path` and checks running PIDs matching `old_path` / `managed_exe`.
/// 2. Downloads into `<managed_dir>\<exe>.tmp` (HTTPS + post-redirect check + timeouts).
/// 3. Validates PE `MZ` header and mandatory SHA-256 (aborts cleanly leaving `old_path` intact on error).
/// 4. Gracefully stops running old copy via `Local\mono_shutdown_pid_<pid>` (never blind-kills).
/// 5. Swaps `.tmp` into canonical `managed_exe` via `.old` with rollback on error.
/// 6. Updates `HKCU\...\Run` (preserving arguments) and `monopress` Explorer context menu.
/// 7. Deletes `old_path` (with dev-build/same-path/data-dir guards & `pending_delete` fallback).
/// 8. Relaunches new `managed_exe` `--minimized` if `was_running == true`.
pub fn install_or_replace_app(
    spec: &SuiteAppSpec,
    release: &ReleaseInfo,
    old_path: Option<&Path>,
    cfg: &HubConfig,
    progress: &DownloadProgress,
    on_progress: impl Fn(),
) -> Result<InstallOutcome, InstallError> {
    let url = release.exe_download_url.as_deref().ok_or_else(|| {
        InstallError::Network(format!("No .exe asset in release {}", release.tag_name))
    })?;
    if !url.trim().starts_with("https://") {
        return Err(InstallError::Network(format!(
            "Refusing non-HTTPS download URL: {}",
            url
        )));
    }

    let managed_exe = cfg.managed_exe_path(spec);
    let managed_dir = cfg.install_dir_path();
    fs::create_dir_all(&managed_dir).map_err(|e| {
        InstallError::Io(format!(
            "Failed to create {}: {}",
            managed_dir.display(),
            e
        ))
    })?;

    let staged_tmp = managed_dir.join(format!("{}.tmp", spec.exe_name));
    let _ = remove_temp_file_explicit(&staged_tmp);

    // Step 2: Download to `.tmp` in managed directory
    wininet_download_to_file(url, &staged_tmp, release.exe_size, progress, &on_progress)
        .map_err(InstallError::Network)?;

    // Track whether the target copy (old_path or managed_exe) was running
    let mut was_running = false;
    let allow_wm_close = matches!(spec.id, "monopress" | "monodrop");

    let mut warnings = finalize_staged_replacement(
        &staged_tmp,
        release.exe_sha256.as_deref(),
        MIN_VALID_EXE_BYTES,
        &managed_exe,
        old_path,
        spec.exe_name,
        None,
        || {
            // Preserve sidecar binaries (sing-box / ffmpeg) before stopping & removing old copy
            if let Some(old_p) = old_path {
                preserve_sidecars_if_needed(spec, old_p, &managed_dir);
            }

            // Collect PIDs running specifically from `old_path` or `managed_exe`
            let mut target_pids = Vec::new();
            if let Some(old_p) = old_path {
                for pid in pids_matching_exe_path(spec.exe_name, old_p) {
                    if !target_pids.contains(&pid) {
                        target_pids.push(pid);
                    }
                }
            }
            for pid in pids_matching_exe_path(spec.exe_name, &managed_exe) {
                if !target_pids.contains(&pid) {
                    target_pids.push(pid);
                }
            }

            if !target_pids.is_empty() {
                was_running = true;
                stop_pids_gracefully(&target_pids, allow_wm_close, 3000).map_err(|_| {
                    InstallError::CouldNotStopRunning {
                        full_name: spec.full_name.to_string(),
                    }
                })?;
            }
            Ok(())
        },
    )?;

    // Step 7: Update system references (HKCU\...\Run & monopress Explorer context menu)
    if let Err(e) = update_app_autostart_if_needed(spec, old_path, &managed_exe) {
        warnings.push(InstallWarning::SystemLinkNote(format!(
            "Autostart update warning: {}",
            e
        )));
    }
    if spec.id == "monopress" {
        if let Some(old_p) = old_path {
            if !is_same_path(old_p, &managed_exe) {
                if let Err(e) = update_monopress_context_menu_if_matches(old_p, &managed_exe) {
                    warnings.push(InstallWarning::SystemLinkNote(format!(
                        "Explorer menu update warning: {}",
                        e
                    )));
                }
            }
        }
    }

    // Step 9: Relaunch new managed binary if the previous copy was running
    let restarted = was_running && launch_app(&managed_exe, true).is_ok();

    Ok(InstallOutcome {
        managed_path: managed_exe,
        tag: release.tag_name.clone(),
        warnings,
        restarted,
    })
}

fn wininet_get_text(url: &str) -> Result<String, String> {
    unsafe {
        let ua_w = to_wide(USER_AGENT);
        let h_inet = InternetHandle::new(InternetOpenW(
            ua_w.as_ptr(),
            INTERNET_OPEN_TYPE_PRECONFIG,
            null(),
            null(),
            0,
        ))
        .ok_or_else(|| "InternetOpenW failed".to_string())?;
        set_wininet_timeouts(h_inet.as_ptr(), 20_000);

        let headers = "Accept: application/vnd.github+json\r\n";
        let headers_w = to_wide(headers);
        let url_w = to_wide(url);
        let flags = INTERNET_FLAG_SECURE | INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE;

        let h_url = InternetHandle::new(InternetOpenUrlW(
            h_inet.as_ptr(),
            url_w.as_ptr(),
            headers_w.as_ptr(),
            (headers_w.len().saturating_sub(1)) as u32,
            flags,
            0,
        ))
        .ok_or_else(|| "Network request failed".to_string())?;
        verify_final_https_url(h_url.as_ptr())?;

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        if HttpQueryInfoW(
            h_url.as_ptr(),
            HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
            &mut status_code as *mut u32 as *mut _,
            &mut status_len,
            null_mut(),
        ) != 0
            && status_code >= 400
        {
            return Err(format!("GitHub HTTP {}", status_code));
        }

        let mut buf = Vec::with_capacity(16 * 1024);
        let mut chunk = [0u8; 4096];
        loop {
            let mut read: u32 = 0;
            let ok = InternetReadFile(
                h_url.as_ptr(),
                chunk.as_mut_ptr() as *mut _,
                chunk.len() as u32,
                &mut read,
            );
            if ok == 0 || read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read as usize]);
            if buf.len() > 512 * 1024 {
                break;
            }
        }

        String::from_utf8(buf).map_err(|_| "Non-UTF8 response from GitHub".into())
    }
}

fn wininet_download_to_file(
    url: &str,
    dest: &Path,
    expected_size: u64,
    progress: &DownloadProgress,
    on_progress: &impl Fn(),
) -> Result<(), String> {
    unsafe {
        let ua_w = to_wide(USER_AGENT);
        let h_inet = InternetHandle::new(InternetOpenW(
            ua_w.as_ptr(),
            INTERNET_OPEN_TYPE_PRECONFIG,
            null(),
            null(),
            0,
        ))
        .ok_or_else(|| "InternetOpenW failed".to_string())?;
        set_wininet_timeouts(h_inet.as_ptr(), 30_000);

        let url_w = to_wide(url);
        let flags = INTERNET_FLAG_SECURE | INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE;
        let h_url = InternetHandle::new(InternetOpenUrlW(
            h_inet.as_ptr(),
            url_w.as_ptr(),
            null(),
            0,
            flags,
            0,
        ))
        .ok_or_else(|| "Download request failed".to_string())?;
        verify_final_https_url(h_url.as_ptr())?;

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        if HttpQueryInfoW(
            h_url.as_ptr(),
            HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
            &mut status_code as *mut u32 as *mut _,
            &mut status_len,
            null_mut(),
        ) != 0
            && status_code >= 400
        {
            return Err(format!("Download HTTP {}", status_code));
        }

        let mut content_len: u32 = 0;
        let mut cl_size: u32 = std::mem::size_of::<u32>() as u32;
        let total = if HttpQueryInfoW(
            h_url.as_ptr(),
            HTTP_QUERY_CONTENT_LENGTH | HTTP_QUERY_FLAG_NUMBER,
            &mut content_len as *mut u32 as *mut _,
            &mut cl_size,
            null_mut(),
        ) != 0
            && content_len > 0
        {
            content_len as u64
        } else {
            expected_size
        };
        progress.total.store(total, AtomicOrdering::Relaxed);

        let mut file = File::create(dest).map_err(|e| format!("Create file failed: {}", e))?;

        let mut chunk = vec![0u8; 32 * 1024];
        let mut written = 0u64;
        let mut since_notify = 0u64;
        let mut io_err: Option<String> = None;

        loop {
            let mut read: u32 = 0;
            let ok = InternetReadFile(
                h_url.as_ptr(),
                chunk.as_mut_ptr() as *mut _,
                chunk.len() as u32,
                &mut read,
            );
            if ok == 0 {
                io_err = Some("Connection interrupted while downloading".into());
                break;
            }
            if read == 0 {
                break;
            }
            if let Err(e) = file.write_all(&chunk[..read as usize]) {
                io_err = Some(format!("Disk write error: {}", e));
                break;
            }
            written += read as u64;
            since_notify += read as u64;
            progress.downloaded.store(written, AtomicOrdering::Relaxed);
            if since_notify >= 64 * 1024 {
                since_notify = 0;
                on_progress();
            }
        }

        let flush_err = file.flush().err();
        drop(file);
        on_progress();

        if let Some(err) = io_err.or_else(|| flush_err.map(|e| format!("Flush error: {}", e))) {
            let _ = remove_temp_file_explicit(dest);
            return Err(err);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::SUITE_APPS;

    #[test]
    fn semver_handles_letter_suffixes() {
        assert!(is_newer_version("v0.4.0c", "v0.4.0"));
        assert!(is_newer_version("v0.4.0c", "v0.4.0b"));
        assert!(is_newer_version("v0.4.1", "v0.4.0c"));
        assert!(!is_newer_version("v0.3.0", "v0.3.0"));
        assert!(!is_newer_version("v0.2.9", "v0.3.0"));
        assert!(is_newer_version("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer_version("1.0.0-rc.1", "1.0.0"));
        assert!(is_newer_version("1.0.0-rc.10", "1.0.0-rc.2"));
        assert!(is_newer_version("1.0.0-alpha.beta", "1.0.0-alpha.1"));
        assert_eq!(compare_versions("1.0.0+build.2", "1.0.0+build.1"), Ordering::Equal);
    }

    #[test]
    fn parses_github_release_payload() {
        let json = r#"{
            "tag_name": "v0.4.0c",
            "html_url": "https://github.com/panicattack123123/monocap/releases/tag/v0.4.0c",
            "published_at": "2026-12-17T22:10:00Z",
            "assets": [
                {"name": "checksums.txt", "size": 120, "browser_download_url": "https://example.com/c.txt"},
                {"name": "monocap.exe", "size": 7371264, "browser_download_url": "https://example.com/monocap.exe"}
            ]
        }"#;
        let spec = SUITE_APPS.iter().find(|a| a.id == "monocap").unwrap();
        let rel = parse_release_json(json, spec).unwrap();
        assert_eq!(rel.tag_name, "v0.4.0c");
        assert_eq!(rel.published_at.as_deref(), Some("2026-12-17"));
        assert_eq!(
            rel.exe_download_url.as_deref(),
            Some("https://example.com/monocap.exe")
        );
        assert_eq!(rel.exe_size, 7371264);
    }

    #[test]
    fn pe_header_validation_rejects_html_or_tiny_files() {
        assert!(validate_pe_header(b"<!DOCTYPE", 8_000_000).is_err());
        assert!(validate_pe_header(b"MZ\x90\x00", 1024).is_err());
        assert!(validate_pe_header(b"MZ\x90\x00", 6_500_000).is_ok());
    }

    #[test]
    fn catalog_includes_monodrop_and_parses_release() {
        let spec = SUITE_APPS.iter().find(|a| a.id == "monodrop").unwrap();
        let json = r#"{
            "tag_name": "v0.1.0",
            "html_url": "https://github.com/panicattack123123/monodrop/releases/tag/v0.1.0",
            "assets": [
                {"name": "monodrop.exe", "size": 5976883, "browser_download_url": "https://example.com/monodrop.exe"}
            ]
        }"#;
        let rel = parse_release_json(json, spec).unwrap();
        assert_eq!(rel.tag_name, "v0.1.0");
        assert_eq!(
            rel.exe_download_url.as_deref(),
            Some("https://example.com/monodrop.exe")
        );
    }

    #[test]
    fn catalog_includes_monopress_and_parses_release() {
        let spec = SUITE_APPS.iter().find(|a| a.id == "monopress").unwrap();
        let json = r#"{
            "tag_name": "v0.1.0",
            "html_url": "https://github.com/panicattack123123/monopress/releases/tag/v0.1.0",
            "assets": [
                {"name": "monopress.exe", "size": 6813696, "browser_download_url": "https://example.com/monopress.exe"}
            ]
        }"#;
        let rel = parse_release_json(json, spec).unwrap();
        assert_eq!(rel.tag_name, "v0.1.0");
        assert_eq!(
            rel.exe_download_url.as_deref(),
            Some("https://example.com/monopress.exe")
        );
    }

    #[test]
    fn replacement_failure_preserves_old_path_and_does_not_queue_delete() {
        let root = std::env::temp_dir().join(format!("monohub_rep_fail_{}", std::process::id()));
        let ext_dir = root.join("ext");
        let managed_dir = root.join("managed");
        let _ = fs::create_dir_all(&ext_dir);
        let _ = fs::create_dir_all(&managed_dir);

        let old_exe = ext_dir.join("monomix.exe");
        let managed_exe = managed_dir.join("monomix.exe");
        let staged_tmp = managed_dir.join("monomix.exe.tmp");
        let queue_path = root.join("pending_delete.json");

        fs::write(&old_exe, b"MZ\x90\x00old-binary-bytes").unwrap();
        fs::write(&staged_tmp, b"MZ\x90\x00new-binary-bytes").unwrap();

        let bad_sha = "0".repeat(64);
        let res = finalize_staged_replacement(
            &staged_tmp,
            Some(&bad_sha),
            8,
            &managed_exe,
            Some(&old_exe),
            "monomix.exe",
            Some(&queue_path),
            || Ok(()),
        );

        assert!(matches!(res, Err(InstallError::Sha256Failed(_))));
        assert!(old_exe.exists(), "old_path must remain untouched on SHA-256 failure");
        assert!(!managed_exe.exists(), "managed_exe must not be created on failure");
        assert!(!staged_tmp.exists(), ".tmp must be cleaned on failure");
        assert!(!queue_path.exists(), "nothing should be queued on failure");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn replacement_ext_to_managed_deletes_only_old_exe_and_skips_dev_builds() {
        let root = std::env::temp_dir().join(format!("monohub_rep_ok_{}", std::process::id()));
        let ext_dir = root.join("downloads");
        let managed_dir = root.join("managed");
        let dev_dir = root.join("target").join("release");
        let _ = fs::create_dir_all(&ext_dir);
        let _ = fs::create_dir_all(&managed_dir);
        let _ = fs::create_dir_all(&dev_dir);

        // 1. Normal ext copy + unrelated neighbor file
        let old_exe = ext_dir.join("monobar.exe");
        let keep_note = ext_dir.join("notes.txt");
        let managed_exe = managed_dir.join("monobar.exe");
        let staged_tmp = managed_dir.join("monobar.exe.tmp");
        let queue_path = root.join("pending_delete.json");

        fs::write(&old_exe, b"MZ\x90\x00old-version").unwrap();
        fs::write(&keep_note, b"keep me").unwrap();
        fs::write(&staged_tmp, b"MZ\x90\x00new-version-v2").unwrap();
        let sha = mono_core::updater::compute_file_sha256(&staged_tmp).unwrap();

        let warnings = finalize_staged_replacement(
            &staged_tmp,
            Some(&sha),
            8,
            &managed_exe,
            Some(&old_exe),
            "monobar.exe",
            Some(&queue_path),
            || Ok(()),
        )
        .unwrap();

        assert!(warnings.is_empty());
        assert!(managed_exe.exists());
        assert_eq!(fs::read(&managed_exe).unwrap(), b"MZ\x90\x00new-version-v2");
        assert!(!old_exe.exists(), "old ext binary must be deleted");
        assert!(keep_note.exists(), "neighbor user files in ext folder must stay intact");

        // 2. Same-path managed update swaps via .old and leaves zero .old behind
        let staged_tmp2 = managed_dir.join("monobar.exe.tmp");
        fs::write(&staged_tmp2, b"MZ\x90\x00new-version-v3").unwrap();
        let sha2 = mono_core::updater::compute_file_sha256(&staged_tmp2).unwrap();
        let warnings2 = finalize_staged_replacement(
            &staged_tmp2,
            Some(&sha2),
            8,
            &managed_exe,
            Some(&managed_exe),
            "monobar.exe",
            Some(&queue_path),
            || Ok(()),
        )
        .unwrap();
        assert!(warnings2.is_empty());
        assert_eq!(fs::read(&managed_exe).unwrap(), b"MZ\x90\x00new-version-v3");
        assert!(!managed_dir.join("monobar.exe.old").exists());

        // 3. Dev build in target\release must NOT be deleted
        let dev_exe = dev_dir.join("monobar.exe");
        let staged_tmp3 = managed_dir.join("monobar.exe.tmp");
        fs::write(&dev_exe, b"MZ\x90\x00dev-build").unwrap();
        fs::write(&staged_tmp3, b"MZ\x90\x00new-version-v4").unwrap();
        let sha3 = mono_core::updater::compute_file_sha256(&staged_tmp3).unwrap();
        let warnings3 = finalize_staged_replacement(
            &staged_tmp3,
            Some(&sha3),
            8,
            &managed_exe,
            Some(&dev_exe),
            "monobar.exe",
            Some(&queue_path),
            || Ok(()),
        )
        .unwrap();
        assert!(dev_exe.exists(), "dev build inside target/release must NOT be deleted");
        assert!(warnings3
            .iter()
            .any(|w| matches!(w, InstallWarning::DevBuildSkipped(_))));

        let _ = fs::remove_dir_all(&root);
    }
}
