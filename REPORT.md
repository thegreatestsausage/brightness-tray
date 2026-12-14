# Итоговый отчёт: `brightness-tray`

## Что сделано

Реализовано лёгкое нативное Windows-приложение на Rust (`D:\Dev\brightness-tray`) — замена Twinkle Tray в одном `.exe` без Electron, WebView и GUI-фреймворков:

- **Управление яркостью (`src/monitors.rs`)**:
  - Внешние мониторы через DDC/CI (`dxva2`: `GetPhysicalMonitorsFromHMONITOR`, `GetMonitorBrightness`/`SetMonitorBrightness`, автоматический fallback на VCP `0x10`, повтор при транзиентной ошибке) и дружественные имена через `QueryDisplayConfig` / `DisplayConfigGetDeviceInfo`.
  - Встроенный экран ноутбука через нативный COM WMI (`WmiMonitorBrightness` / `WmiMonitorBrightnessMethods`, best-effort без запуска дочерних процессов).
  - Неблокирующий фоновый рабочий поток (`brightness-worker`) с дебаунсом и оптимистичным обновлением снимка для UI.
  - Перечитывание мониторов при `WM_DISPLAYCHANGE` и `WM_POWERBROADCAST` (`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`) с задержкой стабилизации 1.5 с и повторным применением расписания.
- **Системный трей, нативный попап и окно настроек (`src/tray.rs`, `src/popup.rs`, `src/settings.rs`)**:
  - Иконка в трее через `Shell_NotifyIconW` со стандартной монохромной 32×32 ARGB-иконкой солнца в стиле Windows 11 Fluent (кольцо + 8 лучей; автоматически подстраивается под светлую `#1B1B1B` и тёмную `#FFFFFF` тему панели задач через `SystemUsesLightTheme` и `WM_SETTINGCHANGE`), с восстановлением по `TaskbarCreated` и отложенным retry при старте до готовности Explorer.
  - ЛКМ — нативный Win32-попап у трея с `TRACKBAR_CLASS` («Все» + ползунок на каждый монитор с именем и процентами), DPI- и theme-aware (Dark/Light), закрывается при потере фокуса или `Esc`.
  - ПКМ — меню с пресетами `0/25/50/75/100%`, галочками «Расписание» и «Автозапуск», «Настройки…», «Открыть конфиг», «Перечитать конфиг», «Выход».
  - Нативное Win32-окно «Настройки…» (`src/settings.rs`): создаётся по требованию и полностью уничтожается при закрытии (+0 МБ в простое); редактирует шаг, дебаунс, автозапуск, хоткеи, аппаратные `Fn+F1`/`Fn+F2`, пресеты, расписание и сохраняет валидированный `config.toml` с сохранением per-monitor переопределений.
  - Колесо мыши над иконкой трея (`WH_MOUSE_LL` + `Shell_NotifyIconGetRect`) меняет яркость всех мониторов на ±шаг.
- **Горячие клавиши и аппаратные `Fn+F1` / `Fn+F2` (`src/hotkeys.rs`, `src/main.rs`)**:
  - Глобальные хоткеи (`RegisterHotKey`), по умолчанию `Ctrl+Alt+Up` / `Ctrl+Alt+Down` (±10%), пресеты и переключение расписания в конфиге; ошибки регистрации логируются и показываются уведомлением без падения.
  - Поддержка аппаратных клавиш яркости `Fn+F1` / `Fn+F2` (HID Consumer Control `0x0070` / `0x006F`) через Raw Input (`RIDEV_INPUTSINK` + `HidP_GetUsages`), включена по умолчанию (`media_brightness_keys = true`).
- **Планировщик (`src/schedule.rs`)**:
  - Точки `HH:MM = яркость`, индивидуальные переопределения по имени или индексу монитора, линейная интерполяция `transition_minutes` (включая переход через полночь), минутный таймер, настраиваемая пауза при ручном изменении (`until_next_point` | `indefinite` | `none`).
- **Конфиг, автозапуск, single instance, CLI (`src/config.rs`, `src/autostart.rs`, `src/log.rs`, `src/main.rs`)**:
  - `%APPDATA%\brightness-tray\config.toml` создаётся при первом запуске с закомментированными дефолтами; при ошибке разбора показывается уведомление и сохраняется последний валидный конфиг.
  - Автозапуск через `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`BrightnessTray`).
  - Single instance через именованный мьютекс `Local\BrightnessTraySingleInstanceMutex`.
  - CLI (`--list`, `--set <0-100> [--monitor N]`, `--autostart on|off`, `--help`/`-h`) с `#![windows_subsystem = "windows"]` и `AttachConsole(ATTACH_PARENT_PROCESS)`.
- **Документация**: `D:\Dev\brightness-tray\README.md` (сборка, конфиг с примером, хоткеи, `Fn+F1`/`Fn+F2`, CLI, диагностика).

## Архитектура

- `main.rs` — точка входа (`windows_subsystem = "windows"`), CLI-режим, single-instance мьютекс, скрытое top-level окно сообщений (принимает broadcast-сообщения), `WM_INPUT` (Raw Input `Fn+F1`/`Fn+F2`), таймеры расписания/перечитывания и координация модулей.
- `monitors.rs` — синхронная и фоновая работа с DDC/CI (`dxva2` + VCP `0x10`), `QueryDisplayConfig` и COM WMI; отдельный поток `brightness-worker` с дебаунсом и снимком `Arc<Mutex<Vec<MonitorInfo>>>`.
- `tray.rs` — генерация адаптивной монохромной `HICON` в памяти, `Shell_NotifyIconW`, контекстное меню, balloon-уведомления и `WH_MOUSE_LL` хук для колеса мыши.
- `popup.rs`, `settings.rs` — нативное Win32-окно попапа с `TRACKBAR_CLASS` (закрытие по `WA_INACTIVE`) и создаваемое по клику окно «Настройки…» с сохранением в `config.toml`.
- `config.rs`, `schedule.rs`, `hotkeys.rs` — чистые функции разбора TOML, расчёта яркости с интерполяцией через полночь и парсинга хоткеев, плюс тонкая обёртка `RegisterHotKey`.
- `autostart.rs`, `log.rs` — реестр HKCU `Run` и потокобезопасный лог `%APPDATA%\brightness-tray\brightness-tray.log` с ограничением 512 КБ.

## Зависимости

Всего 3 прямых крейта (без сторонних GUI/CLI/логирующих/реестровых библиотек):

1. `windows = "0.58"` (только нужные Win32-фичи) — официальные биндинги Win32/COM: DDC/CI (`dxva2`), WMI, `Shell_NotifyIconW`, `TRACKBAR_CLASS`, `RegisterHotKey`, Raw Input/HID, реестр, `AttachConsole`, `GetLocalTime`.
2. `serde = { version = "1", features = ["derive"] }` — десериализация структур конфигурации.
3. `toml = "0.8"` — разбор `config.toml`.

## Результаты проверок

Все сборки выполнялись с `$env:CARGO_HOME = "D:\Dev\cache\cargo"` и `C:\Users\Pavel\.cargo\bin\cargo.exe`.

| Проверка | Результат |
| --- | --- |
| `cargo test` | **49 passed, 0 failed** (интерполяция через полночь, парсинг и сериализация конфига, хоткеи, CLI, HID Consumer Control, DDC-математика, позиционирование попапа, монохромная иконка и валидация формы настроек) |
| `cargo clippy --all-targets -- -D warnings` | **Чисто (0 предупреждений)** |
| `cargo build --release` | **Успешно** (`opt-level="z"`, `lto=true`, `codegen-units=1`, `panic="abort"`, `strip=true`) |
| Размер `target\release\brightness-tray.exe` | **502 784 байт (0.48 МБ)** — требование `< 5 МБ` выполнено с >10× запасом (+36 КБ после добавления окна настроек) |
| `--list` на реальном железе | `0: GI27U1632HE [DDC/CI] 100%` (exit `0`) |
| `--set` + восстановление | `--set 90 --monitor 0` → `--list` подтвердил `90%`; `--set 100 --monitor 0` → `--list` подтвердил восстановление `100%` |
| `--autostart on` / `off` | Запись `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\BrightnessTray` создана (`"D:\Dev\brightness-tray\target\release\brightness-tray.exe"`), затем удалена; после тестов автозапуск выключен (`False`) |
| Single instance | Второй запуск завершился с кодом `0` и записью в лог `Another instance is already running; exiting` |
| Хоткеи и Raw Input (лог) | `Registered 2 hotkeys` (0 ошибок для дефолтных `Ctrl+Alt+Up`/`Down`), `Raw Input brightness keys enabled=true` |
| ОЗУ в простое (> 1 мин, фактически ~47 мин, PID 20948) | **WorkingSet64 = 12 464 128 байт (11.89 МБ)** (< 15 МБ), PrivateMemory = **1.85 МБ**, потоков = **2**, CPU = **0.05 с**; процесс закрыт после замера |

## Работа субагентов и проверка оркестратором

1. **Hy4 (`opencode` / `opencode-go/hy4-flash`) — базовые модули (`reports/core-modules.md`)**:
   - Реализовал `config.rs`, `schedule.rs`, `hotkeys.rs`, `autostart.rs` и 20 unit-тестов без запуска `cargo`.
   - Проверка оркестратором: чтение diff всех 4 файлов, исправление пути импорта `HKEY` (`Win32::System::Registry::HKEY`), проверки пустой строки `REG_SZ` (`size > 2`), переноса временных файлов тестов с `C:` в `target/test-tmp`, убирание дублирующегося `#![allow(dead_code)]` и 2 предупреждений clippy в тестах; прогон `cargo test` (27/27) и `cargo clippy --all-targets -- -D warnings`.
2. **GPT Astra 6.3 (`codex` / `gpt-6.3-astra`, `reasoningEffort: high`) — `src/monitors.rs` (`reports/monitors.md`)**:
   - Реализовал DDC/CI + VCP `0x10`, `QueryDisplayConfig`, нативный COM WMI и дебаунс-воркер с 7 unit-тестами.
   - Проверка оркестратором: чтение кода, прогон тестов/clippy, а также живой запуск `--list` на реальном железе — выявил и исправил баг `0xC0000005` (`ComPtr::cast` на `IErrorInfo` внутри `windows::core::Error` после `CoUninitialize()` в `WmiSession`), переведя ошибки COM в `String` до освобождения `ComApartment`, и добавил различение refresh-сообщений от обычных записей через `WPARAM`.
3. **GPT Astra 6.3 (`codex` / `gpt-6.3-astra`, `reasoningEffort: high`) — `src/tray.rs`, `src/popup.rs`, `src/main.rs` (`reports/ui-and-main.md`)**:
   - Реализовал трей, программную иконку, контекстное меню, колесо мыши, попап с трекбарами, CLI, Raw Input (`Fn+F1`/`Fn+F2`), цикл сообщений и 10 новых unit-тестов.
   - Проверка оркестратором: чтение всех трёх файлов, `cargo test` (37/37), `cargo clippy`, `cargo build --release`, живые проверки CLI, DDC/CI, автозапуска, хоткеев и ОЗУ; добавлен отложенный retry `Shell_NotifyIconW` (`TIMER_TRAY_RETRY`) для устойчивости при автозапуске до инициализации Explorer.
4. **Hy4 (`opencode` / `opencode-go/hy4-flash`) — `README.md` (`reports/readme.md`)**:
   - Написал документацию и проверил встроенные TOML-примеры. Оркестратор сверил соответствие с финальным `main.rs` и дополнил опцию `-h`.
5. **Hy4 (`opencode` / `opencode-go/hy4-flash`) — код-ревью (`reports/review.md`)**:
   - Провёл статический аудит всех 11 файлов (0 Critical, 0 Major, 5 Minor, 5 Notes). Оркестратор исправил M1 (`-h` в README) и M3 (убран лишний `RIDEV_REMOVE` на старте при `media_brightness_keys = false`).
6. **Hy4 (`opencode` / `opencode-go/hy4-flash`) — сериализация конфига (`reports/config-serialize.md`)**:
   - Реализовал `serialize_config`/`save_config` с 4 round-trip тестами и обновил `README.md`. Проверено оркестратором по `git diff` и `cargo test` (41/41).
7. **GPT Astra 6.3 (`codex` / `gpt-6.3-astra`, `reasoningEffort: high`) — монохромная иконка и окно настроек (`reports/settings-and-monochrome-icon.md`)**:
   - Реализовал стандартную монохромную иконку трея (адаптация под `SystemUsesLightTheme` + `WM_SETTINGCHANGE`) и нативное Win32-окно `src/settings.rs` с 8 новыми тестами. Проверено оркестратором по `git diff`, `cargo test` (49/49), `cargo clippy` и размеру release-бинарника (502 784 байт).

## Ограничения и что стоит проверить пользователю вручную

- **Изолированный рабочий стол агента (`WinSta0\exebox-...`)**: команды агента выполняются на отдельном desktop без `Shell_TrayWnd` (`FindWindowW("Shell_TrayWnd", NULL) == 0`), поэтому `Shell_NotifyIconW(NIM_ADD)` внутри песочницы логирует отложенное добавление. Генерация `HICON`, создание окон, хоткеи, Raw Input, DDC/CI и ОЗУ проверены вживую, но **визуальную иконку в трее, клики ЛКМ/ПКМ, перетаскивание ползунков в попапе и живое нажатие аппаратных `Fn+F1`/`Fn+F2`** нужно проверить в обычной интерактивной сессии Windows.
- **WMI на десктопе**: на текущей машине нет встроенного экрана ноутбука (`WmiMonitorBrightness` вернул WDM code 4200 — штатно пропущено), поэтому ветка записи WMI проверена компиляцией, ревью и статической проверкой сигнатур, но не на ноутбучном экране.
- **Per-monitor расписание + `pause_on_manual = "until_next_point"`**: снятие паузы ориентируется на границу точек глобального расписания (`[schedule.points]`), а не индивидуального переопределения монитора (отмечено в ревью M2; самовыравнивается на ближайшей минутной проверке после смены глобальной точки).
- **Переключение «Расписание» из трея**: действует на текущий запуск (в памяти) и не перезаписывает пользовательский `config.toml` с комментариями.

STATUS: done
