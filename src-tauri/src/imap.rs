//! IMAP: TLS-подключение, фоновая синхронизация каждого ящика и загрузка писем по требованию.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_imap::types::{Fetch, Flag};
use futures::TryStreamExt;
use mail_parser::{MessageParser, MimeHeaders};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify};
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

use crate::accounts::{self, Account};
use crate::attachments;
use crate::config::ConfigStore;
use crate::db::Db;
use crate::fake;
use crate::folders::{self, ServerFolder};
use crate::store::{Auth, Folder, Mailbox, Message, Opened, Recipients, Store};
use crate::text::{console_safe, display_safe};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type Session = async_imap::Session<TlsStream<TcpStream>>;

/// Писем за один FETCH: каждая порция сразу появляется в списке.
const BATCH: u32 = 200;
/// Порция меньше этого не бывает, даже на медленном сервере.
const MIN_BATCH: usize = 25;
/// Порция дольше — уменьшаем вдвое, быстрее — увеличиваем.
const SLOW_BATCH: Duration = Duration::from_secs(10);
const FAST_BATCH: Duration = Duration::from_secs(3);
/// Как часто снова просить у сервера заголовки, в которых он отказал.
const RETRY_UNAVAILABLE: Duration = Duration::from_secs(30 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);
/// Как часто сверять флаги (прочитано/важное), изменённые в других клиентах.
/// Новые письма проверяются чаще — интервал в настройках.
const FLAGS_EVERY: Duration = Duration::from_secs(60);
/// Сколько кнопка «Проверить почту» ждёт ящики.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// Сколько создание папки ждёт, пока ящик впервые подключится.
const FOLDER_WAIT: Duration = Duration::from_secs(20);
/// Сколько открытие письма ждёт, пока ящик закончит вход и обход папок.
const CONNECT_WAIT: Duration = Duration::from_secs(60);
/// У скольких последних писем папки сверять флаги.
const FLAGS_WINDOW: u32 = 500;
/// Тела писем до этого размера сохраняются в кэш заранее, в фоне; крупные — при открытии.
const PREFETCH_MAX_BYTES: u32 = 1024 * 1024;
/// Писем за один фоновый FETCH тел.
const PREFETCH_BATCH: usize = 20;
const HEADER_QUERY: &str = "(UID FLAGS INTERNALDATE BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE CONTENT-TYPE)])";

async fn connect(account: &Account, password: &str) -> Result<Session> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Только TLS 1.2+ и проверка сертификата по корням Mozilla; implicit TLS на 993, без STARTTLS.
    let config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let host = account.provider.imap_host;
    let tcp = tokio::time::timeout(TIMEOUT, TcpStream::connect((host, 993))).await??;
    let tls = TlsConnector::from(Arc::new(config)).connect(ServerName::try_from(host)?, tcp).await?;

    let mut client = async_imap::Client::new(tls);
    client.read_response().await?.ok_or("сервер закрыл соединение до приветствия")?;
    let session = client.login(&account.email, password).await.map_err(|(e, _)| e)?;
    Ok(session)
}

/// Все папки ящика, которые стоит синхронизировать (см. [`folders::classify`]), в порядке дерева,
/// и разделитель вложенности из LIST (если сервер его сообщил).
async fn discover_folders(session: &mut Session) -> Result<(Vec<ServerFolder>, Option<String>)> {
    let names: Vec<_> = session.list(Some(""), Some("*")).await?.try_collect().await?;
    let delimiter = names
        .iter()
        .find_map(|name| name.delimiter().filter(|d| !d.is_empty()).map(str::to_string));
    let mut found: Vec<ServerFolder> = Vec::new();
    for name in &names {
        let Some(folder) = folders::classify(name) else { continue };
        // Две папки с одной ролью (бывает у Gmail) — берём первую.
        if found.iter().any(|f| f.folder == folder) {
            continue;
        }
        let display = folders::display_name(name.name(), name.delimiter());
        found.push(ServerFolder { folder, server_name: name.name().to_string(), display });
    }
    if !found.iter().any(|f| f.folder == Folder::Inbox) {
        found.push(ServerFolder { folder: Folder::Inbox, server_name: "INBOX".into(), display: "INBOX".into() });
    }
    found.sort_by(|a, b| (folders::rank(a.folder), a.display.to_lowercase()).cmp(&(folders::rank(b.folder), b.display.to_lowercase())));
    Ok((found, delimiter))
}

/// Синхронизация папки: письма, которые есть на сервере, но ещё нет в кэше.
struct Cursor {
    folder: Folder,
    name: String,
    /// Имя для статуса синхронизации.
    display: String,
    /// Писем в папке на сервере.
    total: usize,
    /// UID ещё не загруженных писем, от новых к старым; пусто — папка загружена целиком.
    missing: Vec<u32>,
    /// UID писем, уже известных из кэша при сканировании: правила применяются к более новым.
    fresh_after: u32,
    /// Текущий размер порции (подстраивается под скорость сервера).
    batch: usize,
}

async fn fetch_batch(app: &AppHandle, session: &mut Session, account: &str, cursor: &mut Cursor) -> Result<Vec<Message>> {
    if cursor.missing.is_empty() {
        return Ok(Vec::new());
    }
    session.examine(&cursor.name).await?;
    let batch: Vec<u32> = cursor.missing.drain(..cursor.missing.len().min(cursor.batch)).collect();
    let set = uid_set(&batch);
    let started = std::time::Instant::now();
    // Только нужные поля заголовка — так же синхронизирует Thunderbird.
    let fetches: Vec<Fetch> = session.uid_fetch(&set, HEADER_QUERY).await?.try_collect().await?;
    let took = started.elapsed();
    let mut parsed: Vec<Message> = fetches
        .iter()
        .filter_map(|f| to_message(f, account, cursor.folder))
        .collect();
    eprintln!(
        "mMail: {}: {} из {} писем за {took:?}",
        console_safe(&cursor.display),
        parsed.len(),
        batch.len()
    );
    // Сервер может отказать в заголовках (Яндекс отвечает «NO [UNAVAILABLE]» на старые письма),
    // а библиотека превращает отказ в пустой ответ. Таким письмам — заглушки с датой и флагами,
    // иначе каждый запуск заново ждал бы их минутами.
    let got: HashSet<u32> = fetches.iter().filter_map(|f| f.uid).collect();
    let lost: Vec<u32> = batch.iter().copied().filter(|uid| !got.contains(uid)).collect();
    if !lost.is_empty() {
        let meta: Vec<Fetch> = session
            .uid_fetch(uid_set(&lost), "(UID FLAGS INTERNALDATE)")
            .await?
            .try_collect()
            .await?;
        eprintln!(
            "mMail: {}: сервер не отдал заголовки {} писем — заглушки",
            console_safe(&cursor.display),
            meta.len()
        );
        parsed.extend(
            meta.iter()
                .filter_map(|f| placeholder(f, account, cursor.folder)),
        );
    }
    cursor.batch = if took > SLOW_BATCH { (cursor.batch / 2).max(MIN_BATCH) } else if took < FAST_BATCH { (cursor.batch * 2).min(BATCH as usize) } else { cursor.batch };
    if cursor.folder == Folder::Inbox && parsed.iter().any(|m| m.uid.is_some_and(|uid| uid > cursor.fresh_after)) {
        let (fresh, history): (Vec<Message>, Vec<Message>) =
            parsed.into_iter().partition(|m| m.uid.is_some_and(|uid| uid > cursor.fresh_after));
        let mut kept = apply_rules(app, account, fresh).await;
        let mut combined = history;
        combined.append(&mut kept);
        parsed = combined;
    }
    Ok(parsed)
}

/// Набор UID для команды IMAP: подряд идущие сворачиваются в диапазоны («1:3,7,9:10»).
fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        while i + 1 < sorted.len() && sorted[i + 1] == sorted[i] + 1 {
            i += 1;
        }
        parts.push(if sorted[i] == start { start.to_string() } else { format!("{start}:{}", sorted[i]) });
        i += 1;
    }
    parts.join(",")
}

/// Открывает шифрованный кэш (ключ — из KWallet) и сразу показывает сохранённые письма.
async fn open_cache(app: &AppHandle) -> Result<()> {
    if app.state::<Store>().has_db() {
        return Ok(());
    }
    let key = accounts::db_key().await?;
    let dir = app.path().app_data_dir()?;
    let db = tauri::async_runtime::spawn_blocking(move || Db::open(&dir, &key)).await??;
    app.state::<Store>().attach_db(db)?;
    let _ = app.emit("mailbox-changed", ());
    // Содержимое писем старше срока хранения (его могли открыть в прошлый раз) — убираем.
    if let Some(cutoff) = app.state::<ConfigStore>().get().body_cutoff() {
        let handle = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(e) = handle.state::<Store>().clear_bodies(cutoff) {
                eprintln!("mMail: очистка кэша не удалась: {e}");
            }
        });
    }
    Ok(())
}

/// Письмо, заголовок которого сервер не отдал: только UID, флаги и дата получения.
fn placeholder(fetch: &Fetch, account: &str, folder: Folder) -> Option<Message> {
    let flags: Vec<_> = fetch.flags().collect();
    Some(Message {
        account: Some(account.to_string()),
        folder,
        uid: Some(fetch.uid?),
        starred: flags.contains(&Flag::Flagged),
        unread: !flags.contains(&Flag::Seen),
        from_name: String::new(),
        from_addr: String::new(),
        subject: String::new(),
        timestamp: fetch.internal_date().map(|d| d.timestamp()).unwrap_or_default(),
        auth: Auth::Unknown,
        html: None,
        message_id: None,
        references: Vec::new(),
        has_attachments: false,
        attachments: Vec::new(),
        unavailable: true,
        recipients: None,
    })
}

fn to_message(fetch: &Fetch, account: &str, folder: Folder) -> Option<Message> {
    let parsed = MessageParser::default().parse_headers(fetch.header()?)?;
    let from = parsed.from().and_then(|a| a.first());
    let from_addr = from.and_then(|a| a.address()).unwrap_or_default().to_string();
    let from_name = from.and_then(|a| a.name()).map(str::to_string).unwrap_or_else(|| from_addr.clone());
    let timestamp = parsed
        .date()
        .map(|d| d.to_timestamp())
        .or_else(|| fetch.internal_date().map(|d| d.timestamp()))
        .unwrap_or_default();
    let flags: Vec<_> = fetch.flags().collect();

    Some(Message {
        account: Some(account.to_string()),
        folder,
        uid: fetch.uid,
        starred: flags.contains(&Flag::Flagged),
        unread: !flags.contains(&Flag::Seen),
        from_name,
        from_addr,
        recipients: Some(recipients(&parsed)),
        subject: parsed.subject().unwrap_or("(без темы)").to_string(),
        timestamp,
        // Проверка отправителя — по полным заголовкам, когда письмо открывают.
        auth: Auth::Unknown,
        html: None,
        message_id: None,
        references: Vec::new(),
        // multipart/mixed почти всегда означает вложения; точно узнаем при открытии.
        has_attachments: parsed.content_type().is_some_and(|ct| {
            ct.ctype().eq_ignore_ascii_case("multipart") && ct.subtype().is_some_and(|s| s.eq_ignore_ascii_case("mixed"))
        }),
        attachments: Vec::new(),
        unavailable: false,
    })
}

/// Кому и копия; `undisclosed-recipients:;` — пустая группа, список останется пустым.
fn recipients(parsed: &mail_parser::Message) -> Recipients {
    let list = |a: Option<&mail_parser::Address>| -> Vec<Mailbox> {
        a.into_iter()
            .flat_map(|a| a.iter())
            .filter_map(|a| {
                let addr = a.address()?.to_string();
                Some(Mailbox { name: a.name().map(str::to_string).unwrap_or_default(), addr })
            })
            .collect()
    };
    Recipients { to: list(parsed.to()), cc: list(parsed.cc()) }
}

/// Вердикт по самому верхнему Authentication-Results.
///
/// Провайдер добавляет свой заголовок сверху, выше всего, что мог вписать отправитель.
/// Более нижние заголовки не рассматриваем даже если их authserv-id выглядит доверенным:
/// иначе письмо с поддельным `Authentication-Results: mxfront.mail.yandex.net; dmarc=pass`
/// могло бы «перебить» настоящий результат, если его authserv-id не попал в список.
/// Если верхний заголовок не от доверенного сервера — результата нет, а не «идём дальше».
fn auth_verdict(mut headers: impl Iterator<Item = String>, trusted: &[&str]) -> Auth {
    let Some(header) = headers.next() else {
        return Auth::Unknown;
    };
    let value = strip_comments_and_quotes(&header).to_ascii_lowercase();
    let mut segments = value.split(';');
    let authserv = segments
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default();
    if !trusted
        .iter()
        .any(|t| authserv == t.trim_start_matches('.') || authserv.ends_with(t))
    {
        return Auth::Unknown;
    }
    // Результат метода — первое слово своего сегмента («dmarc=fail header.from=…»);
    // остальное (адреса, селекторы) задаёт отправитель, по нему не судим.
    let results: Vec<&str> = segments
        .filter_map(|s| s.split_whitespace().next())
        .collect();
    let has = |result: &str| results.contains(&result);
    if has("dmarc=pass") {
        Auth::Pass
    } else if has("dmarc=fail") || (has("spf=fail") && !has("dkim=pass")) {
        Auth::Fail
    } else {
        Auth::Unknown
    }
}

/// Убирает комментарии `(…)` и строки в кавычках (RFC 5322 CFWS/quoted-string): туда
/// отправитель может вписать что угодно, например адрес конверта `"x dmarc=pass"@evil.example`.
fn strip_comments_and_quotes(header: &str) -> String {
    let mut out = String::with_capacity(header.len());
    let (mut depth, mut quoted, mut escaped) = (0u32, false, false);
    for c in header.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted || depth > 0 => escaped = true,
            '"' if depth == 0 => quoted = !quoted,
            '(' if !quoted => {
                depth += 1;
                out.push(' ');
            }
            ')' if !quoted && depth > 0 => depth -= 1,
            _ if quoted || depth > 0 => {}
            _ => out.push(c),
        }
    }
    out
}

#[derive(Clone, Serialize)]
pub struct SyncStatus {
    state: &'static str,
    message: String,
}

/// Подключённый ящик: папки на сервере и отдельная сессия для открытия писем.
struct Connection {
    account: Account,
    /// Папки в порядке дерева, с именами для людей; обновляются по LIST раз в минуту.
    list: std::sync::Mutex<Vec<ServerFolder>>,
    /// Разделитель вложенности папок из LIST (для CREATE).
    delimiter: std::sync::Mutex<String>,
    /// Папку создали из интерфейса — синхронизации пора перечитать LIST.
    folders_changed: AtomicBool,
    reader: Mutex<Option<Session>>,
    /// Ящик удалён или добавлен заново — фоновая синхронизация должна остановиться.
    cancelled: AtomicBool,
    /// Кнопка «Проверить почту»: `check` — просьба, `wake` прерывает IDLE или паузу между опросами,
    /// `checked` — сигнал, что проверка прошла (успешно или нет).
    check: AtomicBool,
    wake: tokio::sync::Notify,
    checked: tokio::sync::Notify,
}

impl Connection {
    /// Имя папки на сервере для команд IMAP.
    fn server_name(&self, folder: Folder) -> Option<String> {
        self.list.lock().unwrap().iter().find(|f| f.folder == folder).map(|f| f.server_name.clone())
    }

    fn delimiter(&self) -> String {
        self.delimiter.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub struct Imap {
    connections: std::sync::Mutex<HashMap<String, Arc<Connection>>>,
    /// Статус по каждому ящику; в шапку уходит сводка.
    statuses: std::sync::Mutex<BTreeMap<String, SyncStatus>>,
    /// Номер запуска синхронизации каждого ящика: прежний запуск видит, что его сменили
    /// (ящик удалили или добавили заново), и перестаёт повторять попытки.
    runs: std::sync::Mutex<HashMap<String, u64>>,
    /// Будит открытие письма, когда ящик зарегистрировал подключение.
    connected: Notify,
    demo: AtomicBool,
}

fn set_status(app: &AppHandle, email: &str, state: &'static str, message: impl Into<String>) {
    let message = console_safe(&message.into()).into_owned();
    eprintln!("mMail: [{state}] {}: {message}", console_safe(email));
    let imap = app.state::<Imap>();
    imap.statuses.lock().unwrap().insert(email.to_string(), SyncStatus { state, message });
    let _ = app.emit("sync-status", imap.summary());
}

impl Imap {
    fn summary(&self) -> SyncStatus {
        if self.demo.load(Ordering::Relaxed) {
            return SyncStatus { state: "demo", message: "Демо-данные: добавьте почтовый ящик в настройках".into() };
        }
        let statuses = self.statuses.lock().unwrap();
        if statuses.is_empty() {
            return SyncStatus { state: "ok", message: "Нет почтовых ящиков — добавьте в настройках".into() };
        }
        let pick = |state: &str| -> Vec<String> {
            statuses
                .iter()
                .filter(|(_, s)| s.state == state)
                .map(|(email, s)| format!("{}: {}", console_safe(email), s.message))
                .collect()
        };
        let locked = pick("locked");
        if !locked.is_empty() {
            return SyncStatus { state: "locked", message: locked.join(" · ") };
        }
        let (errors, busy) = (pick("error"), pick("busy"));
        match (errors.is_empty(), busy.is_empty()) {
            (false, _) => SyncStatus { state: "error", message: errors.join(" · ") },
            (true, false) => SyncStatus { state: "busy", message: busy.join(" · ") },
            (true, true) => SyncStatus { state: "ok", message: String::new() },
        }
    }

    /// Ящики, о которых ядро уже знает (в том числе ещё подключающиеся).
    pub fn known_accounts(&self) -> Vec<String> {
        self.statuses.lock().unwrap().keys().filter(|k| k.contains('@')).cloned().collect()
    }

    /// Папки подключённого ящика для дерева; `None`, пока ящик не подключился.
    pub fn folders(&self, email: &str) -> Option<Vec<ServerFolder>> {
        self.connection(email).map(|c| c.list.lock().unwrap().clone())
    }

    /// «Проверить почту»: будит синхронизацию всех ящиков и ждёт, пока они проверят папки
    /// (не дольше `CHECK_TIMEOUT` — ящик может как раз переподключаться).
    pub async fn check_now(&self) {
        let conns: Vec<Arc<Connection>> = self.connections.lock().unwrap().values().cloned().collect();
        // Ожидание создаём до сигнала: notify_waiters будит и ещё не опрошенные Notified.
        let done: Vec<_> = conns.iter().map(|c| c.checked.notified()).collect();
        for c in &conns {
            c.check.store(true, Ordering::Relaxed);
            c.wake.notify_one();
        }
        let _ = tokio::time::timeout(CHECK_TIMEOUT, futures::future::join_all(done)).await;
    }

    fn connection(&self, email: &str) -> Option<Arc<Connection>> {
        self.connections.lock().unwrap().get(email).cloned()
    }

    /// Ждёт подключения ящика: письмо из кэша можно открыть раньше, чем вход и обход папок
    /// закончатся. Уведомление создаём до повторной проверки, чтобы не потерять `notify_waiters`.
    async fn wait_connection(&self, email: &str, timeout: Duration) -> Option<Arc<Connection>> {
        if let Some(conn) = self.connection(email) {
            return Some(conn);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.connected.notified();
            if let Some(conn) = self.connection(email) {
                return Some(conn);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    /// Регистрирует подключение; прежнее для того же ящика останавливается.
    fn register(&self, conn: Arc<Connection>) {
        if let Some(old) = self.connections.lock().unwrap().insert(conn.account.email.clone(), conn) {
            old.cancelled.store(true, Ordering::Relaxed);
        }
        self.connected.notify_waiters();
    }

    fn unregister(&self, email: &str) {
        self.runs.lock().unwrap().remove(email);
        if let Some(old) = self.connections.lock().unwrap().remove(email) {
            old.cancelled.store(true, Ordering::Relaxed);
        }
        self.statuses.lock().unwrap().remove(email);
    }

    /// Новый запуск синхронизации ящика; прежний (если ещё повторяет попытки) останавливается.
    fn begin_run(&self, email: &str) -> u64 {
        let mut runs = self.runs.lock().unwrap();
        let run = runs.get(email).map_or(1, |r| r + 1);
        runs.insert(email.to_string(), run);
        run
    }

    fn is_current_run(&self, email: &str, run: u64) -> bool {
        self.runs.lock().unwrap().get(email) == Some(&run)
    }
}

/// Для UI, который подписался на события позже, чем ядро начало синхронизацию.
#[tauri::command]
pub fn sync_status(imap: State<'_, Imap>) -> SyncStatus {
    imap.summary()
}

const STORE_STATUS: &str = "Хранилище";

/// Повторная попытка открыть хранилище (например, после отказа в окне KWallet).
#[tauri::command]
pub async fn unlock_store(app: AppHandle) {
    set_status(&app, STORE_STATUS, "busy", "открываю…");
    app.state::<Imap>().statuses.lock().unwrap().remove(STORE_STATUS);
    start(app).await;
}

/// Запуск: синхронизируем все ящики из KWallet, а если их нет — показываем демо-данные.
pub async fn start(app: AppHandle) {
    let emails = match accounts::list().await {
        Ok(emails) => emails,
        Err(e) => {
            set_status(&app, "KWallet", "error", format!("нет доступа: {e}"));
            return;
        }
    };
    if emails.is_empty() {
        app.state::<Imap>().demo.store(true, Ordering::Relaxed);
        app.state::<Store>().replace_all(fake::generate(10_000));
        let _ = app.emit("mailbox-changed", ());
        let _ = app.emit("sync-status", app.state::<Imap>().summary());
        return;
    }
    // Без кэша не синхронизируем: если KWallet закрыт, паролей ящиков всё равно не получить.
    if let Err(e) = open_cache(&app).await {
        set_status(&app, STORE_STATUS, "locked", format!("закрыто: {e}"));
        return;
    }
    for email in emails {
        match Account::new(&email) {
            Ok(account) => {
                tauri::async_runtime::spawn(sync_account(app.clone(), account));
            }
            Err(e) => set_status(&app, &email, "error", e.to_string()),
        }
    }
}

/// Синхронизация ящика. Ошибка до основного цикла (вход, LIST — например, сервер оборвал
/// соединение) не останавливает ящик до перезапуска: повторяем с паузой 5 с … 5 мин.
async fn sync_account(app: AppHandle, account: Account) {
    let email = account.email.clone();
    let run = app.state::<Imap>().begin_run(&email);
    let mut delay = Duration::from_secs(5);
    loop {
        let result = run_sync(&app, account.clone()).await;
        if !app.state::<Imap>().is_current_run(&email, run) {
            return;
        }
        match result {
            Ok(()) => return set_status(&app, &email, "ok", ""),
            Err(e) => set_status(&app, &email, "error", format!("ошибка синхронизации, повторю через {} с: {e}", delay.as_secs())),
        }
        tokio::time::sleep(delay).await;
        if !app.state::<Imap>().is_current_run(&email, run) {
            return;
        }
        delay = (delay * 2).min(Duration::from_secs(300));
    }
}

async fn run_sync(app: &AppHandle, account: Account) -> Result<()> {
    let email = account.email.clone();
    set_status(app, &email, "busy", "вход…");
    let password = accounts::password(&email).await?;
    // Два подключения: фоновая синхронизация не задерживает открытие писем.
    let mut session = connect(&account, &password).await?;
    let reader = connect(&account, &password).await?;
    drop(password);

    // Возможности спрашиваем сразу после входа, пока сессия чистая: у Яндекса после отказов
    // в заголовках (NO [UNAVAILABLE]) ответ на CAPABILITY приходил пустым.
    let capabilities = session.capabilities().await;
    let store = app.state::<Store>();
    let started = std::time::Instant::now();
    let (list, delimiter) = discover_folders(&mut session).await?;
    eprintln!(
        "mMail: {}: LIST — {} папок за {:?}",
        console_safe(&email),
        list.len(),
        started.elapsed()
    );
    let mut cursors = Vec::new();
    for f in &list {
        match scan_folder(app, &mut session, &email, f).await {
            Ok(cursor) => cursors.push(cursor),
            // Папка могла исчезнуть между LIST и EXAMINE или быть недоступной — остальные не ждут.
            Err(e) => eprintln!(
                "mMail: папка {} недоступна: {}",
                console_safe(&f.display),
                console_safe(&e.to_string())
            ),
        }
    }
    // Папки, удалённые на сервере, пока программа была закрыта, — из кэша тоже.
    for gone in store
        .folders_of(&email)
        .into_iter()
        .filter(|f| !list.iter().any(|s| s.folder == *f))
    {
        eprintln!(
            "mMail: {}: папки {} больше нет на сервере",
            console_safe(&email),
            console_safe(&format!("{gone:?}"))
        );
        store.remove_folder(&email, gone);
    }
    let delimiter = delimiter.unwrap_or_else(|| account.provider.folder_delimiter.to_string());
    let conn = Arc::new(Connection {
        account,
        list: std::sync::Mutex::new(list),
        delimiter: std::sync::Mutex::new(delimiter),
        folders_changed: AtomicBool::new(false),
        reader: Mutex::new(Some(reader)),
        cancelled: AtomicBool::new(false),
        check: AtomicBool::new(false),
        wake: tokio::sync::Notify::new(),
        checked: tokio::sync::Notify::new(),
    });
    app.state::<Imap>().register(conn.clone());
    // Список папок с сервера готов — дерево должно перестроиться, даже если новых писем нет.
    let _ = app.emit("mailbox-changed", ());

    let step = |cursor: &Cursor, messages: Vec<Message>| {
        if !messages.is_empty() {
            store.append(messages);
            let _ = app.emit("mailbox-changed", ());
        }
        let done = cursor.total - cursor.missing.len();
        let label = match folders::special_name(cursor.folder) {
            Some(name) => crate::i18n::text(app, name),
            None => cursor.display.clone(),
        };
        set_status(app, &email, "busy", format!("{label} {done} / {}", cursor.total));
    };
    // Сначала свежие письма всех папок, потом в фоне — всё остальное, входящие первыми.
    for cursor in &mut cursors {
        // Письма из кэша уже на экране; до первой порции показываем, сколько ещё качать.
        step(cursor, Vec::new());
        match fetch_batch(app, &mut session, &email, cursor).await {
            Ok(messages) => step(cursor, messages),
            Err(e) => {
                eprintln!(
                    "mMail: {}: первая порция «{}» не загрузилась: {}",
                    console_safe(&email),
                    console_safe(&cursor.display),
                    console_safe(&e.to_string())
                );
                break;
            }
        }
    }

    let poll = || Duration::from_secs(app.state::<ConfigStore>().get().poll_seconds());
    let mut last_poll = std::time::Instant::now();
    let mut last_flags = std::time::Instant::now();
    let mut prefetching = store.has_db();
    let mut skipped = HashSet::new();
    let idle = match capabilities {
        Ok(caps) => {
            let idle = caps.has_str("IDLE");
            if !idle {
                let names: Vec<String> = caps.iter().map(|c| format!("{c:?}")).collect();
                eprintln!(
                    "mMail: {}: возможности сервера: {}",
                    console_safe(&email),
                    console_safe(&names.join(" "))
                );
            }
            idle
        }
        Err(e) => {
            eprintln!(
                "mMail: {}: CAPABILITY не удалось: {}",
                console_safe(&email),
                console_safe(&e.to_string())
            );
            false
        }
    };
    eprintln!(
        "mMail: {}: IDLE {}",
        console_safe(&email),
        if idle {
            "есть — новые письма приходят сразу"
        } else {
            "нет — опрос по интервалу"
        }
    );
    let mut idle_ok = false;
    // Заглушки (сервер не отдал заголовок) пробуем снова — не чаще раза в полчаса.
    let mut last_retry = std::time::Instant::now();
    let mut recipients_filled = false;

    // Один цикл с приоритетами: история папок → тела писем для офлайна → ожидание новостей.
    // Раз в минуту — LIST (появившиеся и удалённые папки) и флаги. Любая ошибка — переподключение,
    // а не остановка синхронизации.
    loop {
        if conn.cancelled.load(Ordering::Relaxed) {
            let _ = session.logout().await;
            return Ok(());
        }
        // Всё загружено и сервер умеет IDLE: ждём его событий на «Входящих» до минуты.
        // IDLE забирает сессию себе, поэтому эта ветка — отдельно от общего блока ниже.
        let quiet = idle
            && !prefetching
            && !conn.folders_changed.load(Ordering::Relaxed)
            && cursors.iter().all(|c| c.missing.is_empty());
        if quiet && last_flags.elapsed() < FLAGS_EVERY {
            if !idle_ok {
                set_status(app, &email, "ok", "");
                idle_ok = true;
            }
            let inbox = conn.server_name(Folder::Inbox).unwrap_or_else(|| "INBOX".into());
            let limit = FLAGS_EVERY.saturating_sub(last_flags.elapsed()).max(Duration::from_secs(1));
            let mut forced = false;
            let outcome = match idle_wait(session, &inbox, limit, &conn.wake).await {
                Ok((back, news)) => {
                    session = back;
                    forced = conn.check.swap(false, Ordering::Relaxed);
                    if news || forced { refresh(app, &mut session, &email, &mut cursors, true).await } else { Ok(()) }
                }
                Err(e) => {
                    // Сессия ушла в idle_wait и не вернулась — нужна новая.
                    eprintln!(
                        "mMail: {}: IDLE прервался ({}) — переподключаюсь",
                        console_safe(&email),
                        console_safe(&e.to_string())
                    );
                    session = reconnect(app, &conn).await?;
                    Ok(())
                }
            };
            if let Err(e) = outcome {
                eprintln!(
                    "mMail: {}: {} — переподключаюсь",
                    console_safe(&email),
                    console_safe(&e.to_string())
                );
                session = reconnect(app, &conn).await?;
                last_flags = std::time::Instant::now() - FLAGS_EVERY;
            }
            if forced {
                conn.checked.notify_waiters();
            }
            continue;
        }
        let result: Result<()> = async {
            if conn.folders_changed.swap(false, Ordering::Relaxed) {
                resync_folders(app, &mut session, &conn, &mut cursors).await?;
                refresh(app, &mut session, &email, &mut cursors, true).await?;
                last_flags = std::time::Instant::now();
                last_poll = last_flags;
            }
            if last_flags.elapsed() >= FLAGS_EVERY {
                resync_folders(app, &mut session, &conn, &mut cursors).await?;
                refresh(app, &mut session, &email, &mut cursors, true).await?;
                last_flags = std::time::Instant::now();
                last_poll = last_flags;
            }
            if last_retry.elapsed() >= RETRY_UNAVAILABLE && cursors.iter().all(|c| c.missing.is_empty()) {
                last_retry = std::time::Instant::now();
                retry_unavailable(app, &mut session, &email, &cursors).await?;
            }
            if !recipients_filled && cursors.iter().all(|c| c.missing.is_empty()) {
                fill_recipients(app, &mut session, &email, &cursors).await?;
                recipients_filled = true;
            }
            if let Some(cursor) = cursors.iter_mut().find(|c| !c.missing.is_empty()) {
                let messages = fetch_batch(app, &mut session, &email, cursor).await?;
                step(cursor, messages);
                idle_ok = false;
            } else if prefetching {
                match prefetch_bodies(app, &mut session, &conn.account, &cursors, &mut skipped).await? {
                    0 => prefetching = false,
                    left => set_status(app, &email, "busy", format!("сохраняю письма: осталось {left}")),
                }
            } else {
                if !idle_ok {
                    set_status(app, &email, "ok", "");
                    idle_ok = true;
                }
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    () = conn.wake.notified() => {}
                }
            }
            // Пока идёт история или подкачка тел — новые письма проверяем по интервалу
            // или сразу, если попросили кнопкой (тогда и свои папки).
            let forced = conn.check.swap(false, Ordering::Relaxed);
            if forced || last_poll.elapsed() >= poll() {
                refresh(app, &mut session, &email, &mut cursors, forced).await?;
                last_poll = std::time::Instant::now();
            }
            if forced {
                conn.checked.notify_waiters();
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            // Кнопка не должна крутиться до таймаута, если проверка упала.
            conn.checked.notify_waiters();
            eprintln!(
                "mMail: {}: {} — переподключаюсь",
                console_safe(&email),
                console_safe(&e.to_string())
            );
            session = reconnect(app, &conn).await?;
            idle_ok = false;
            // Папку могли удалить на сервере — сверяем список сразу, а не через минуту.
            last_flags = std::time::Instant::now() - FLAGS_EVERY;
        }
    }
}

/// Повторная попытка получить заголовки заглушек — небольшой порцией из каждой папки.
async fn retry_unavailable(app: &AppHandle, session: &mut Session, email: &str, cursors: &[Cursor]) -> Result<()> {
    let store = app.state::<Store>();
    for cursor in cursors {
        let uids: Vec<u32> = store.unavailable_uids(email, cursor.folder).into_iter().take(MIN_BATCH).collect();
        if uids.is_empty() {
            continue;
        }
        session.examine(&cursor.name).await?;
        let fetches: Vec<Fetch> = session
            .uid_fetch(uid_set(&uids), HEADER_QUERY)
            .await?
            .try_collect()
            .await?;
        let found: Vec<Message> = fetches
            .iter()
            .filter_map(|f| to_message(f, email, cursor.folder))
            .collect();
        eprintln!(
            "mMail: {}: {}: повторно — заголовки {} из {} заглушек",
            console_safe(&email),
            console_safe(&cursor.display),
            found.len(),
            uids.len()
        );
        if !found.is_empty() {
            store.replace_headers(found);
            let _ = app.emit("mailbox-changed", ());
        }
    }
    Ok(())
}

/// Отправленные и черновики из кэша до v4 — без получателей: дозапрашиваем заголовки.
async fn fill_recipients(app: &AppHandle, session: &mut Session, email: &str, cursors: &[Cursor]) -> Result<()> {
    let store = app.state::<Store>();
    for cursor in cursors {
        let uids = store.missing_recipients(email, cursor.folder);
        if uids.is_empty() {
            continue;
        }
        session.examine(&cursor.name).await?;
        for chunk in uids.chunks(BATCH as usize) {
            let fetches: Vec<Fetch> = session.uid_fetch(uid_set(chunk), HEADER_QUERY).await?.try_collect().await?;
            let found: Vec<Message> = fetches.iter().filter_map(|f| to_message(f, email, cursor.folder)).collect();
            if !found.is_empty() {
                store.replace_headers(found);
                let _ = app.emit("mailbox-changed", ());
            }
        }
        eprintln!(
            "mMail: {}: {}: получатели — {} писем",
            console_safe(&email),
            console_safe(&cursor.display),
            uids.len()
        );
    }
    Ok(())
}

/// Открывает папку, сверяет UIDVALIDITY и кэш с сервером; курсор с недостающими письмами.
async fn scan_folder(app: &AppHandle, session: &mut Session, email: &str, f: &ServerFolder) -> Result<Cursor> {
    let store = app.state::<Store>();
    let started = std::time::Instant::now();
    let mailbox = session.examine(&f.server_name).await?;
    store.check_validity(email, f.folder, mailbox.uid_validity.unwrap_or_default());
    // Список UID папки — дёшево даже для десятков тысяч писем; сверяем с кэшем.
    let examined = started.elapsed();
    let on_server: HashSet<u32> = if mailbox.exists == 0 {
        HashSet::new()
    } else {
        let uids = session.uid_search("ALL").await?;
        // Яндекс иногда отвечает на холодный поиск пустым списком, хотя письма есть:
        // пустой курсор потом не даёт докачать папку. Лучше повторить позже.
        if uids.is_empty() {
            return Err(format!(
                "UID SEARCH вернул 0 писем, а сервер сообщил {} — повторю позже",
                mailbox.exists
            )
            .into());
        }
        uids
    };
    eprintln!(
        "mMail: {}: {}: EXAMINE {examined:?}, UID SEARCH {} писем {:?}",
        console_safe(&email),
        console_safe(&f.display),
        on_server.len(),
        started.elapsed() - examined
    );
    if store.retain_on_server(email, f.folder, &on_server) {
        let _ = app.emit("mailbox-changed", ());
    }
    let known = store.uids(email, f.folder);
    let fresh_after = known.iter().copied().max().unwrap_or(0);
    let missing = missing_uids(&on_server, &known);
    Ok(Cursor {
        folder: f.folder,
        name: f.server_name.clone(),
        display: f.display.clone(),
        total: on_server.len(),
        missing,
        fresh_after,
        batch: BATCH as usize,
    })
}

/// UID, которых ещё нет в кэше, — от новых к старым.
fn missing_uids(on_server: &HashSet<u32>, known: &HashSet<u32>) -> Vec<u32> {
    let mut missing: Vec<u32> = on_server.iter().copied().filter(|uid| !known.contains(uid)).collect();
    missing.sort_unstable_by(|a, b| b.cmp(a));
    missing
}

/// LIST заново: удалённые на сервере папки убираем из дерева и кэша, новые — начинаем синхронизировать.
async fn resync_folders(app: &AppHandle, session: &mut Session, conn: &Connection, cursors: &mut Vec<Cursor>) -> Result<()> {
    let email = conn.account.email.as_str();
    let store = app.state::<Store>();
    let (list, delimiter) = discover_folders(session).await?;
    if let Some(delimiter) = delimiter {
        *conn.delimiter.lock().unwrap() = delimiter;
    }
    let mut changed = false;
    cursors.retain(|c| {
        let keep = list.iter().any(|f| f.folder == c.folder && f.server_name == c.name);
        if !keep {
            eprintln!(
                "mMail: {}: папки «{}» больше нет на сервере",
                console_safe(&email),
                console_safe(&c.display)
            );
            store.remove_folder(email, c.folder);
            changed = true;
        }
        keep
    });
    for f in &list {
        if cursors.iter().any(|c| c.folder == f.folder) {
            continue;
        }
        match scan_folder(app, session, email, f).await {
            Ok(cursor) => {
                eprintln!(
                    "mMail: {}: новая папка «{}»",
                    console_safe(&email),
                    console_safe(&f.display)
                );
                cursors.push(cursor);
                changed = true;
            }
            Err(e) => eprintln!(
                "mMail: папка {} недоступна: {}",
                console_safe(&f.display),
                console_safe(&e.to_string())
            ),
        }
    }
    cursors.sort_by_key(|c| (folders::rank(c.folder), c.display.to_lowercase()));
    {
        let mut current = conn.list.lock().unwrap();
        changed |= current.len() != list.len() || current.iter().zip(&list).any(|(a, b)| a.display != b.display);
        *current = list;
    }
    if changed {
        let _ = app.emit("mailbox-changed", ());
    }
    Ok(())
}

/// Новое подключение после обрыва; пока сети нет — повторяем, не останавливая синхронизацию ящика.
async fn reconnect(app: &AppHandle, conn: &Connection) -> Result<Session> {
    let email = &conn.account.email;
    let mut delay = Duration::from_secs(5);
    loop {
        if conn.cancelled.load(Ordering::Relaxed) {
            return Err("ящик отключён".into());
        }
        let attempt: Result<Session> = async {
            let password = accounts::password(email).await?;
            connect(&conn.account, &password).await
        }
        .await;
        match attempt {
            Ok(session) => {
                // Связь восстановлена — убираем ошибку «нет связи» из шапки сразу,
                // иначе она висит до следующего изменения статуса (например, до письма).
                set_status(app, email, "ok", "");
                return Ok(session);
            }
            Err(e) => {
                set_status(app, email, "error", format!("нет связи с сервером ({e}), повторю через {} с", delay.as_secs()));
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(300));
            }
        }
    }
}

/// IDLE (RFC 2177) на «Входящих»: ждём, пока сервер сообщит об изменениях, но не дольше `limit`.
/// Возвращает сессию и признак, что что-то пришло (иначе — просто истёк срок).
async fn idle_wait(mut session: Session, inbox: &str, limit: Duration, wake: &tokio::sync::Notify) -> Result<(Session, bool)> {
    // EXAMINE, а не SELECT: только читаем, флаги \Recent не трогаем.
    session.examine(inbox).await?;
    let mut handle = session.idle();
    handle.init().await?;
    let news = {
        let (wait, stop) = handle.wait_with_timeout(limit);
        // «Проверить почту»: сброс StopSource штатно прерывает IDLE (ManualInterrupt), и сессия
        // остаётся в порядке для DONE — в отличие от брошенного на полпути ожидания.
        let interrupt = async move {
            wake.notified().await;
            drop(stop);
            std::future::pending::<()>().await
        };
        let wait = async {
            tokio::select! {
                response = wait => response,
                () = interrupt => unreachable!(),
            }
        };
        // Сервер может продлевать ожидание «* OK Still here» — ограничиваем снаружи.
        match tokio::time::timeout(limit + Duration::from_secs(5), wait).await {
            Ok(response) => matches!(response?, async_imap::extensions::idle::IdleResponse::NewData(_)),
            Err(_) => false,
        }
    };
    Ok((handle.done().await?, news))
}

/// Следующая порция тел писем, которых ещё нет в кэше (новые первыми). Возвращает, сколько осталось.
async fn prefetch_bodies(
    app: &AppHandle,
    session: &mut Session,
    account: &Account,
    cursors: &[Cursor],
    skipped: &mut HashSet<(Folder, u32)>,
) -> Result<usize> {
    let store = app.state::<Store>();
    let since = app.state::<ConfigStore>().get().body_cutoff();
    let pending = |c: &Cursor, skipped: &HashSet<(Folder, u32)>| -> Vec<u32> {
        store.unopened(&account.email, c.folder, since).into_iter().filter(|uid| !skipped.contains(&(c.folder, *uid))).collect()
    };
    let Some((cursor, uids)) = cursors.iter().map(|c| (c, pending(c, skipped))).find(|(_, uids)| !uids.is_empty()) else {
        return Ok(0);
    };
    let batch = &uids[..uids.len().min(PREFETCH_BATCH)];
    // Порцию отмечаем заранее: письмо, на котором сервер или разбор ломается, не будет повторяться по кругу.
    skipped.extend(batch.iter().map(|uid| (cursor.folder, *uid)));

    session.examine(&cursor.name).await?;
    let sizes: Vec<Fetch> = session.uid_fetch(uid_set(batch), "(UID RFC822.SIZE)").await?.try_collect().await?;
    let small: Vec<u32> = sizes.iter().filter(|f| f.size.is_some_and(|s| s <= PREFETCH_MAX_BYTES)).filter_map(|f| f.uid).collect();
    if !small.is_empty() {
        let fetches: Vec<Fetch> = session.uid_fetch(uid_set(&small), "(UID BODY.PEEK[])").await?.try_collect().await?;
        let mut changed = false;
        for f in &fetches {
            let (Some(uid), Some(raw)) = (f.uid, f.body()) else { continue };
            match parse_opened(raw, account.provider, cursor.folder) {
                Ok(opened) => {
                    let with_attachments = !opened.attachments.is_empty();
                    changed |= store.set_opened_uid(&account.email, cursor.folder, uid, opened);
                    // Вложения сохраняются из исходника письма: держим его рядом с телом.
                    if with_attachments {
                        store.cache_raw(&account.email, cursor.folder, uid, raw);
                    }
                }
                Err(e) => eprintln!(
                    "mMail: письмо {uid} не разобрано: {}",
                    console_safe(&e.to_string())
                ),
            }
        }
        if changed {
            let _ = app.emit("mailbox-changed", ());
        }
        // Пачка писем (до мегабайта каждое) уже на диске — освобождённое отдаём системе.
        drop(fetches);
        crate::memory::trim();
    }
    Ok(cursors.iter().map(|c| pending(c, skipped).len()).sum())
}

/// Применяет правила сортировки к новым письмам «Входящих»: подходящие переносит на сервере
/// и возвращает только оставшиеся во «Входящих» письма (перенесённые не попадают в кэш здесь —
/// они придут при синхронизации целевой папки).
async fn apply_rules(app: &AppHandle, email: &str, messages: Vec<Message>) -> Vec<Message> {
    let rules = app.state::<ConfigStore>().get().rules;
    if rules.is_empty() || !messages.iter().any(|m| m.folder == Folder::Inbox) {
        return messages;
    }
    let imap = app.state::<Imap>();
    let mut kept = Vec::with_capacity(messages.len());
    let mut moved = false;
    for message in messages {
        if message.folder != Folder::Inbox {
            kept.push(message);
            continue;
        }
        let Some(rule) = crate::rules::matching_rule(&rules, email, &message) else {
            kept.push(message);
            continue;
        };
        let Some(target) = Folder::from_key(&rule.target) else {
            kept.push(message);
            continue;
        };
        let Some(uid) = message.uid else {
            kept.push(message);
            continue;
        };
        if target == Folder::Inbox {
            kept.push(message);
            continue;
        }
        match imap.move_message(email, Folder::Inbox, uid, target).await {
            Ok(()) => {
                moved = true;
                eprintln!(
                    "mMail: {}: правило {} перенесло письмо {} в {}",
                    console_safe(email),
                    rule.id,
                    uid,
                    console_safe(&target.key())
                );
            }
            Err(e) => {
                eprintln!(
                    "mMail: {}: правило {} не сработало: {}",
                    console_safe(email),
                    rule.id,
                    console_safe(&e.to_string())
                );
                kept.push(message);
            }
        }
    }
    if moved {
        let _ = app.emit("mailbox-changed", ());
    }
    kept
}

/// Новые письма (UID больше известных) и, если `with_flags`, актуальные флаги последних писем.
async fn refresh(app: &AppHandle, session: &mut Session, email: &str, cursors: &mut [Cursor], with_flags: bool) -> Result<()> {
    let store = app.state::<Store>();
    let mut changed = false;
    for cursor in cursors.iter_mut() {
        // Свои папки (не стандартные) проверяем реже — вместе с флагами, раз в минуту:
        // их может быть много, а EXAMINE каждой — лишний запрос на каждом опросе.
        if matches!(cursor.folder, Folder::Other(_)) && !with_flags {
            continue;
        }
        let mailbox = session.examine(&cursor.name).await?;
        if mailbox.exists == 0 {
            // Папку очистили на сервере — у нас тоже пусто.
            if cursor.missing.is_empty() {
                changed |= store.retain_on_server(email, cursor.folder, &HashSet::new());
            }
            cursor.total = 0;
            cursor.missing.clear();
            continue;
        }
        let stored = store.uids(email, cursor.folder);
        let max = stored.iter().copied().max().unwrap_or(0);
        // Писем на сервере не столько, сколько у нас, — что-то удалили, перенесли
        // в другом клиенте или первый SEARCH вернул пустой список. Сверяем UID целиком
        // и недостающие отдаём основному циклу: он качает их порциями, а не запросом 1:*.
        if cursor.missing.is_empty() && mailbox.exists as usize != stored.len() {
            let on_server: HashSet<u32> = session.uid_search("ALL").await?;
            if on_server.is_empty() {
                eprintln!(
                    "mMail: {}: {}: UID SEARCH пуст, а сервер сообщил {} — повторю позже",
                    console_safe(email),
                    console_safe(&cursor.display),
                    mailbox.exists
                );
                continue;
            }
            changed |= store.retain_on_server(email, cursor.folder, &on_server);
            let missing = missing_uids(&on_server, &stored);
            if !missing.is_empty() {
                cursor.total = on_server.len();
                cursor.missing = missing;
                // Докачаем обычными порциями в основном цикле — не просим 1:* целиком.
                continue;
            }
        }
        // Пустую папку, которую ещё грузит основной цикл, не трогаем — иначе получим дубли.
        // Если история ещё качается, свежие письма всё равно проверяем: они приходят раньше.
        if max > 0 {
            let fetches: Vec<Fetch> = session.uid_fetch(format!("{}:*", max + 1), HEADER_QUERY).await?.try_collect().await?;
            // «N:*» всегда возвращает хотя бы последнее письмо, даже если его UID меньше N.
            let fresh: Vec<Message> = fetches
                .iter()
                .filter(|f| f.uid.is_some_and(|uid| uid > max))
                .filter_map(|f| to_message(f, email, cursor.folder))
                .collect();
            let fresh = if cursor.folder == Folder::Inbox {
                apply_rules(app, email, fresh).await
            } else {
                fresh
            };
            if !fresh.is_empty() {
                // Новые непрочитанные во «Входящих» — уведомление (после записи: нужен id для клика).
                let incoming: Vec<(u32, String, String)> = fresh
                    .iter()
                    .filter(|m| m.folder == Folder::Inbox && m.unread)
                    .filter_map(|m| Some((m.uid?, m.from_name.clone(), m.subject.clone())))
                    .collect();
                store.append(fresh);
                changed = true;
                let mail: Vec<crate::notify::NewMail> = incoming
                    .into_iter()
                    .filter_map(|(uid, from, subject)| {
                        Some(crate::notify::NewMail { id: store.id_of(email, Folder::Inbox, uid)?, account: email.to_string(), from, subject })
                    })
                    .collect();
                crate::notify::new_mail(app, mail);
            }
        }
        if !with_flags {
            continue;
        }
        let first = mailbox.exists.saturating_sub(FLAGS_WINDOW - 1).max(1);
        let fetches: Vec<Fetch> = session.fetch(format!("{first}:*"), "(UID FLAGS)").await?.try_collect().await?;
        let flags: Vec<_> = fetches
            .iter()
            .filter_map(|f| {
                let flags: Vec<_> = f.flags().collect();
                Some((f.uid?, !flags.contains(&Flag::Seen), flags.contains(&Flag::Flagged)))
            })
            .collect();
        changed |= store.update_flags(email, cursor.folder, &flags);
    }
    if changed {
        let _ = app.emit("mailbox-changed", ());
    }
    Ok(())
}

/// Проверка ящика перед сохранением: вход на сервер и сразу выход.
async fn verify(account: &Account, password: &str) -> Result<()> {
    let mut session = connect(account, password).await?;
    let _ = session.logout().await;
    Ok(())
}

#[tauri::command]
pub async fn list_accounts() -> std::result::Result<Vec<String>, String> {
    accounts::list()
        .await
        .map(|list| {
            list.into_iter()
                .map(|a| display_safe(&a).into_owned())
                .collect()
        })
        .map_err(|e| e.to_string())
}

/// Добавляет ящик: проверяет вход, кладёт пароль в KWallet и запускает синхронизацию.
#[tauri::command]
pub async fn add_account(app: AppHandle, email: String, password: String) -> std::result::Result<String, String> {
    let password = Zeroizing::new(password);
    let account = Account::new(&email).map_err(|e| e.to_string())?;
    verify(&account, &password).await.map_err(|e| format!("не удалось войти: {e}"))?;
    accounts::save(&account, &password).await.map_err(|e| format!("не удалось сохранить в KWallet: {e}"))?;
    drop(password);

    let imap = app.state::<Imap>();
    if imap.demo.swap(false, Ordering::Relaxed) {
        app.state::<Store>().replace_all(Vec::new());
        let _ = app.emit("mailbox-changed", ());
    }
    // Первый ящик (или хранилище не открылось при запуске): без кэша почта работает, но не сохраняется.
    if let Err(e) = open_cache(&app).await {
        set_status(&app, STORE_STATUS, "error", format!("не открылось, письма не сохраняются: {e}"));
    }
    let email = account.email.clone();
    app.state::<Store>().remove_account(&email);
    tauri::async_runtime::spawn(sync_account(app.clone(), account));
    Ok(email)
}

/// Удаляет ящик: останавливает синхронизацию, убирает письма и пароль из KWallet.
#[tauri::command]
pub async fn remove_account(app: AppHandle, email: String) -> std::result::Result<(), String> {
    let email = email.trim().to_lowercase();
    accounts::remove(&email).await.map_err(|e| e.to_string())?;
    let imap = app.state::<Imap>();
    imap.unregister(&email);
    crate::compose::remove_account_drafts(&app, &email);
    let _ = app.emit("drafts-changed", ());
    let _ = app.emit("mailbox-changed", ());
    let _ = app.emit("sync-status", imap.summary());
    Ok(())
}

impl Imap {
    /// Письмо целиком с сервера (BODY.PEEK — не помечается прочитанным); одна попытка переподключения.
    pub async fn raw(&self, email: &str, folder: Folder, uid: u32) -> Result<Vec<u8>> {
        let conn = self.wait_connection(email, CONNECT_WAIT).await.ok_or("ящик ещё подключается")?;
        let name = &conn.server_name(folder).ok_or("папка не найдена на сервере")?;
        let mut reader = conn.reader.lock().await;
        for attempt in 0..2 {
            if reader.is_none() {
                let password = accounts::password(email).await?;
                *reader = Some(connect(&conn.account, &password).await?);
            }
            match fetch_raw(reader.as_mut().unwrap(), name, uid).await {
                Ok(raw) => return Ok(raw),
                Err(e) if attempt == 0 => {
                    eprintln!(
                        "mMail: IMAP-сессия {} сброшена ({}), переподключаюсь",
                        console_safe(&email),
                        console_safe(&e.to_string())
                    );
                    *reader = None;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    /// Только заголовки списка (для писем из старого кэша, у которых тело уже скачано).
    pub async fn headers(&self, email: &str, folder: Folder, uid: u32) -> Result<Option<Message>> {
        let conn = self.connection(email).ok_or("ящик ещё подключается")?;
        let name = &conn.server_name(folder).ok_or("папка не найдена на сервере")?;
        let mut reader = conn.reader.lock().await;
        if reader.is_none() {
            let password = accounts::password(email).await?;
            *reader = Some(connect(&conn.account, &password).await?);
        }
        let session = reader.as_mut().unwrap();
        let fetched: Result<Vec<Fetch>> = async {
            session.examine(name).await?;
            Ok(session.uid_fetch(uid.to_string(), HEADER_QUERY).await?.try_collect().await?)
        }
        .await;
        match fetched {
            Ok(fetches) => Ok(fetches.first().and_then(|f| to_message(f, email, folder))),
            Err(e) => {
                *reader = None;
                Err(e)
            }
        }
    }

    /// Тело письма, проверка отправителя, идентификаторы цепочки и список вложений.
    pub async fn open(&self, email: &str, folder: Folder, uid: u32) -> Result<Opened> {
        Ok(self.open_raw(email, folder, uid).await?.0)
    }

    /// То же, но вместе с исходником письма: его кладут в кэш, чтобы вложения
    /// сохранялись без повторной загрузки письма с сервера.
    pub async fn open_raw(&self, email: &str, folder: Folder, uid: u32) -> Result<(Opened, Vec<u8>)> {
        let raw = self.raw(email, folder, uid).await?;
        let provider = self.connection(email).ok_or("ящик отключён")?.account.provider;
        Ok((parse_opened(&raw, provider, folder)?, raw))
    }
}

/// Тело письма, проверка отправителя, идентификаторы цепочки и список вложений (без их содержимого).
fn parse_opened(raw: &[u8], provider: &accounts::Provider, folder: Folder) -> Result<Opened> {
    let parsed = MessageParser::default().parse(raw).ok_or("не удалось разобрать письмо")?;
    // В «Отправленных» и «Черновиках» провайдер свой заголовок не добавляет, поэтому верхним
    // оказался бы Authentication-Results из самого письма. Вердикт там не считаем.
    let auth = if matches!(folder, Folder::Sent | Folder::Drafts) {
        Auth::Unknown
    } else {
        let auth_results = parsed
            .headers()
            .iter()
            .filter(|h| h.name().eq_ignore_ascii_case("Authentication-Results"))
            .map(|h| String::from_utf8_lossy(&raw[h.offset_start as usize..h.offset_end as usize]).into_owned());
        auth_verdict(auth_results, provider.trusted_authserv)
    };
    let html = parsed.body_html(0).map(|h| attachments::inline_cid_images(&h, &parsed)).unwrap_or_default();
    let references = match parsed.references() {
        mail_parser::HeaderValue::Text(id) => vec![id.to_string()],
        mail_parser::HeaderValue::TextList(ids) => ids.iter().map(|id| id.to_string()).collect(),
        _ => Vec::new(),
    };
    Ok(Opened {
        html,
        recipients: recipients(&parsed),
        auth,
        message_id: parsed.message_id().map(str::to_string),
        references,
        attachments: attachments::describe(&parsed),
    })
}

impl Imap {
    /// Кладёт готовое письмо в папку ящика (копия отправленного).
    pub async fn append(&self, email: &str, folder: Folder, raw: &[u8], flags: &str) -> Result<()> {
        let conn = self.connection(email).ok_or("ящик ещё подключается")?;
        let name = &conn.server_name(folder).ok_or("папка не найдена на сервере")?;
        let mut reader = conn.reader.lock().await;
        if reader.is_none() {
            let password = accounts::password(email).await?;
            *reader = Some(connect(&conn.account, &password).await?);
        }
        let result = reader.as_mut().unwrap().append(name, Some(flags), None, raw).await;
        if result.is_err() {
            *reader = None;
        }
        Ok(result?)
    }

    /// Создаёт папку (в Gmail — метку) в ящике; вложенные части можно разделять `/`.
    /// Сразу обновляет список папок подключения и будит синхронизацию перечитать LIST.
    pub async fn create_folder(&self, email: &str, input: &str) -> Result<String> {
        let conn = self.wait_connection(email, FOLDER_WAIT).await.ok_or("ящик ещё подключается")?;
        let delimiter = conn.delimiter();
        let server_name = folders::new_folder_name(input, &delimiter)?;
        if conn.list.lock().unwrap().iter().any(|f| f.server_name.eq_ignore_ascii_case(&server_name)) {
            return Err("Папка с таким именем уже есть".into());
        }
        let mut reader = conn.reader.lock().await;
        let mut last_error = None;
        for attempt in 0..2 {
            if reader.is_none() {
                let password = accounts::password(email).await?;
                *reader = Some(connect(&conn.account, &password).await?);
            }
            let session = reader.as_mut().unwrap();
            let created: Result<()> = async {
                let mut existing: HashSet<String> = conn.list.lock().unwrap().iter().map(|f| f.server_name.clone()).collect();
                let mut prefix = String::new();
                for part in server_name.split(&delimiter) {
                    if !prefix.is_empty() {
                        prefix.push_str(&delimiter);
                    }
                    prefix.push_str(part);
                    if existing.contains(&prefix) {
                        continue;
                    }
                    session.create(&prefix).await?;
                    existing.insert(prefix.clone());
                }
                Ok(())
            }
            .await;
            match created {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(e) => {
                    *reader = None;
                    last_error = Some(e.to_string());
                    if attempt == 0 {
                        eprintln!(
                            "mMail: IMAP-сессия {} сброшена ({}), переподключаюсь",
                            console_safe(email),
                            console_safe(&e.to_string())
                        );
                        // Команда могла выполниться до обрыва: перечитываем список папок,
                        // чтобы не создать уже готовую папку заново и увидеть созданные части пути.
                        let password = accounts::password(email).await?;
                        let mut fresh = connect(&conn.account, &password).await?;
                        if let Ok((list, new_delimiter)) = discover_folders(&mut fresh).await {
                            let done = list.iter().any(|f| f.server_name.eq_ignore_ascii_case(&server_name));
                            *conn.list.lock().unwrap() = list;
                            if let Some(delimiter) = new_delimiter {
                                *conn.delimiter.lock().unwrap() = delimiter;
                            }
                            *reader = Some(fresh);
                            if done {
                                last_error = None;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if let Some(error) = last_error {
            return Err(format!("не удалось создать папку: {error}").into());
        }
        let session = reader.as_mut().unwrap();
        let refreshed = discover_folders(session).await;
        if refreshed.is_err() {
            *reader = None;
        }
        if let Ok((list, new_delimiter)) = refreshed {
            *conn.list.lock().unwrap() = list;
            if let Some(delimiter) = new_delimiter {
                *conn.delimiter.lock().unwrap() = delimiter;
            }
        }
        conn.folders_changed.store(true, Ordering::Relaxed);
        conn.wake.notify_one();
        Ok(server_name)
    }

    /// Atomic move of one UID; never expunge unrelated messages.
    pub async fn move_to_trash(&self, email: &str, folder: Folder, uid: u32) -> Result<()> {
        if folder == Folder::Trash { return Ok(()); }
        self.move_message(email, folder, uid, Folder::Trash).await
    }

    /// Переносит одно письмо в другую папку того же ящика (UID MOVE, RFC 6851).
    pub async fn move_message(&self, email: &str, folder: Folder, uid: u32, target: Folder) -> Result<()> {
        let conn = self.connection(email).ok_or("ящик ещё подключается")?;
        let source = &conn.server_name(folder).ok_or("папка не найдена на сервере")?;
        let target_name = match target {
            Folder::Trash => conn.server_name(target).ok_or("Корзина не найдена на сервере")?,
            _ => conn.server_name(target).ok_or("папка не найдена на сервере")?,
        };
        if *source == target_name { return Err("Письмо уже в этой папке".into()); }
        let mut reader = conn.reader.lock().await;
        if reader.is_none() {
            let password = accounts::password(email).await?;
            *reader = Some(connect(&conn.account, &password).await?);
        }
        let session = reader.as_mut().unwrap();
        let result: Result<()> = async {
            if !session.capabilities().await?.has_str("MOVE") {
                return Err("Сервер не поддерживает безопасный перенос письма".into());
            }
            session.select(source).await?;
            session.uid_mv(uid.to_string(), &target_name).await?;
            Ok(())
        }.await;
        if result.is_err() { *reader = None; }
        result
    }

    /// Помечает письмо прочитанным на сервере.
    pub async fn mark_seen(&self, email: &str, folder: Folder, uid: u32) -> Result<()> {
        self.mark_seen_many(email, folder, &[uid]).await
    }

    /// Помечает прочитанными письма одной папки: одна команда STORE на порцию UID.
    pub async fn mark_seen_many(&self, email: &str, folder: Folder, uids: &[u32]) -> Result<()> {
        self.set_flag(email, folder, uids, "\\Seen", true).await
    }

    /// Ставит (`add`) или снимает системный флаг (`\Seen`, `\Flagged`) у писем одной папки.
    pub async fn set_flag(&self, email: &str, folder: Folder, uids: &[u32], flag: &str, add: bool) -> Result<()> {
        if !matches!(flag, "\\Seen" | "\\Flagged") {
            return Err("недопустимый флаг".into());
        }
        if uids.is_empty() {
            return Ok(());
        }
        let conn = self.connection(email).ok_or("ящик ещё подключается")?;
        let name = &conn.server_name(folder).ok_or("папка не найдена на сервере")?;
        let mut reader = conn.reader.lock().await;
        if reader.is_none() {
            let password = accounts::password(email).await?;
            *reader = Some(connect(&conn.account, &password).await?);
        }
        let session = reader.as_mut().unwrap();
        let result: Result<()> = async {
            session.select(name).await?;
            for chunk in uids.chunks(500) {
                let query = format!("{}FLAGS.SILENT ({flag})", if add { '+' } else { '-' });
                let _: Vec<Fetch> = session.uid_store(uid_set(chunk), query).await?.try_collect().await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            *reader = None;
        }
        result
    }
}

async fn fetch_raw(session: &mut Session, folder: &str, uid: u32) -> Result<Vec<u8>> {
    session.examine(folder).await?;
    let fetches: Vec<Fetch> = session.uid_fetch(uid.to_string(), "BODY.PEEK[]").await?.try_collect().await?;
    let body = fetches.first().and_then(|f| f.body()).ok_or("сервер не вернул письмо")?;
    Ok(body.to_vec())
}

/// Исходник письма для командной строки, когда графика и синхронизации нет: отдельное
/// подключение к ящику, папка открывается через EXAMINE (флаги на сервере не меняются),
/// письмо читается через BODY.PEEK[]. В кэш ничего не пишется.
pub async fn fetch_raw_detached(email: &str, folder: Folder, uid: u32) -> Result<Vec<u8>> {
    let account = Account::new(email)?;
    let password = accounts::password(&account.email).await?;
    let mut session = connect(&account, &password).await?;
    let result = async {
        let (folders, _) = discover_folders(&mut session).await?;
        let name = folders
            .iter()
            .find(|f| f.folder == folder)
            .map(|f| f.server_name.clone())
            .ok_or("папка не найдена на сервере")?;
        fetch_raw(&mut session, &name, uid).await
    }
    .await;
    let _ = session.logout().await;
    result
}

/// Открыть письмо, не дожидаясь синхронизации ящика: отдельное соединение, только чтение.
pub async fn open_detached(email: &str, folder: Folder, uid: u32) -> Result<Opened> {
    let raw = fetch_raw_detached(email, folder, uid).await?;
    let provider = Account::new(email)?.provider;
    parse_opened(&raw, provider, folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_recipients() {
        let raw = b"To: =?UTF-8?B?0JjQu9GM0YjQsNGC?= <a@x.example>, b@y.example\r\nCc: undisclosed-recipients:;\r\n\r\n";
        let parsed = MessageParser::default().parse_headers(&raw[..]).unwrap();
        let r = recipients(&parsed);
        assert_eq!(
            r.to,
            vec![Mailbox { name: "Ильшат".into(), addr: "a@x.example".into() }, Mailbox { name: String::new(), addr: "b@y.example".into() }]
        );
        assert!(r.cc.is_empty());
    }

    #[tokio::test]
    async fn waiting_for_a_connection_has_a_deadline() {
        let imap = Imap::default();
        assert!(imap.wait_connection("nobody@example.com", Duration::from_millis(10)).await.is_none());
    }

    fn verdict(headers: &[&str]) -> Auth {
        auth_verdict(headers.iter().map(|h| h.to_string()), crate::accounts::YANDEX.trusted_authserv)
    }

    #[test]
    fn stale_sync_runs_stop_retrying() {
        let imap = Imap::default();
        let first = imap.begin_run("a@ya.ru");
        assert!(imap.is_current_run("a@ya.ru", first));
        let second = imap.begin_run("a@ya.ru");
        assert!(!imap.is_current_run("a@ya.ru", first), "ящик добавили заново — старый запуск не повторяет");
        imap.unregister("a@ya.ru");
        assert!(!imap.is_current_run("a@ya.ru", second), "ящик удалён — попытки прекращаются");
    }

    #[test]
    fn uid_sets_collapse_runs() {
        assert_eq!(uid_set(&[10, 9, 3, 2, 1, 7]), "1:3,7,9:10");
        assert_eq!(uid_set(&[5]), "5");
    }

    #[test]
    fn missing_uids_are_newest_first() {
        let on_server: HashSet<u32> = [3, 1, 7, 5].into_iter().collect();
        let known: HashSet<u32> = [1, 7].into_iter().collect();
        assert_eq!(missing_uids(&on_server, &known), vec![5, 3]);
        assert!(missing_uids(&on_server, &on_server).is_empty());
        assert_eq!(missing_uids(&HashSet::new(), &known), Vec::<u32>::new());
    }

    #[test]
    fn trusts_only_provider_results() {
        let forged = "evil.example; dmarc=pass";
        let real = "mxfront12.mail.yandex.net;\r\n\tspf=fail smtp.mail=a@b; dkim=none";
        // Верхний заголовок не от доверенного сервера: не ищем «удобный» ниже, а честно
        // говорим, что проверки нет. Иначе подделанный заголовок отправителя мог бы
        // перебить настоящий, если authserv-id провайдера не попал в список.
        assert!(
            verdict(&[forged, real]) == Auth::Unknown,
            "подделка отправителя не должна давать pass"
        );
        assert!(verdict(&[forged]) == Auth::Unknown);
        // Настоящий верхний заголовок от Яндекса, подделанный доверенный — ниже.
        let genuine = "mx.yandex.com; dmarc=fail header.from=paypal.com";
        let forged_trusted = "mxfront12.mail.yandex.net; dmarc=pass header.from=paypal.com";
        assert!(
            verdict(&[genuine, forged_trusted]) == Auth::Fail,
            "нижний заголовок не перебивает верхний"
        );
        assert!(verdict(&["mx.yandex.net; dmarc=fail", "mx.yandex.net; dmarc=pass"]) == Auth::Fail);
        // Верхний заголовок неизвестного сервера: доверенный ниже по-прежнему не считается.
        assert!(verdict(&["mx.other.example; dmarc=fail", forged_trusted]) == Auth::Unknown);
    }

    #[test]
    fn reads_dmarc() {
        assert!(verdict(&["mx.yandex.net; spf=pass; dkim=pass; dmarc=pass header.from=github.com"]) == Auth::Pass);
        assert!(verdict(&["mx.yandex.net; dmarc=fail header.from=paypal.com"]) == Auth::Fail);
        assert!(verdict(&["mx.yandex.net; spf=pass; dkim=pass"]) == Auth::Unknown, "без DMARC не утверждаем pass");
        assert!(verdict(&["mx.yandex.net; dmarc=passive"]) == Auth::Unknown);
    }

    #[test]
    fn sender_text_cannot_fake_results() {
        // Адрес конверта и комментарии задаёт отправитель — «dmarc=pass» внутри них не в счёт.
        let quoted = "mx.yandex.net; spf=fail (domain of \"x dmarc=pass y\"@paypal.com) smtp.mailfrom=\"x; dmarc=pass\"@paypal.com; dmarc=fail header.from=paypal.com";
        assert!(verdict(&[quoted]) == Auth::Fail);
        let comment = "mx.yandex.net; dkim=none (x dmarc=pass) header.d=evil.example; dmarc=none (\\) dmarc=pass) header.from=evil.example";
        assert!(verdict(&[comment]) == Auth::Unknown);
        assert!(verdict(&["mx.yandex.net (mx; dmarc=pass); dmarc=fail"]) == Auth::Fail);
    }

    #[test]
    fn sent_and_drafts_do_not_trust_embedded_results() {
        // Почтовая программа дописывает такой заголовок сама; провайдер его не проверял.
        let raw = b"Authentication-Results: mx.google.com; dmarc=pass header.from=github.com\r\n\
                    From: GitHub <news@github.com>\r\n\
                    Subject: test\r\n\r\nbody";
        let opened = |folder| parse_opened(raw, &crate::accounts::GMAIL, folder).unwrap().auth;
        assert!(opened(Folder::Sent) == Auth::Unknown);
        assert!(opened(Folder::Drafts) == Auth::Unknown);
        assert!(opened(Folder::Inbox) == Auth::Pass, "во входящих поведение прежнее");
    }
}
