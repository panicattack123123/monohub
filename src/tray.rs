use std::sync::mpsc::{self, Receiver};

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::i18n::Lang;
use crate::win_api::{get_system_dpi, wake_hidden_hwnd};

pub enum TrayAction {
    Toggle,
    Show,
    StopAll,
    CheckUpdates,
    Quit,
}

pub struct AppTray {
    tray: TrayIcon,
    rx: Receiver<TrayAction>,
    item_open: MenuItem,
    item_stop_all: MenuItem,
    item_check_updates: MenuItem,
    item_quit: MenuItem,
}

impl AppTray {
    pub fn new(ctx: egui::Context, hwnd: isize, lang: Lang) -> Result<Self, String> {
        let menu = Menu::new();
        let item_open = MenuItem::new(lang.pick("Открыть mono.", "Open mono."), true, None);
        let item_stop_all = MenuItem::new(lang.pick("Остановить все", "Stop all"), true, None);
        let item_check_updates = MenuItem::new(
            lang.pick("Проверить обновления", "Check updates"),
            true,
            None,
        );
        let item_quit = MenuItem::new(lang.pick("Выход", "Quit"), true, None);

        let id_open = item_open.id().clone();
        let id_stop = item_stop_all.id().clone();
        let id_updates = item_check_updates.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append(&item_open);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_stop_all);
        let _ = menu.append(&item_check_updates);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        // At 100% DPI (96), use the dedicated pixel-snapped 16x16 tray glyph with zero outer frame.
        // At higher DPI scaling (125%+), use the crisp 32x32 module icon.
        let icon = if get_system_dpi() <= 96 {
            let rgba = include_bytes!("../assets/icon_16.rgba").to_vec();
            Icon::from_rgba(rgba, 16, 16).map_err(|e| e.to_string())?
        } else {
            let rgba = include_bytes!("../assets/icon_32.rgba").to_vec();
            Icon::from_rgba(rgba, 32, 32).map_err(|e| e.to_string())?
        };

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("mono.")
            .with_icon(icon)
            .build()
            .map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel::<TrayAction>();

        let ctx_icon = ctx.clone();
        let tx_icon = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx_icon.send(TrayAction::Toggle);
                wake_hidden_hwnd(hwnd);
                ctx_icon.request_repaint();
            }
        }));

        let ctx_menu = ctx;
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let action = if event.id == id_open {
                Some(TrayAction::Show)
            } else if event.id == id_stop {
                Some(TrayAction::StopAll)
            } else if event.id == id_updates {
                Some(TrayAction::CheckUpdates)
            } else if event.id == id_quit {
                Some(TrayAction::Quit)
            } else {
                None
            };
            if let Some(act) = action {
                let _ = tx.send(act);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            }
        }));

        Ok(Self {
            tray,
            rx,
            item_open,
            item_stop_all,
            item_check_updates,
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
            .set_text(lang.pick("Открыть mono.", "Open mono."));
        self.item_stop_all
            .set_text(lang.pick("Остановить все", "Stop all"));
        self.item_check_updates
            .set_text(lang.pick("Проверить обновления", "Check updates"));
        self.item_quit.set_text(lang.pick("Выход", "Quit"));
        let _ = self.tray.set_tooltip(Some("mono."));
    }
}
