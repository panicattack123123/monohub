use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, Frame, Layout, Margin, Pos2, Rect, RichText, Rounding, Sense, Stroke,
    Vec2, ViewportCommand,
};
use mono_core::replace::{enqueue_pending_delete, safe_delete_exe_with_retries, DeleteOutcome};
use mono_core::theme::{
    contrast_fg, font_mono, font_mono_medium, font_ui, font_ui_semibold, ThemeMode, ThemeSync,
    ThemeTokens,
};
use mono_core::updater::{open_url, UpdaterConfig, UpdaterHandle};
use mono_core::widgets::{
    toast_overlay, update_badge_interactive, update_modal_overlay, update_settings_row,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::catalog::{
    default_install_dir, find_spec, HubConfig, SuiteAppSpec, SUITE_APPS, SUITE_HOTKEYS,
    SUITE_LANDING_URL,
};
use crate::github::{
    fetch_latest_release, install_or_replace_app, is_newer_version, DownloadProgress, InstallError,
    InstallOutcome, ReleaseInfo,
};
use crate::i18n::Lang;
use crate::tray::{AppTray, TrayAction};
use crate::win_api::{
    apply_dwm_style_for_theme, discover_app_exe, find_extra_app_copies, get_foreground_hwnd,
    hide_hwnd, hide_window_and_restore_focus, inspect_app_autostart, is_autostart_enabled,
    launch_app_with_opts, open_folder_in_explorer, park_hwnd_offscreen, prepare_foreground_focus,
    scan_running_suite_processes, scan_task_scheduler_paths, set_app_autostart, set_autostart,
    set_hwnd_topmost, set_toolwindow_style, show_window_fullscreen_aware, stop_app_gracefully,
    wake_hidden_hwnd, ChildTraySuppressor, MonitorTarget, RevealOptions, RunningProcess,
    SingleInstanceGuard, WindowAnchor,
};

pub const POPOVER_WIDTH: f32 = 368.0;
pub const POPOVER_HEIGHT: f32 = 480.0;

const SELF_AUTOSTART_KEY: &str = "Monohub";
const TRAY_BLUR_DEBOUNCE_MS: u64 = 180;
const SHOW_FOCUS_GRACE_MS: u64 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Settings,
    Hotkeys,
    Detail(&'static str),
}

enum WorkerMsg {
    ProcessSnapshot(HashMap<String, RunningProcess>),
    TaskSchedulerPaths(HashMap<&'static str, PathBuf>),
    ReleaseResult {
        app_id: &'static str,
        result: Result<ReleaseInfo, String>,
    },
    InstallFinished {
        app_id: &'static str,
        result: Result<InstallOutcome, InstallError>,
    },
    StopFinished {
        app_id: &'static str,
        result: Result<bool, String>,
    },
    UninstallFinished {
        app_id: &'static str,
        result: Result<Option<PathBuf>, String>,
    },
}

#[derive(Default)]
struct AppRuntimeState {
    exe_path: Option<PathBuf>,
    is_external: bool,
    extra_copies: Vec<PathBuf>,
    last_warning: Option<String>,
    running: Option<RunningProcess>,
    autostart: bool,
    release: Option<ReleaseInfo>,
    checking_release: bool,
    release_error: Option<String>,
    downloading: Option<DownloadProgress>,
    pending_toggle: Option<(bool, Instant)>,
}

pub struct MonohubApp {
    cfg: HubConfig,
    theme: ThemeSync,
    install_dir_buf: String,
    view: View,
    states: HashMap<&'static str, AppRuntimeState>,
    task_paths: HashMap<&'static str, PathBuf>,
    last_proc_snap: HashMap<String, RunningProcess>,
    install_queue: VecDeque<&'static str>,

    // Popover & tray lifecycle
    hwnd: isize,
    visible: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    show_requested: Arc<AtomicBool>,
    instance_guard: Option<Arc<SingleInstanceGuard>>,
    tray_suppressor: Option<ChildTraySuppressor>,
    start_minimized: bool,
    startup_stage: u8,
    pinned: bool,
    dialog_open: bool,
    confirm_delete: Option<&'static str>,
    last_blur: Option<Instant>,
    shown_at: Option<Instant>,
    pending_focus_frames: u8,
    prev_fg_hwnd: isize,
    ever_had_focus: bool,
    force_quit: bool,
    self_autostart: bool,
    tray: Option<AppTray>,

    // Async messaging
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    last_proc_scan: Instant,
    proc_scan_busy: Arc<AtomicBool>,

    // Self-updater & toast
    updater: UpdaterHandle,
    toast: Option<(String, Instant)>,
    brand_icon: egui::TextureHandle,
}

impl MonohubApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        guard: SingleInstanceGuard,
        start_minimized: bool,
    ) -> Self {
        let theme = ThemeSync::load_and_apply(&cc.egui_ctx);

        let hwnd = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        // Hide from Alt+Tab and taskbar, apply Windows 11 8px DWM rounding + border,
        // and park offscreen before Frame 0 so there is zero white flash.
        set_toolwindow_style(hwnd);
        apply_dwm_style_for_theme(hwnd, theme.tokens.is_dark, theme.tokens.border_colorref());
        park_hwnd_offscreen(hwnd);

        let cfg = HubConfig::load();
        let install_dir_buf = cfg.install_dir.clone();
        let visible = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let show_requested = Arc::new(AtomicBool::new(false));

        let tray = AppTray::new(cc.egui_ctx.clone(), hwnd, cfg.lang).ok();
        let tray_suppressor = if cfg.hide_child_trays {
            ChildTraySuppressor::acquire()
        } else {
            None
        };
        let guard_arc = Arc::new(guard);

        // Single-instance wake listener (0 wakeups/sec in idle via INFINITE wait)
        {
            let g = guard_arc.clone();
            let stop = stop_flag.clone();
            let req = show_requested.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                while g.wait_show_until_stopped() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    req.store(true, Ordering::Relaxed);
                    wake_hidden_hwnd(hwnd);
                    ctx.request_repaint();
                }
            });
        }

        let check_self_updates = cfg.check_updates;
        let updater = UpdaterHandle::spawn_with_config(
            UpdaterConfig::for_github("panicattack123123/monohub", env!("CARGO_PKG_VERSION")),
            move || check_self_updates,
            {
                let s = stop_flag.clone();
                move || s.load(Ordering::Relaxed)
            },
            {
                let ctx = cc.egui_ctx.clone();
                let vis = visible.clone();
                move || {
                    if vis.load(Ordering::Relaxed) {
                        ctx.request_repaint();
                    }
                }
            },
        );

        let (tx, rx) = mpsc::channel();
        let mut states = HashMap::new();
        for spec in SUITE_APPS {
            states.insert(spec.id, AppRuntimeState::default());
        }

        // Background Task Scheduler scan (picks up MonovpnAutostart etc. without blocking UI)
        {
            let tx_ts = tx.clone();
            let ctx_ts = cc.egui_ctx.clone();
            let vis_ts = visible.clone();
            std::thread::spawn(move || {
                let tasks = scan_task_scheduler_paths();
                let _ = tx_ts.send(WorkerMsg::TaskSchedulerPaths(tasks));
                if vis_ts.load(Ordering::Relaxed) {
                    ctx_ts.request_repaint();
                }
            });
        }

        let self_autostart = is_autostart_enabled(SELF_AUTOSTART_KEY);

        let brand_image = egui::ColorImage::from_rgba_unmultiplied(
            [64, 64],
            include_bytes!("../assets/icon_64.rgba"),
        );
        let brand_icon = cc.egui_ctx.load_texture(
            "mono_brand_mark",
            brand_image,
            egui::TextureOptions::LINEAR,
        );

        let mut app = Self {
            cfg,
            theme,
            install_dir_buf,
            view: View::List,
            states,
            task_paths: HashMap::new(),
            last_proc_snap: HashMap::new(),
            install_queue: VecDeque::new(),
            hwnd,
            visible,
            stop_flag,
            show_requested,
            instance_guard: Some(guard_arc),
            tray_suppressor,
            start_minimized,
            startup_stage: 0,
            pinned: false,
            dialog_open: false,
            confirm_delete: None,
            last_blur: None,
            shown_at: None,
            pending_focus_frames: 0,
            prev_fg_hwnd: 0,
            ever_had_focus: false,
            force_quit: false,
            self_autostart,
            tray,
            tx,
            rx,
            last_proc_scan: Instant::now() - Duration::from_secs(10),
            proc_scan_busy: Arc::new(AtomicBool::new(false)),
            updater,
            toast: None,
            brand_icon,
        };

        let snap = scan_running_suite_processes();
        app.apply_process_snapshot(snap);

        if app.cfg.check_updates {
            app.refresh_all_releases(&cc.egui_ctx);
        }

        app
    }

    fn suppress_autohide(&self) -> bool {
        self.pinned
            || self.updater.snapshot().modal_open
            || self.confirm_delete.is_some()
            || self.dialog_open
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn sync_tray_suppressor(&mut self) {
        if self.cfg.hide_child_trays {
            if self.tray_suppressor.is_none() {
                self.tray_suppressor = ChildTraySuppressor::acquire();
            }
        } else {
            self.tray_suppressor = None;
        }
    }

    fn show_popover(&mut self, ctx: &egui::Context) {
        self.theme.sync_now(ctx, self.hwnd);
        let t = self.theme.tokens;
        let out = show_window_fullscreen_aware(
            self.hwnd,
            RevealOptions {
                width_logical: POPOVER_WIDTH,
                height_logical: POPOVER_HEIGHT,
                anchor: WindowAnchor::BottomRight {
                    margin_logical: 10.0,
                },
                monitor: MonitorTarget::Cursor,
                always_topmost: true,
                toolwindow: true,
            },
        );
        if out.prev_fg_hwnd != 0 {
            self.prev_fg_hwnd = out.prev_fg_hwnd;
        }
        self.ever_had_focus = out.focused;
        apply_dwm_style_for_theme(self.hwnd, t.is_dark, t.border_colorref());
        self.visible.store(true, Ordering::Relaxed);
        self.shown_at = Some(Instant::now());
        self.pending_focus_frames = if out.over_exclusive_d3d { 0 } else { 2 };
        self.trigger_process_scan(ctx);
        ctx.request_repaint();
    }

    fn hide_popover(&mut self, ctx: &egui::Context, from_blur: bool) {
        if from_blur {
            self.last_blur = Some(Instant::now());
        }
        self.visible.store(false, Ordering::Relaxed);
        self.pending_focus_frames = 0;
        self.ever_had_focus = false;
        self.confirm_delete = None;
        let prev = if from_blur {
            self.prev_fg_hwnd = 0;
            0
        } else {
            std::mem::take(&mut self.prev_fg_hwnd)
        };
        hide_window_and_restore_focus(self.hwnd, prev, true);
        let _ = ctx;
    }

    fn apply_process_snapshot(&mut self, snap: HashMap<String, RunningProcess>) {
        self.last_proc_snap = snap;
        self.recompute_discovery();
    }

    fn recompute_discovery(&mut self) {
        let now = Instant::now();
        let mut cfg_dirty = false;

        for spec in SUITE_APPS {
            let running = self.last_proc_snap.get(spec.exe_name).cloned();
            let (reg_auto, reg_path) = inspect_app_autostart(spec);
            let task_path = self.task_paths.get(spec.id).cloned();
            let auto_on = reg_auto || task_path.is_some();

            let discovered = discover_app_exe(
                spec,
                &self.cfg,
                running.as_ref(),
                reg_path.as_ref(),
                task_path.as_ref(),
            );

            match &discovered {
                Some(d) => {
                    if !d.is_external {
                        if let Some(entry) = self.cfg.apps.get_mut(spec.id) {
                            if entry.custom_path.take().is_some() {
                                cfg_dirty = true;
                            }
                        }
                    } else if d.stale_config_cleared || d.from_running_process {
                        let new_str = d.path.to_string_lossy().to_string();
                        let entry = self
                            .cfg
                            .apps
                            .entry(spec.id.to_string())
                            .or_default();
                        if entry.custom_path.as_deref() != Some(new_str.as_str()) {
                            entry.custom_path = Some(new_str);
                            cfg_dirty = true;
                        }
                    }
                }
                None => {
                    if let Some(entry) = self.cfg.apps.get_mut(spec.id) {
                        if entry.custom_path.take().is_some() {
                            cfg_dirty = true;
                        }
                    }
                }
            }

            let extras = discovered
                .as_ref()
                .map(|d| {
                    find_extra_app_copies(
                        spec,
                        &self.cfg,
                        &d.path,
                        running.as_ref(),
                        reg_path.as_ref(),
                        task_path.as_ref(),
                    )
                })
                .unwrap_or_default();

            if let Some(st) = self.states.get_mut(spec.id) {
                let actual_on = running.is_some();
                if let Some((target, until)) = st.pending_toggle {
                    if actual_on == target || now >= until {
                        st.pending_toggle = None;
                    }
                }
                st.running = running;
                st.autostart = auto_on;
                st.extra_copies = extras;
                if let Some(d) = discovered {
                    st.exe_path = Some(d.path);
                    st.is_external = d.is_external;
                } else {
                    st.exe_path = None;
                    st.is_external = false;
                }
            }
        }

        if cfg_dirty {
            self.cfg.save();
        }
    }

    fn trigger_process_scan(&mut self, ctx: &egui::Context) {
        if self.proc_scan_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        self.last_proc_scan = Instant::now();
        let tx = self.tx.clone();
        let busy = self.proc_scan_busy.clone();
        let ctx_c = ctx.clone();
        let vis = self.visible.clone();
        std::thread::spawn(move || {
            let snap = scan_running_suite_processes();
            let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
            busy.store(false, Ordering::SeqCst);
            if vis.load(Ordering::Relaxed) {
                ctx_c.request_repaint();
            }
        });
    }

    fn refresh_all_releases(&mut self, ctx: &egui::Context) {
        for spec in SUITE_APPS {
            if let Some(st) = self.states.get_mut(spec.id) {
                if st.checking_release {
                    continue;
                }
                st.checking_release = true;
                st.release_error = None;
            }
            let tx = self.tx.clone();
            let ctx_c = ctx.clone();
            let vis = self.visible.clone();
            std::thread::spawn(move || {
                let res = fetch_latest_release(spec);
                let _ = tx.send(WorkerMsg::ReleaseResult {
                    app_id: spec.id,
                    result: res,
                });
                if vis.load(Ordering::Relaxed) {
                    ctx_c.request_repaint();
                }
            });
        }
    }

    fn has_active_download(&self) -> bool {
        self.states.values().any(|s| s.downloading.is_some())
    }

    fn is_update_available(&self, spec: &SuiteAppSpec) -> bool {
        let Some(st) = self.states.get(spec.id) else {
            return false;
        };
        if st.exe_path.is_none() {
            return false;
        }
        let Some(ref rel) = st.release else {
            return false;
        };
        match self
            .cfg
            .apps
            .get(spec.id)
            .and_then(|r| r.installed_tag.as_deref())
        {
            Some(installed) => is_newer_version(&rel.tag_name, installed),
            None => false,
        }
    }

    fn enqueue_install_or_update(&mut self, app_id: &'static str, ctx: &egui::Context) {
        let Some(spec) = find_spec(app_id) else {
            return;
        };
        let Some(st) = self.states.get(app_id) else {
            return;
        };
        if st.downloading.is_some() {
            return;
        }
        if st.exe_path.is_some() && !st.is_external && !self.is_update_available(spec) {
            return;
        }
        if !self.install_queue.contains(&app_id) {
            self.install_queue.push_back(app_id);
        }
        self.pump_install_queue(ctx);
    }

    fn pump_install_queue(&mut self, ctx: &egui::Context) {
        if self.has_active_download() {
            return;
        }
        let Some(app_id) = self.install_queue.pop_front() else {
            return;
        };
        let Some(spec) = find_spec(app_id) else {
            return;
        };

        let (release, old_path) = self
            .states
            .get(app_id)
            .map(|s| (s.release.clone(), s.exe_path.clone()))
            .unwrap_or((None, None));

        let expected_size = release.as_ref().map(|r| r.exe_size).unwrap_or(0);
        let prog = DownloadProgress::new(expected_size);
        if let Some(st) = self.states.get_mut(app_id) {
            st.downloading = Some(prog.clone());
            st.last_warning = None;
        }

        let cfg_clone = self.cfg.clone();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();

        std::thread::spawn(move || {
            let rel_res = match release {
                Some(r) => Ok(r),
                None => fetch_latest_release(spec).map_err(InstallError::Network),
            };
            match rel_res {
                Ok(rel) => {
                    let ctx_prog = ctx_c.clone();
                    let res = install_or_replace_app(
                        spec,
                        &rel,
                        old_path.as_deref(),
                        &cfg_clone,
                        &prog,
                        move || {
                            ctx_prog.request_repaint();
                        },
                    );
                    let _ = tx.send(WorkerMsg::InstallFinished {
                        app_id,
                        result: res,
                    });
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::InstallFinished {
                        app_id,
                        result: Err(e),
                    });
                }
            }
            ctx_c.request_repaint();
        });
    }

    fn toggle_app_running(
        &mut self,
        spec: &'static SuiteAppSpec,
        turn_on: bool,
        ctx: &egui::Context,
    ) {
        let exe_path = self.states.get(spec.id).and_then(|s| s.exe_path.clone());
        let Some(exe) = exe_path else {
            return;
        };

        if let Some(st) = self.states.get_mut(spec.id) {
            st.pending_toggle = Some((turn_on, Instant::now() + Duration::from_secs(3)));
        }

        if turn_on {
            if let Err(e) = launch_app_with_opts(&exe, true, false) {
                self.show_toast(e);
            } else {
                let tx = self.tx.clone();
                let ctx_c = ctx.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(450));
                    let snap = scan_running_suite_processes();
                    let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
                    ctx_c.request_repaint();
                });
            }
        } else {
            let tx = self.tx.clone();
            let ctx_c = ctx.clone();
            std::thread::spawn(move || {
                let res = stop_app_gracefully(spec);
                let _ = tx.send(WorkerMsg::StopFinished {
                    app_id: spec.id,
                    result: res,
                });
                let snap = scan_running_suite_processes();
                let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
                ctx_c.request_repaint();
            });
        }
    }

    fn open_or_reveal_app(&mut self, app_id: &'static str, ctx: &egui::Context) {
        let Some(spec) = find_spec(app_id) else {
            return;
        };
        let exe_path = self.states.get(app_id).and_then(|s| s.exe_path.clone());
        if let Some(exe) = exe_path {
            if let Err(e) = launch_app_with_opts(&exe, false, false) {
                self.show_toast(e);
            } else {
                self.trigger_process_scan(ctx);
            }
        } else {
            self.show_toast(match self.cfg.lang {
                Lang::Ru => format!("{} не установлен", spec.short_name),
                Lang::En => format!("{} is not installed", spec.short_name),
            });
        }
    }

    fn uninstall_app(&mut self, spec: &'static SuiteAppSpec, ctx: &egui::Context) {
        let Some(exe) = self.states.get(spec.id).and_then(|s| s.exe_path.clone()) else {
            return;
        };
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        let app_id = spec.id;
        std::thread::spawn(move || {
            if let Err(e) = stop_app_gracefully(spec) {
                let _ = tx.send(WorkerMsg::UninstallFinished {
                    app_id,
                    result: Err(e),
                });
                ctx_c.request_repaint();
                return;
            }
            let _ = set_app_autostart(spec, &exe, false);
            let res = match safe_delete_exe_with_retries(&exe, None, spec.exe_name) {
                DeleteOutcome::Deleted | DeleteOutcome::AlreadyGone => Ok(None),
                DeleteOutcome::Locked { path, .. } => {
                    let _ = enqueue_pending_delete(&path, spec.exe_name);
                    Ok(Some(path))
                }
                DeleteOutcome::Skipped(reason) => {
                    Err(format!("Protected file skipped: {:?}", reason))
                }
            };
            let _ = tx.send(WorkerMsg::UninstallFinished { app_id, result: res });
            ctx_c.request_repaint();
        });
    }

    fn launch_all_minimized(&mut self, ctx: &egui::Context) {
        let mut launched = 0usize;
        for spec in SUITE_APPS {
            if let Some(st) = self.states.get(spec.id) {
                if st.running.is_none() {
                    if let Some(ref exe) = st.exe_path {
                        if launch_app_with_opts(exe, true, false).is_ok() {
                            launched += 1;
                        }
                    }
                }
            }
        }
        let msg = if launched > 0 {
            match self.cfg.lang {
                Lang::Ru => format!("Запущено в фон: {}", launched),
                Lang::En => format!("Launched in background: {}", launched),
            }
        } else {
            self.cfg
                .lang
                .pick("Все установленные уже запущены", "All installed already running")
                .to_string()
        };
        self.show_toast(msg);
        self.trigger_process_scan(ctx);
    }

    fn stop_all_apps(&mut self, ctx: &egui::Context) {
        let lang = self.cfg.lang;
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        self.show_toast(lang.pick("Останавливаем утилиты…", "Stopping utilities…"));
        std::thread::spawn(move || {
            for spec in SUITE_APPS {
                let res = stop_app_gracefully(spec);
                if res.is_err() {
                    let _ = tx.send(WorkerMsg::StopFinished {
                        app_id: spec.id,
                        result: res,
                    });
                }
            }
            let snap = scan_running_suite_processes();
            let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
            ctx_c.request_repaint();
        });
    }

    fn drain_worker_messages(&mut self, ctx: &egui::Context) {
        let mut need_rescan = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::ProcessSnapshot(snap) => {
                    self.apply_process_snapshot(snap);
                }
                WorkerMsg::TaskSchedulerPaths(tasks) => {
                    self.task_paths = tasks;
                    self.recompute_discovery();
                }
                WorkerMsg::ReleaseResult { app_id, result } => {
                    if let Some(st) = self.states.get_mut(app_id) {
                        st.checking_release = false;
                        match result {
                            Ok(rel) => {
                                st.release = Some(rel);
                                st.release_error = None;
                            }
                            Err(e) => {
                                st.release_error = Some(e);
                            }
                        }
                    }
                }
                WorkerMsg::InstallFinished { app_id, result } => {
                    if let Some(st) = self.states.get_mut(app_id) {
                        st.downloading = None;
                    }
                    let spec_opt = find_spec(app_id);
                    let short = spec_opt.map(|s| s.short_name).unwrap_or(app_id);
                    let lang = self.cfg.lang;
                    match result {
                        Ok(outcome) => {
                            let entry = self
                                .cfg
                                .apps
                                .entry(app_id.to_string())
                                .or_default();
                            entry.installed_tag = Some(outcome.tag.clone());
                            // Managed binary is now canonical primary; clear any old `ext` path
                            entry.custom_path = None;
                            self.cfg.save();

                            let first_warn = outcome
                                .warnings
                                .first()
                                .map(|w| w.user_message(lang));
                            if let Some(st) = self.states.get_mut(app_id) {
                                st.exe_path = Some(outcome.managed_path);
                                st.is_external = false;
                                st.last_warning = first_warn.clone();
                            }

                            if let Some(warn_msg) = first_warn {
                                self.show_toast(warn_msg);
                            } else if outcome.restarted {
                                self.show_toast(match lang {
                                    Lang::Ru => format!("{} {} обновлён и перезапущен", short, outcome.tag),
                                    Lang::En => format!("{} {} updated and restarted", short, outcome.tag),
                                });
                            } else {
                                self.show_toast(match lang {
                                    Lang::Ru => format!("{} {} установлен", short, outcome.tag),
                                    Lang::En => format!("{} {} installed", short, outcome.tag),
                                });
                            }
                            need_rescan = true;
                        }
                        Err(e) => {
                            // Never alter cfg.apps on failure: old_path stays primary & intact
                            let msg = e.user_message(lang);
                            if let Some(st) = self.states.get_mut(app_id) {
                                st.last_warning = Some(msg.clone());
                            }
                            self.show_toast(format!("{}: {}", short, msg));
                        }
                    }
                    self.pump_install_queue(ctx);
                }
                WorkerMsg::StopFinished { app_id, result } => {
                    let spec_opt = find_spec(app_id);
                    let short = spec_opt.map(|s| s.short_name).unwrap_or(app_id);
                    let full = spec_opt.map(|s| s.full_name).unwrap_or(app_id);
                    let lang = self.cfg.lang;
                    match result {
                        Ok(true) => {
                            self.show_toast(match lang {
                                Lang::Ru => format!("{} остановлен", short),
                                Lang::En => format!("{} stopped", short),
                            });
                        }
                        Ok(false) => {}
                        Err(_) => {
                            if let Some(st) = self.states.get_mut(app_id) {
                                st.pending_toggle = None;
                            }
                            self.show_toast(match lang {
                                Lang::Ru => format!("Закройте {} вручную", full),
                                Lang::En => format!("Close {} manually", full),
                            });
                        }
                    }
                }
                WorkerMsg::UninstallFinished { app_id, result } => {
                    let spec_opt = find_spec(app_id);
                    let short = spec_opt.map(|s| s.short_name).unwrap_or(app_id);
                    let full = spec_opt.map(|s| s.full_name).unwrap_or(app_id);
                    let lang = self.cfg.lang;
                    match result {
                        Ok(None) => {
                            self.cfg.apps.remove(app_id);
                            self.cfg.save();
                            self.confirm_delete = None;
                            self.show_toast(match lang {
                                Lang::Ru => format!("{} удалён", short),
                                Lang::En => format!("{} removed", short),
                            });
                            need_rescan = true;
                        }
                        Ok(Some(queued_path)) => {
                            self.cfg.apps.remove(app_id);
                            self.cfg.save();
                            self.confirm_delete = None;
                            self.show_toast(match lang {
                                Lang::Ru => format!(
                                    "{} занят — удалится при следующем запуске ({})",
                                    short,
                                    queued_path.display()
                                ),
                                Lang::En => format!(
                                    "{} locked — queued for cleanup ({})",
                                    short,
                                    queued_path.display()
                                ),
                            });
                            need_rescan = true;
                        }
                        Err(_) => {
                            self.confirm_delete = None;
                            self.show_toast(match lang {
                                Lang::Ru => format!("Закройте {} вручную и повторите", full),
                                Lang::En => format!("Close {} manually and retry", full),
                            });
                        }
                    }
                }
            }
        }
        if need_rescan {
            self.trigger_process_scan(ctx);
        }
    }

    fn handle_tray_actions(&mut self, ctx: &egui::Context) {
        let actions = self.tray.as_ref().map(|t| t.poll()).unwrap_or_default();
        for action in actions {
            match action {
                TrayAction::Toggle => {
                    if self.visible.load(Ordering::Relaxed) {
                        self.hide_popover(ctx, false);
                    } else {
                        // Debounce 180ms after focus-loss hide so clicking the tray icon
                        // to close the open popover never immediately reopens it.
                        let recently_blurred = self
                            .last_blur
                            .map(|t| t.elapsed() < Duration::from_millis(TRAY_BLUR_DEBOUNCE_MS))
                            .unwrap_or(false);
                        if !recently_blurred {
                            self.show_popover(ctx);
                        }
                    }
                }
                TrayAction::Show => {
                    self.show_popover(ctx);
                }
                TrayAction::StopAll => {
                    self.stop_all_apps(ctx);
                }
                TrayAction::CheckUpdates => {
                    self.show_popover(ctx);
                    self.refresh_all_releases(ctx);
                    self.updater.check_now();
                    self.show_toast(self.cfg.lang.pick("Проверяем обновления…", "Checking updates…"));
                }
                TrayAction::Quit => {
                    self.force_quit = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Header (38-40px): `mono.` left | total RAM + Hotkeys, Settings, Pin right
    // ─────────────────────────────────────────────────────────────────────────
    fn render_header(&mut self, ctx: &egui::Context, t: ThemeTokens) {
        let lang = self.cfg.lang;
        let total_ram: f32 = self
            .states
            .values()
            .filter_map(|s| s.running.as_ref())
            .map(|r| r.ram_mb())
            .sum();

        egui::TopBottomPanel::top("mono_popover_header")
            .exact_height(40.0)
            .frame(
                Frame::none()
                    .fill(t.surface)
                    .inner_margin(Margin::symmetric(12.0, 0.0)),
            )
            .show(ctx, |ui| {
                // Allow dragging only when pinned
                if self.pinned {
                    let drag = ui.interact(
                        ui.max_rect(),
                        egui::Id::new("mono_header_drag"),
                        Sense::drag(),
                    );
                    if drag.drag_started() {
                        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }
                }

                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if self.view == View::List {
                        // Brand mark (B3 Dark Tile m.) + `mono.`
                        ui.image((self.brand_icon.id(), Vec2::splat(18.0)));
                        ui.label(
                            RichText::new("mono.")
                                .font(font_mono_medium(14.0))
                                .color(t.text),
                        );
                    } else {
                        if back_btn(ui, t, lang.pick("← Назад", "← Back")).clicked() {
                            self.confirm_delete = None;
                            self.view = View::List;
                        }
                        let sub_title = match self.view {
                            View::Settings => lang.pick("Настройки", "Settings"),
                            View::Hotkeys => lang.pick("Хоткеи", "Hotkeys"),
                            View::Detail(id) => find_spec(id).map(|s| s.full_name).unwrap_or(""),
                            View::List => "",
                        };
                        ui.label(
                            RichText::new(sub_title)
                                .font(font_mono_medium(12.5))
                                .color(t.muted),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        // Pin toggle
                        if header_icon_btn(ui, t, HeaderIcon::Pin, self.pinned)
                            .on_hover_text(if self.pinned {
                                lang.pick("Открепить окно", "Unpin window")
                            } else {
                                lang.pick("Закрепить поверх окон", "Pin window")
                            })
                            .clicked()
                        {
                            self.pinned = !self.pinned;
                        }

                        // Settings toggle
                        let in_settings = self.view == View::Settings;
                        if header_icon_btn(ui, t, HeaderIcon::Settings, in_settings)
                            .on_hover_text(lang.pick("Настройки", "Settings"))
                            .clicked()
                        {
                            self.confirm_delete = None;
                            self.view = if in_settings { View::List } else { View::Settings };
                        }

                        // Hotkeys toggle
                        let in_hotkeys = self.view == View::Hotkeys;
                        if header_icon_btn(ui, t, HeaderIcon::Hotkeys, in_hotkeys)
                            .on_hover_text(lang.pick("Хоткеи", "Hotkeys"))
                            .clicked()
                        {
                            self.confirm_delete = None;
                            self.view = if in_hotkeys { View::List } else { View::Hotkeys };
                        }

                        // Total RAM on List view
                        if self.view == View::List && total_ram > 0.5 {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!("{:.0} MB", total_ram))
                                    .font(font_mono(11.0))
                                    .color(t.muted),
                            );
                        }
                    });
                });

                // 1px bottom hairline
                let rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(rect.left() - 12.0, rect.bottom() - 0.5),
                        Pos2::new(rect.right() + 12.0, rect.bottom() - 0.5),
                    ],
                    Stroke::new(1.0_f32, t.border),
                );
            });
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Footer (30px): version + self-update badge | `Обновить N` when updates exist
    // ─────────────────────────────────────────────────────────────────────────
    fn render_footer(&mut self, ctx: &egui::Context, t: ThemeTokens) {
        let lang = self.cfg.lang;
        let updates_available: Vec<&'static str> = SUITE_APPS
            .iter()
            .filter(|s| self.is_update_available(s))
            .map(|s| s.id)
            .collect();
        let any_checking = self.states.values().any(|s| s.checking_release);

        egui::TopBottomPanel::bottom("mono_popover_footer")
            .exact_height(32.0)
            .frame(
                Frame::none()
                    .fill(t.surface)
                    .inner_margin(Margin::symmetric(12.0, 0.0)),
            )
            .show(ctx, |ui| {
                // 1px top hairline
                let rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(rect.left() - 12.0, rect.top() + 0.5),
                        Pos2::new(rect.right() + 12.0, rect.top() + 0.5),
                    ],
                    Stroke::new(1.0_f32, t.border),
                );

                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .font(font_mono(10.5))
                            .color(t.muted),
                    );

                    update_badge_interactive(ui, &self.updater, lang == Lang::Ru, 20.0);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        if !updates_available.is_empty() {
                            let lbl = match lang {
                                Lang::Ru => format!("Обновить {}", updates_available.len()),
                                Lang::En => format!("Update {}", updates_available.len()),
                            };
                            let btn = egui::Button::new(
                                RichText::new(lbl).font(font_ui_semibold(11.0)).color(t.warn),
                            )
                            .fill(t.elevated)
                            .stroke(Stroke::new(1.0_f32, t.border_strong))
                            .rounding(Rounding::same(t.radius_control))
                            .min_size(Vec2::new(0.0, 22.0));
                            if ui.add(btn).clicked() {
                                for id in updates_available {
                                    self.enqueue_install_or_update(id, ctx);
                                }
                            }
                        } else {
                            let sym = if any_checking { "…" } else { "↻" };
                            let btn = egui::Button::new(
                                RichText::new(sym).font(font_mono(11.5)).color(t.muted),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .rounding(Rounding::same(t.radius_control))
                            .min_size(Vec2::new(22.0, 22.0));
                            if ui
                                .add(btn)
                                .on_hover_text(lang.pick("Проверить обновления", "Check updates"))
                                .clicked()
                            {
                                self.refresh_all_releases(ctx);
                                self.trigger_process_scan(ctx);
                            }
                        }
                    });
                });
            });
    }

    // ─────────────────────────────────────────────────────────────────────────
    // View::List — 7 flat rows (50-52px), 1px dividers, elevated hover only
    // ─────────────────────────────────────────────────────────────────────────
    fn render_list_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, t: ThemeTokens) {
        let lang = self.cfg.lang;
        let missing: Vec<&'static str> = SUITE_APPS
            .iter()
            .filter(|s| {
                self.states
                    .get(s.id)
                    .map(|st| st.exe_path.is_none())
                    .unwrap_or(true)
            })
            .map(|s| s.id)
            .collect();
        let running_count = self.states.values().filter(|s| s.running.is_some()).count();
        let installed_count = SUITE_APPS.len() - missing.len();

        // Zero vertical spacing so flat rows sit flush against their 1px dividers
        ui.spacing_mut().item_spacing.y = 0.0;

        // Compact status + batch strip (34px)
        let (strip_rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::hover());
        ui.allocate_new_ui(
            egui::UiBuilder::new().max_rect(strip_rect.shrink2(Vec2::new(12.0, 0.0))),
            |ui| {
            ui.horizontal_centered(|ui| {
                let status_str = match lang {
                    Lang::Ru => format!("{}/{} запущено", running_count, installed_count),
                    Lang::En => format!("{}/{} running", running_count, installed_count),
                };
                ui.label(
                    RichText::new(status_str)
                        .font(font_mono(10.5))
                        .color(t.muted),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    if running_count > 0
                        && subtle_link_btn(ui, t, lang.pick("Стоп все", "Stop all")).clicked()
                    {
                        self.stop_all_apps(ctx);
                    }

                    if installed_count > running_count
                        && subtle_link_btn(ui, t, lang.pick("Запустить все", "Start all")).clicked()
                    {
                        self.launch_all_minimized(ctx);
                    }

                    if !missing.is_empty() {
                        let lbl = match lang {
                            Lang::Ru => format!("Установить ({})", missing.len()),
                            Lang::En => format!("Install ({})", missing.len()),
                        };
                        if subtle_link_btn(ui, t, &lbl).clicked() {
                            for id in missing {
                                self.enqueue_install_or_update(id, ctx);
                            }
                        }
                    }
                });
            });
        });

        ui.painter().line_segment(
            [
                Pos2::new(strip_rect.left(), strip_rect.bottom()),
                Pos2::new(strip_rect.right(), strip_rect.bottom()),
            ],
            Stroke::new(1.0_f32, t.border),
        );

        // 7 flat rows
        let mut action_toggle: Option<(&'static SuiteAppSpec, bool)> = None;
        let mut action_install: Option<&'static str> = None;
        let mut action_detail: Option<&'static str> = None;
        let mut action_reveal: Option<&'static str> = None;

        for (idx, spec) in SUITE_APPS.iter().enumerate() {
            let st = match self.states.get(spec.id) {
                Some(s) => s,
                None => continue,
            };

            let installed = st.exe_path.is_some();
            let actual_running = st.running.is_some();
            let visual_running = st
                .pending_toggle
                .map(|(target, _)| target)
                .unwrap_or(actual_running);
            let ram_str = st
                .running
                .as_ref()
                .map(|r| format!("{:.0} MB", r.ram_mb()))
                .unwrap_or_else(|| "—".to_string());
            let dl_pct = st.downloading.as_ref().map(|d| (d.fraction() * 100.0).round() as u32);
            let has_update = self.is_update_available(spec);

            let row_h = 53.0;
            let (row_rect, row_resp) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());

            let pointer_in_row = ui.rect_contains_pointer(row_rect);

            // Flat hover highlight (elevated only, no border glow)
            if pointer_in_row {
                ui.painter().rect_filled(row_rect, 0.0, t.elevated);
            }

            // 1px divider below every row except the last
            if idx + 1 < SUITE_APPS.len() {
                ui.painter().line_segment(
                    [
                        Pos2::new(row_rect.left() + 12.0, row_rect.bottom()),
                        Pos2::new(row_rect.right() - 12.0, row_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, t.border),
                );
            }

            // Right-side fixed geometry:
            // [··· 22px] [gap 6] [Action btn 62px] [gap 8] [RAM col 46px] [right pad 12]
            let right_pad = 12.0;
            let more_w = 22.0;
            let btn_w = 60.0;
            let ram_w = 46.0;

            let more_rect = Rect::from_center_size(
                Pos2::new(row_rect.right() - right_pad - more_w * 0.5, row_rect.center().y),
                Vec2::new(more_w, 24.0),
            );
            let btn_rect = Rect::from_center_size(
                Pos2::new(more_rect.left() - 6.0 - btn_w * 0.5, row_rect.center().y),
                Vec2::new(btn_w, 24.0),
            );
            let ram_rect = Rect::from_min_max(
                Pos2::new(btn_rect.left() - 8.0 - ram_w, row_rect.top()),
                Pos2::new(btn_rect.left() - 8.0, row_rect.bottom()),
            );

            // Status dot (left)
            let dot_center = Pos2::new(row_rect.left() + 17.0, row_rect.top() + 18.0);
            if visual_running {
                ui.painter().circle_filled(dot_center, 3.5, t.ok);
            } else if installed {
                ui.painter()
                    .circle_stroke(dot_center, 3.0, Stroke::new(1.2_f32, t.border_strong));
            } else {
                ui.painter().circle_filled(dot_center, 2.5, t.border);
            }

            // Left text column (starts at fixed x=28 so all `.` align vertically!)
            let text_left = row_rect.left() + 28.0;
            let text_max_w = (ram_rect.left() - text_left - 6.0).max(60.0);

            // Module short name (`.bar`, `.mix`, ...)
            let name_col = if installed { t.text } else { t.muted };
            let name_galley = ui.painter().layout_no_wrap(
                spec.short_name.to_string(),
                font_mono_medium(13.0),
                name_col,
            );
            let name_pos = Pos2::new(text_left, row_rect.top() + 9.0);
            let name_end_x = name_pos.x + name_galley.size().x;
            ui.painter().galley(name_pos, name_galley, name_col);

            // Subtle warn dot next to name if update is available
            if has_update {
                ui.painter().circle_filled(
                    Pos2::new(name_end_x + 7.0, row_rect.top() + 18.0),
                    2.5,
                    t.warn,
                );
            }

            // Short subtitle (1 line, clipped cleanly to text_max_w)
            let sub_galley = ui.painter().layout(
                spec.short_desc(lang).to_string(),
                font_ui(11.0),
                t.muted,
                f32::INFINITY,
            );
            let sub_clip = Rect::from_min_size(
                Pos2::new(text_left, row_rect.top() + 28.0),
                Vec2::new(text_max_w, 16.0),
            );
            ui.painter()
                .with_clip_rect(sub_clip)
                .galley(sub_clip.min, sub_galley, t.muted);

            // Fixed-width right-aligned RAM column
            let ram_label = if let Some(pct) = dl_pct {
                format!("{}%", pct)
            } else {
                ram_str
            };
            let ram_col = if actual_running || dl_pct.is_some() {
                t.muted
            } else {
                t.border_strong
            };
            let ram_galley = ui
                .painter()
                .layout_no_wrap(ram_label, font_mono(11.0), ram_col);
            let ram_pos = Pos2::new(
                ram_rect.right() - ram_galley.size().x,
                row_rect.center().y - ram_galley.size().y * 0.5,
            );
            ui.painter().galley(ram_pos, ram_galley, ram_col);

            // Single primary action button (Start / Stop / Install)
            let btn_id = ui.make_persistent_id(("mono_row_btn", spec.id));
            let btn_resp = ui.interact(
                btn_rect,
                btn_id,
                if dl_pct.is_some() {
                    Sense::hover()
                } else {
                    Sense::click()
                },
            );
            let btn_hovered = btn_resp.hovered() && dl_pct.is_none();

            let (btn_text, btn_fill, btn_stroke, btn_txt_col) = if let Some(pct) = dl_pct {
                (format!("{}%", pct), t.elevated, t.border, t.muted)
            } else if !installed {
                (
                    lang.pick("Уст.", "Install").to_string(),
                    t.accent,
                    t.accent,
                    t.accent_fg,
                )
            } else if visual_running {
                (
                    lang.pick("Стоп", "Stop").to_string(),
                    if btn_hovered { t.surface } else { t.bg },
                    if btn_hovered { t.danger } else { t.border_strong },
                    if btn_hovered { t.danger } else { t.muted },
                )
            } else {
                (
                    lang.pick("Старт", "Start").to_string(),
                    if btn_hovered { t.accent } else { t.surface },
                    if btn_hovered { t.accent } else { t.border_strong },
                    if btn_hovered { t.accent_fg } else { t.text },
                )
            };

            ui.painter().rect(
                btn_rect,
                Rounding::same(t.radius_control),
                btn_fill,
                Stroke::new(1.0_f32, btn_stroke),
            );
            let bgal = ui
                .painter()
                .layout_no_wrap(btn_text, font_ui_semibold(11.0), btn_txt_col);
            ui.painter().galley(
                Pos2::new(
                    btn_rect.center().x - bgal.size().x * 0.5,
                    btn_rect.center().y - bgal.size().y * 0.5,
                ),
                bgal,
                btn_txt_col,
            );

            if btn_resp.clicked() && dl_pct.is_none() {
                if !installed {
                    action_install = Some(spec.id);
                } else {
                    action_toggle = Some((spec, !visual_running));
                }
            } else if btn_hovered {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            // `···` button (always visible so Detail panel is easy to find)
            let more_id = ui.make_persistent_id(("mono_row_more", spec.id));
            let more_resp = ui.interact(more_rect, more_id, Sense::click());
            if more_resp.hovered() {
                ui.painter().rect_filled(
                    more_rect,
                    Rounding::same(t.radius_control),
                    t.surface,
                );
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let dots_col = if more_resp.hovered() {
                t.text
            } else if has_update {
                t.warn
            } else {
                t.muted
            };
            let c = more_rect.center();
            for dx in [-4.5_f32, 0.0, 4.5] {
                ui.painter()
                    .circle_filled(Pos2::new(c.x + dx, c.y), 1.25, dots_col);
            }
            if more_resp.clicked() {
                action_detail = Some(spec.id);
            }

            // Clicking the row opens/reveals the app itself; `···` opens its Detail panel
            if row_resp.clicked() && !btn_resp.hovered() && !more_resp.hovered() {
                if installed {
                    action_reveal = Some(spec.id);
                } else {
                    action_detail = Some(spec.id);
                }
            }
        }

        if let Some((spec, turn_on)) = action_toggle {
            self.toggle_app_running(spec, turn_on, ctx);
        }
        if let Some(id) = action_install {
            self.enqueue_install_or_update(id, ctx);
        }
        if let Some(id) = action_detail {
            self.confirm_delete = None;
            self.view = View::Detail(id);
        }
        if let Some(id) = action_reveal {
            self.open_or_reveal_app(id, ctx);
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // View::Detail(app_id) — version, status, RAM, hotkey, autostart, path/ext,
    // Folder, Delete (with inline confirmation setting suppress_autohide)
    // ─────────────────────────────────────────────────────────────────────────
    fn render_detail_view(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        t: ThemeTokens,
        app_id: &'static str,
    ) {
        let Some(spec) = find_spec(app_id) else {
            self.view = View::List;
            return;
        };
        let lang = self.cfg.lang;
        let has_update = self.is_update_available(spec);

        let (
            installed,
            is_external,
            exe_path,
            extra_copies,
            last_warning,
            running,
            autostart,
            latest_tag,
            dl_pct,
        ) = {
            let st = self.states.get(spec.id);
            (
                st.and_then(|s| s.exe_path.as_ref()).is_some(),
                st.map(|s| s.is_external).unwrap_or(false),
                st.and_then(|s| s.exe_path.clone()),
                st.map(|s| s.extra_copies.clone()).unwrap_or_default(),
                st.and_then(|s| s.last_warning.clone()),
                st.and_then(|s| s.running.clone()),
                st.map(|s| s.autostart).unwrap_or(false),
                st.and_then(|s| s.release.as_ref().map(|r| r.tag_name.clone())),
                st.and_then(|s| s.downloading.as_ref().map(|d| (d.fraction() * 100.0).round() as u32)),
            )
        };
        let installed_tag = self
            .cfg
            .apps
            .get(spec.id)
            .and_then(|r| r.installed_tag.clone());

        ui.add_space(10.0);
        Frame::none()
            .inner_margin(Margin::symmetric(14.0, 0.0))
            .show(ui, |ui| {
                // Title + description
                ui.horizontal(|ui| {
                    let (dot_r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                    if running.is_some() {
                        ui.painter().circle_filled(dot_r.center(), 4.0, t.ok);
                    } else {
                        ui.painter()
                            .circle_stroke(dot_r.center(), 3.5, Stroke::new(1.3_f32, t.border_strong));
                    }
                    ui.label(
                        RichText::new(spec.short_name)
                            .font(font_mono_medium(16.0))
                            .color(t.text),
                    );
                    if is_external {
                        kbd_chip(ui, t, "ext", t.muted);
                    }
                });
                ui.add_space(4.0);
                ui.label(RichText::new(spec.desc(lang)).font(font_ui(12.0)).color(t.muted));
                ui.add_space(12.0);

                // Flat key-value list separated by 1px borders
                detail_kv_row(
                    ui,
                    t,
                    lang.pick("Статус", "Status"),
                    if running.is_some() {
                        lang.pick("Запущена", "Running")
                    } else if installed {
                        lang.pick("Остановлена", "Stopped")
                    } else {
                        lang.pick("Не установлена", "Not installed")
                    },
                    if running.is_some() { t.ok } else { t.muted },
                );

                let ver_text = match (&installed_tag, &latest_tag) {
                    (Some(cur), Some(lat)) if has_update => format!("{} → {}", cur, lat),
                    (Some(cur), _) => cur.clone(),
                    (None, Some(lat)) if installed => format!("{} (ext)", lat),
                    (None, Some(lat)) => lat.clone(),
                    (None, None) => "—".to_string(),
                };
                detail_kv_row(
                    ui,
                    t,
                    lang.pick("Версия", "Version"),
                    &ver_text,
                    if has_update { t.warn } else { t.text },
                );

                let ram_text = running
                    .as_ref()
                    .map(|r| format!("{:.1} MB", r.ram_mb()))
                    .unwrap_or_else(|| "—".to_string());
                detail_kv_row(ui, t, "RAM", &ram_text, t.text);

                // Hotkey row
                divider(ui, t);
                ui.horizontal(|ui| {
                    ui.set_min_height(32.0);
                    ui.label(
                        RichText::new(lang.pick("Хоткей", "Hotkey"))
                            .font(font_ui(12.0))
                            .color(t.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        kbd_chip(ui, t, spec.hotkey_badge, t.text);
                    });
                });

                // Autostart toggle row (when installed)
                if let Some(ref exe) = exe_path {
                    divider(ui, t);
                    ui.horizontal(|ui| {
                        ui.set_min_height(34.0);
                        ui.label(
                            RichText::new(lang.pick("Автозапуск", "Autostart"))
                                .font(font_ui(12.0))
                                .color(t.muted),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if flat_toggle(ui, t, egui::Id::new(("detail_auto", spec.id)), autostart)
                                .clicked()
                            {
                                let next = !autostart;
                                match set_app_autostart(spec, exe, next) {
                                    Ok(()) => {
                                        if let Some(st) = self.states.get_mut(spec.id) {
                                            st.autostart = next;
                                        }
                                        self.show_toast(if next {
                                            lang.pick("Автозапуск включён", "Autostart enabled")
                                        } else {
                                            lang.pick("Автозапуск выключен", "Autostart disabled")
                                        });
                                    }
                                    Err(e) => self.show_toast(e),
                                }
                            }
                        });
                    });

                    // File path row
                    divider(ui, t);
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(lang.pick("Путь к файлу", "Executable path"))
                            .font(font_ui(11.0))
                            .color(t.muted),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(exe.to_string_lossy().to_string())
                            .font(font_mono(10.5))
                            .color(t.text),
                    );
                    ui.add_space(6.0);
                }

                divider(ui, t);
                ui.add_space(10.0);

                // Primary action row
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if let Some(pct) = dl_pct {
                        ui.label(
                            RichText::new(match lang {
                                Lang::Ru => format!("Загрузка… {}%", pct),
                                Lang::En => format!("Downloading… {}%", pct),
                            })
                            .font(font_mono(11.5))
                            .color(t.muted),
                        );
                    } else if !installed {
                        if accent_btn(ui, t, lang.pick("Установить", "Install")).clicked() {
                            self.enqueue_install_or_update(spec.id, ctx);
                        }
                    } else {
                        if accent_btn(ui, t, lang.pick("Открыть", "Open")).clicked() {
                            self.open_or_reveal_app(spec.id, ctx);
                        }
                        if running.is_some() {
                            if secondary_btn(ui, t, lang.pick("Стоп", "Stop")).clicked() {
                                self.toggle_app_running(spec, false, ctx);
                            }
                        } else if secondary_btn(ui, t, lang.pick("Старт", "Start")).clicked() {
                            self.toggle_app_running(spec, true, ctx);
                        }

                        if has_update {
                            let lbl = lang.pick("Обновить", "Update");
                            let btn = egui::Button::new(
                                RichText::new(lbl).font(font_ui_semibold(11.5)).color(t.warn),
                            )
                            .fill(t.elevated)
                            .stroke(Stroke::new(1.0_f32, t.border_strong))
                            .rounding(Rounding::same(t.radius_control))
                            .min_size(Vec2::new(0.0, 28.0));
                            if ui.add(btn).clicked() {
                                self.enqueue_install_or_update(spec.id, ctx);
                            }
                        } else if is_external {
                            let lbl = lang.pick("В mono.", "Move to managed");
                            if secondary_btn(ui, t, lbl)
                                .on_hover_text(lang.pick(
                                    "Установить управляемую копию и удалить старую внешнюю",
                                    "Install managed copy and remove the old external binary",
                                ))
                                .clicked()
                            {
                                self.enqueue_install_or_update(spec.id, ctx);
                            }
                        }
                    }
                });

                ui.add_space(8.0);

                // Secondary utility row: Folder, GitHub, Delete
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if let Some(ref exe) = exe_path {
                        if secondary_btn(ui, t, lang.pick("Папка", "Folder")).clicked() {
                            let folder = exe
                                .parent()
                                .map(|p| p.to_path_buf())
                                .unwrap_or_else(|| self.cfg.install_dir_path());
                            open_folder_in_explorer(&folder);
                        }
                    }

                    if secondary_btn(ui, t, "GitHub ↗").clicked() {
                        open_url(&spec.repo_url());
                    }

                    if installed {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let del_btn = egui::Button::new(
                                RichText::new(lang.pick("Удалить", "Delete"))
                                    .font(font_ui(11.5))
                                    .color(t.danger),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .rounding(Rounding::same(t.radius_control))
                            .min_size(Vec2::new(0.0, 28.0));
                            if ui.add(del_btn).clicked() {
                                self.confirm_delete = Some(spec.id);
                            }
                        });
                    }
                });

                // Unobtrusive warning block (dev-build kept / locked old copy queued / error)
                if let Some(ref warn_msg) = last_warning {
                    ui.add_space(8.0);
                    Frame::none()
                        .fill(t.surface)
                        .stroke(Stroke::new(1.0_f32, t.warn))
                        .rounding(Rounding::same(t.radius_card))
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(warn_msg)
                                    .font(font_ui(11.0))
                                    .color(t.warn),
                            );
                        });
                }

                // Unobtrusive notice when additional untracked copies of the same binary exist on disk
                if !extra_copies.is_empty() {
                    ui.add_space(8.0);
                    Frame::none()
                        .fill(t.surface)
                        .stroke(Stroke::new(1.0_f32, t.border_strong))
                        .rounding(Rounding::same(t.radius_card))
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(lang.pick(
                                    "На диске найдены лишние копии (не удалены автоматически):",
                                    "Extra copies found on disk (not removed automatically):",
                                ))
                                .font(font_ui(11.0))
                                .color(t.muted),
                            );
                            ui.add_space(3.0);
                            for extra in &extra_copies {
                                ui.label(
                                    RichText::new(extra.to_string_lossy().to_string())
                                        .font(font_mono(10.0))
                                        .color(t.text),
                                );
                            }
                        });
                }

                // Inline delete confirmation (sets suppress_autohide = true while open)
                if self.confirm_delete == Some(spec.id) {
                    ui.add_space(10.0);
                    Frame::none()
                        .fill(t.surface)
                        .stroke(Stroke::new(1.0_f32, t.danger))
                        .rounding(Rounding::same(t.radius_card))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(match lang {
                                    Lang::Ru => {
                                        format!("Удалить {}? Конфиги сохранятся.", spec.exe_name)
                                    }
                                    Lang::En => {
                                        format!("Delete {}? Configs will be kept.", spec.exe_name)
                                    }
                                })
                                .font(font_ui(11.5))
                                .color(t.text),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let confirm = egui::Button::new(
                                    RichText::new(lang.pick("Да, удалить", "Yes, delete"))
                                        .font(font_ui_semibold(11.5))
                                        .color(contrast_fg(t.danger)),
                                )
                                .fill(t.danger)
                                .stroke(Stroke::NONE)
                                .rounding(Rounding::same(t.radius_control))
                                .min_size(Vec2::new(0.0, 26.0));
                                if ui.add(confirm).clicked() {
                                    self.uninstall_app(spec, ctx);
                                }
                                if secondary_btn(ui, t, lang.pick("Отмена", "Cancel")).clicked() {
                                    self.confirm_delete = None;
                                }
                            });
                        });
                }
            });
    }

    // ─────────────────────────────────────────────────────────────────────────
    // View::Hotkeys — flat list aligned with monospace short names + `<kbd>`
    // ─────────────────────────────────────────────────────────────────────────
    fn render_hotkeys_view(&self, ui: &mut egui::Ui, t: ThemeTokens) {
        let lang = self.cfg.lang;
        Frame::none()
            .inner_margin(Margin::symmetric(14.0, 8.0))
            .show(ui, |ui| {
                for (idx, hk) in SUITE_HOTKEYS.iter().enumerate() {
                    if idx > 0 {
                        divider(ui, t);
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(hk.short_name)
                                    .font(font_mono_medium(12.0))
                                    .color(t.text),
                            );
                            ui.label(
                                RichText::new(lang.pick(hk.desc_ru, hk.desc_en))
                                    .font(font_ui(11.0))
                                    .color(t.muted),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            kbd_chip(ui, t, hk.shortcut, t.text);
                        });
                    });
                    ui.add_space(6.0);
                }
            });
    }

    // ─────────────────────────────────────────────────────────────────────────
    // View::Settings — Dark/Light only, RU/EN, tray/autostart, install dir, updater
    // ─────────────────────────────────────────────────────────────────────────
    fn render_settings_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, t: ThemeTokens) {
        let lang = self.cfg.lang;

        Frame::none()
            .inner_margin(Margin::symmetric(14.0, 8.0))
            .show(ui, |ui| {
                // Theme: Dark / Light segmented control (only Dark/Light per spec)
                ui.horizontal(|ui| {
                    ui.set_min_height(36.0);
                    ui.label(
                        RichText::new(lang.pick("Тема", "Theme"))
                            .font(font_ui(12.5))
                            .color(t.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let is_dark = self.theme.config.mode.is_dark();
                        if seg_btn(ui, t, lang.pick("Светлая", "Light"), !is_dark).clicked() {
                            self.theme.set_mode(ctx, self.hwnd, ThemeMode::Light);
                        }
                        if seg_btn(ui, t, lang.pick("Тёмная", "Dark"), is_dark).clicked() {
                            self.theme.set_mode(ctx, self.hwnd, ThemeMode::Dark);
                        }
                    });
                });

                divider(ui, t);

                // Language: RU / EN
                ui.horizontal(|ui| {
                    ui.set_min_height(36.0);
                    ui.label(
                        RichText::new(lang.pick("Язык", "Language"))
                            .font(font_ui(12.5))
                            .color(t.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if seg_btn(ui, t, "EN", lang == Lang::En).clicked() && lang != Lang::En {
                            self.cfg.lang = Lang::En;
                            self.cfg.save();
                            if let Some(ref tray) = self.tray {
                                tray.set_lang(Lang::En);
                            }
                        }
                        if seg_btn(ui, t, "RU", lang == Lang::Ru).clicked() && lang != Lang::Ru {
                            self.cfg.lang = Lang::Ru;
                            self.cfg.save();
                            if let Some(ref tray) = self.tray {
                                tray.set_lang(Lang::Ru);
                            }
                        }
                    });
                });

                divider(ui, t);

                // Hide child trays
                let hide_trays = self.cfg.hide_child_trays;
                if toggle_setting_row(
                    ui,
                    t,
                    "set_hide_trays",
                    lang.pick("Единая иконка в трее", "Single tray icon"),
                    hide_trays,
                ) {
                    self.cfg.hide_child_trays = !hide_trays;
                    self.cfg.save();
                    self.sync_tray_suppressor();
                }

                divider(ui, t);

                // Self autostart
                let self_auto = self.self_autostart;
                if toggle_setting_row(
                    ui,
                    t,
                    "set_self_auto",
                    lang.pick("Запускать mono. с Windows", "Launch mono. at startup"),
                    self_auto,
                ) {
                    let next = !self_auto;
                    match set_autostart(SELF_AUTOSTART_KEY, next) {
                        Ok(()) => self.self_autostart = next,
                        Err(e) => self.show_toast(e),
                    }
                }

                divider(ui, t);

                // Check updates automatically
                let check_upd = self.cfg.check_updates;
                if toggle_setting_row(
                    ui,
                    t,
                    "set_check_upd",
                    lang.pick("Проверять обновления", "Check updates automatically"),
                    check_upd,
                ) {
                    self.cfg.check_updates = !check_upd;
                    self.cfg.save();
                }

                divider(ui, t);
                ui.add_space(8.0);

                // Install folder
                ui.label(
                    RichText::new(lang.pick("Папка утилит", "Install folder"))
                        .font(font_ui(12.0))
                        .color(t.muted),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.install_dir_buf)
                        .font(font_mono(11.0))
                        .desired_width(ui.available_width()),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if secondary_btn(ui, t, lang.pick("Применить", "Apply")).clicked() {
                        let trimmed = self.install_dir_buf.trim();
                        if !trimmed.is_empty() {
                            self.cfg.install_dir = trimmed.to_string();
                            self.cfg.save();
                            self.recompute_discovery();
                            self.show_toast(lang.pick("Папка обновлена", "Folder updated"));
                        }
                    }
                    if secondary_btn(ui, t, lang.pick("Открыть", "Open")).clicked() {
                        open_folder_in_explorer(&self.cfg.install_dir_path());
                    }
                    if secondary_btn(ui, t, lang.pick("Сброс", "Reset")).clicked() {
                        let def = default_install_dir().to_string_lossy().to_string();
                        self.install_dir_buf = def.clone();
                        self.cfg.install_dir = def;
                        self.cfg.save();
                        self.recompute_discovery();
                    }
                });

                ui.add_space(8.0);
                divider(ui, t);
                ui.add_space(8.0);

                // Self-updater settings row
                update_settings_row(ui, &self.updater, lang == Lang::Ru);

                ui.add_space(8.0);
                divider(ui, t);
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("mono. v{}", env!("CARGO_PKG_VERSION")))
                            .font(font_mono(11.0))
                            .color(t.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if subtle_link_btn(ui, t, "Website ↗").clicked() {
                            open_url(SUITE_LANDING_URL);
                        }
                    });
                });
                ui.add_space(6.0);
            });
    }
}

impl eframe::App for MonohubApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.tokens.clear_color()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Two-stage zero-flash / zero-focus-steal startup:
        // Frame 0 renders once offscreen (with active=false when --minimized); Frame 1 hides or shows cleanly.
        if self.startup_stage == 0 {
            self.startup_stage = 1;
            ctx.request_repaint();
            if self.start_minimized {
                return;
            }
        } else if self.startup_stage == 1 {
            self.startup_stage = 2;
            if self.start_minimized {
                hide_hwnd(self.hwnd);
                return;
            } else {
                self.show_popover(ctx);
            }
        }

        if self.show_requested.swap(false, Ordering::SeqCst) {
            self.show_popover(ctx);
        }

        self.handle_tray_actions(ctx);
        self.drain_worker_messages(ctx);

        if ctx.input(|i| i.viewport().close_requested())
            && !self.force_quit
            && self.cfg.close_to_tray
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_popover(ctx, false);
            return;
        }

        // Hidden state: 0% CPU — pause RAM polling & do not schedule repaints.
        if !self.visible.load(Ordering::Relaxed) {
            return;
        }

        // Sync shared theme.json if modified externally
        self.theme.poll(ctx, self.hwnd);
        let t = self.theme.tokens;

        // Reinforce foreground focus right after reveal and re-assert HWND_TOPMOST above fullscreen
        let is_fg = get_foreground_hwnd() == self.hwnd;
        if is_fg {
            self.ever_had_focus = true;
        }
        if self.pending_focus_frames > 0 {
            self.pending_focus_frames -= 1;
            if !is_fg {
                prepare_foreground_focus(self.hwnd);
                set_hwnd_topmost(self.hwnd, true);
                if get_foreground_hwnd() == self.hwnd {
                    self.ever_had_focus = true;
                }
            }
        }

        // Auto-hide on focus loss (only after popover actually acquired focus — prevents 240ms UIPI blur-suicide
        // when opened over an elevated fullscreen window).
        let focused = is_fg || ctx.input(|i| i.viewport().focused).unwrap_or(false);
        if focused {
            self.ever_had_focus = true;
        }
        let past_grace = self
            .shown_at
            .map(|s| s.elapsed() >= Duration::from_millis(SHOW_FOCUS_GRACE_MS))
            .unwrap_or(true);
        if self.ever_had_focus && !focused && past_grace && !self.suppress_autohide() {
            self.hide_popover(ctx, true);
            return;
        }

        // Escape key: close modal -> cancel confirm -> back to List -> hide popover
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.updater.snapshot().modal_open {
                self.updater.close_modal();
            } else if self.confirm_delete.is_some() {
                self.confirm_delete = None;
            } else if self.view != View::List {
                self.view = View::List;
            } else {
                self.hide_popover(ctx, false);
                return;
            }
        }

        // RAM & process polling only while popover is open
        if self.last_proc_scan.elapsed() >= Duration::from_secs(2) {
            self.trigger_process_scan(ctx);
        }

        self.render_header(ctx, t);
        self.render_footer(ctx, t);

        egui::CentralPanel::default()
            .frame(Frame::none().fill(t.bg).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.view {
                        View::List => self.render_list_view(ui, ctx, t),
                        View::Settings => self.render_settings_view(ui, ctx, t),
                        View::Hotkeys => self.render_hotkeys_view(ui, t),
                        View::Detail(id) => self.render_detail_view(ui, ctx, t, id),
                    });
            });

        if let Some((ref msg, until)) = self.toast {
            if Instant::now() < until {
                toast_overlay(ctx, "mono_popover_toast", msg);
            } else {
                self.toast = None;
            }
        }

        let mut should_exit_for_update = false;
        update_modal_overlay(
            ctx,
            &self.updater,
            "mono.",
            self.cfg.lang == Lang::Ru,
            || {
                should_exit_for_update = true;
            },
        );
        if should_exit_for_update {
            self.cfg.save();
            self.tray_suppressor = None;
            self.stop_flag.store(true, Ordering::SeqCst);
            self.instance_guard = None;
            self.force_quit = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }

        let cadence = if self.has_active_download() {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(1000)
        };
        ctx.request_repaint_after(cadence);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tray_suppressor = None;
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(ref g) = self.instance_guard {
            g.signal_waiter();
        }
        self.cfg.save();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Neutral Studio minimal UI primitives (zero hardcoded colors)
// ─────────────────────────────────────────────────────────────────────────────

enum HeaderIcon {
    Hotkeys,
    Settings,
    Pin,
}

fn header_icon_btn(
    ui: &mut egui::Ui,
    t: ThemeTokens,
    icon: HeaderIcon,
    active: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if active || hovered {
            let fill = if active { t.elevated } else { t.bg };
            let stroke = if active {
                Stroke::new(1.0_f32, t.border_strong)
            } else {
                Stroke::NONE
            };
            ui.painter()
                .rect(rect, Rounding::same(t.radius_control), fill, stroke);
        }
        let col = if active || hovered { t.text } else { t.muted };
        let c = rect.center();
        let st = Stroke::new(1.3_f32, col);
        let p = ui.painter();
        match icon {
            HeaderIcon::Hotkeys => {
                // Minimal keyboard outline + 3 key ticks
                let kb = Rect::from_center_size(c, Vec2::new(13.0, 9.0));
                p.rect_stroke(kb, Rounding::same(2.0), st);
                for dx in [-3.5_f32, 0.0, 3.5] {
                    p.line_segment(
                        [Pos2::new(c.x + dx - 0.8, c.y - 1.2), Pos2::new(c.x + dx + 0.8, c.y - 1.2)],
                        st,
                    );
                }
                p.line_segment(
                    [Pos2::new(c.x - 3.0, c.y + 1.6), Pos2::new(c.x + 3.0, c.y + 1.6)],
                    st,
                );
            }
            HeaderIcon::Settings => {
                // Minimal 2-slider settings glyph
                p.line_segment([Pos2::new(c.x - 6.0, c.y - 3.0), Pos2::new(c.x + 6.0, c.y - 3.0)], st);
                p.circle_filled(Pos2::new(c.x - 2.0, c.y - 3.0), 2.0, col);
                p.line_segment([Pos2::new(c.x - 6.0, c.y + 3.0), Pos2::new(c.x + 6.0, c.y + 3.0)], st);
                p.circle_filled(Pos2::new(c.x + 2.5, c.y + 3.0), 2.0, col);
            }
            HeaderIcon::Pin => {
                // Minimal thumbtack glyph
                p.line_segment([Pos2::new(c.x - 3.0, c.y - 5.0), Pos2::new(c.x + 3.0, c.y - 5.0)], st);
                p.line_segment([Pos2::new(c.x - 2.2, c.y - 5.0), Pos2::new(c.x - 2.2, c.y - 0.5)], st);
                p.line_segment([Pos2::new(c.x + 2.2, c.y - 5.0), Pos2::new(c.x + 2.2, c.y - 0.5)], st);
                p.line_segment([Pos2::new(c.x - 4.5, c.y - 0.5), Pos2::new(c.x + 4.5, c.y - 0.5)], st);
                p.line_segment([Pos2::new(c.x, c.y - 0.5), Pos2::new(c.x, c.y + 5.5)], st);
            }
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn back_btn(ui: &mut egui::Ui, t: ThemeTokens, label: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).font(font_ui_semibold(12.0)).color(t.text))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .rounding(Rounding::same(t.radius_control))
        .min_size(Vec2::new(0.0, 24.0));
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn subtle_link_btn(ui: &mut egui::Ui, t: ThemeTokens, label: &str) -> egui::Response {
    let font = font_ui(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(galley.size().x + 4.0, 20.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let col = if resp.hovered() { t.text } else { t.muted };
        ui.painter().galley(
            Pos2::new(rect.left() + 2.0, rect.center().y - galley.size().y * 0.5),
            galley,
            col,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn kbd_chip(ui: &mut egui::Ui, t: ThemeTokens, text: &str, text_col: Color32) {
    Frame::none()
        .fill(t.elevated)
        .stroke(Stroke::new(1.0_f32, t.border))
        .rounding(Rounding::same(t.radius_kbd))
        .inner_margin(Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).font(font_mono(10.5)).color(text_col));
        });
}

fn accent_btn(ui: &mut egui::Ui, t: ThemeTokens, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).font(font_ui_semibold(11.5)).color(t.accent_fg))
            .fill(t.accent)
            .stroke(Stroke::NONE)
            .rounding(Rounding::same(t.radius_control))
            .min_size(Vec2::new(0.0, 28.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn secondary_btn(ui: &mut egui::Ui, t: ThemeTokens, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).font(font_ui(11.5)).color(t.text))
            .fill(t.surface)
            .stroke(Stroke::new(1.0_f32, t.border_strong))
            .rounding(Rounding::same(t.radius_control))
            .min_size(Vec2::new(0.0, 28.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn seg_btn(ui: &mut egui::Ui, t: ThemeTokens, label: &str, active: bool) -> egui::Response {
    let (fill, stroke, txt) = if active {
        (t.accent, t.accent, t.accent_fg)
    } else {
        (t.surface, t.border, t.muted)
    };
    ui.add(
        egui::Button::new(RichText::new(label).font(font_ui_semibold(11.0)).color(txt))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, stroke))
            .rounding(Rounding::same(t.radius_control))
            .min_size(Vec2::new(44.0, 24.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn divider(ui: &mut egui::Ui, t: ThemeTokens) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, t.border);
}

fn detail_kv_row(ui: &mut egui::Ui, t: ThemeTokens, key: &str, val: &str, val_col: Color32) {
    divider(ui, t);
    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        ui.label(RichText::new(key).font(font_ui(12.0)).color(t.muted));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(val).font(font_mono(11.5)).color(val_col));
        });
    });
}

fn toggle_setting_row(
    ui: &mut egui::Ui,
    t: ThemeTokens,
    id_key: &str,
    label: &str,
    value: bool,
) -> bool {
    let mut toggled = false;
    ui.horizontal(|ui| {
        ui.set_min_height(36.0);
        ui.label(RichText::new(label).font(font_ui(12.5)).color(t.text));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if flat_toggle(ui, t, egui::Id::new(id_key), value).clicked() {
                toggled = true;
            }
        });
    });
    toggled
}

fn flat_toggle(ui: &mut egui::Ui, t: ThemeTokens, id: egui::Id, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(34.0, 18.0), Sense::click());
    let how_on = ui.ctx().animate_bool_with_time(id, on, 0.14);
    if ui.is_rect_visible(rect) {
        let radius = 9.0;
        let off_track = if resp.hovered() {
            t.border_strong
        } else {
            t.elevated
        };
        let track = lerp_color(off_track, t.accent, how_on);
        let stroke = if on {
            Stroke::NONE
        } else {
            Stroke::new(1.0_f32, t.border_strong)
        };
        ui.painter()
            .rect(rect, Rounding::same(radius), track, stroke);

        let pad = 2.5;
        let cx = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let thumb = lerp_color(t.muted, t.accent_fg, how_on);
        ui.painter()
            .circle_filled(Pos2::new(cx, rect.center().y), radius - pad, thumb);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}
