//! Значок в трее (StatusNotifierItem): меню, отметка непрочитанных, режимы «панель / трей».
//! На Linux значок не получает кликов — всё через меню (KDE открывает его и по левому клику).

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Listener, Manager, Wry};

use crate::config::{ConfigStore, TrayMode};
use crate::store::{Scope, Store};
use crate::tray_icon::{self, Style};

const TRAY_ID: &str = "main";
/// Значки: (обычный, с меткой непрочитанных).
const COLOR: (&[u8], &[u8]) = (include_bytes!("../icons/tray/normal.png"), include_bytes!("../icons/tray/unread.png"));
const MONO_LIGHT: (&[u8], &[u8]) =
    (include_bytes!("../icons/tray/mono-light.png"), include_bytes!("../icons/tray/mono-light-unread.png"));
const MONO_DARK: (&[u8], &[u8]) =
    (include_bytes!("../icons/tray/mono-dark.png"), include_bytes!("../icons/tray/mono-dark-unread.png"));

/// Пункт меню с числом непрочитанных: заголовок-подсказка (у SNI на Linux нет всплывающих подсказок).
#[derive(Default)]
pub struct TrayState {
    unread_item: Mutex<Option<MenuItem<Wry>>>,
    localized_items: Mutex<Vec<(MenuItem<Wry>, &'static str)>>,
    /// Что сейчас показано: число непрочитанных, стиль, прогресс загрузки и фаза анимации;
    /// `None` — ещё ничего.
    shown: Mutex<Option<(usize, u8, Option<u8>, u8)>>,
    /// Процент скачиваемого обновления; `None` — сейчас ничего не скачивается.
    download: Mutex<Option<u8>>,
    anim_phase: AtomicU8,
    anim_running: AtomicBool,
}

pub fn init(app: &AppHandle) -> tauri::Result<()> {
    apply(app)?;
    let handle = app.clone();
    app.listen_any("mailbox-changed", move |_| update_unread(&handle));
    Ok(())
}

/// Приводит трей и панель задач в соответствие с настройками. Вызывать в главном потоке.
pub fn apply(app: &AppHandle) -> tauri::Result<()> {
    let mode = app.state::<ConfigStore>().get().tray_mode();
    // Значок создаётся один раз и дальше только прячется: удалённый appindicator не освобождает
    // свой путь в D-Bus, и пересозданный значок оставался бы мёртвым, без меню.
    match app.tray_by_id(TRAY_ID) {
        Some(tray) => tray.set_visible(mode.tray())?,
        None if mode.tray() => create(app)?,
        None => {}
    }
    let hidden = app.get_webview_window("main").is_some_and(|w| w.is_visible().is_ok_and(|v| !v));
    if !mode.tray() && hidden {
        // Без трея скрытое окно было бы не вернуть.
        show_main(app);
    }
    let state = app.state::<TrayState>();
    for (item, key) in state.localized_items.lock().unwrap().iter() {
        item.set_text(crate::i18n::text(app, key))?;
    }
    *state.shown.lock().unwrap() = None;
    update_unread(app);
    if let Some(window) = app.get_webview_window("main") {
        crate::blur::set_skip_taskbar(&window, mode == TrayMode::Tray);
    }
    Ok(())
}

/// Крестик главного окна прячет его в трей, а не закрывает приложение.
pub fn hides_on_close(app: &AppHandle) -> bool {
    let config = app.state::<ConfigStore>().get();
    config.tray_mode().tray() && config.close_to_tray.unwrap_or(true) && app.tray_by_id(TRAY_ID).is_some()
}

fn create(app: &AppHandle) -> tauri::Result<()> {
    let unread = MenuItem::with_id(app, "unread", crate::i18n::text(app, "Нет непрочитанных"), false, None::<&str>)?;
    let labels = [
        ("show", "Открыть mMail"),
        ("compose", "Написать письмо"),
        ("update", "Проверить обновления"),
        ("settings", "Настройки"),
        ("quit", "Выйти"),
    ];
    let items = labels.iter().map(|(id, key)| MenuItem::with_id(app, *id, crate::i18n::text(app, key), true, None::<&str>)).collect::<tauri::Result<Vec<_>>>()?;
    let menu = Menu::with_items(
        app,
        &[
            &unread,
            &PredefinedMenuItem::separator(app)?,
            &items[0],
            &items[1],
            &items[2],
            &items[3],
            &PredefinedMenuItem::separator(app)?,
            &items[4],
        ],
    )?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::from_bytes(COLOR.0)?)
        .title("mMail")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_main(app),
            "compose" => {
                let state = app.state::<crate::compose::ComposeState>();
                if let Err(e) = crate::compose::open_compose(app.clone(), state, Default::default()) {
                    eprintln!("mMail: окно письма не открылось: {e}");
                }
            }
            "update" => crate::update::check_from_tray(app.clone()),
            "settings" => {
                if let Err(e) = crate::commands::open_settings(app.clone()) {
                    eprintln!("mMail: окно настроек не открылось: {e}");
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;
    *app.state::<TrayState>().unread_item.lock().unwrap() = Some(unread);
    *app.state::<TrayState>().localized_items.lock().unwrap() = items.into_iter().zip(labels.iter().map(|(_, key)| *key)).collect();
    Ok(())
}

pub fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Показывает скачивание обновления прямо на значке трея: кольцо вокруг письма заполняется
/// по проценту, по нему бежит анимированная искра. `None` — вернуть обычный значок.
pub fn set_download_progress(app: &AppHandle, percent: Option<u8>) {
    let state = app.state::<TrayState>();
    *state.download.lock().unwrap() = percent.map(|p| p.min(100));
    if percent.is_some() {
        if !state.anim_running.swap(true, Ordering::SeqCst) {
            spawn_animator(app.clone());
        }
    } else {
        state.anim_phase.store(0, Ordering::Relaxed);
    }
    update_unread(app);
}

fn spawn_animator(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let state = app.state::<TrayState>();
            let download = state.download.lock().unwrap();
            if download.is_none() {
                // Флаг сбрасывается под тем же замком: новый старт загрузки не потеряет анимацию.
                state.anim_running.store(false, Ordering::SeqCst);
                drop(download);
                break;
            }
            let next = (state.anim_phase.load(Ordering::Relaxed) + 1) % tray_icon::PROGRESS_FRAMES;
            state.anim_phase.store(next, Ordering::Relaxed);
            drop(download);
            update_unread(&app);
        }
    });
}

fn icon_set(app: &AppHandle) -> ((&'static [u8], &'static [u8]), Style) {
    let style = match app.state::<ConfigStore>().get().tray_icon.as_deref() {
        Some("light") => Style::Light,
        Some("dark") => Style::Dark,
        Some("auto") if dark_panel() => Style::Light,
        Some("auto") => Style::Dark,
        _ => Style::Color,
    };
    let set = match style {
        Style::Color => COLOR,
        Style::Light => MONO_LIGHT,
        Style::Dark => MONO_DARK,
    };
    (set, style)
}

/// Значок с меткой и пункт меню, если число непрочитанных или состояние загрузки изменилось.
fn update_unread(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let count = app.state::<Store>().unread(Scope::All, "inbox");
    let (set, style) = icon_set(app);
    let state = app.state::<TrayState>();
    let progress = *state.download.lock().unwrap();
    let phase = state.anim_phase.load(Ordering::Relaxed) % tray_icon::PROGRESS_FRAMES;
    let style_id = match style {
        Style::Color => 0,
        Style::Light => 1,
        Style::Dark => 2,
    };
    let icon = if count > 0 { set.1 } else { set.0 };
    let key = (count, style_id, progress, if progress.is_some() { phase } else { 0 });
    if state.shown.lock().unwrap().replace(key) == Some(key) {
        return;
    }
    let image = match progress {
        Some(percent) => match tray_icon::progress_frame(icon, style, percent, phase) {
            Some(rgba) => Some(Image::new_owned(rgba, tray_icon::SIZE, tray_icon::SIZE)),
            None => Image::from_bytes(icon).ok(),
        },
        None => Image::from_bytes(icon).ok(),
    };
    if let Some(image) = image {
        let _ = tray.set_icon(Some(image));
    }
    let item = state.unread_item.lock().unwrap().clone();
    if let Some(item) = item {
        let _ = item.set_text(if count > 0 { format!("{} {count}", crate::i18n::text(app, "Непрочитанных:")) } else { crate::i18n::text(app, "Нет непрочитанных") });
    }
}

/// Тёмная ли тема KDE: по цвету фона окон из `~/.config/kdeglobals` (панель Plasma следует ему же).
pub(crate) fn dark_panel() -> bool {
    let Some(path) = dirs_config().map(|d| d.join("kdeglobals")) else { return true };
    let Ok(text) = std::fs::read_to_string(path) else { return true };
    let mut in_window = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_window = line == "[Colors:Window]";
        } else if let Some(rgb) = line.strip_prefix("BackgroundNormal=").filter(|_| in_window) {
            let c: Vec<f32> = rgb.split(',').filter_map(|v| v.trim().parse().ok()).collect();
            if let [r, g, b, ..] = c[..] {
                return 0.2126 * r + 0.7152 * g + 0.0722 * b < 128.0;
            }
        }
    }
    true
}

fn dirs_config() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
}
