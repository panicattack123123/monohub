use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::i18n::Lang;

pub const GITHUB_OWNER: &str = "panicattack123123";
pub const SUITE_LANDING_URL: &str = "https://panicattack123123.github.io/mono/";

#[derive(Debug, Clone, Copy)]
pub struct HotkeyEntry {
    pub app_id: &'static str,
    pub shortcut: &'static str,
    pub desc_ru: &'static str,
    pub desc_en: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct SuiteAppSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub repo: &'static str,
    pub exe_name: &'static str,
    /// Primary `HKCU\...\Run` value name to write, followed by legacy aliases to recognize/clean.
    pub autostart_keys: &'static [&'static str],
    /// Optional Windows Task Scheduler task names to inspect for autostart & path discovery.
    pub task_names: &'static [&'static str],
    pub hotkey_badge: &'static str,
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

    pub fn desc(&self, lang: Lang) -> &'static str {
        lang.pick(self.desc_ru, self.desc_en)
    }
}

pub const SUITE_APPS: &[SuiteAppSpec] = &[
    SuiteAppSpec {
        id: "monobar",
        name: "monobar",
        repo: "monobar",
        exe_name: "monobar.exe",
        autostart_keys: &["Monobar", "monobar"],
        task_names: &["MonobarAutostart"],
        hotkey_badge: "Alt+Space",
        desc_ru: "Буфер обмена, заметки, калькулятор и таймеры",
        desc_en: "Clipboard history, notes, inline calculator & timers",
    },
    SuiteAppSpec {
        id: "monomix",
        name: "monomix",
        repo: "monomix",
        exe_name: "monomix.exe",
        autostart_keys: &["Monomix", "monomix"],
        task_names: &["MonomixAutostart"],
        hotkey_badge: "Alt+Wheel",
        desc_ru: "Поканальный WASAPI-микшер, авто-дакинг и OSD",
        desc_en: "Per-app WASAPI audio mixer, voice ducking & OSD",
    },
    SuiteAppSpec {
        id: "monotrack",
        name: "monotrack",
        repo: "monotrack",
        exe_name: "monotrack.exe",
        autostart_keys: &["Monotrack", "monotrack"],
        task_names: &["MonotrackAutostart"],
        hotkey_badge: "Tray",
        desc_ru: "Локальный трекер экранного времени и сайтов",
        desc_en: "100% local screen-time & browser activity tracker",
    },
    SuiteAppSpec {
        id: "monoled",
        name: "monoled",
        repo: "monoled",
        exe_name: "monoled.exe",
        autostart_keys: &["Monoled", "monoled"],
        task_names: &["MonoledAutostart"],
        hotkey_badge: "Ctrl+Alt+E",
        desc_ru: "BLE LED-ленты, GDI Ambilight и WASAPI FFT",
        desc_en: "BLE LED strips with GDI Ambilight & WASAPI FFT",
    },
    SuiteAppSpec {
        id: "monovpn",
        name: "monovpn",
        repo: "monovpn",
        exe_name: "monovpn.exe",
        autostart_keys: &["Monovpn", "monovpn"],
        task_names: &["MonovpnAutostart", "monovpn"],
        hotkey_badge: "Ctrl+Alt+V",
        desc_ru: "sing-box VPN (VLESS/Reality, TUN и прокси)",
        desc_en: "Minimalist sing-box VPN (VLESS/Reality, TUN/Proxy)",
    },
    SuiteAppSpec {
        id: "monocap",
        name: "monocap",
        repo: "monocap",
        exe_name: "monocap.exe",
        autostart_keys: &["monocap", "Monocap"],
        task_names: &["MonocapAutostart"],
        hotkey_badge: "Ctrl+]",
        desc_ru: "Откаты в RAM без износа SSD и скриншоты",
        desc_en: "Zero-SSD-wear RAM instant replay & screenshots",
    },
    SuiteAppSpec {
        id: "monopress",
        name: "monopress",
        repo: "monopress",
        exe_name: "monopress.exe",
        autostart_keys: &["Monopress", "monopress"],
        task_names: &["MonopressAutostart"],
        hotkey_badge: "Tray",
        desc_ru: "Сжатие видео под лимиты Discord/Telegram (NVENC/CPU)",
        desc_en: "GPU/CPU video compressor for Discord & Telegram limits",
    },
];

pub const SUITE_HOTKEYS: &[HotkeyEntry] = &[
    HotkeyEntry {
        app_id: "monobar",
        shortcut: "Alt + Space",
        desc_ru: "Открыть/скрыть быструю панель буфера обмена и заметок",
        desc_en: "Toggle quick bar (clipboard, notes, calculator & timers)",
    },
    HotkeyEntry {
        app_id: "monomix",
        shortcut: "Alt + Wheel",
        desc_ru: "Громкость окна под курсором с монохромным OSD",
        desc_en: "Adjust volume of hovered window with monochrome OSD",
    },
    HotkeyEntry {
        app_id: "monoled",
        shortcut: "Ctrl + Alt + E",
        desc_ru: "Включить/выключить Ambilight-подсветку экрана",
        desc_en: "Toggle native GDI Ambilight screen sync",
    },
    HotkeyEntry {
        app_id: "monoled",
        shortcut: "Ctrl + Alt + B",
        desc_ru: "Включить/выключить светомузыку WASAPI Loopback FFT",
        desc_en: "Toggle WASAPI Loopback FFT music sync",
    },
    HotkeyEntry {
        app_id: "monovpn",
        shortcut: "Ctrl + Alt + V",
        desc_ru: "Подключить или отключить VPN-туннель",
        desc_en: "Toggle VPN connection",
    },
    HotkeyEntry {
        app_id: "monocap",
        shortcut: "Ctrl + ]",
        desc_ru: "Сохранить мгновенный откат (Instant Replay) из RAM",
        desc_en: "Save instant replay buffer from RAM to MP4",
    },
    HotkeyEntry {
        app_id: "monocap",
        shortcut: "Win + Shift + S",
        desc_ru: "Захват области экрана с аннотациями и блюром",
        desc_en: "Capture frozen region screenshot with annotations",
    },
    HotkeyEntry {
        app_id: "monocap",
        shortcut: "PrintScreen / Alt+PrtSc",
        desc_ru: "Скриншот активного монитора / активного окна",
        desc_en: "Capture active monitor / active window",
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
            if let Ok(mut cfg) = serde_json::from_str::<HubConfig>(&raw) {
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
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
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
