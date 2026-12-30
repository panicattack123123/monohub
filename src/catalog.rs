use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::i18n::Lang;

pub const GITHUB_OWNER: &str = "panicattack123123";
pub const SUITE_LANDING_URL: &str = "https://panicattack123123.github.io/mono/";

#[derive(Debug, Clone, Copy)]
pub struct HotkeyEntry {
    #[allow(dead_code)]
    pub app_id: &'static str,
    pub short_name: &'static str,
    pub shortcut: &'static str,
    pub desc_ru: &'static str,
    pub desc_en: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct SuiteAppSpec {
    pub id: &'static str,
    /// Short name inside `mono.` (e.g. `.bar`, `.mix`).
    pub short_name: &'static str,
    /// Full display name outside `mono.` (e.g. `mono.bar`, `mono.mix`).
    pub full_name: &'static str,
    /// Legacy alias kept for internal lookups.
    #[allow(dead_code)]
    pub name: &'static str,
    pub repo: &'static str,
    pub exe_name: &'static str,
    /// Primary `HKCU\...\Run` value name to write, followed by legacy aliases to recognize/clean.
    pub autostart_keys: &'static [&'static str],
    /// Optional Windows Task Scheduler task names to inspect for autostart & path discovery.
    pub task_names: &'static [&'static str],
    pub hotkey_badge: &'static str,
    pub short_ru: &'static str,
    pub short_en: &'static str,
    pub desc_ru: &'static str,
    pub desc_en: &'static str,
}

impl SuiteAppSpec {
    pub fn primary_autostart_key(&self) -> &'static str {
        self.autostart_keys[0]
    }

    pub fn repo_url(&self) -> String {
        format!("https://github.com/{}/{}", GITHUB_OWNER, self.repo)
    }

    pub fn full_repo(&self) -> String {
        format!("{}/{}", GITHUB_OWNER, self.repo)
    }

    pub fn short_desc(&self, lang: Lang) -> &'static str {
        lang.pick(self.short_ru, self.short_en)
    }

    pub fn desc(&self, lang: Lang) -> &'static str {
        lang.pick(self.desc_ru, self.desc_en)
    }
}

pub const SUITE_APPS: &[SuiteAppSpec] = &[
    SuiteAppSpec {
        id: "monobar",
        short_name: ".bar",
        full_name: "mono.bar",
        name: "monobar",
        repo: "monobar",
        exe_name: "monobar.exe",
        autostart_keys: &["Monobar", "monobar"],
        task_names: &["MonobarAutostart"],
        hotkey_badge: "Alt+Space",
        short_ru: "Буфер, заметки и калькулятор",
        short_en: "Clipboard, notes & calculator",
        desc_ru: "Буфер обмена, заметки, калькулятор и таймеры",
        desc_en: "Clipboard history, notes, inline calculator & timers",
    },
    SuiteAppSpec {
        id: "monomix",
        short_name: ".mix",
        full_name: "mono.mix",
        name: "monomix",
        repo: "monomix",
        exe_name: "monomix.exe",
        autostart_keys: &["Monomix", "monomix"],
        task_names: &["MonomixAutostart"],
        hotkey_badge: "Alt+Wheel",
        short_ru: "WASAPI-микшер и OSD",
        short_en: "Per-app WASAPI mixer & OSD",
        desc_ru: "Поканальный WASAPI-микшер, авто-дакинг и OSD",
        desc_en: "Per-app WASAPI audio mixer, voice ducking & OSD",
    },
    SuiteAppSpec {
        id: "monotrack",
        short_name: ".track",
        full_name: "mono.track",
        name: "monotrack",
        repo: "monotrack",
        exe_name: "monotrack.exe",
        autostart_keys: &["Monotrack", "monotrack"],
        task_names: &["MonotrackAutostart"],
        hotkey_badge: "Tray",
        short_ru: "Экранное время и сайты",
        short_en: "Local screen time & sites",
        desc_ru: "Локальный трекер экранного времени и сайтов",
        desc_en: "100% local screen-time & browser activity tracker",
    },
    SuiteAppSpec {
        id: "monoled",
        short_name: ".led",
        full_name: "mono.led",
        name: "monoled",
        repo: "monoled",
        exe_name: "monoled.exe",
        autostart_keys: &["Monoled", "monoled"],
        task_names: &["MonoledAutostart"],
        hotkey_badge: "Ctrl+Alt+E",
        short_ru: "BLE LED, Ambilight и FFT",
        short_en: "BLE LED, Ambilight & FFT",
        desc_ru: "BLE LED-ленты, GDI Ambilight и WASAPI FFT",
        desc_en: "BLE LED strips with GDI Ambilight & WASAPI FFT",
    },
    SuiteAppSpec {
        id: "monovpn",
        short_name: ".vpn",
        full_name: "mono.vpn",
        name: "monovpn",
        repo: "monovpn",
        exe_name: "monovpn.exe",
        autostart_keys: &["Monovpn", "monovpn"],
        task_names: &["MonovpnAutostart", "monovpn"],
        hotkey_badge: "Ctrl+Alt+V",
        short_ru: "sing-box TUN и прокси",
        short_en: "sing-box TUN & proxy",
        desc_ru: "sing-box VPN (VLESS/Reality, TUN и прокси)",
        desc_en: "Minimalist sing-box VPN (VLESS/Reality, TUN/Proxy)",
    },
    SuiteAppSpec {
        id: "monocap",
        short_name: ".cap",
        full_name: "mono.cap",
        name: "monocap",
        repo: "monocap",
        exe_name: "monocap.exe",
        autostart_keys: &["monocap", "Monocap"],
        task_names: &["MonocapAutostart"],
        hotkey_badge: "Ctrl+]",
        short_ru: "Откаты в RAM и скриншоты",
        short_en: "RAM replay & screenshots",
        desc_ru: "Откаты в RAM без износа SSD и скриншоты",
        desc_en: "Zero-SSD-wear RAM instant replay & screenshots",
    },
    SuiteAppSpec {
        id: "monopress",
        short_name: ".press",
        full_name: "mono.press",
        name: "monopress",
        repo: "monopress",
        exe_name: "monopress.exe",
        autostart_keys: &["Monopress", "monopress"],
        task_names: &["MonopressAutostart"],
        hotkey_badge: "Tray",
        short_ru: "Сжатие видео под лимиты",
        short_en: "Video compressor for limits",
        desc_ru: "Сжатие видео под лимиты Discord/Telegram (NVENC/CPU)",
        desc_en: "GPU/CPU video compressor for Discord & Telegram limits",
    },
    SuiteAppSpec {
        id: "monodrop",
        short_name: ".drop",
        full_name: "mono.drop",
        name: "monodrop",
        repo: "monodrop",
        exe_name: "monodrop.exe",
        autostart_keys: &["Monodrop", "monodrop"],
        task_names: &["MonodropAutostart"],
        hotkey_badge: "LAN",
        short_ru: "Локальный обмен телефон ↔ ПК",
        short_en: "Local LAN phone ↔ PC drop",
        desc_ru: "Локальный обмен фото, файлами, ссылками и буфером по Wi-Fi",
        desc_en: "Local Wi-Fi drop feed for photos, files, links & clipboard",
    },
];

pub const SUITE_HOTKEYS: &[HotkeyEntry] = &[
    HotkeyEntry {
        app_id: "monobar",
        short_name: ".bar",
        shortcut: "Alt+Space",
        desc_ru: "Открыть/скрыть панель буфера и заметок",
        desc_en: "Toggle quick bar (clipboard, notes, calc)",
    },
    HotkeyEntry {
        app_id: "monomix",
        short_name: ".mix",
        shortcut: "Alt+Wheel",
        desc_ru: "Громкость окна под курсором (OSD)",
        desc_en: "Adjust hovered window volume with OSD",
    },
    HotkeyEntry {
        app_id: "monoled",
        short_name: ".led",
        shortcut: "Ctrl+Alt+E",
        desc_ru: "Включить/выключить Ambilight экрана",
        desc_en: "Toggle native GDI Ambilight sync",
    },
    HotkeyEntry {
        app_id: "monoled",
        short_name: ".led",
        shortcut: "Ctrl+Alt+B",
        desc_ru: "Светомузыка WASAPI Loopback FFT",
        desc_en: "Toggle WASAPI Loopback FFT music sync",
    },
    HotkeyEntry {
        app_id: "monovpn",
        short_name: ".vpn",
        shortcut: "Ctrl+Alt+V",
        desc_ru: "Подключить/отключить VPN-туннель",
        desc_en: "Toggle VPN connection",
    },
    HotkeyEntry {
        app_id: "monocap",
        short_name: ".cap",
        shortcut: "Ctrl+]",
        desc_ru: "Сохранить откат (Instant Replay) из RAM",
        desc_en: "Save instant replay buffer from RAM",
    },
    HotkeyEntry {
        app_id: "monocap",
        short_name: ".cap",
        shortcut: "Win+Shift+S",
        desc_ru: "Захват области с аннотациями и блюром",
        desc_en: "Capture frozen region with annotations",
    },
    HotkeyEntry {
        app_id: "monocap",
        short_name: ".cap",
        shortcut: "PrtSc",
        desc_ru: "Скриншот монитора (Alt+PrtSc — окно)",
        desc_en: "Capture monitor (Alt+PrtSc — active window)",
    },
];

pub fn find_spec(id: &str) -> Option<&'static SuiteAppSpec> {
    SUITE_APPS.iter().find(|s| s.id == id)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppRecord {
    pub installed_tag: Option<String>,
    pub custom_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    pub install_dir: String,
    pub lang: Lang,
    pub close_to_tray: bool,
    pub check_updates: bool,
    pub hide_child_trays: bool,
    pub apps: HashMap<String, AppRecord>,
}

pub fn default_install_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("mono").join("bin")
    } else {
        PathBuf::from("mono_bin")
    }
}

pub fn config_file_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("monohub").join("config.json")
    } else {
        PathBuf::from("monohub_config.json")
    }
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            install_dir: default_install_dir().to_string_lossy().to_string(),
            lang: Lang::Ru,
            close_to_tray: true,
            check_updates: true,
            hide_child_trays: true,
            apps: HashMap::new(),
        }
    }
}

impl HubConfig {
    pub fn load() -> Self {
        let path = config_file_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            let trimmed = raw.trim_start_matches('\u{feff}');
            if let Ok(mut cfg) = serde_json::from_str::<HubConfig>(trimmed) {
                if cfg.install_dir.trim().is_empty() {
                    cfg.install_dir = default_install_dir().to_string_lossy().to_string();
                }
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        let path = config_file_path();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = mono_core::win::atomic_write(&path, json.as_bytes());
        }
    }

    pub fn install_dir_path(&self) -> PathBuf {
        let trimmed = self.install_dir.trim();
        if trimmed.is_empty() {
            default_install_dir()
        } else {
            PathBuf::from(trimmed)
        }
    }

    pub fn managed_exe_path(&self, spec: &SuiteAppSpec) -> PathBuf {
        self.install_dir_path().join(spec.exe_name)
    }
}
