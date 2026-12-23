use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use windows_sys::Win32::Networking::WinInet::{
    HttpQueryInfoW, InternetCloseHandle, InternetOpenUrlW, InternetOpenW, InternetReadFile,
    HTTP_QUERY_CONTENT_LENGTH, HTTP_QUERY_FLAG_NUMBER, HTTP_QUERY_STATUS_CODE,
    INTERNET_FLAG_NO_CACHE_WRITE, INTERNET_FLAG_RELOAD, INTERNET_FLAG_SECURE,
    INTERNET_OPEN_TYPE_PRECONFIG,
};

use crate::catalog::{HubConfig, SuiteAppSpec};
use crate::win_api::{inspect_app_autostart, launch_app, set_app_autostart, stop_app_by_exe_name, to_wide};

const USER_AGENT: &str = concat!("monohub/", env!("CARGO_PKG_VERSION"));
const MIN_VALID_EXE_BYTES: u64 = 512 * 1024; // 512 KB sanity floor

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag_name: String,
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

/// Parses semver tags including optional letter suffix (e.g. `v0.4.0c` -> `(0, 4, 0, "c")`).
pub fn parse_version(tag: &str) -> (u32, u32, u32, String) {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let main = clean.split('-').next().unwrap_or(clean);
    let parts: Vec<&str> = main.split('.').collect();

    let major = parts.first().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);

    let (patch, suffix) = if let Some(p_raw) = parts.get(2) {
        let num_len = p_raw.bytes().take_while(|b| b.is_ascii_digit()).count();
        let num = p_raw[..num_len].parse::<u32>().unwrap_or(0);
        let suf = p_raw[num_len..].to_lowercase();
        (num, suf)
    } else {
        (0, String::new())
    };

    (major, minor, patch, suffix)
}

pub fn compare_versions(a: &str, b: &str) -> Ordering {
    parse_version(a).cmp(&parse_version(b))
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
        // Prefer exact exe_name match, fallback to first `.exe` asset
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

pub fn validate_pe_header(first_bytes: &[u8], total_size: u64) -> Result<(), String> {
    if first_bytes.len() < 2 || first_bytes[0] != b'M' || first_bytes[1] != b'Z' {
        return Err("Downloaded file is not a valid Windows executable (missing MZ header)".into());
    }
    if total_size < MIN_VALID_EXE_BYTES {
        return Err(format!(
            "Downloaded binary too small ({} bytes)",
            total_size
        ));
    }
    Ok(())
}

/// Downloads an app release `.exe` into `existing_target_exe` (in-place update when already
/// installed, even in an external folder) or into `<install_dir>\<exe_name>` for fresh installs.
/// Safely stops any running instance, validates PE `MZ` header, atomically swaps the file,
/// preserves autostart, and restarts `--minimized` if it was previously running.
pub fn install_or_update_app(
    spec: &SuiteAppSpec,
    release: &ReleaseInfo,
    existing_target_exe: Option<&Path>,
    cfg: &HubConfig,
    progress: &DownloadProgress,
    on_progress: impl Fn(),
) -> Result<String, String> {
    let url = release
        .exe_download_url
        .as_deref()
        .ok_or_else(|| format!("No .exe asset in release {}", release.tag_name))?;

    let target_exe = match existing_target_exe {
        Some(p) => p.to_path_buf(),
        None => cfg.managed_exe_path(spec),
    };
    let target_dir = target_exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| cfg.install_dir_path());
    fs::create_dir_all(&target_dir)
        .map_err(|e| format!("Failed to create {}: {}", target_dir.display(), e))?;

    let part_exe = target_dir.join(format!("{}.part", spec.exe_name));

    // Stream download to `.part`
    wininet_download_to_file(url, &part_exe, release.exe_size, progress, &on_progress)?;

    // Validate PE header & size
    let meta = fs::metadata(&part_exe).map_err(|e| format!("Stat failed: {}", e))?;
    let head = {
        let mut f = File::open(&part_exe).map_err(|e| format!("Open failed: {}", e))?;
        let mut buf = [0u8; 4];
        use std::io::Read;
        let n = f.read(&mut buf).map_err(|e| format!("Read failed: {}", e))?;
        buf[..n].to_vec()
    };
    if let Err(err) = validate_pe_header(&head, meta.len()) {
        let _ = fs::remove_file(&part_exe);
        return Err(err);
    }

    // Verify SHA-256 digest when provided by GitHub Releases
    if let Some(ref expected_sha) = release.exe_sha256 {
        let actual_sha = mono_core::updater::compute_file_sha256(&part_exe).map_err(|e| {
            let _ = fs::remove_file(&part_exe);
            format!("SHA-256 check failed: {}", e)
        })?;
        if !actual_sha.eq_ignore_ascii_case(expected_sha) {
            let _ = fs::remove_file(&part_exe);
            return Err("SHA-256 checksum mismatch — download corrupted".into());
        }
    }

    // Stop running instance if active
    let was_running = stop_app_by_exe_name(spec.exe_name);

    // Swap file cleanly (retry briefly in case Windows Defender / OS releases file lock)
    let backup_exe = target_dir.join(format!("{}.old", spec.exe_name));
    let _ = fs::remove_file(&backup_exe);

    let mut swapped = false;
    let mut last_err = String::new();
    for _ in 0..8 {
        if target_exe.exists() {
            if let Err(e) = fs::rename(&target_exe, &backup_exe) {
                last_err = format!("Target binary locked: {}", e);
                std::thread::sleep(std::time::Duration::from_millis(180));
                continue;
            }
        }
        match fs::rename(&part_exe, &target_exe) {
            Ok(()) => {
                swapped = true;
                break;
            }
            Err(e) => {
                last_err = format!("Swap failed: {}", e);
                if backup_exe.exists() && !target_exe.exists() {
                    let _ = fs::rename(&backup_exe, &target_exe);
                }
                std::thread::sleep(std::time::Duration::from_millis(180));
            }
        }
    }

    if !swapped {
        let _ = fs::remove_file(&part_exe);
        return Err(last_err);
    }

    let _ = fs::remove_file(&backup_exe);

    // Keep autostart pointing to the newly installed/updated binary if enabled
    let (auto_on, _) = inspect_app_autostart(spec);
    if auto_on {
        let _ = set_app_autostart(spec, &target_exe, true);
    }

    if was_running {
        let _ = launch_app(&target_exe, true);
    }

    Ok(target_exe.to_string_lossy().to_string())
}

fn wininet_get_text(url: &str) -> Result<String, String> {
    unsafe {
        let ua_w = to_wide(USER_AGENT);
        let h_inet = InternetOpenW(
            ua_w.as_ptr(),
            INTERNET_OPEN_TYPE_PRECONFIG,
            null(),
            null(),
            0,
        );
        if h_inet.is_null() {
            return Err("InternetOpenW failed".into());
        }

        let headers = "Accept: application/vnd.github+json\r\n";
        let headers_w = to_wide(headers);
        let url_w = to_wide(url);
        let flags = INTERNET_FLAG_SECURE | INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE;

        let h_url = InternetOpenUrlW(
            h_inet,
            url_w.as_ptr(),
            headers_w.as_ptr(),
            (headers_w.len().saturating_sub(1)) as u32,
            flags,
            0,
        );
        if h_url.is_null() {
            InternetCloseHandle(h_inet);
            return Err("Network request failed".into());
        }

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        if HttpQueryInfoW(
            h_url,
            HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
            &mut status_code as *mut u32 as *mut _,
            &mut status_len,
            null_mut(),
        ) != 0
            && status_code >= 400
        {
            InternetCloseHandle(h_url);
            InternetCloseHandle(h_inet);
            return Err(format!("GitHub HTTP {}", status_code));
        }

        let mut buf = Vec::with_capacity(16 * 1024);
        let mut chunk = [0u8; 4096];
        loop {
            let mut read: u32 = 0;
            let ok = InternetReadFile(
                h_url,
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

        InternetCloseHandle(h_url);
        InternetCloseHandle(h_inet);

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
        let h_inet = InternetOpenW(
            ua_w.as_ptr(),
            INTERNET_OPEN_TYPE_PRECONFIG,
            null(),
            null(),
            0,
        );
        if h_inet.is_null() {
            return Err("InternetOpenW failed".into());
        }

        let url_w = to_wide(url);
        let flags = INTERNET_FLAG_SECURE | INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE;
        let h_url = InternetOpenUrlW(h_inet, url_w.as_ptr(), null(), 0, flags, 0);
        if h_url.is_null() {
            InternetCloseHandle(h_inet);
            return Err("Download request failed".into());
        }

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        if HttpQueryInfoW(
            h_url,
            HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
            &mut status_code as *mut u32 as *mut _,
            &mut status_len,
            null_mut(),
        ) != 0
            && status_code >= 400
        {
            InternetCloseHandle(h_url);
            InternetCloseHandle(h_inet);
            return Err(format!("Download HTTP {}", status_code));
        }

        let mut content_len: u32 = 0;
        let mut cl_size: u32 = std::mem::size_of::<u32>() as u32;
        let total = if HttpQueryInfoW(
            h_url,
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

        let mut file = match File::create(dest) {
            Ok(f) => f,
            Err(e) => {
                InternetCloseHandle(h_url);
                InternetCloseHandle(h_inet);
                return Err(format!("Create file failed: {}", e));
            }
        };

        let mut chunk = vec![0u8; 32 * 1024];
        let mut written = 0u64;
        let mut since_notify = 0u64;
        let mut io_err: Option<String> = None;

        loop {
            let mut read: u32 = 0;
            let ok = InternetReadFile(
                h_url,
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

        let _ = file.flush();
        InternetCloseHandle(h_url);
        InternetCloseHandle(h_inet);
        on_progress();

        if let Some(err) = io_err {
            let _ = fs::remove_file(dest);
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
}
