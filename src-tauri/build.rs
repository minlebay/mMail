fn main() {
    // Явный список команд: UI может вызвать только то, что разрешено в capabilities/.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&["context_menu_items", "google_status", "google_connect", "google_disconnect", "calendar_list", "calendar_set_visible", "calendar_events", "calendar_save_event", "calendar_delete_event", "mark_message_read", "mark_folder_read", "set_message_flags", "trash_message", "move_messages", "create_folder", "list_rules", "save_rule", "delete_rule", "translate_message", "translate_text", "write_clipboard", "list_folders", "list_messages", "get_message", "message_calendar_invite", "set_sender_trusted", "get_appearance", "set_appearance", "set_zoom", "save_attachment", "open_saved_attachment", "reveal_saved_attachment", "storage_info", "set_body_days", "clear_cache", "open_settings", "set_show_all_accounts", "set_notifications", "open_link", "sync_status", "list_accounts", "add_account", "remove_account",
    "unlock_store", "send_message", "open_compose", "compose_init", "save_draft", "delete_draft", "pick_attachments", "clean_compose_html", "window_pins", "set_window_pin", "set_title_buttons", "set_calendar_view", "set_calendar_full_titles", "set_soft_mail_edges", "check_mail", "update_status", "check_update", "install_update", "mail_view_load", "mail_view_visible", "mail_view_bounds", "mail_view_zoom", "mail_link_hover", "pending_link", "open_message_request", "translate_selection_request"]),
    ))
    .expect("failed to run tauri-build");
}
