# Встроенная система обновлений `mono` (`mono-core::updater`)

Все приложения линейки `mono` используют единый переиспользуемый модуль автообновления из крейта **`mono-core`**.

## Как это работает
1. **Проверка версий:** асинхронно через 4 сек после старта и далее раз в 6 часов (или вручную в Настройках). Запросы идут строго по **HTTPS** через нативный WinINet на GitHub Releases API (`releases/latest`) или на кастомный JSON-манифест.
2. **Уведомление:** при наличии новой версии (SemVer) в шапке появляется тихий бейдж `↑ vX.Y.Z`. По клику открывается встроенное окно в стиле Monochrome Glass с версиями, Changelog и кнопками **«Обновить сейчас»** / **«Позже»** (откладывает на 24 часа в `%APPDATA%\<app>\updater_state.json`).
   - Если в тексте релиза на GitHub есть маркер `[mandatory]` (или `"mandatory": true` в манифесте), окно открывается автоматически и кнопка «Позже» скрывается.
3. **Фоновая загрузка и SHA-256:** файл качается во временный `<app>.exe.new` с проверкой свободного места на диске, прогресс-баром (`%`, МБ, скорость `MB/s`) и кнопкой отмены. После загрузки проверяется PE-заголовок `MZ` и **SHA-256** (берётся автоматически из поля `assets[].digest` GitHub API). При несовпадении временный файл удаляется, а установка блокируется.
4. **Безопасная замена и перезапуск:** текущий `<app>.exe` переименовывается в `<app>.exe.old`, на его место ставится проверенный `<app>.exe.new` (с автоматическим откатом при ошибке и UAC-помощником, если папка защищена), запускается новый процесс с `--restarting`, а старый сохраняет конфиг и закрывается. При следующем старте `cleanup_old_update_files()` тихо удаляет `.old`.
5. **Логи:** все этапы пишутся в `%APPDATA%\<app_id>\updater.log`.

---

## 1. Подключение в другое приложение `mono`

В `Cargo.toml` уже подключён `mono-core` — достаточно выполнить `cargo update -p mono-core`.

**1) В `src/main.rs` (первой строкой `main()`):**
```rust
mono_core::updater::cleanup_old_update_files();
```

**2) В `App::new` (создание апдейтера):**
```rust
use mono_core::updater::{UpdaterConfig, UpdaterHandle};

let updater = UpdaterHandle::spawn_with_config(
    UpdaterConfig::for_github("panicattack123123/<app>", env!("CARGO_PKG_VERSION")),
    move || check_updates_enabled,
    move || stop_flag.load(Ordering::Relaxed),
    move || ctx.request_repaint(),
);
```

**3) В шапке окна (`update_badge_interactive`) и в Настройках (`update_settings_row`):**
```rust
use mono_core::widgets::{
    update_badge_interactive, update_modal_overlay, update_settings_row,
};

// В шапке:
update_badge_interactive(ui, &self.updater, is_ru, 24.0);

// В настройках:
update_settings_row(ui, &self.updater, is_ru);
```

**4) В конце `eframe::App::update`:**
```rust
let mut restart_now = false;
update_modal_overlay(ctx, &self.updater, "<app>", is_ru, || {
    restart_now = true;
});
if restart_now {
    self.save_state(); // сохранить конфиг / БД
    self.force_quit = true;
    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    return;
}
```

---

## 2. Как публиковать новый релиз

1. Поднять `version = "X.Y.Z"` в `Cargo.toml`.
2. Собрать релизный бинарник:
   ```powershell
   cargo build --release
   Copy-Item target\release\monohub.exe monohub.exe -Force
   ```
3. Запушить коммит и создать релиз на GitHub — **SHA-256 (`digest`) GitHub вычислит и отдаст автоматически**:
   ```powershell
   gh release create vX.Y.Z monohub.exe --title "monohub vX.Y.Z" --notes "- Описание изменений"
   ```
   - Чтобы сделать обновление **обязательным** (без кнопки «Позже»), добавь `[mandatory]` в текст `--notes`.
   - При использовании собственного JSON-манифеста посчитать SHA-256 можно командой:
     ```powershell
     (Get-FileHash monohub.exe -Algorithm SHA256).Hash.ToLower()
     ```

---

## 3. Локальное тестирование (Dev Mode)

- Отключить автообновление в разработке:
  ```powershell
  $env:MONO_UPDATER_DISABLE = "1"
  ```
- Протестировать полный цикл обновления локально (без публикации на GitHub) через `MONO_UPDATER_MOCK_JSON`:
  1. Скопируй `monohub.exe` в тестовую папку, например `C:\Temp\mono-test\monohub.exe`, и положи рядом «новую» копию `C:\Temp\mono-test\monohub_new.exe`.
  2. Вычисли её SHA-256:
     ```powershell
     $sha = (Get-FileHash C:\Temp\mono-test\monohub_new.exe -Algorithm SHA256).Hash.ToLower()
     ```
  3. Создай `C:\Temp\mono-test\mock.json`:
     ```json
     {
       "app": "monohub",
       "version": "9.9.9",
       "mandatory": false,
       "releaseDate": "2026-12-23T12:00:00Z",
       "changelog": "- Тестовое локальное обновление\n- Проверка SHA-256 и перезапуска",
       "platforms": {
         "windows-x64": {
           "url": "C:\\Temp\\mono-test\\monohub_new.exe",
           "sha256": "<ВСТАВЬ_$sha>",
           "size": 6784000
         }
       }
     }
     ```
  4. Запусти:
     ```powershell
     $env:MONO_UPDATER_MOCK_JSON = "C:\Temp\mono-test\mock.json"
     C:\Temp\mono-test\monohub.exe
     ```
  5. Чтобы проверить защиту от подмены файла — поменяй 1 символ в `"sha256"` и нажми «Обновить сейчас»: установка должна заблокироваться с ошибкой SHA-256 и удалить временный `.new`.
