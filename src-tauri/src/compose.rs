//! Окно написания письма: открытие, начальные данные (ответ/пересылка с цитатой), вложения.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

use crate::imap::Imap;
use crate::store::{date_label, DraftAttachment, Folder, SavedDraft, Store};
use crate::text::display_safe;
use crate::{accounts, sanitize};

/// Лимит вложений на письмо — как у Gmail.
pub const MAX_ATTACHMENTS_BYTES: u64 = 25 * 1024 * 1024;

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Prefill {
    /// Желаемый отправитель (ящик выбранной папки или ящик исходного письма).
    pub(crate) from: Option<String>,
    pub(crate) to: String,
    pub(crate) cc: String,
    pub(crate) bcc: String,
    pub(crate) subject: String,
    /// Готовый текст письма (простой текст) — для писем, открытых извне.
    pub(crate) body: String,
    /// Файлы для писем, открытых извне. Из UI их передать нельзя (`skip`) — только ядро знает пути.
    #[serde(skip)]
    pub(crate) attach: Vec<PathBuf>,
    /// Исходное письмо для ответа или пересылки.
    pub(crate) source: Option<u32>,
    /// ID из CLI (`ящик:папка:uid`), когда окно открыто до того, как кэш успел загрузиться.
    #[serde(skip)]
    pub(crate) source_ref: Option<String>,
    /// Локальный черновик, который открывается на редактирование.
    pub(crate) draft: Option<u32>,
    /// "new" | "reply" | "forward"
    pub(crate) kind: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeInit {
    from: String,
    accounts: Vec<String>,
    to: String,
    cc: String,
    bcc: String,
    subject: String,
    body: String,
    attachments: Vec<AttachmentInfo>,
    kind: String,
    /// Строка над цитатой: «17.10.2026 13:28, Имя <адрес> пишет:» или шапка пересылки.
    quote_header: Option<String>,
    /// Очищенный HTML исходного письма, без внешних ресурсов.
    quote_html: Option<String>,
    in_reply_to: Option<String>,
    references: Vec<String>,
    /// Открыт сохранённый черновик: его id, готовая разметка и режим редактора.
    draft_id: Option<u32>,
    draft_html: Option<String>,
    draft_mode: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct AttachmentInfo {
    id: u64,
    name: String,
    size: u64,
}

/// Начальные данные открытых окон и выбранные файлы. Путь к файлу знает только ядро:
/// UI получает id и имя, поэтому подсунуть в письмо произвольный файл с диска нельзя.
#[derive(Default)]
pub struct ComposeState {
    next_window: AtomicU32,
    next_file: AtomicU64,
    prefills: Mutex<HashMap<String, Prefill>>,
    /// Ключ — (метка окна, id файла): вложение, выбранное в одном черновике, недоступно
    /// другому окну, даже если оно угадает последовательный id.
    files: Mutex<HashMap<(String, u64), PathBuf>>,
}

impl ComposeState {
    /// Запомнить выбранный файл; в UI уходят только id, имя и размер.
    fn register(&self, window: &str, path: &Path) -> Option<AttachmentInfo> {
        self.register_with(window, path, None)
    }

    /// Как [`Self::register`], но с сохранённым именем вложения черновика.
    fn register_with(&self, window: &str, path: &Path, name: Option<String>) -> Option<AttachmentInfo> {
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        let id = self.next_file.fetch_add(1, Ordering::Relaxed) + 1;
        let name = name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into()));
        self.files
            .lock()
            .unwrap()
            .insert((window.to_string(), id), path.to_path_buf());
        Some(AttachmentInfo {
            id,
            name,
            size: meta.len(),
        })
    }

    pub fn file(&self, window: &str, id: u64) -> Option<PathBuf> {
        self.files
            .lock()
            .unwrap()
            .get(&(window.to_string(), id))
            .cloned()
    }

    fn set_file(&self, window: &str, id: u64, path: PathBuf) {
        if let Some(slot) = self.files.lock().unwrap().get_mut(&(window.to_string(), id)) {
            *slot = path;
        }
    }
}

#[tauri::command]
pub fn open_compose(app: AppHandle, state: State<'_, ComposeState>, prefill: Prefill) -> Result<(), String> {
    let label = format!("compose-{}", state.next_window.fetch_add(1, Ordering::Relaxed));
    let title = if prefill.subject.is_empty() { crate::i18n::text(&app, "Новое письмо") } else { prefill.subject.clone() };
    state.prefills.lock().unwrap().insert(label.clone(), prefill);

    let builder = crate::glass_window(&app, &label, &title).inner_size(820.0, 680.0).min_inner_size(560.0, 420.0);
    // Все окна письма открываются размера последнего изменённого.
    let window = crate::window_state::restore(&app, "compose", builder, (560.0, 420.0))
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()
        .map_err(|e| e.to_string())?;
    crate::window_state::track(&app, &window, "compose");
    crate::finish_window(&app, &window).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn compose_init(
    window: WebviewWindow,
    state: State<'_, ComposeState>,
    store: State<'_, Store>,
    imap: State<'_, Imap>,
) -> Result<ComposeInit, String> {
    let prefill = state
        .prefills
        .lock()
        .unwrap()
        .remove(window.label())
        .unwrap_or_default();
    let window_label = window.label().to_string();
    let accounts: Vec<String> = accounts::list()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|a| display_safe(&a).into_owned())
        .collect();
    if let Some(draft_id) = prefill.draft {
        let draft = store.draft(draft_id).ok_or("черновик не найден")?;
        let from = if accounts.contains(&draft.from) { draft.from.clone() } else { accounts.first().cloned().unwrap_or(draft.from.clone()) };
        return Ok(ComposeInit {
            from,
            accounts,
            to: display_safe(&draft.to).into_owned(),
            cc: display_safe(&draft.cc).into_owned(),
            bcc: display_safe(&draft.bcc).into_owned(),
            subject: display_safe(&draft.subject).into_owned(),
            body: draft.body,
            attachments: draft
                .attachments
                .iter()
                .filter_map(|a| state.register_with(&window_label, &a.path, Some(a.name.clone())))
                .collect(),
            kind: "draft".into(),
            quote_header: None,
            quote_html: None,
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            draft_id: Some(draft.id),
            draft_html: draft.html,
            draft_mode: Some(draft.mode),
        });
    }
    let from_explicit = prefill.from.is_some();
    let from = prefill
        .from
        .filter(|f| accounts.contains(f))
        .or_else(|| accounts.first().cloned())
        .unwrap_or_default();

    let mut init = ComposeInit {
        from,
        accounts,
        to: display_safe(&prefill.to).into_owned(),
        cc: display_safe(&prefill.cc).into_owned(),
        bcc: display_safe(&prefill.bcc).into_owned(),
        subject: display_safe(&prefill.subject).into_owned(),
        body: prefill.body,
        attachments: prefill
            .attach
            .iter()
            .filter_map(|path| state.register(&window_label, path))
            .collect(),
        kind: prefill.kind.clone(),
        quote_header: None,
        quote_html: None,
        in_reply_to: None,
        references: Vec::new(),
        draft_id: None,
        draft_html: None,
        draft_mode: None,
    };
    let source_id = match prefill.source {
        Some(id) => Some(id),
        None => match prefill.source_ref.as_deref() {
            Some(raw) => wait_for_source(&store, raw).await?,
            None => None,
        },
    };
    let Some(mut source) = source_id.and_then(|id| store.details(id)) else { return Ok(init) };

    // Исходное письмо могли ещё не открывать — загружаем тело (и Message-ID) с сервера.
    if source.html.is_none() {
        if let (Some(account), Some(uid)) = (source.account.clone(), source.uid) {
            // Ответ из CLI может открыться до того, как синхронизация подключила ящик:
            // в этом случае читаем письмо отдельным соединением, не дожидаясь её.
            let opened = if prefill.source_ref.is_some() {
                crate::imap::open_detached(&account, source.folder, uid).await.map_err(|e| e.to_string())?
            } else {
                imap.open(&account, source.folder, uid).await.map_err(|e| e.to_string())?
            };
            store.set_opened(source.id, opened);
            source = store.details(source.id).ok_or("письмо пропало")?;
        }
    }

    if prefill.kind == "reply" {
        if !from_explicit {
            if let Some(account) = source.account.as_ref().filter(|a| init.accounts.contains(a)) {
                init.from = account.clone();
            }
        }
        if init.to.trim().is_empty() {
            init.to = display_safe(&source.from_addr).into_owned();
        }
        if init.subject.trim().is_empty() {
            init.subject = display_safe(&reply_subject(&source.subject)).into_owned();
        }
    }

    let when = date_label(source.timestamp);
    let sender = format!(
        "{} <{}>",
        display_safe(&source.from_name),
        display_safe(&source.from_addr)
    );
    init.quote_header = Some(if prefill.kind == "forward" {
        format!(
            "---------- Пересылаемое сообщение ----------\nОт: {sender}\nДата: {when}\nТема: {}",
            display_safe(&source.subject)
        )
    } else {
        format!("{when}, {sender} пишет:")
    });
    init.quote_html = source.html.as_deref().map(|html| sanitize::clean_quote_html(html).html);
    if prefill.kind == "reply" {
        if let Some(id) = &source.message_id {
            init.in_reply_to = Some(id.clone());
            init.references = source.references.clone();
            init.references.push(id.clone());
        }
    }
    Ok(init)
}

/// ID из `mmail list/search` → id письма в памяти. Если окно ответа открылось раньше,
/// чем загрузился кэш, ждём его; когда кэш уже загружен, а письма в нём нет — ошибка сразу.
async fn wait_for_source(store: &Store, raw: &str) -> Result<Option<u32>, String> {
    let (account, folder, uid) = crate::headless::parse_id(raw)
        .ok_or("reply: ID как в list/search — ящик:папка:uid")?;
    let folder = Folder::from_key(&folder).ok_or("reply: неизвестная папка в ID")?;
    let uid = u32::try_from(uid).map_err(|_| "reply: некорректный UID письма")?;
    for attempt in 0..40 {
        if let Some(id) = store.id_of(&account, folder, uid) {
            return Ok(Some(id));
        }
        if store.has_db() || attempt == 39 {
            return Err(format!(
                "письмо {raw} не найдено в кэше — обновите список писем в mMail"
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    unreachable!()
}

fn reply_subject(subject: &str) -> String {
    let lower = subject.to_lowercase();
    if lower.starts_with("re:") || lower.starts_with("fw:") || lower.starts_with("fwd:") {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    }
}

/// HTML, набранный в режиме «Код»: прежде чем показать его в редакторе, чистим тем же
/// фильтром, что и входящие письма (без скриптов, обработчиков и внешних картинок).
#[tauri::command]
pub fn clean_compose_html(html: String) -> Result<String, String> {
    if html.len() > 1024 * 1024 {
        return Err("письмо слишком большое".into());
    }
    Ok(sanitize::clean_html(&html, false).html)
}

const MAX_DRAFT_FIELD: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftPayload {
    #[serde(default)]
    id: Option<u32>,
    from: String,
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    bcc: String,
    subject: String,
    body: String,
    #[serde(default)]
    html: Option<String>,
    mode: String,
    #[serde(default)]
    in_reply_to: Option<String>,
    #[serde(default)]
    references: Vec<String>,
    #[serde(default)]
    attachments: Vec<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSaved {
    id: u32,
    updated_at: i64,
}

fn drafts_root(app: &AppHandle) -> Result<PathBuf, String> {
    let root = app.path().app_data_dir().map_err(|e| e.to_string())?.join("drafts");
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    Ok(root)
}

fn draft_dir(app: &AppHandle, id: u32) -> Result<PathBuf, String> {
    let dir = drafts_root(app)?.join(id.to_string());
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn remove_draft_dir(app: &AppHandle, id: u32) {
    if let Ok(dir) = app.path().app_data_dir() {
        let _ = fs::remove_dir_all(dir.join("drafts").join(id.to_string()));
    }
}

pub(crate) fn remove_draft_files(app: &AppHandle, drafts: &[SavedDraft]) {
    for draft in drafts {
        remove_draft_dir(app, draft.id);
    }
}

pub(crate) fn discard_draft(app: &AppHandle, store: &Store, id: u32) -> Result<(), String> {
    if store.remove_draft(id)? {
        remove_draft_dir(app, id);
    }
    Ok(())
}

/// Удаление ящика: вместе с письмами уходят и его локальные черновики с копиями вложений.
pub(crate) fn remove_account_drafts(app: &AppHandle, email: &str) {
    let store = app.state::<Store>();
    let drafts = store.drafts_of(email);
    store.remove_account(email);
    remove_draft_files(app, &drafts);
}

/// Копии вложений черновика — в приватный каталог данных приложения (0700/0600),
/// чтобы черновик пережил перезапуск и не зависел от исходного файла на диске.
fn store_draft_attachments(
    app: &AppHandle,
    compose: &ComposeState,
    window: &str,
    draft_id: u32,
    old: &[DraftAttachment],
    sources: &[(u64, PathBuf, u64)],
) -> Result<Vec<DraftAttachment>, String> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let dir = draft_dir(app, draft_id)?;
    let mut stored = Vec::with_capacity(sources.len());
    for (index, (attach_id, source, size)) in sources.iter().enumerate() {
        // Вложение уже лежит в каталоге черновика (открытый черновик) — не копируем заново.
        if let Some(old) = old.iter().find(|a| a.path == *source) {
            stored.push(old.clone());
            continue;
        }
        let original = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "вложение".into());
        let name = crate::attachments::safe_name(&original);
        let dest = dir.join(format!("{}-{}", index + 1, name));
        let bytes = fs::read(source).map_err(|e| format!("{}: {e}", source.display()))?;
        crate::attachments::write_private(&dest, &bytes, true).map_err(|e| format!("{}: {e}", dest.display()))?;
        compose.set_file(window, *attach_id, dest.clone());
        stored.push(DraftAttachment { name, path: dest, size: *size });
    }
    Ok(stored)
}

/// Автосохранение черновика из окна письма: создаёт новый (`id = null`) или обновляет прежний.
#[tauri::command]
pub fn save_draft(
    app: AppHandle,
    window: WebviewWindow,
    store: State<'_, Store>,
    compose: State<'_, ComposeState>,
    draft: DraftPayload,
) -> Result<DraftSaved, String> {
    if !matches!(draft.mode.as_str(), "html" | "text") {
        return Err("неизвестный режим редактора".into());
    }
    for (name, value) in [("отправитель", &draft.from), ("получатели", &draft.to), ("копия", &draft.cc), ("скрытая копия", &draft.bcc), ("тема", &draft.subject)] {
        if value.len() > MAX_DRAFT_FIELD {
            return Err(format!("{name}: слишком длинная строка"));
        }
    }
    if draft.body.len() > 1024 * 1024 || draft.html.as_ref().is_some_and(|h| h.len() > 1024 * 1024) {
        return Err("письмо слишком большое".into());
    }
    let existing = draft.id.and_then(|id| store.draft(id));
    let old = existing.as_ref().map(|d| d.attachments.clone()).unwrap_or_default();
    let window_label = window.label().to_string();
    let mut sources = Vec::with_capacity(draft.attachments.len());
    let mut total = 0u64;
    for id in &draft.attachments {
        let path = compose.file(&window_label, *id).ok_or("вложение не найдено — прикрепите файл заново")?;
        let meta = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{}: не файл", path.display()));
        }
        total += meta.len();
        if total > MAX_ATTACHMENTS_BYTES {
            return Err("вложения больше 25 МБ".into());
        }
        sources.push((*id, path, meta.len()));
    }

    let now = chrono::Local::now().timestamp();
    let mut record = SavedDraft {
        id: existing.as_ref().map(|d| d.id).unwrap_or(0),
        from: draft.from,
        to: draft.to,
        cc: draft.cc,
        bcc: draft.bcc,
        subject: draft.subject,
        body: draft.body,
        html: draft.html,
        mode: draft.mode,
        in_reply_to: draft.in_reply_to,
        references: draft.references,
        attachments: old.clone(),
        created_at: existing.as_ref().map(|d| d.created_at).unwrap_or(now),
        updated_at: now,
    };
    let created = record.id == 0;
    if created {
        record = store.put_draft(record)?;
    }
    let id = record.id;
    let stored = match store_draft_attachments(&app, &compose, &window_label, id, &old, &sources) {
        Ok(stored) => stored,
        Err(e) => {
            if created {
                let _ = store.remove_draft(id);
                remove_draft_dir(&app, id);
            }
            return Err(e);
        }
    };
    record.attachments = stored;
    let saved = match store.put_draft(record) {
        Ok(saved) => saved,
        Err(e) => {
            if created {
                let _ = store.remove_draft(id);
                remove_draft_dir(&app, id);
            }
            return Err(e);
        }
    };
    let keep: HashSet<PathBuf> = saved.attachments.iter().map(|a| a.path.clone()).collect();
    if let Ok(root) = app.path().app_data_dir() {
        let dir = root.join("drafts").join(id.to_string());
        for attachment in &old {
            if !keep.contains(&attachment.path) && attachment.path.parent() == Some(dir.as_path()) {
                let _ = fs::remove_file(&attachment.path);
            }
        }
    }
    let _ = app.emit("drafts-changed", ());
    Ok(DraftSaved { id: saved.id, updated_at: saved.updated_at })
}

#[tauri::command]
pub fn delete_draft(app: AppHandle, store: State<'_, Store>, id: u32) -> Result<(), String> {
    discard_draft(&app, &store, id)?;
    let _ = app.emit("drafts-changed", ());
    Ok(())
}

/// Системный диалог выбора файлов открывает ядро; в UI уходят только id, имя и размер.
#[tauri::command]
pub async fn pick_attachments(
    window: WebviewWindow,
    app: AppHandle,
    state: State<'_, ComposeState>,
) -> Result<Vec<AttachmentInfo>, String> {
    let Some(picked) = app
        .dialog()
        .file()
        .set_title(crate::i18n::text(&app, "Прикрепить файлы"))
        .blocking_pick_files()
    else {
        return Ok(Vec::new());
    };
    let mut infos = Vec::new();
    let label = window.label().to_string();
    for file in picked {
        let Ok(path) = file.into_path() else { continue };
        infos.extend(state.register(&label, &path));
    }
    Ok(infos)
}

/// Открыть окно письма из фонового потока (уведомление, D-Bus): окна GTK и размытие KWin
/// создаются только в главном потоке.
pub fn open_from_background(app: &AppHandle, prefill: Prefill) {
    let handle = app.clone();
    let opened = app.run_on_main_thread(move || {
        if let Err(e) = open_compose(handle.clone(), tauri::Manager::state::<ComposeState>(&handle), prefill) {
            eprintln!("mMail: окно письма: {e}");
        }
    });
    if let Err(e) = opened {
        eprintln!("mMail: окно письма: {e}");
    }
}

/// «Ответить» из уведомления о письме: то же, что кнопка «Ответить» в просмотре.
pub fn open_reply(app: &AppHandle, id: u32) -> Result<(), String> {
    let store = tauri::Manager::state::<Store>(app);
    let m = store.details(id).ok_or("письмо пропало")?;
    let prefill = Prefill {
        from: m.account.clone(),
        to: display_safe(&m.from_addr).into_owned(),
        subject: display_safe(&reply_subject(&m.subject)).into_owned(),
        source: Some(id),
        kind: "reply".into(),
        ..Default::default()
    };
    open_from_background(app, prefill);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_cannot_attach_files_by_path() {
        // Путь к файлу знает только ядро: из UI вложение не передать, даже если окно скомпрометировано.
        let prefill: Prefill = serde_json::from_str(r#"{"to":"a@b.example","attach":["/home/user/.ssh/id_ed25519"]}"#).unwrap();
        assert_eq!(prefill.to, "a@b.example");
        assert!(prefill.attach.is_empty());
        assert!(
            ComposeState::default().file("compose-1", 1).is_none(),
            "чужой id файла ничего не даёт"
        );
    }

    #[test]
    fn attachments_are_scoped_to_their_window() {
        let dir = std::env::temp_dir().join(format!("mmail-attach-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.bin");
        std::fs::write(&path, b"x").unwrap();
        let state = ComposeState::default();
        let attachment = state.register("compose-1", &path).unwrap();
        assert!(state.file("compose-1", attachment.id).is_some());
        assert!(
            state.file("compose-2", attachment.id).is_none(),
            "вложение одного окна не видно другому"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
