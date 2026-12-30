use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use mono_core::replace::{
    enqueue_pending_delete, is_same_path, normalize_windows_path, rewrite_command_exe_path,
    safe_delete_exe_with_retries, split_command_exe_and_args, DeleteOutcome,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, BOOL, HWND, INVALID_HANDLE_VALUE, LPARAM,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};

pub use mono_core::win::{
    apply_dwm_style_for_theme, get_foreground_hwnd, get_system_dpi, hide_hwnd,
    hide_window_and_restore_focus, is_autostart_enabled, park_hwnd_offscreen,
    prepare_foreground_focus, request_graceful_shutdown_pid, set_autostart, set_hwnd_topmost,
    set_toolwindow_style, show_window_fullscreen_aware, to_wide, wait_for_pid_exit,
    wake_hidden_hwnd, ChildTraySuppressor, MonitorTarget, RevealOptions, ShutdownResult,
    SingleInstanceGuard, WindowAnchor,
};

use crate::catalog::{HubConfig, SuiteAppSpec, SUITE_APPS};

const RUN_REG_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Default)]
pub struct RunningProcess {
    pub pids: Vec<u32>,
    pub instances: Vec<(u32, Option<PathBuf>)>,
    pub exe_path: Option<PathBuf>,
    pub ram_bytes: u64,
}

impl RunningProcess {
    pub fn ram_mb(&self) -> f32 {
        self.ram_bytes as f32 / (1024.0 * 1024.0)
    }
}

/// Snapshots all running `mono` suite processes (by lowercase exe filename) with PIDs,
/// full executable paths, and combined WorkingSet memory usage.
pub fn scan_running_suite_processes() -> HashMap<String, RunningProcess> {
    let mut map: HashMap<String, RunningProcess> = HashMap::new();
    let targets: Vec<&str> = SUITE_APPS.iter().map(|a| a.exe_name).collect();

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return map;
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe_lower = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();

                if let Some(&matched_exe) = targets.iter().find(|&&t| t == exe_lower) {
                    let pid = entry.th32ProcessID;
                    let (full_path, ram) = query_process_details(pid);
                    let slot = map.entry(matched_exe.to_string()).or_default();
                    slot.pids.push(pid);
                    slot.instances.push((pid, full_path.clone()));
                    if slot.exe_path.is_none() {
                        slot.exe_path = full_path;
                    }
                    slot.ram_bytes = slot.ram_bytes.saturating_add(ram);
                }

                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }

        CloseHandle(snap);
    }

    map
}

fn query_process_details(pid: u32) -> (Option<PathBuf>, u64) {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return (None, 0);
        }

        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let path = if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0
            && size > 0
        {
            Some(PathBuf::from(String::from_utf16_lossy(&buf[..size as usize])))
        } else {
            None
        };

        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ram = if K32GetProcessMemoryInfo(handle, &mut pmc, pmc.cb) != 0 {
            pmc.WorkingSetSize as u64
        } else {
            0
        };

        CloseHandle(handle);
        (path, ram)
    }
}

/// Parses an executable path from a `HKCU\...\Run` command line string
/// (e.g. `"C:\path\to\monobar.exe" --minimized` or `C:\mono\monobar.exe --minimized`).
pub fn parse_exe_from_run_value(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path_str = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        // Case-insensitive ASCII byte scan avoids UTF-8 byte-offset panic from `to_lowercase()`
        if let Some(pos) = trimmed
            .as_bytes()
            .windows(4)
            .position(|w| w.eq_ignore_ascii_case(b".exe"))
        {
            &trimmed[..pos + 4]
        } else {
            trimmed.split_whitespace().next()?
        }
    };
    let clean = path_str.trim();
    if clean.is_empty() {
        None
    } else {
        Some(PathBuf::from(clean))
    }
}

/// Reads the string value of `HKCU\...\Run\<name>` if present.
pub fn read_run_registry_value(value_name: &str) -> Option<String> {
    unsafe {
        let subkey = to_wide(RUN_REG_PATH);
        let mut hkey = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }

        let val_name = to_wide(value_name);
        let mut data_len: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut data_len,
        );
        if rc != 0 || data_len < 2 {
            RegCloseKey(hkey);
            return None;
        }

        let mut wide = vec![0u16; (data_len as usize).div_ceil(2)];
        let rc2 = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            null_mut(),
            null_mut(),
            wide.as_mut_ptr() as *mut u8,
            &mut data_len,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return None;
        }

        let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        Some(String::from_utf16_lossy(&wide[..end]))
    }
}

/// Checks if any of `spec.autostart_keys` is registered in `HKCU\...\Run`.
/// Returns `(is_enabled, parsed_exe_path)`.
pub fn inspect_app_autostart(spec: &SuiteAppSpec) -> (bool, Option<PathBuf>) {
    for &key in spec.autostart_keys {
        if let Some(val) = read_run_registry_value(key) {
            return (true, parse_exe_from_run_value(&val));
        }
    }
    (false, None)
}

fn write_run_registry_command(
    keys_to_clean: &[&str],
    primary_key: &str,
    command: &str,
) -> Result<(), String> {
    unsafe {
        let subkey = to_wide(RUN_REG_PATH);
        let mut hkey = null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed: {}", rc));
        }

        for &alias in keys_to_clean {
            let alias_w = to_wide(alias);
            let _ = RegDeleteValueW(hkey, alias_w.as_ptr());
        }

        let data = to_wide(command);
        let primary_w = to_wide(primary_key);
        let rc2 = RegSetValueExW(
            hkey,
            primary_w.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            (data.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            Err(format!("RegSetValueExW failed: {}", rc2))
        } else {
            Ok(())
        }
    }
}

/// If autostart is already enabled for `spec` (or any alias points to `old_path`),
/// updates `HKCU\...\Run` to point to `new_path` while preserving all existing launch arguments.
pub fn update_app_autostart_if_needed(
    spec: &SuiteAppSpec,
    old_path: Option<&Path>,
    new_path: &Path,
) -> Result<bool, String> {
    // If a Windows Scheduled Task already owns autostart (e.g. MonovpnAutostart for elevated TUN),
    // clean any duplicate HKCU\...\Run entries instead of keeping two startup triggers.
    if !spec.task_names.is_empty() && query_task_scheduler_exe(spec.task_names).is_some() {
        let _ = clear_run_registry_aliases(spec.autostart_keys);
        return Ok(false);
    }

    let mut existing_raw: Option<String> = None;
    for &key in spec.autostart_keys {
        if let Some(val) = read_run_registry_value(key) {
            existing_raw = Some(val);
            break;
        }
    }

    let Some(raw) = existing_raw else {
        return Ok(false);
    };

    let safe_new = normalize_discovered_exe(new_path, spec.exe_name);
    if !is_valid_pe_exe(&safe_new) {
        return Err(format!(
            "Refusing to register non-executable autostart path: {}",
            safe_new.display()
        ));
    }

    // Rewrite preserving existing arguments (e.g. --minimized / --tray).
    // If existing value matches `old_path` or is the active autostart entry for this app, update it.
    let rewritten = match rewrite_command_exe_path(&raw, None, &safe_new) {
        Some(cmd) => cmd,
        None => format!("\"{}\" --minimized", safe_new.display()),
    };

    // Skip write only if already identical and under the primary key
    let already_exact = read_run_registry_value(spec.primary_autostart_key())
        .as_deref()
        .is_some_and(|v| v == rewritten)
        && old_path
            .and_then(|old| {
                split_command_exe_and_args(&raw).map(|(p, _)| !is_same_path(&p, old))
            })
            .unwrap_or(true);
    if already_exact {
        return Ok(false);
    }

    write_run_registry_command(spec.autostart_keys, spec.primary_autostart_key(), &rewritten)?;
    Ok(true)
}

/// On `monohub` startup, checks if `HKCU\...\Run\Monohub` still points to a different older
/// `monohub.exe` copy. If so, updates autostart (preserving arguments) to the current binary
/// and removes or queues the old `monohub.exe` safely (never touching dev builds).
pub fn reconcile_self_autostart_and_old_hub() -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    if !is_valid_pe_exe(&cur) {
        return None;
    }
    let raw = read_run_registry_value("Monohub")?;
    let (old_exe, _) = split_command_exe_and_args(&raw)?;
    if is_same_path(&old_exe, &cur) {
        return None;
    }

    // Only auto-migrate when running from a non-dev binary so cargo run during development
    // doesn't clobber the user's installed autostart path.
    if mono_core::replace::is_dev_build_path(&cur) {
        return None;
    }

    if let Some(rewritten) = rewrite_command_exe_path(&raw, Some(&old_exe), &cur) {
        let _ = write_run_registry_command(&["Monohub", "monohub"], "Monohub", &rewritten);
    }

    match safe_delete_exe_with_retries(&old_exe, Some(&cur), "monohub.exe") {
        DeleteOutcome::Deleted => Some(old_exe),
        DeleteOutcome::Locked { path, .. } => {
            let _ = enqueue_pending_delete(&path, "monohub.exe");
            None
        }
        DeleteOutcome::AlreadyGone | DeleteOutcome::Skipped(_) => None,
    }
}

fn clear_run_registry_aliases(keys_to_clean: &[&str]) -> Result<(), String> {
    unsafe {
        let subkey = to_wide(RUN_REG_PATH);
        let mut hkey = null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed: {}", rc));
        }
        for &alias in keys_to_clean {
            let alias_w = to_wide(alias);
            let _ = RegDeleteValueW(hkey, alias_w.as_ptr());
        }
        RegCloseKey(hkey);
        Ok(())
    }
}

/// Sets or removes `HKCU\...\Run` entry for a suite utility, cleaning any legacy alias keys
/// and avoiding duplicates when a Task Scheduler autostart entry (e.g. `MonovpnAutostart`) exists.
pub fn set_app_autostart(
    spec: &SuiteAppSpec,
    exe_path: &Path,
    enable: bool,
) -> Result<(), String> {
    let has_task = !spec.task_names.is_empty() && query_task_scheduler_exe(spec.task_names).is_some();
    if has_task {
        // Always clean duplicate HKCU\Run aliases when Scheduled Task exists.
        let _ = clear_run_registry_aliases(spec.autostart_keys);
        if enable {
            return Ok(());
        }
        for &tn in spec.task_names {
            let _ = std::process::Command::new("schtasks.exe")
                .args(["/Delete", "/F", "/TN", tn])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        if query_task_scheduler_exe(spec.task_names).is_some() {
            return Err("Задача Планировщика требует прав администратора — отключи автозапуск внутри mono.vpn".to_string());
        }
        return Ok(());
    }

    unsafe {
        let subkey = to_wide(RUN_REG_PATH);
        let mut hkey = null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed: {}", rc));
        }

        // Clean all aliases first to avoid duplicate startup entries
        for &alias in spec.autostart_keys {
            let alias_w = to_wide(alias);
            let _ = RegDeleteValueW(hkey, alias_w.as_ptr());
        }

        let res = if enable {
            let safe_exe = normalize_discovered_exe(exe_path, spec.exe_name);
            if !is_valid_pe_exe(&safe_exe) {
                RegCloseKey(hkey);
                return Err(format!(
                    "Refusing to register non-executable autostart path: {}",
                    safe_exe.display()
                ));
            }
            let cmd = format!("\"{}\" --minimized", safe_exe.display());
            let data = to_wide(&cmd);
            let primary_w = to_wide(spec.primary_autostart_key());
            let rc2 = RegSetValueExW(
                hkey,
                primary_w.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            );
            if rc2 != 0 {
                Err(format!("RegSetValueExW failed: {}", rc2))
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };

        RegCloseKey(hkey);
        res
    }
}

/// Validates that `path` exists, has a `.exe` extension, is a non-empty regular file,
/// and starts with the PE `MZ` header.
///
/// Enforcing `.exe` prevents Windows from opening renamed in-place update backups
/// like `monovpn.exe.old.prev` in Notepad via ShellExecute/Run.
pub fn is_valid_pe_exe(path: &Path) -> bool {
    let is_exe_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe_ext {
        return false;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 2 {
        return false;
    }
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).is_ok() && magic == *b"MZ"
}

/// If `path` points to a renamed backup (e.g. `monovpn.exe.old.prev` returned by
/// `QueryFullProcessImageNameW` after an in-place update), resolves it back to the
/// sibling canonical `<expected_exe_name>` in the same directory when present.
pub fn normalize_discovered_exe(path: &Path, expected_exe_name: &str) -> PathBuf {
    if is_valid_pe_exe(path) {
        return path.to_path_buf();
    }
    if let Some(parent) = path.parent() {
        let sibling = parent.join(expected_exe_name);
        if is_valid_pe_exe(&sibling) {
            return sibling;
        }
    }
    path.to_path_buf()
}

/// Extracts `<Command>...</Command>` path from a Windows Task Scheduler XML export.
pub fn extract_command_from_task_xml(raw_bytes: &[u8]) -> Option<PathBuf> {
    let text = if raw_bytes.len() >= 2 && raw_bytes[0] == 0xFF && raw_bytes[1] == 0xFE {
        let u16s: Vec<u16> = raw_bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else if raw_bytes.len() >= 4 && raw_bytes[1] == 0 && raw_bytes[3] == 0 {
        let u16s: Vec<u16> = raw_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(raw_bytes).into_owned()
    };

    let start = text.find("<Command>")? + "<Command>".len();
    let end = text[start..].find("</Command>")?;
    let cmd = text[start..start + end]
        .trim()
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    parse_exe_from_run_value(&cmd)
}

/// Queries Windows Task Scheduler for any configured task name of `spec`, returning
/// the executable path if the task exists.
pub fn query_task_scheduler_exe(task_names: &[&str]) -> Option<PathBuf> {
    for &tn in task_names {
        let out = std::process::Command::new("schtasks.exe")
            .args(["/Query", "/TN", tn, "/XML"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if out.status.success() {
            if let Some(p) = extract_command_from_task_xml(&out.stdout) {
                return Some(p);
            }
        }
    }
    None
}

/// Scans Windows Task Scheduler once for all suite apps (designed to run on a background thread).
pub fn scan_task_scheduler_paths() -> HashMap<&'static str, PathBuf> {
    let mut map = HashMap::new();
    for spec in SUITE_APPS {
        if let Some(p) = query_task_scheduler_exe(spec.task_names) {
            map.insert(spec.id, p);
        }
    }
    map
}

/// Checks if `exe_path` resides inside `monohub`'s own managed folder or directly next to `monohub.exe`.
pub fn is_path_local_to_hub(exe_path: &Path, cfg: &HubConfig) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    if let Some(parent) = exe_path.parent() {
        let parent_n = norm(parent);
        if parent_n == norm(&cfg.install_dir_path()) {
            return true;
        }
        if let Ok(cur) = std::env::current_exe() {
            if let Some(hub_dir) = cur.parent() {
                if parent_n == norm(hub_dir) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct DiscoveredApp {
    pub path: PathBuf,
    pub is_external: bool,
    pub from_running_process: bool,
    pub stale_config_cleared: bool,
}

/// Resolves the best valid PE `.exe` path for an app in strict priority order:
/// 1. Local `monohub` folder (`<install_dir>\<exe>` or sibling next to `monohub.exe`)
/// 2. Saved path in `config.json` (verified PE; flags stale path if deleted/invalid)
/// 3. Active Windows process (`QueryFullProcessImageNameW`)
/// 4. Windows Autostart (`HKCU\...\Run` and Task Scheduler)
/// 5. Standard paths (`%LOCALAPPDATA%\mono`, `%APPDATA%\mono`, `PATH`, and depth-1 sibling folders)
pub fn discover_app_exe(
    spec: &SuiteAppSpec,
    cfg: &HubConfig,
    running: Option<&RunningProcess>,
    reg_path: Option<&PathBuf>,
    task_path: Option<&PathBuf>,
) -> Option<DiscoveredApp> {
    let mut stale_config_cleared = false;

    // 1. Local monohub folder (managed install dir or right next to monohub.exe)
    let managed = cfg.managed_exe_path(spec);
    if is_valid_pe_exe(&managed) {
        return Some(DiscoveredApp {
            path: managed,
            is_external: false,
            from_running_process: false,
            stale_config_cleared,
        });
    }
    if let Ok(cur) = std::env::current_exe() {
        if let Some(hub_dir) = cur.parent() {
            let sibling = hub_dir.join(spec.exe_name);
            if is_valid_pe_exe(&sibling) {
                return Some(DiscoveredApp {
                    path: sibling,
                    is_external: false,
                    from_running_process: false,
                    stale_config_cleared,
                });
            }
        }
    }

    // 2. Saved path in config
    if let Some(rec) = cfg.apps.get(spec.id) {
        if let Some(ref custom) = rec.custom_path {
            let p = PathBuf::from(custom);
            if is_valid_pe_exe(&p) {
                let is_ext = !is_path_local_to_hub(&p, cfg);
                return Some(DiscoveredApp {
                    path: p,
                    is_external: is_ext,
                    from_running_process: false,
                    stale_config_cleared,
                });
            } else {
                stale_config_cleared = true;
            }
        }
    }

    // 3. Active Windows process
    if let Some(run) = running {
        if let Some(ref raw_p) = run.exe_path {
            let p = normalize_discovered_exe(raw_p, spec.exe_name);
            if is_valid_pe_exe(&p) {
                let is_ext = !is_path_local_to_hub(&p, cfg);
                return Some(DiscoveredApp {
                    path: p,
                    is_external: is_ext,
                    from_running_process: true,
                    stale_config_cleared,
                });
            }
        }
    }

    // 4. Autostart (HKCU\...\Run + Task Scheduler)
    for raw_candidate in [reg_path, task_path].into_iter().flatten() {
        let candidate = normalize_discovered_exe(raw_candidate, spec.exe_name);
        if is_valid_pe_exe(&candidate) {
            let is_ext = !is_path_local_to_hub(&candidate, cfg);
            return Some(DiscoveredApp {
                path: candidate,
                is_external: is_ext,
                from_running_process: false,
                stale_config_cleared,
            });
        }
    }

    // 5. Standard paths (no full-disk scan)
    let mut std_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local).join("mono");
        std_dirs.push(base.clone());
        std_dirs.push(base.join("bin"));
    }
    if let Ok(roaming) = std::env::var("APPDATA") {
        let base = PathBuf::from(roaming).join("mono");
        std_dirs.push(base.clone());
        std_dirs.push(base.join("bin"));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            std_dirs.push(dir);
        }
    }

    for dir in std_dirs {
        let cand = dir.join(spec.exe_name);
        if is_valid_pe_exe(&cand) {
            let is_ext = !is_path_local_to_hub(&cand, cfg);
            return Some(DiscoveredApp {
                path: cand,
                is_external: is_ext,
                from_running_process: false,
                stale_config_cleared,
            });
        }
    }

    // Depth-1 subfolders next to monohub.exe (and depth-1 sibling folders of monohub's directory)
    if let Ok(cur) = std::env::current_exe() {
        if let Some(hub_dir) = cur.parent() {
            let scan_roots = [Some(hub_dir), hub_dir.parent()];
            for root in scan_roots.into_iter().flatten() {
                if let Ok(entries) = std::fs::read_dir(root) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_dir() {
                            let cand = p.join(spec.exe_name);
                            if is_valid_pe_exe(&cand) {
                                let is_ext = !is_path_local_to_hub(&cand, cfg);
                                return Some(DiscoveredApp {
                                    path: cand,
                                    is_external: is_ext,
                                    from_running_process: false,
                                    stale_config_cleared,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

/// Scans bounded standard locations (never full-disk) for any OTHER valid `.exe` copies
/// of `spec` distinct from `primary_exe`, so `Detail` can show an unobtrusive notice.
pub fn find_extra_app_copies(
    spec: &SuiteAppSpec,
    cfg: &HubConfig,
    primary_exe: &Path,
    running: Option<&RunningProcess>,
    reg_path: Option<&PathBuf>,
    task_path: Option<&PathBuf>,
) -> Vec<PathBuf> {
    let primary_norm = normalize_windows_path(primary_exe);
    let mut seen: Vec<String> = vec![primary_norm];
    let mut extras: Vec<PathBuf> = Vec::new();

    let mut consider = |raw_cand: &Path| {
        let cand = normalize_discovered_exe(raw_cand, spec.exe_name);
        if !is_valid_pe_exe(&cand) {
            return;
        }
        let norm = normalize_windows_path(&cand);
        if !seen.contains(&norm) {
            seen.push(norm);
            extras.push(cand);
        }
    };

    if let Some(run) = running {
        for (_, maybe_p) in &run.instances {
            if let Some(p) = maybe_p {
                consider(p);
            }
        }
    }
    for p in [reg_path, task_path].into_iter().flatten() {
        consider(p);
    }

    let managed = cfg.managed_exe_path(spec);
    consider(&managed);

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local).join("mono");
        dirs.push(base.clone());
        dirs.push(base.join("bin"));
    }
    if let Ok(roaming) = std::env::var("APPDATA") {
        let base = PathBuf::from(roaming).join("mono");
        dirs.push(base.clone());
        dirs.push(base.join("bin"));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            dirs.push(dir);
        }
    }
    for dir in dirs {
        consider(&dir.join(spec.exe_name));
    }

    if let Ok(cur) = std::env::current_exe() {
        if let Some(hub_dir) = cur.parent() {
            consider(&hub_dir.join(spec.exe_name));
            for root in [Some(hub_dir), hub_dir.parent()].into_iter().flatten() {
                if let Ok(entries) = std::fs::read_dir(root) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_dir() {
                            consider(&p.join(spec.exe_name));
                        }
                    }
                }
            }
        }
    }

    extras
}

/// Launches an app (or reveals/focuses it via its `SingleInstanceGuard` if already running).
pub fn launch_app(exe_path: &Path, minimized: bool) -> Result<(), String> {
    launch_app_with_opts(exe_path, minimized, false)
}

pub fn launch_app_with_opts(exe_path: &Path, minimized: bool, no_tray: bool) -> Result<(), String> {
    let mut cmd = std::process::Command::new(exe_path);
    if minimized {
        cmd.arg("--minimized");
    }
    if no_tray {
        cmd.arg("--no-tray");
    }
    if let Some(dir) = exe_path.parent() {
        cmd.current_dir(dir);
    }
    cmd.creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to launch {}: {}", exe_path.display(), e))
}

unsafe extern "system" fn enum_close_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let target_pids = &*(lparam as *const Vec<u32>);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != 0 && target_pids.contains(&pid) {
        let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
    1
}

/// Returns PIDs of running instances of `exe_name` whose executable path matches `target_path`
/// (resolved via canonicalized case-insensitive Windows path comparison).
pub fn pids_matching_exe_path(exe_name: &str, target_path: &Path) -> Vec<u32> {
    let proc_map = scan_running_suite_processes();
    let Some(info) = proc_map.get(exe_name) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for (pid, maybe_path) in &info.instances {
        if let Some(p) = maybe_path {
            let norm_p = normalize_discovered_exe(p, exe_name);
            if is_same_path(&norm_p, target_path) || is_same_path(p, target_path) {
                matched.push(*pid);
            }
        }
    }
    matched
}

/// Requests graceful shutdown for each PID in `pids` via `Local\mono_shutdown_pid_<pid>`.
/// If `allow_wm_close_fallback` is true (e.g. `monopress`, which genuinely exits on `WM_CLOSE`),
/// falls back to `WM_CLOSE` when an older binary does not register the shutdown event.
///
/// Never calls `TerminateProcess` blindly: if any target PID fails to close within `timeout_ms`,
/// returns `Err(...)` so the caller aborts cleanly and prompts the user to close the app manually.
pub fn stop_pids_gracefully(
    pids: &[u32],
    allow_wm_close_fallback: bool,
    timeout_ms: u32,
) -> Result<bool, String> {
    if pids.is_empty() {
        return Ok(false);
    }

    for &pid in pids {
        match request_graceful_shutdown_pid(pid, timeout_ms) {
            ShutdownResult::ExitedGracefully | ShutdownResult::AlreadyExited => {}
            ShutdownResult::NotSupportedOrAccessDenied => {
                if allow_wm_close_fallback {
                    let single = vec![pid];
                    unsafe {
                        let _ =
                            EnumWindows(Some(enum_close_proc), &single as *const Vec<u32> as LPARAM);
                    }
                    if wait_for_pid_exit(pid, timeout_ms) {
                        continue;
                    }
                }
                return Err(format!("PID {} does not support graceful shutdown or denied access", pid));
            }
            ShutdownResult::TimedOut => {
                return Err(format!("PID {} did not exit within {} ms", pid, timeout_ms));
            }
        }
    }

    Ok(true)
}

/// Gracefully stops all running instances of `spec` without blind `TerminateProcess`.
/// Returns `Ok(true)` if at least one instance was stopped cleanly, `Ok(false)` if none ran.
pub fn stop_app_gracefully(spec: &SuiteAppSpec) -> Result<bool, String> {
    let proc_map = scan_running_suite_processes();
    let Some(info) = proc_map.get(spec.exe_name) else {
        return Ok(false);
    };
    if info.pids.is_empty() {
        return Ok(false);
    }
    stop_pids_gracefully(
        &info.pids,
        matches!(spec.id, "monopress" | "monodrop"),
        3000,
    )
}

pub fn open_folder_in_explorer(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::process::Command::new("explorer.exe")
        .arg(dir)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_quoted_run_command() {
        let p = parse_exe_from_run_value(r#""C:\Users\kys\AppData\Local\mono\bin\monobar.exe" --minimized"#);
        assert_eq!(
            p,
            Some(PathBuf::from(r"C:\Users\kys\AppData\Local\mono\bin\monobar.exe"))
        );
    }

    #[test]
    fn parse_unquoted_run_command_with_spaces_before_exe() {
        let p = parse_exe_from_run_value(r"C:\My Apps\mono\monocap.exe --minimized");
        assert_eq!(p, Some(PathBuf::from(r"C:\My Apps\mono\monocap.exe")));
    }

    #[test]
    fn parse_unquoted_run_command_with_unicode_and_spaces() {
        let p = parse_exe_from_run_value("C:\\Пользователи\\İstanbul\\monocap.EXE --minimized");
        assert_eq!(
            p,
            Some(PathBuf::from("C:\\Пользователи\\İstanbul\\monocap.EXE"))
        );
    }

    #[test]
    fn parse_empty_run_command_returns_none() {
        assert_eq!(parse_exe_from_run_value("   "), None);
    }

    #[test]
    fn extracts_command_from_utf8_and_utf16_task_xml() {
        let xml = r#"<Task><Actions><Exec><Command>C:\mono\monovpn.exe</Command></Exec></Actions></Task>"#;
        assert_eq!(
            extract_command_from_task_xml(xml.as_bytes()),
            Some(PathBuf::from(r"C:\mono\monovpn.exe"))
        );

        let mut utf16 = vec![0xFFu8, 0xFEu8];
        for u in xml.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            extract_command_from_task_xml(&utf16),
            Some(PathBuf::from(r"C:\mono\monovpn.exe"))
        );
    }

    #[test]
    fn valid_pe_check_enforces_mz_header_and_exe_extension() {
        let dir = std::env::temp_dir().join("monohub_pe_test");
        let _ = std::fs::create_dir_all(&dir);
        let bad = dir.join("bad.exe");
        let good = dir.join("monovpn.exe");
        let renamed_backup = dir.join("monovpn.exe.old.prev");
        let _ = std::fs::write(&bad, b"NOT_PE_HEADER");
        let _ = std::fs::write(&good, b"MZ\x90\x00test");
        let _ = std::fs::write(&renamed_backup, b"MZ\x90\x00test");
        assert!(!is_valid_pe_exe(&bad));
        assert!(is_valid_pe_exe(&good));
        assert!(!is_valid_pe_exe(&renamed_backup));
        assert_eq!(normalize_discovered_exe(&renamed_backup, "monovpn.exe"), good);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
