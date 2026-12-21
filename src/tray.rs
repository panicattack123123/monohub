use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::catalog::SUITE_APPS;
use crate::i18n::Lang;
use crate::win_api::{get_foreground_hwnd, hide_hwnd, is_window_visible, wake_hidden_hwnd};

pub enum TrayAction {
    Show,
    OpenApp(&'static str),
    LaunchAll,
    StopAll,
    OpenFolder,
    Quit,
}

pub struct AppTray {
    tray: TrayIcon,
    rx: Receiver<TrayAction>,
    item_open: MenuItem,
    item_launch_all: MenuItem,
    item_stop_all: MenuItem,
    item_folder: MenuItem,
    item_quit: MenuItem,
}

impl AppTray {
    pub fn new(
        ctx: egui::Context,
        visible: Arc<AtomicBool>,
        hwnd: isize,
        lang: Lang,
    ) -> Result<Self, String> {
        let menu = Menu::new();
        let item_open = MenuItem::new(lang.pick("Открыть monohub", "Open monohub"), true, None);
        let item_launch_all = MenuItem::new(
            lang.pick("Запустить все (в фон)", "Launch all (background)"),
            true,
            None,
        );
        let item_stop_all = MenuItem::new(lang.pick("Остановить все", "Stop all"), true, None);
        let item_folder = MenuItem::new(
            lang.pick("Папка утилит", "Open install folder"),
            true,
            None,
        );
        let item_quit = MenuItem::new(lang.pick("Выход", "Quit"), true, None);

        let id_open = item_open.id().clone();
        let id_launch = item_launch_all.id().clone();
        let id_stop = item_stop_all.id().clone();
        let id_folder = item_folder.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append(&item_open);
        let _ = menu.append(&PredefinedMenuItem::separator());

        // Direct quick-launch items for all 6 suite utilities from the single mono tray icon
        let mut app_item_ids: Vec<(tray_icon::menu::MenuId, &'static str)> = Vec::new();
        for spec in SUITE_APPS {
            let label = format!("{}  ({})", spec.name, spec.hotkey_badge);
            let item = MenuItem::new(label, true, None);
            app_item_ids.push((item.id().clone(), spec.id));
            let _ = menu.append(&item);
        }

        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_launch_all);
        let _ = menu.append(&item_stop_all);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_folder);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let rgba = include_bytes!("../assets/icon_32.rgba").to_vec();
        let icon = Icon::from_rgba(rgba, 32, 32).map_err(|e| e.to_string())?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(lang.pick("monohub — центр утилит mono", "monohub — mono suite hub"))
            .with_icon(icon)
            .build()
            .map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel::<TrayAction>();

        let ctx_icon = ctx.clone();
        let vis_icon = visible.clone();
        let tx_icon = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let fg = get_foreground_hwnd();
                let open_and_focused = is_window_visible(hwnd) && fg == hwnd;
                if open_and_focused {
                    vis_icon.store(false, Ordering::Relaxed);
                    hide_hwnd(hwnd);
                } else {
                    vis_icon.store(true, Ordering::Relaxed);
                    let _ = tx_icon.send(TrayAction::Show);
                    wake_hidden_hwnd(hwnd);
                    ctx_icon.request_repaint();
                }
            }
        }));

        let ctx_menu = ctx;
        let vis_menu = visible;
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == id_open {
                vis_menu.store(true, Ordering::Relaxed);
                let _ = tx.send(TrayAction::Show);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            } else if let Some((_, app_id)) = app_item_ids.iter().find(|(id, _)| *id == event.id) {
                let _ = tx.send(TrayAction::OpenApp(*app_id));
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            } else if event.id == id_launch {
                let _ = tx.send(TrayAction::LaunchAll);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            } else if event.id == id_stop {
                let _ = tx.send(TrayAction::StopAll);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            } else if event.id == id_folder {
                let _ = tx.send(TrayAction::OpenFolder);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            } else if event.id == id_quit {
                let _ = tx.send(TrayAction::Quit);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            }
        }));

        Ok(Self {
            tray,
            rx,
            item_open,
            item_launch_all,
            item_stop_all,
            item_folder,
            item_quit,
        })
    }

    pub fn poll(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(a) = self.rx.try_recv() {
            out.push(a);
        }
        out
    }

    pub fn set_lang(&self, lang: Lang) {
        self.item_open
            .set_text(lang.pick("Открыть monohub", "Open monohub"));
        self.item_launch_all
            .set_text(lang.pick("Запустить все (в фон)", "Launch all (background)"));
        self.item_stop_all
            .set_text(lang.pick("Остановить все", "Stop all"));
        self.item_folder
            .set_text(lang.pick("Папка утилит", "Open install folder"));
        self.item_quit.set_text(lang.pick("Выход", "Quit"));
        let _ = self.tray.set_tooltip(Some(
            lang.pick("monohub — центр утилит mono", "monohub — mono suite hub"),
        ));
    }
}
