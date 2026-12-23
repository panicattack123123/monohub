use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, FontFamily, FontId, Frame, Layout, Margin, Pos2, Rect, RichText,
    Rounding, Sense, Stroke, Vec2, ViewportCommand,
};
use mono_core::theme::{
    clear_color, configure_fonts_and_style, handle_frameless_resize, BAR_EMPTY, BG_CANVAS,
    BG_HOVER, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use mono_core::updater::{open_url, UpdaterConfig, UpdaterHandle};
use mono_core::widgets::{
    mini_tag, mono_card, toast_overlay, update_badge_interactive, update_modal_overlay,
    update_settings_row,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::catalog::{
    default_install_dir, find_spec, AppRecord, HubConfig, SuiteAppSpec, SUITE_APPS, SUITE_HOTKEYS,
    SUITE_LANDING_URL,
};
use crate::github::{
    fetch_latest_release, install_or_update_app, is_newer_version, DownloadProgress, ReleaseInfo,
};
use crate::i18n::Lang;
use crate::tray::{AppTray, TrayAction};
use crate::win_api::{
    apply_dwm_style, discover_app_exe, hide_hwnd, inspect_app_autostart, is_autostart_enabled,
    launch_app_with_opts, open_folder_in_explorer, park_hwnd_offscreen,
    position_hwnd_on_cursor_monitor, scan_running_suite_processes, scan_task_scheduler_paths,
    set_app_autostart, set_autostart, set_hwnd_topmost, show_hwnd_on_cursor_monitor,
    spawn_hidden_poll_guard, stop_app_by_exe_name, wake_hidden_hwnd, ChildTraySuppressor,
    RunningProcess, SingleInstanceGuard,
};

const SELF_AUTOSTART_KEY: &str = "Monohub";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Apps,
    Hotkeys,
    Settings,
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
        tag: String,
        result: Result<String, String>,
    },
}

struct AppRuntimeState {
    exe_path: Option<PathBuf>,
    is_external: bool,
    running: Option<RunningProcess>,
    autostart: bool,
    release: Option<ReleaseInfo>,
    checking_release: bool,
    release_error: Option<String>,
    downloading: Option<DownloadProgress>,
    pending_toggle: Option<(bool, Instant)>,
}

impl Default for AppRuntimeState {
    fn default() -> Self {
        Self {
            exe_path: None,
            is_external: false,
            running: None,
            autostart: false,
            release: None,
            checking_release: false,
            release_error: None,
            downloading: None,
            pending_toggle: None,
        }
    }
}

pub struct MonohubApp {
    cfg: HubConfig,
    install_dir_buf: String,
    tab: Tab,
    states: HashMap<&'static str, AppRuntimeState>,
    task_paths: HashMap<&'static str, PathBuf>,
    last_proc_snap: HashMap<String, RunningProcess>,
    install_queue: VecDeque<&'static str>,

    // Window & tray lifecycle
    hwnd: isize,
    visible: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    show_requested: Arc<AtomicBool>,
    instance_guard: Option<Arc<SingleInstanceGuard>>,
    tray_suppressor: Option<ChildTraySuppressor>,
    dwm_applied: bool,
    hide_after_first_frame: bool,
    pending_reveal: bool,
    always_on_top: bool,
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
}

impl MonohubApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        guard: SingleInstanceGuard,
        start_minimized: bool,
    ) -> Self {
        configure_fonts_and_style(
            &cc.egui_ctx,
            include_bytes!("../assets/fonts/Inter-Regular.ttf"),
            include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
        );

        let hwnd = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        if start_minimized {
            park_hwnd_offscreen(hwnd);
        } else {
            position_hwnd_on_cursor_monitor(hwnd);
            apply_dwm_style(hwnd);
        }

        let cfg = HubConfig::load();
        let install_dir_buf = cfg.install_dir.clone();
        let visible = Arc::new(AtomicBool::new(!start_minimized));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let show_requested = Arc::new(AtomicBool::new(false));

        let tray = AppTray::new(cc.egui_ctx.clone(), visible.clone(), hwnd, cfg.lang).ok();
        let tray_suppressor = if cfg.hide_child_trays {
            ChildTraySuppressor::acquire()
        } else {
            None
        };
        let guard_arc = Arc::new(guard);

        // Single-instance wake listener
        {
            let g = guard_arc.clone();
            let stop = stop_flag.clone();
            let vis = visible.clone();
            let req = show_requested.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if g.wait_show_requested(350) {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        req.store(true, Ordering::Relaxed);
                        vis.store(true, Ordering::Relaxed);
                        wake_hidden_hwnd(hwnd);
                        ctx.request_repaint();
                    }
                }
            });
        }

        spawn_hidden_poll_guard(
            hwnd,
            {
                let v = visible.clone();
                move || v.load(Ordering::Relaxed)
            },
            {
                let s = stop_flag.clone();
                move || s.load(Ordering::Relaxed)
            },
        );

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
            std::thread::spawn(move || {
                let tasks = scan_task_scheduler_paths();
                let _ = tx_ts.send(WorkerMsg::TaskSchedulerPaths(tasks));
                ctx_ts.request_repaint();
            });
        }

        let self_autostart = is_autostart_enabled(SELF_AUTOSTART_KEY);

        let mut app = Self {
            cfg,
            install_dir_buf,
            tab: Tab::Apps,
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
            dwm_applied: !start_minimized,
            hide_after_first_frame: start_minimized,
            pending_reveal: !start_minimized,
            always_on_top: false,
            force_quit: false,
            self_autostart,
            tray,
            tx,
            rx,
            last_proc_scan: Instant::now() - Duration::from_secs(10),
            proc_scan_busy: Arc::new(AtomicBool::new(false)),
            updater,
            toast: None,
        };

        let snap = scan_running_suite_processes();
        app.apply_process_snapshot(snap);

        if app.cfg.check_updates {
            app.refresh_all_releases(&cc.egui_ctx);
        }

        app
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

            // Clean stale config path if file was deleted, and persist active process paths
            match &discovered {
                Some(d) => {
                    if d.stale_config_cleared || d.from_running_process {
                        let new_str = d.path.to_string_lossy().to_string();
                        let entry = self
                            .cfg
                            .apps
                            .entry(spec.id.to_string())
                            .or_insert_with(AppRecord::default);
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

            if let Some(st) = self.states.get_mut(spec.id) {
                let actual_on = running.is_some();
                if let Some((target, until)) = st.pending_toggle {
                    if actual_on == target || now >= until {
                        st.pending_toggle = None;
                    }
                }
                st.running = running;
                st.autostart = auto_on;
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
        std::thread::spawn(move || {
            let snap = scan_running_suite_processes();
            let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
            busy.store(false, Ordering::SeqCst);
            ctx_c.request_repaint();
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
            std::thread::spawn(move || {
                let res = fetch_latest_release(spec);
                let _ = tx.send(WorkerMsg::ReleaseResult {
                    app_id: spec.id,
                    result: res,
                });
                ctx_c.request_repaint();
            });
        }
    }

    fn has_active_download(&self) -> bool {
        self.states.values().any(|s| s.downloading.is_some())
    }

    /// Enqueues an install (if missing) or in-place update (only if newer release exists).
    /// Strictly refuses duplicate downloads when already installed with no update available.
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
        let is_installed = st.exe_path.is_some();
        if is_installed && !self.is_update_available(spec) {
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

        let (release, existing_target) = self
            .states
            .get(app_id)
            .map(|s| (s.release.clone(), s.exe_path.clone()))
            .unwrap_or((None, None));

        let expected_size = release.as_ref().map(|r| r.exe_size).unwrap_or(0);
        let prog = DownloadProgress::new(expected_size);
        if let Some(st) = self.states.get_mut(app_id) {
            st.downloading = Some(prog.clone());
        }

        let cfg_clone = self.cfg.clone();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();

        std::thread::spawn(move || {
            let rel_res = match release {
                Some(r) => Ok(r),
                None => fetch_latest_release(spec),
            };
            match rel_res {
                Ok(rel) => {
                    let tag = rel.tag_name.clone();
                    let ctx_prog = ctx_c.clone();
                    let res = install_or_update_app(
                        spec,
                        &rel,
                        existing_target.as_deref(),
                        &cfg_clone,
                        &prog,
                        move || {
                            ctx_prog.request_repaint();
                        },
                    );
                    let _ = tx.send(WorkerMsg::InstallFinished {
                        app_id,
                        tag,
                        result: res,
                    });
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::InstallFinished {
                        app_id,
                        tag: String::new(),
                        result: Err(e),
                    });
                }
            }
            ctx_c.request_repaint();
        });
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

    fn toggle_app_running(
        &mut self,
        spec: &'static SuiteAppSpec,
        turn_on: bool,
        ctx: &egui::Context,
    ) {
        let lang = self.cfg.lang;
        let exe_path = self.states.get(spec.id).and_then(|s| s.exe_path.clone());
        let Some(exe) = exe_path else {
            return;
        };

        if let Some(st) = self.states.get_mut(spec.id) {
            st.pending_toggle = Some((turn_on, Instant::now() + Duration::from_secs(3)));
        }

        if turn_on {
            // Do not pass `--no-tray`: child apps dynamically follow the
            // `Local\monohub_hide_child_trays` mutex so their tray icons return
            // automatically if monohub exits or the setting is turned off.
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
            let exe_name = spec.exe_name;
            let tx = self.tx.clone();
            let ctx_c = ctx.clone();
            std::thread::spawn(move || {
                let _ = stop_app_by_exe_name(exe_name);
                let snap = scan_running_suite_processes();
                let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
                ctx_c.request_repaint();
            });
            self.show_toast(match lang {
                Lang::Ru => format!("{} остановлен", spec.name),
                Lang::En => format!("{} stopped", spec.name),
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
            self.reveal_window();
            self.show_toast(match self.cfg.lang {
                Lang::Ru => format!("{} не установлен", spec.name),
                Lang::En => format!("{} is not installed", spec.name),
            });
        }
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
                .pick(
                    "Все установленные утилиты уже запущены",
                    "All installed apps already running",
                )
                .to_string()
        };
        self.show_toast(msg);
        self.trigger_process_scan(ctx);
    }

    fn stop_all_apps(&mut self, ctx: &egui::Context) {
        let lang = self.cfg.lang;
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        self.show_toast(lang.pick("Останавливаем утилиты mono...", "Stopping mono utilities..."));
        std::thread::spawn(move || {
            for spec in SUITE_APPS {
                let _ = stop_app_by_exe_name(spec.exe_name);
            }
            let snap = scan_running_suite_processes();
            let _ = tx.send(WorkerMsg::ProcessSnapshot(snap));
            ctx_c.request_repaint();
        });
    }

    fn hide_to_tray(&mut self) {
        self.visible.store(false, Ordering::Relaxed);
        hide_hwnd(self.hwnd);
    }

    fn reveal_window(&mut self) {
        self.visible.store(true, Ordering::Relaxed);
        if !self.dwm_applied {
            apply_dwm_style(self.hwnd);
            self.dwm_applied = true;
        }
        show_hwnd_on_cursor_monitor(self.hwnd, self.always_on_top);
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
                WorkerMsg::InstallFinished {
                    app_id,
                    tag,
                    result,
                } => {
                    if let Some(st) = self.states.get_mut(app_id) {
                        st.downloading = None;
                    }
                    match result {
                        Ok(installed_path) => {
                            let entry = self
                                .cfg
                                .apps
                                .entry(app_id.to_string())
                                .or_insert_with(AppRecord::default);
                            entry.installed_tag = Some(tag.clone());
                            entry.custom_path = Some(installed_path);
                            self.cfg.save();
                            let msg = match self.cfg.lang {
                                Lang::Ru => format!("{} {} установлен", app_id, tag),
                                Lang::En => format!("{} {} installed", app_id, tag),
                            };
                            self.show_toast(msg);
                            need_rescan = true;
                        }
                        Err(e) => {
                            let msg = match self.cfg.lang {
                                Lang::Ru => format!("Ошибка {}: {}", app_id, e),
                                Lang::En => format!("{} failed: {}", app_id, e),
                            };
                            self.show_toast(msg);
                        }
                    }
                    self.pump_install_queue(ctx);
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
                TrayAction::Show => self.reveal_window(),
                TrayAction::OpenApp(id) => self.open_or_reveal_app(id, ctx),
                TrayAction::LaunchAll => self.launch_all_minimized(ctx),
                TrayAction::StopAll => self.stop_all_apps(ctx),
                TrayAction::OpenFolder => open_folder_in_explorer(&self.cfg.install_dir_path()),
                TrayAction::Quit => {
                    self.force_quit = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let lang = self.cfg.lang;
        let running_count = self.states.values().filter(|s| s.running.is_some()).count();
        let total_ram: f32 = self
            .states
            .values()
            .filter_map(|s| s.running.as_ref())
            .map(|r| r.ram_mb())
            .sum();
        let updates_available: Vec<&'static str> = SUITE_APPS
            .iter()
            .filter(|s| self.is_update_available(s))
            .map(|s| s.id)
            .collect();

        egui::TopBottomPanel::top("monohub_top_bar")
            .frame(
                Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(16.0, 10.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                let bar_resp = ui.interact(
                    ui.max_rect(),
                    egui::Id::new("monohub_title_drag"),
                    Sense::drag(),
                );
                if bar_resp.drag_started() {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    let (dot_rect, _) =
                        ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                    ui.painter()
                        .rect_filled(dot_rect, Rounding::same(3.0), TEXT_PRIMARY);

                    ui.label(
                        RichText::new("monohub")
                            .font(FontId::new(14.5, FontFamily::Monospace))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    let stat_txt = if running_count > 0 {
                        format!("{}/{} · {:.0} MB", running_count, SUITE_APPS.len(), total_ram)
                    } else {
                        format!("0/{}", SUITE_APPS.len())
                    };
                    mini_tag(ui, &stat_txt);

                    ui.add_space(6.0);

                    if pill_tab(ui, lang.pick("Утилиты", "Apps"), self.tab == Tab::Apps).clicked() {
                        self.tab = Tab::Apps;
                    }
                    if pill_tab(ui, lang.pick("Хоткеи", "Hotkeys"), self.tab == Tab::Hotkeys)
                        .clicked()
                    {
                        self.tab = Tab::Hotkeys;
                    }
                    if pill_tab(
                        ui,
                        lang.pick("Настройки", "Settings"),
                        self.tab == Tab::Settings,
                    )
                    .clicked()
                    {
                        self.tab = Tab::Settings;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        if icon_btn(ui, "×", false)
                            .on_hover_text(if self.cfg.close_to_tray {
                                lang.pick("Скрыть в трей", "Hide to tray")
                            } else {
                                lang.pick("Выход", "Quit")
                            })
                            .clicked()
                        {
                            if self.cfg.close_to_tray {
                                self.hide_to_tray();
                            } else {
                                self.force_quit = true;
                                ctx.send_viewport_cmd(ViewportCommand::Close);
                            }
                        }

                        if icon_btn(ui, "—", false)
                            .on_hover_text(lang.pick("Свернуть в трей", "Minimize to tray"))
                            .clicked()
                        {
                            self.hide_to_tray();
                        }

                        if small_btn(ui, "pin", self.always_on_top)
                            .on_hover_text(lang.pick("Поверх окон", "Always on top"))
                            .clicked()
                        {
                            self.always_on_top = !self.always_on_top;
                            set_hwnd_topmost(self.hwnd, self.always_on_top);
                        }

                        if small_btn(ui, lang.code(), false)
                            .on_hover_text(lang.pick("Сменить язык", "Switch language"))
                            .clicked()
                        {
                            self.cfg.lang = self.cfg.lang.toggle();
                            self.cfg.save();
                            if let Some(ref tray) = self.tray {
                                tray.set_lang(self.cfg.lang);
                            }
                        }

                        let any_checking = self.states.values().any(|s| s.checking_release);
                        if icon_btn(ui, if any_checking { "·" } else { "↻" }, false)
                            .on_hover_text(lang.pick(
                                "Обновить список релизов GitHub",
                                "Refresh GitHub Releases",
                            ))
                            .clicked()
                        {
                            self.refresh_all_releases(ctx);
                            self.trigger_process_scan(ctx);
                        }

                        update_badge_interactive(ui, &self.updater, lang == Lang::Ru, 24.0);

                        if !updates_available.is_empty() {
                            let label = match lang {
                                Lang::Ru => format!("↑ Обновить ({})", updates_available.len()),
                                Lang::En => format!("↑ Update ({})", updates_available.len()),
                            };
                            if primary_pill_btn(ui, &label, 24.0).clicked() {
                                for id in updates_available {
                                    self.enqueue_install_or_update(id, ctx);
                                }
                            }
                        }
                    });
                });
            });
    }

    fn render_apps_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let lang = self.cfg.lang;
        // Install All strictly targets ONLY utilities not yet discovered anywhere (neither local nor ext)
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
        let installed_count = SUITE_APPS.len() - missing.len();
        let running_count = self.states.values().filter(|s| s.running.is_some()).count();

        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(lang.pick("ЛИНЕЙКА MONO", "MONO SUITE"))
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(TEXT_MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "{}/{} {}",
                        installed_count,
                        SUITE_APPS.len(),
                        lang.pick("установлено", "installed")
                    ))
                    .font(FontId::new(11.5, FontFamily::Monospace))
                    .color(TEXT_SECONDARY),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    if small_btn(ui, lang.pick("Папка", "Folder"), false).clicked() {
                        open_folder_in_explorer(&self.cfg.install_dir_path());
                    }
                    if running_count > 0
                        && small_btn(ui, lang.pick("Стоп все", "Stop All"), false).clicked()
                    {
                        self.stop_all_apps(ctx);
                    }
                    if installed_count > 0
                        && small_btn(ui, lang.pick("Запустить все", "Launch All"), false).clicked()
                    {
                        self.launch_all_minimized(ctx);
                    }
                    if !missing.is_empty() {
                        let lbl = match lang {
                            Lang::Ru => format!("Установить все ({})", missing.len()),
                            Lang::En => format!("Install All ({})", missing.len()),
                        };
                        if primary_pill_btn(ui, &lbl, 24.0).clicked() {
                            for id in missing {
                                self.enqueue_install_or_update(id, ctx);
                            }
                        }
                    }
                });
            });
        });

        ui.add_space(12.0);

        // Strictly top-aligned 2-column grid with uniform card heights
        let cols = if ui.available_width() >= 640.0 { 2 } else { 1 };
        for row in SUITE_APPS.chunks(cols) {
            if cols == 2 {
                ui.columns(2, |columns| {
                    if let Some(left_spec) = row.first() {
                        self.render_app_card(&mut columns[0], ctx, left_spec);
                    }
                    if let Some(right_spec) = row.get(1) {
                        self.render_app_card(&mut columns[1], ctx, right_spec);
                    }
                });
            } else if let Some(spec) = row.first() {
                self.render_app_card(ui, ctx, spec);
            }
            ui.add_space(10.0);
        }
    }

    fn render_app_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        spec: &'static SuiteAppSpec,
    ) {
        let lang = self.cfg.lang;
        let update_avail = self.is_update_available(spec);
        let installed_tag = self
            .cfg
            .apps
            .get(spec.id)
            .and_then(|r| r.installed_tag.clone());

        let (
            exe_path,
            is_external,
            running,
            autostart,
            release,
            checking,
            rel_err,
            downloading,
            pending_toggle,
        ) = {
            let st = self.states.get(spec.id).unwrap();
            (
                st.exe_path.clone(),
                st.is_external,
                st.running.clone(),
                st.autostart,
                st.release.clone(),
                st.checking_release,
                st.release_error.clone(),
                st.downloading.clone(),
                st.pending_toggle,
            )
        };
        let queued = self.install_queue.contains(&spec.id);
        let is_running = running.is_some();
        let display_on = pending_toggle.map(|(v, _)| v).unwrap_or(is_running);
        let is_installed = exe_path.is_some();

        // Smooth hover interpolation using previous frame's card rect
        let card_rect_id = egui::Id::new(("card_rect", spec.id));
        let prev_rect: Option<Rect> = ctx.data(|d| d.get_temp(card_rect_id));
        let is_hovered = prev_rect
            .map(|r| ui.rect_contains_pointer(r))
            .unwrap_or(false);
        let hover_t = ctx.animate_bool_with_time(
            egui::Id::new(("card_hover_anim", spec.id)),
            is_hovered,
            0.14,
        );

        let base_fill = if display_on {
            Color32::from_rgb(17, 17, 20) // #111114
        } else {
            Color32::from_rgb(13, 13, 16) // #0D0D10
        };
        let base_border = if display_on {
            Color32::from_rgb(39, 39, 42) // #27272A
        } else {
            Color32::from_rgb(26, 26, 32) // #1A1A20
        };
        let fill_col = lerp_color(base_fill, Color32::from_rgb(21, 21, 26), hover_t); // -> #15151A
        let border_col = lerp_color(base_border, Color32::from_rgb(60, 60, 70), hover_t); // -> #3C3C46

        let frame_resp = Frame::none()
            .fill(fill_col)
            .stroke(Stroke::new(1.0_f32, border_col))
            .rounding(Rounding::same(12.0))
            .inner_margin(Margin::symmetric(16.0, 14.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // ── 1. HEADER ROW ──
                // Left: 6x6 status dot + App name + subtle version
                // Right: refined 36x20 iOS toggle (no duplicate dot!)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    let (dot_r, dot_resp) =
                        ui.allocate_exact_size(Vec2::new(8.0, 18.0), Sense::hover());
                    let c = dot_r.center();
                    if is_running {
                        ui.painter().circle_filled(
                            c,
                            5.2,
                            Color32::from_rgba_unmultiplied(250, 250, 250, 26),
                        );
                        ui.painter().circle_filled(c, 3.0, TEXT_PRIMARY);
                        dot_resp.on_hover_text(lang.pick("Работает", "Running"));
                    } else {
                        ui.painter()
                            .circle_filled(c, 3.0, Color32::from_rgb(63, 63, 70)); // #3F3F46
                        dot_resp.on_hover_text(if is_installed {
                            lang.pick("Остановлено", "Stopped")
                        } else {
                            lang.pick("Не установлено", "Not installed")
                        });
                    }

                    let title_col = if display_on {
                        TEXT_PRIMARY // #FAFAFA
                    } else {
                        TEXT_SECONDARY // #A1A1AA
                    };
                    ui.label(
                        RichText::new(spec.name)
                            .font(FontId::new(15.5, FontFamily::Monospace))
                            .strong()
                            .color(title_col),
                    );

                    // Version immediately to the right of title (11px #52525B)
                    let ver_text = if let Some(ref tag) = installed_tag {
                        Some(tag.as_str())
                    } else if let Some(ref rel) = release {
                        Some(rel.tag_name.as_str())
                    } else if checking {
                        Some("...")
                    } else {
                        None
                    };
                    if let Some(vt) = ver_text {
                        let ver_lbl = ui.label(
                            RichText::new(vt)
                                .font(FontId::new(11.0, FontFamily::Monospace))
                                .color(Color32::from_rgb(82, 82, 91)), // #52525B
                        );
                        if let Some(ref err) = rel_err {
                            ver_lbl.on_hover_text(err);
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let sw_resp = ios_toggle(
                            ui,
                            egui::Id::new(("ios_sw", spec.id)),
                            display_on,
                            is_installed && downloading.is_none() && !queued,
                        );
                        if sw_resp.clicked() && is_installed && downloading.is_none() && !queued {
                            self.toggle_app_running(spec, !display_on, ctx);
                        }
                    });
                });

                ui.add_space(6.0);

                // ── 2. SINGLE-LINE DESCRIPTION (Inter 13px #A1A1AA, ellipsis truncate) ──
                ui.add(
                    egui::Label::new(
                        RichText::new(spec.desc(lang))
                            .font(FontId::new(13.0, FontFamily::Proportional))
                            .color(TEXT_SECONDARY),
                    )
                    .truncate(),
                );

                ui.add_space(10.0);

                // ── 3. METADATA ROW (fixed 22px height; clean 8px gap, no bullets) ──
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 22.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        if let Some(ref prog) = downloading {
                            let frac = prog.fraction();
                            let dl_mb = prog.downloaded.load(Ordering::Relaxed) as f32
                                / (1024.0 * 1024.0);
                            let tot_mb =
                                prog.total.load(Ordering::Relaxed) as f32 / (1024.0 * 1024.0);

                            let bar_w = (ui.available_width() - 125.0).max(80.0);
                            let (bar_rect, _) =
                                ui.allocate_exact_size(Vec2::new(bar_w, 5.0), Sense::hover());
                            ui.painter()
                                .rect_filled(bar_rect, Rounding::same(2.5), BAR_EMPTY);
                            let fill_rect = Rect::from_min_size(
                                bar_rect.min,
                                Vec2::new((bar_rect.width() * frac).max(4.0), bar_rect.height()),
                            );
                            ui.painter()
                                .rect_filled(fill_rect, Rounding::same(2.5), TEXT_PRIMARY);

                            let status_txt = if tot_mb > 0.0 {
                                format!("{:.1}/{:.1} MB", dl_mb, tot_mb)
                            } else {
                                format!("{:.1} MB...", dl_mb)
                            };
                            ui.label(
                                RichText::new(status_txt)
                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                    .color(TEXT_SECONDARY),
                            );
                        } else if queued {
                            ui.label(
                                RichText::new(lang.pick("В очереди...", "Queued..."))
                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            // <kbd> hotkey badge
                            let is_tray_only = spec.hotkey_badge == "Tray";
                            kbd_badge(
                                ui,
                                spec.hotkey_badge,
                                if is_tray_only {
                                    Color32::from_rgb(113, 113, 122) // #71717A
                                } else {
                                    Color32::from_rgb(212, 212, 216) // #D4D4D8
                                },
                            );

                            // Live RAM (11.5px #71717A) — hidden when stopped
                            if let Some(ref run) = running {
                                ui.label(
                                    RichText::new(format!("{:.0} MB", run.ram_mb()))
                                        .font(FontId::new(11.5, FontFamily::Monospace))
                                        .color(Color32::from_rgb(113, 113, 122)),
                                );
                            }

                            // Compact `ext` badge with full path tooltip when discovered outside monohub
                            if is_installed && is_external {
                                let ext_resp = ext_badge(ui);
                                let tip = if let Some(ref p) = exe_path {
                                    format!(
                                        "{}\n{}",
                                        lang.pick(
                                            "Запущено из внешней папки (вне monohub)",
                                            "Running from external folder (outside monohub)",
                                        ),
                                        p.display()
                                    )
                                } else {
                                    lang.pick(
                                        "Запущено из внешней папки (вне monohub)",
                                        "Running from external folder (outside monohub)",
                                    )
                                    .to_string()
                                };
                                ext_resp.on_hover_text(tip);
                            }
                        }
                    },
                );

                // ── 4. FOOTER DIVIDER (1px #1C1C22, 10px above & below) ──
                ui.add_space(10.0);
                let (div_rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().line_segment(
                    [div_rect.left_center(), div_rect.right_center()],
                    Stroke::new(1.0_f32, Color32::from_rgb(28, 28, 34)), // #1C1C22
                );
                ui.add_space(10.0);

                // ── 5. FOOTER ACTIONS ROW ──
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    // Left: Primary action button (`Открыть` / `Open`, or `Установить` / `Install`)
                    if is_installed {
                        let open_resp =
                            footer_primary_btn(ui, lang.pick("Открыть", "Open"), downloading.is_none());
                        if open_resp.clicked() && downloading.is_none() {
                            if let Some(ref exe) = exe_path {
                                if let Err(e) = launch_app_with_opts(exe, false, false) {
                                    self.show_toast(e);
                                } else {
                                    self.trigger_process_scan(ctx);
                                }
                            }
                        }
                    } else {
                        let can_install = downloading.is_none() && !queued;
                        let inst_lbl = if downloading.is_some() {
                            lang.pick("Загрузка…", "Loading…")
                        } else if queued {
                            lang.pick("В очереди", "Queued")
                        } else {
                            lang.pick("Установить", "Install")
                        };
                        let inst_resp = footer_primary_btn(ui, inst_lbl, can_install);
                        if inst_resp.clicked() && can_install {
                            self.enqueue_install_or_update(spec.id, ctx);
                        }
                    }

                    // Right: Secondary actions (`Авто`, conditional `↓`, GitHub vector icon)
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        // Far-right: 26x26 GitHub vector icon button
                        if github_icon_btn(ui)
                            .on_hover_text(lang.pick("Открыть на GitHub", "Open on GitHub"))
                            .clicked()
                        {
                            let url = release
                                .as_ref()
                                .map(|r| r.html_url.clone())
                                .unwrap_or_else(|| spec.repo_url());
                            open_url(&url);
                        }

                        // Conditional `↓` button: ONLY when not installed OR update available (strictly hidden otherwise!)
                        if (!is_installed || update_avail) && downloading.is_none() && !queued {
                            let tip = if update_avail {
                                let ver = release
                                    .as_ref()
                                    .map(|r| r.tag_name.as_str())
                                    .unwrap_or("latest");
                                match lang {
                                    Lang::Ru => format!("Обновить до {}", ver),
                                    Lang::En => format!("Update to {}", ver),
                                }
                            } else {
                                lang.pick("Установить", "Install").to_string()
                            };
                            if download_icon_btn(ui, update_avail)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                self.enqueue_install_or_update(spec.id, ctx);
                            }
                        }

                        // `Авто` / `Auto` subtle toggle pill (when installed)
                        if is_installed && downloading.is_none() {
                            let auto_resp =
                                auto_toggle_btn(ui, lang.pick("Авто", "Auto"), autostart)
                                    .on_hover_text(lang.pick(
                                        "Автозапуск с Windows (--minimized)",
                                        "Start with Windows (--minimized)",
                                    ));
                            if auto_resp.clicked() {
                                if let Some(ref exe) = exe_path {
                                    let next = !autostart;
                                    match set_app_autostart(spec, exe, next) {
                                        Ok(()) => {
                                            if let Some(st) = self.states.get_mut(spec.id) {
                                                st.autostart = next;
                                            }
                                            self.show_toast(if next {
                                                match lang {
                                                    Lang::Ru => {
                                                        format!("Автозапуск {} включён", spec.name)
                                                    }
                                                    Lang::En => {
                                                        format!("{} autostart enabled", spec.name)
                                                    }
                                                }
                                            } else {
                                                match lang {
                                                    Lang::Ru => {
                                                        format!(
                                                            "Автозапуск {} выключен",
                                                            spec.name
                                                        )
                                                    }
                                                    Lang::En => {
                                                        format!("{} autostart disabled", spec.name)
                                                    }
                                                }
                                            });
                                        }
                                        Err(e) => self.show_toast(e),
                                    }
                                }
                            }
                        }
                    });
                });
            });

        // Store rect for next frame hover detection & paint subtle 1px top Monochrome Glass sheen when active
        let rect = frame_resp.response.rect;
        ctx.data_mut(|d| d.insert_temp(card_rect_id, rect));
        if display_on {
            let y = rect.top() + 1.0;
            ui.painter().line_segment(
                [Pos2::new(rect.left() + 12.0, y), Pos2::new(rect.right() - 12.0, y)],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 15)),
            );
        }
    }

    fn render_hotkeys_tab(&self, ui: &mut egui::Ui) {
        let lang = self.cfg.lang;
        mono_card(ui, |ui| {
            ui.label(
                RichText::new(lang.pick("ГЛОБАЛЬНЫЕ ХОТКЕИ ЛИНЕЙКИ", "SUITE GLOBAL HOTKEYS"))
                    .font(FontId::new(11.0, FontFamily::Monospace))
                    .color(TEXT_MUTED),
            );
            ui.add_space(10.0);

            for (i, hk) in SUITE_HOTKEYS.iter().enumerate() {
                if i > 0 {
                    ui.add_space(4.0);
                }
                let running = self
                    .states
                    .get(hk.app_id)
                    .map(|s| s.running.is_some())
                    .unwrap_or(false);

                Frame::none()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(12.0, 9.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;

                            let (dot, _) =
                                ui.allocate_exact_size(Vec2::new(7.0, 7.0), Sense::hover());
                            ui.painter().circle_filled(
                                dot.center(),
                                3.0,
                                if running { TEXT_PRIMARY } else { TEXT_MUTED },
                            );

                            ui.add_sized(
                                Vec2::new(150.0, 20.0),
                                egui::Label::new(
                                    RichText::new(hk.shortcut)
                                        .font(FontId::new(12.0, FontFamily::Monospace))
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                ),
                            );

                            mini_tag(ui, hk.app_id);

                            ui.label(
                                RichText::new(lang.pick(hk.desc_ru, hk.desc_en))
                                    .font(FontId::new(12.0, FontFamily::Proportional))
                                    .color(TEXT_SECONDARY),
                            );
                        });
                    });
            }
        });
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let lang = self.cfg.lang;

        mono_card(ui, |ui| {
            ui.label(
                RichText::new(lang.pick("ПАПКА УСТАНОВКИ УТИЛИТ", "INSTALL DIRECTORY"))
                    .font(FontId::new(11.0, FontFamily::Monospace))
                    .color(TEXT_MUTED),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.install_dir_buf)
                        .font(FontId::new(12.0, FontFamily::Monospace))
                        .desired_width((ui.available_width() - 220.0).max(200.0)),
                );
                if primary_pill_btn(ui, lang.pick("Сохранить", "Save"), 24.0).clicked() {
                    let clean = self.install_dir_buf.trim().to_string();
                    self.cfg.install_dir = if clean.is_empty() {
                        default_install_dir().to_string_lossy().to_string()
                    } else {
                        clean
                    };
                    self.install_dir_buf = self.cfg.install_dir.clone();
                    self.cfg.save();
                    self.recompute_discovery();
                    self.show_toast(lang.pick("Папка сохранена", "Install folder saved"));
                }
                if small_btn(ui, lang.pick("Сброс", "Reset"), false).clicked() {
                    self.cfg.install_dir = default_install_dir().to_string_lossy().to_string();
                    self.install_dir_buf = self.cfg.install_dir.clone();
                    self.cfg.save();
                    self.recompute_discovery();
                }
                if small_btn(ui, lang.pick("Открыть", "Open"), false).clicked() {
                    open_folder_in_explorer(&self.cfg.install_dir_path());
                }
            });
        });

        ui.add_space(10.0);

        mono_card(ui, |ui| {
            ui.label(
                RichText::new(lang.pick("ТРЕЙ И СИСТЕМА", "TRAY & SYSTEM"))
                    .font(FontId::new(11.0, FontFamily::Monospace))
                    .color(TEXT_MUTED),
            );
            ui.add_space(10.0);

            setting_ios_row(
                ui,
                "set_hide_trays",
                lang.pick(
                    "Скрывать иконки утилит mono в трее (оставлять только monohub)",
                    "Hide individual mono tray icons (keep only monohub in tray)",
                ),
                self.cfg.hide_child_trays,
                |next| {
                    self.cfg.hide_child_trays = next;
                    self.cfg.save();
                    self.sync_tray_suppressor();
                    self.show_toast(if next {
                        lang.pick(
                            "Иконки утилит скроются (в трее только monohub)",
                            "Child tray icons hidden (monohub only)",
                        )
                    } else {
                        lang.pick(
                            "Иконки утилит возвращены в трей",
                            "Individual tray icons restored",
                        )
                    });
                },
            );

            ui.add_space(8.0);
            setting_ios_row(
                ui,
                "set_self_auto",
                lang.pick(
                    "Запускать monohub вместе с Windows (в трей)",
                    "Launch monohub with Windows (minimized to tray)",
                ),
                self.self_autostart,
                |next| match set_autostart(SELF_AUTOSTART_KEY, next) {
                    Ok(()) => {
                        self.self_autostart = next;
                        self.show_toast(if next {
                            lang.pick("Автозапуск monohub включён", "monohub autostart enabled")
                        } else {
                            lang.pick("Автозапуск monohub выключен", "monohub autostart disabled")
                        });
                    }
                    Err(e) => self.show_toast(e),
                },
            );

            ui.add_space(8.0);
            setting_ios_row(
                ui,
                "set_close_tray",
                lang.pick(
                    "Сворачивать в трей по кнопке «×»",
                    "Minimize to tray on close button (×)",
                ),
                self.cfg.close_to_tray,
                |next| {
                    self.cfg.close_to_tray = next;
                    self.cfg.save();
                },
            );

            ui.add_space(8.0);
            setting_ios_row(
                ui,
                "set_check_upd",
                lang.pick(
                    "Проверять релизы GitHub при запуске",
                    "Check GitHub Releases on launch",
                ),
                self.cfg.check_updates,
                |next| {
                    self.cfg.check_updates = next;
                    self.cfg.save();
                },
            );
        });

        ui.add_space(10.0);

        mono_card(ui, |ui| {
            update_settings_row(ui, &self.updater, lang == Lang::Ru);
            ui.add_space(10.0);
            let (sep, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
            ui.painter()
                .rect_filled(sep, 0.0, Color32::from_rgb(0x1C, 0x1C, 0x22));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(format!("monohub v{}", env!("CARGO_PKG_VERSION")))
                            .font(FontId::new(13.5, FontFamily::Monospace))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(lang.pick(
                            "Единый центр установки, запуска и обновлений линейки mono",
                            "Unified installer, launcher & updater for the mono Windows suite",
                        ))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(TEXT_SECONDARY),
                    );
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if small_btn(ui, "mono suite →", false).clicked() {
                        open_url(SUITE_LANDING_URL);
                    }
                    if small_btn(
                        ui,
                        lang.pick("Обновить список утилит", "Refresh suite releases"),
                        false,
                    )
                    .clicked()
                    {
                        self.refresh_all_releases(ctx);
                    }
                });
            });
        });
    }
}

impl eframe::App for MonohubApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        clear_color()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.hide_after_first_frame {
            self.hide_after_first_frame = false;
            self.hide_to_tray();
            return;
        }

        if self.pending_reveal {
            self.pending_reveal = false;
            self.reveal_window();
        }

        if self.show_requested.swap(false, Ordering::SeqCst) {
            self.reveal_window();
        }

        self.handle_tray_actions(ctx);
        self.drain_worker_messages(ctx);

        if ctx.input(|i| i.viewport().close_requested())
            && !self.force_quit
            && self.cfg.close_to_tray
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_to_tray();
            return;
        }

        if !self.visible.load(Ordering::Relaxed) {
            return;
        }

        if self.last_proc_scan.elapsed() >= Duration::from_secs(2) {
            self.trigger_process_scan(ctx);
        }

        handle_frameless_resize(ctx);

        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.updater.snapshot().modal_open {
                self.updater.close_modal();
            } else {
                self.hide_to_tray();
                return;
            }
        }

        self.render_top_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(16.0, 12.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.tab {
                        Tab::Apps => self.render_apps_tab(ui, ctx),
                        Tab::Hotkeys => self.render_hotkeys_tab(ui),
                        Tab::Settings => self.render_settings_tab(ui, ctx),
                    });
            });

        if let Some((ref msg, until)) = self.toast {
            if Instant::now() < until {
                toast_overlay(ctx, "monohub_toast", msg);
            } else {
                self.toast = None;
            }
        }

        let mut should_exit_for_update = false;
        update_modal_overlay(
            ctx,
            &self.updater,
            "monohub",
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

/// Refined 36x20 monochrome iOS-style pill toggle switch.
/// ON: track `#E4E4E7`, thumb `#09090B`. OFF: track `#222228`, thumb `#71717A`.
fn ios_toggle(ui: &mut egui::Ui, id: egui::Id, on: bool, enabled: bool) -> egui::Response {
    let desired_size = Vec2::new(36.0, 20.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(desired_size, sense);
    let how_on = ui.ctx().animate_bool_with_time(id, on && enabled, 0.16);

    if ui.is_rect_visible(rect) {
        let radius = 10.0;
        let off_track = if !enabled {
            Color32::from_rgb(24, 24, 28)
        } else if resp.hovered() {
            Color32::from_rgb(44, 44, 52)
        } else {
            Color32::from_rgb(34, 34, 40) // #222228
        };
        let on_track = Color32::from_rgb(228, 228, 231); // #E4E4E7
        let track_col = lerp_color(off_track, on_track, how_on);

        ui.painter().rect_filled(rect, Rounding::same(radius), track_col);

        let pad = 2.5;
        let thumb_r = radius - pad;
        let cx = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let off_thumb = if enabled {
            Color32::from_rgb(113, 113, 122) // #71717A
        } else {
            Color32::from_rgb(63, 63, 70)
        };
        let thumb_col = lerp_color(off_thumb, BG_CANVAS, how_on); // -> #09090B
        ui.painter()
            .circle_filled(Pos2::new(cx, rect.center().y), thumb_r, thumb_col);
    }

    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Compact `<kbd>` hotkey pill (`#18181B`, border `1px #27272A`, rounding `5px`, padding `6x2`).
fn kbd_badge(ui: &mut egui::Ui, text: &str, text_col: Color32) {
    Frame::none()
        .fill(Color32::from_rgb(24, 24, 27)) // #18181B
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(39, 39, 42))) // #27272A
        .rounding(Rounding::same(5.0))
        .inner_margin(Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(FontId::new(11.0, FontFamily::Monospace))
                    .color(text_col),
            );
        });
}

/// Compact `ext` badge (`#18181B`, text `#71717A`, border `1px #222228`, 10.5px).
fn ext_badge(ui: &mut egui::Ui) -> egui::Response {
    Frame::none()
        .fill(Color32::from_rgb(24, 24, 27)) // #18181B
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(34, 34, 40))) // #222228
        .rounding(Rounding::same(5.0))
        .inner_margin(Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.label(
                RichText::new("ext")
                    .font(FontId::new(10.5, FontFamily::Monospace))
                    .color(Color32::from_rgb(113, 113, 122)), // #71717A
            );
        })
        .response
}

/// Primary footer action (`Открыть` / `Open` or `Установить` / `Install`).
/// Fill `#1C1C22`, border `1px #2E2E36`, text `#FAFAFA` 12.5px Inter, rounding 7px, pad 12x5.
/// Hover: fill `#27272E`, border `#3C3C46`.
fn footer_primary_btn(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let font = FontId::new(12.5, FontFamily::Proportional);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let desired = Vec2::new(galley.size().x + 24.0, (galley.size().y + 10.0).max(26.0));
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(desired, sense);

    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let fill = if hovered {
            Color32::from_rgb(39, 39, 46) // #27272E
        } else {
            Color32::from_rgb(28, 28, 34) // #1C1C22
        };
        let border = if hovered {
            Color32::from_rgb(60, 60, 70) // #3C3C46
        } else {
            Color32::from_rgb(46, 46, 54) // #2E2E36
        };
        let txt_col = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };

        ui.painter()
            .rect(rect, Rounding::same(7.0), fill, Stroke::new(1.0_f32, border));
        let text_pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, txt_col);
    }

    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Refined `Авто` / `Auto` footer toggle pill without harsh white border.
/// ON: `#1A1A20`, border `#32323C`, text `#E4E4E7`, 4px `#FAFAFA` dot on left.
/// OFF: transparent, border `#222228`, text `#52525B`.
/// Hover: border `#3C3C46`, text `#FAFAFA`.
fn auto_toggle_btn(ui: &mut egui::Ui, label: &str, on: bool) -> egui::Response {
    let font = FontId::new(11.5, FontFamily::Proportional);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let dot_space = if on { 10.0 } else { 0.0 };
    let desired = Vec2::new(galley.size().x + 18.0 + dot_space, 26.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());

    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if on {
            Color32::from_rgb(26, 26, 32) // #1A1A20
        } else if hovered {
            Color32::from_rgb(24, 24, 28)
        } else {
            Color32::TRANSPARENT
        };
        let border = if hovered {
            Color32::from_rgb(60, 60, 70) // #3C3C46
        } else if on {
            Color32::from_rgb(50, 50, 60) // #32323C
        } else {
            Color32::from_rgb(34, 34, 40) // #222228
        };
        let txt_col = if hovered {
            TEXT_PRIMARY // #FAFAFA
        } else if on {
            Color32::from_rgb(228, 228, 231) // #E4E4E7
        } else {
            Color32::from_rgb(82, 82, 91) // #52525B
        };

        ui.painter()
            .rect(rect, Rounding::same(6.0), fill, Stroke::new(1.0_f32, border));

        let content_w = galley.size().x + dot_space;
        let start_x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        if on {
            ui.painter()
                .circle_filled(Pos2::new(start_x + 2.0, cy), 2.0, TEXT_PRIMARY);
        }
        let text_pos = Pos2::new(start_x + dot_space, cy - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, txt_col);
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// 26x26 square vector download/update button with optional 4px `#FAFAFA` update indicator dot.
fn download_icon_btn(ui: &mut egui::Ui, show_update_dot: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, Rounding::same(6.0), Color32::from_rgb(28, 28, 34));
        }
        let col = if hovered {
            TEXT_PRIMARY
        } else if show_update_dot {
            Color32::from_rgb(212, 212, 216)
        } else {
            Color32::from_rgb(113, 113, 122)
        };
        let c = rect.center();
        let st = Stroke::new(1.4_f32, col);
        // Clean vector download arrow + tray line
        ui.painter()
            .line_segment([Pos2::new(c.x, c.y - 5.0), Pos2::new(c.x, c.y + 2.5)], st);
        ui.painter().line_segment(
            [Pos2::new(c.x - 3.2, c.y - 0.5), Pos2::new(c.x, c.y + 2.7)],
            st,
        );
        ui.painter().line_segment(
            [Pos2::new(c.x + 3.2, c.y - 0.5), Pos2::new(c.x, c.y + 2.7)],
            st,
        );
        ui.painter().line_segment(
            [Pos2::new(c.x - 4.5, c.y + 5.2), Pos2::new(c.x + 4.5, c.y + 5.2)],
            st,
        );

        if show_update_dot {
            ui.painter().circle_filled(
                Pos2::new(rect.right() - 4.5, rect.top() + 4.5),
                2.0,
                TEXT_PRIMARY,
            );
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// 26x26 square vector GitHub icon button (`#52525B`, hover `#FAFAFA` + `#1C1C22` fill).
fn github_icon_btn(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(26.0, 26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, Rounding::same(6.0), Color32::from_rgb(28, 28, 34));
        }
        let col = if hovered {
            TEXT_PRIMARY // #FAFAFA
        } else {
            Color32::from_rgb(82, 82, 91) // #52525B
        };
        let c = rect.center();
        let st = Stroke::new(1.3_f32, col);
        // Crisp geometric Octocat / Git-branch vector emblem
        // Outer circle + two subtle cat ears + inner base silhouette
        ui.painter().circle_stroke(Pos2::new(c.x, c.y + 0.3), 6.2, st);
        // Left & right ears on top of inner head
        let head_c = Pos2::new(c.x, c.y + 1.0);
        ui.painter().circle_filled(head_c, 2.7, col);
        ui.painter().line_segment(
            [Pos2::new(c.x - 2.3, c.y - 0.8), Pos2::new(c.x - 2.8, c.y - 2.7)],
            Stroke::new(1.4_f32, col),
        );
        ui.painter().line_segment(
            [Pos2::new(c.x + 2.3, c.y - 0.8), Pos2::new(c.x + 2.8, c.y - 2.7)],
            Stroke::new(1.4_f32, col),
        );
        // Shoulders into bottom rim
        ui.painter().line_segment(
            [Pos2::new(c.x - 2.2, c.y + 5.6), Pos2::new(c.x - 1.4, c.y + 3.2)],
            Stroke::new(1.6_f32, col),
        );
        ui.painter().line_segment(
            [Pos2::new(c.x + 2.2, c.y + 5.6), Pos2::new(c.x + 1.4, c.y + 3.2)],
            Stroke::new(1.6_f32, col),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

fn pill_tab(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let (fill, text_col, stroke_col) = if active {
        (TEXT_PRIMARY, BG_CANVAS, TEXT_PRIMARY)
    } else {
        (BG_SURFACE, TEXT_SECONDARY, BORDER_SUBTLE)
    };
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(12.0, FontFamily::Proportional))
            .color(text_col),
    )
    .fill(fill)
    .stroke(Stroke::new(1.0_f32, stroke_col))
    .rounding(Rounding::same(7.0))
    .min_size(Vec2::new(0.0, 26.0));
    ui.add(btn)
}

fn primary_pill_btn(ui: &mut egui::Ui, label: &str, height: f32) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(11.5, FontFamily::Proportional))
            .strong()
            .color(BG_CANVAS),
    )
    .fill(TEXT_PRIMARY)
    .stroke(Stroke::new(1.0_f32, TEXT_PRIMARY))
    .rounding(Rounding::same(6.0))
    .min_size(Vec2::new(0.0, height));
    ui.add(btn)
}

fn small_btn(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let (fill, text_col, stroke_col) = if active {
        (BG_HOVER, TEXT_PRIMARY, TEXT_PRIMARY)
    } else {
        (BG_SURFACE, TEXT_SECONDARY, BORDER_SUBTLE)
    };
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(text_col),
    )
    .fill(fill)
    .stroke(Stroke::new(1.0_f32, stroke_col))
    .rounding(Rounding::same(6.0))
    .min_size(Vec2::new(0.0, 22.0));
    ui.add(btn)
}

fn icon_btn(ui: &mut egui::Ui, symbol: &str, active: bool) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(symbol)
            .font(FontId::new(12.5, FontFamily::Monospace))
            .color(if active { TEXT_PRIMARY } else { TEXT_SECONDARY }),
    )
    .fill(BG_SURFACE)
    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
    .rounding(Rounding::same(6.0))
    .min_size(Vec2::new(26.0, 24.0));
    ui.add(btn)
}

fn setting_ios_row(
    ui: &mut egui::Ui,
    id_key: &str,
    label: &str,
    value: bool,
    on_toggle: impl FnOnce(bool),
) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .font(FontId::new(12.5, FontFamily::Proportional))
                .color(TEXT_PRIMARY),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ios_toggle(ui, egui::Id::new(id_key), value, true).clicked() {
                on_toggle(!value);
            }
        });
    });
}
