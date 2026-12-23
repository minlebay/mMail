// Единственная точка общения UI с Rust-ядром. Сети и диска у UI нет.
import { invoke } from '@tauri-apps/api/core';

export const listFolders = () => invoke('list_folders');

export const syncStatus = () => invoke('sync_status');
export const unlockStore = () => invoke('unlock_store');

// account: null — все ящики, '' — демо, иначе адрес ящика.
// fromAddr/toAddr — точный фильтр по адресу (входящие — отправитель, отправленные — получатель).
export const listMessages = (account, folder, query, offset, limit, unreadOnly = false, fromAddr = null, toAddr = null) =>
  invoke('list_messages', { account, folder, query, offset, limit, unreadOnly, fromAddr, toAddr });

export const getMessage = (id, showRemote = false) => invoke('get_message', { id, showRemote });

export const setSenderTrusted = (address, trusted) => invoke('set_sender_trusted', { address, trusted });

// Передаём только id запроса: сам адрес хранится в ядре.
// Событие link-request — только сигнал; адрес забирает главное окно этой командой.
export const pendingLink = () => invoke('pending_link');
export const openLink = (id) => invoke('open_link', { id });

// Адрес ссылки под курсором: { revision, url }; событие mail-link-hover — только сигнал.
export const mailLinkHover = () => invoke('mail_link_hover');
// Письмо из уведомления: { id, account }; open-message — только сигнал.
export const openMessageRequest = () => invoke('open_message_request');
// Выделенный текст: translate-selection — только сигнал.
export const translateSelectionRequest = () => invoke('translate_selection_request');

export const getAppearance = () => invoke('get_appearance');

// a: { language, theme, scheme, opacity, middleClickMinimize, zoom, pollSeconds, trayMode, trayIcon, closeToTray }
export const setAppearance = (a) => invoke('set_appearance', a);

// Шифрованный кэш писем: { bytes, bodyDays } (bodyDays null — хранить всё).
export const storageInfo = () => invoke('storage_info');
export const setBodyDays = (days) => invoke('set_body_days', { days });
export const clearCache = () => invoke('clear_cache');

export const setShowAllAccounts = (show) => invoke('set_show_all_accounts', { show });
// Google Календарь (OAuth: клиент из Google Cloud Console, вход — в браузере).
export const googleStatus = () => invoke('google_status');
export const googleConnect = (clientId, clientSecret) => invoke('google_connect', { clientId, clientSecret });
export const googleDisconnect = () => invoke('google_disconnect');
export const calendarList = () => invoke('calendar_list');
export const calendarSetVisible = (id, visible) => invoke('calendar_set_visible', { id, visible });
// from/to — RFC 3339; события: { id, calendarId, title, start, end, allDay, location, description, descriptionHtml, recurring }
export const calendarEvents = (calendars, from, to) => invoke('calendar_events', { calendars, from, to });
export const calendarSaveEvent = (calendarId, eventId, draft) => invoke('calendar_save_event', { calendarId, eventId, draft });
export const calendarDeleteEvent = (calendarId, eventId) => invoke('calendar_delete_event', { calendarId, eventId });
export const setNotifications = (mail, events) => invoke('set_notifications', { mail, events });
export const setCalendarView = (view) => invoke('set_calendar_view', { view });
export const setCalendarFullTitles = (full) => invoke('set_calendar_full_titles', { full });
export const setSoftMailEdges = (soft) => invoke('set_soft_mail_edges', { soft });
export const checkMail = () => invoke('check_mail');
// Обновления из GitHub Releases: статус, ручная проверка и установка с перезапуском.
export const updateStatus = () => invoke('update_status');
export const checkUpdate = () => invoke('check_update');
export const installUpdate = () => invoke('install_update');
export const mailViewLoad = (html) => invoke('mail_view_load', { html });
export const mailViewVisible = (visible) => invoke('mail_view_visible', { visible });
export const mailViewBounds = (x, y, width, height) => invoke('mail_view_bounds', { x, y, width, height });
export const mailViewZoom = (zoom) => invoke('mail_view_zoom', { zoom });
export const setTitleButtons = (windowButtons, pinButtons) => invoke('set_title_buttons', { windowButtons, pinButtons });
// Поверх других окон / на всех рабочих столах — для окна, которое вызывает.
export const windowPins = () => invoke('window_pins');
export const setWindowPin = (pin, on) => invoke('set_window_pin', { pin, on });
export const openSettings = () => invoke('open_settings');

export const setZoom = (scale) => invoke('set_zoom', { scale });

export const listAccounts = () => invoke('list_accounts');

export const addAccount = (email, password) => invoke('add_account', { email, password });

export const removeAccount = (email) => invoke('remove_account', { email });

export const sendMessage = (draft) => invoke('send_message', { draft });

export const openCompose = (prefill) => invoke('open_compose', { prefill });

export const composeInit = () => invoke('compose_init');

// Черновики: автосохранение из окна письма и удаление из списка/окна.
export const saveDraft = (draft) => invoke('save_draft', { draft });
export const deleteDraft = (id) => invoke('delete_draft', { id });

// Файлы выбираются в системном диалоге ядра; сюда приходят только id, имя и размер.
export const pickAttachments = () => invoke('pick_attachments');
export const cleanComposeHtml = (html) => invoke('clean_compose_html', { html });

// Путь выбирается в системном диалоге ядра; возвращает false, если сохранение отменили.
export const saveAttachment = (id, index) => invoke('save_attachment', { id, index });
// Открыть можно только то, что сохранили в этом сеансе: ядро помнит путь по id и номеру.
export const openSavedAttachment = (id, index) => invoke('open_saved_attachment', { id, index });
export const revealSavedAttachment = (id, index) => invoke('reveal_saved_attachment', { id, index });

// Приглашение на встречу из вложенного text/calendar: { title, allDay, start, end, location, description, recurrence, cancelled }.
export const messageCalendarInvite = (id) => invoke('message_calendar_invite', { id });

export const writeClipboard = (text) => invoke('write_clipboard', { text });

export const markMessageRead = (id) => invoke('mark_message_read', { id });
export const markFolderRead = (account, folder, query = '', fromAddr = null, toAddr = null) =>
  invoke('mark_folder_read', { account, folder, query, fromAddr, toAddr });
export const trashMessage = (id) => invoke('trash_message', { id });
export const moveMessages = (ids, account, folder) => invoke('move_messages', { ids, account, folder });
export const createFolder = (account, name) => invoke('create_folder', { account, name });
// Правила сортировки: { id, account, field, value, target, enabled }.
export const listRules = () => invoke('list_rules');
export const saveRule = (rule) => invoke('save_rule', rule);
export const deleteRule = (id) => invoke('delete_rule', { id });
// flags: { unread?: boolean, starred?: boolean } — «важное» это флаг, письмо остаётся в своей папке.
export const setMessageFlags = (id, flags) => invoke('set_message_flags', { id, unread: flags.unread ?? null, starred: flags.starred ?? null });
// Перевод (Google, по явному действию): { text, srcdoc?, sourceLanguage }. srcdoc — для песочницы письма.
export const translateMessage = (id, language = null) => invoke('translate_message', { id, language });
export const translateText = (text) => invoke('translate_text', { text });
