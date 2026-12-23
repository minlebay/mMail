mod accounts;
mod attachments;
mod blur;
mod commands;
mod calendar;
mod cli;
mod compose;
mod config;
mod context_menu;
mod db;
mod fake;
mod google;
mod folders;
mod headless;
mod imap;
mod i18n;
mod invite;
mod links;
mod mailview;
mod memory;
mod notify;
mod remote;
mod rules;
mod sanitize;
mod scheme;
mod smtp;
mod store;
mod text;
mod tray;
mod update;
mod window_pins;
mod window_state;
mod translation;
mod tray_icon;

use tauri::webview::NewWindowResponse;
use tauri::window::Color;
use tauri::{AppHandle, Emitter, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// Должен совпадать с border-radius у `.window` в App.svelte (в CSS-пикселях).
const CORNER_RADIUS: i32 = 12;

/// Радиус скругления для размытия KWin в логических пикселях окна: WebKit увеличивает
/// CSS-пиксели на масштаб, поэтому без умножения угол размытия не совпадает со скруглением.
fn scaled_corner_radius(zoom: f64) -> i32 {
    (f64::from(CORNER_RADIUS) * zoom).round() as i32
}

fn main() {
    memory::limit_arenas();
    // Команды чтения обслуживаются до Tauri: без окна, без D-Bus и без второго экземпляра.
    if let Some(code) = headless::run(&std::env::args().collect::<Vec<_>>()) {
        std::process::exit(code);
    }
    tauri::Builder::default()
        .manage(store::Store::default())
        .manage(commands::SavedAttachments::default())
        .manage(imap::Imap::default())
        .manage(links::PendingLink::default())
        .manage(mailview::MailHover::default())
        .manage(notify::PendingOpen::default())
        .manage(translation::PendingSelection::default())
        .manage(compose::ComposeState::default())
        .manage(tray::TrayState::default())
        .manage(window_pins::PinState::default())
        .manage(google::Google::default())
        .manage(update::UpdateState::default())
        // Второй запуск не создаёт копию, а передаёт аргументы работающему mMail (D-Bus):
        // без аргументов — показать окно, `-compose …` / `mailto:…` — открыть новое письмо.
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| match cli::parse(&argv, std::path::Path::new(&cwd)) {
            Ok(Some(prefill)) => compose::open_from_background(app, prefill),
            Ok(None) => {
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || tray::show_main(&handle));
            }
            Err(e) => notify::cli_error(app, &e),
        }))
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            commands::list_folders,
            commands::list_messages,
            commands::get_message,
            commands::message_calendar_invite,
            commands::set_sender_trusted,
            commands::get_appearance,
            commands::set_appearance,
            commands::set_zoom,
            commands::save_attachment,
            commands::open_saved_attachment,
            commands::reveal_saved_attachment,
            commands::storage_info,
            commands::set_body_days,
            commands::clear_cache,
            commands::open_settings,
            commands::set_show_all_accounts,
            commands::set_notifications,
            commands::set_title_buttons,
            commands::set_calendar_view,
            commands::set_calendar_full_titles,
            commands::set_soft_mail_edges,
            commands::check_mail,
            update::update_status,
            update::check_update,
            update::install_update,
            mailview::mail_view_load,
            mailview::mail_view_visible,
            mailview::mail_view_bounds,
            mailview::mail_view_zoom,
            mailview::mail_link_hover,
            window_pins::window_pins,
            window_pins::set_window_pin,
            commands::write_clipboard,
            context_menu::context_menu_items,
            google::google_status,
            google::google_connect,
            google::google_disconnect,
            calendar::calendar_list,
            calendar::calendar_set_visible,
            calendar::calendar_events,
            calendar::calendar_save_event,
            calendar::calendar_delete_event,
            commands::mark_message_read,
            commands::mark_folder_read,
            commands::set_message_flags,
            commands::trash_message,
            commands::move_messages,
            commands::create_folder,
            rules::list_rules,
            rules::save_rule,
            rules::delete_rule,
            translation::translate_message,
            translation::translate_text,
            translation::translate_selection_request,
            links::open_link,
            links::pending_link,
            notify::open_message_request,
            imap::sync_status,
            imap::list_accounts,
            imap::add_account,
            imap::remove_account,
            imap::unlock_store,
            smtp::send_message,
            compose::open_compose,
            compose::compose_init,
            compose::save_draft,
            compose::delete_draft,
            compose::pick_attachments,
            compose::clean_compose_html,
        ])
        .setup(|app| {
            app.manage(config::ConfigStore::load(app.path().app_config_dir()?));
            scheme::init(app.handle());
            let builder = glass_window(app.handle(), "main", "mMail").inner_size(1200.0, 780.0).min_inner_size(900.0, 560.0);
            let window = window_state::restore(app.handle(), "main", builder, (900.0, 560.0))
                .on_new_window({
                    // Клик по ссылке в письме: окно не открываем никогда, а просим UI подтвердить.
                    let app = app.handle().clone();
                    move |url, _| {
                        if links::openable(&url) {
                            app.state::<links::PendingLink>().request(url);
                            let _ = app.emit_to("main", "link-request", ());
                        }
                        NewWindowResponse::Deny
                    }
                })
                .build()?;
            finish_window(app.handle(), &window)?;
            window_state::track(app.handle(), &window, "main");
            // Крестик в режиме трея прячет окно; само приложение закрывается пунктом «Выйти».
            let handle = app.handle().clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if tray::hides_on_close(&handle) {
                        api.prevent_close();
                        if let Some(main) = handle.get_webview_window("main") {
                            let _ = main.hide();
                        }
                    }
                }
            });
            if let Err(e) = tray::init(app.handle()) {
                eprintln!("mMail: трей недоступен: {e}");
            }
            // Первый запуск сразу с письмом (`mmail -compose …`, ссылка mailto: из браузера).
            let argv: Vec<String> = std::env::args().collect();
            match cli::parse(&argv, &std::env::current_dir().unwrap_or_default()) {
                Ok(Some(prefill)) => compose::open_compose(app.handle().clone(), app.state(), prefill)?,
                Ok(None) => {}
                Err(e) => notify::cli_error(app.handle(), &e),
            }
            tauri::async_runtime::spawn(imap::start(app.handle().clone()));
            tauri::async_runtime::spawn(notify::reminders_loop(app.handle().clone()));
            tauri::async_runtime::spawn(update::auto_check_loop(app.handle().clone()));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running mMail");
}

/// Окно приложения: без рамки KDE (шапка и кнопки свои), прозрачное — фон размывает KWin.
pub(crate) fn glass_window<'a>(app: &'a AppHandle, label: &str, title: &str) -> WebviewWindowBuilder<'a, tauri::Wry, AppHandle> {
    WebviewWindowBuilder::new(app, label, WebviewUrl::default())
        .title(title)
        .decorations(false)
        .transparent(true)
        .background_color(Color(0, 0, 0, 0))
        .zoom_hotkeys_enabled(false)
        .on_navigation(is_app_url)
}

/// Общее для всех окон: масштаб из настроек, меню редактирования, размытие KWin.
pub(crate) fn finish_window(app: &AppHandle, window: &WebviewWindow) -> tauri::Result<()> {
    let zoom = app.state::<config::ConfigStore>().get().zoom.unwrap_or(1.0);
    let zoom = zoom.clamp(commands::ZOOM_MIN, commands::ZOOM_MAX);
    let _ = window.set_zoom(zoom);

    // Редактирование и копирование доступны, навигация WebKit остаётся запрещена.
    let (handle, label) = (app.clone(), window.label().to_string());
    window.with_webview(move |webview| {
        // Письма показывает только главное окно — тело письма в своём WebKit поверх страницы.
        if label == "main" {
            crate::mailview::install(&webview.inner(), handle.clone(), zoom);
        }
        crate::context_menu::install(&webview.inner(), handle, label);
    })?;

    if let Err(e) = blur::enable(window, scaled_corner_radius(zoom)) {
        eprintln!("mMail: размытие KWin недоступно: {e}");
    }
    window_pins::restore(app, window);
    Ok(())
}

/// Webview может показывать только само приложение: любая другая навигация режется.
fn is_app_url(url: &Url) -> bool {
    match url.scheme() {
        "tauri" => true,
        "about" => matches!(url.path(), "blank" | "srcdoc"),
        "http" if cfg!(debug_assertions) => {
            url.host_str() == Some("127.0.0.1") && url.port() == Some(1420)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corner_radius_follows_zoom() {
        assert_eq!(scaled_corner_radius(1.0), 12);
        assert_eq!(scaled_corner_radius(1.2), 14);
        assert_eq!(scaled_corner_radius(0.5), 6);
        assert_eq!(scaled_corner_radius(2.0), 24);
    }

    #[test]
    fn windows_navigate_only_inside_the_app() {
        for ok in ["tauri://localhost/", "tauri://localhost/index.html", "about:blank", "about:srcdoc"] {
            assert!(is_app_url(&Url::parse(ok).unwrap()), "{ok}");
        }
        for bad in ["https://evil.example/", "http://evil.example/", "file:///etc/passwd", "about:config", "data:text/html,x", "javascript:alert(1)"] {
            assert!(!is_app_url(&Url::parse(bad).unwrap()), "{bad}");
        }
    }
}
