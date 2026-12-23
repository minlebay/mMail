//! Кэш писем на диске: SQLCipher (AES-256, шифруется весь файл, включая журнал WAL).
//! Ключ — 32 случайных байта в KWallet; без него файл не прочитать. Сервер остаётся
//! источником правды: потерянный ключ означает лишь, что кэш соберётся заново.

use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use zeroize::Zeroizing;

use crate::imap::Result;
use crate::store::{Auth, DraftAttachment, Folder, Message, Opened, Recipients, SavedDraft};

const SCHEMA_VERSION: i32 = 6;

pub struct Db(Mutex<Connection>);

impl Db {
    /// Открывает (или создаёт) базу. Если файл зашифрован другим ключом — он бесполезен, создаём заново.
    pub fn open(dir: &Path, key: &[u8; 32]) -> Result<Self> {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let path = dir.join("mail.db");
        let conn = match Self::connect(&path, key) {
            Ok(conn) => conn,
            Err(e) if path.exists() => {
                eprintln!("mMail: кэш не открывается этим ключом ({e}) — создаю заново");
                for suffix in ["", "-wal", "-shm"] {
                    let _ = fs::remove_file(format!("{}{suffix}", path.display()));
                }
                Self::connect(&path, key)?
            }
            Err(e) => return Err(e),
        };
        // Журналы -wal/-shm SQLite создаёт с правами самого файла базы; уже созданные — поправляем.
        for suffix in ["", "-wal", "-shm"] {
            let file = format!("{}{suffix}", path.display());
            if Path::new(&file).exists() {
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(Self(Mutex::new(conn)))
    }

    fn connect(path: &Path, key: &[u8; 32]) -> Result<Connection> {
        // Файл создаём сами с правами 0600, а не SQLite по umask (0644). O_NOFOLLOW:
        // подменённый symlink в каталоге данных не должен увести запись в чужой файл.
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let conn = Connection::open(path)?;
        let hex = Zeroizing::new(key.iter().map(|b| format!("{b:02x}")).collect::<String>());
        // Сырой ключ (x'…'), без PBKDF2: он и так случайный, а не пароль.
        conn.execute_batch(&Zeroizing::new(format!("PRAGMA key = \"x'{}'\";", hex.as_str())))?;
        // Неверный ключ обнаруживается при первом чтении.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
        // journal_size_limit: после checkpoint журнал ужимается, а не остаётся размером с самую большую запись.
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON; PRAGMA journal_size_limit = 67108864;")?;
        migrate(&conn)?;
        Ok(conn)
    }

    /// Заголовки писем без содержимого: тело читается с диска при открытии ([`Db::body`]),
    /// иначе весь кэш (сотни мегабайт) висел бы в памяти. Второе в паре — есть ли тело на диске.
    pub fn load(&self) -> Result<(Vec<(Message, bool)>, Vec<(String, Folder, u32)>)> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT account, folder, uid, unread, starred, from_name, from_addr, subject, timestamp, auth,
                    has_attachments, html IS NOT NULL, message_id, refs, attachments, unavailable, recipients FROM messages",
        )?;
        let messages = stmt
            .query_map([], |r| {
                let message = Message {
                    account: Some(r.get(0)?),
                    folder: folder_from(r.get(1)?),
                    uid: Some(r.get(2)?),
                    unread: r.get(3)?,
                    starred: r.get(4)?,
                    from_name: r.get(5)?,
                    from_addr: r.get(6)?,
                    subject: r.get(7)?,
                    timestamp: r.get(8)?,
                    auth: auth_from(&r.get::<_, String>(9)?),
                    has_attachments: r.get(10)?,
                    html: None,
                    message_id: r.get(12)?,
                    references: serde_json::from_str(&r.get::<_, String>(13)?).unwrap_or_default(),
                    attachments: serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or_default(),
                    unavailable: r.get(15)?,
                    // JSON; не JSON (строка имён из сборки 0.1.9) — неизвестно, дозапросим.
                    recipients: r.get::<_, Option<String>>(16)?.and_then(|j| serde_json::from_str(&j).ok()),
                };
                Ok((message, r.get(11)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = conn.prepare("SELECT account, folder, uidvalidity FROM folders")?;
        let validity = stmt
            .query_map([], |r| Ok((r.get(0)?, folder_from(r.get(1)?), r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((messages, validity))
    }

    /// Черновики из шифрованного кэша. Тела храним только здесь: их немного,
    /// а нужны они целиком при открытии окна письма.
    pub fn load_drafts(&self) -> Result<Vec<SavedDraft>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, from_addr, to_addr, cc, bcc, subject, body, html, mode, in_reply_to, refs, attachments, created_at, updated_at
             FROM drafts ORDER BY updated_at DESC, id DESC",
        )?;
        let drafts = stmt
            .query_map([], |r| {
                let id: i64 = r.get(0)?;
                Ok(SavedDraft {
                    id: u32::try_from(id).map_err(|_| rusqlite::Error::InvalidQuery)?,
                    from: r.get(1)?,
                    to: r.get(2)?,
                    cc: r.get(3)?,
                    bcc: r.get(4)?,
                    subject: r.get(5)?,
                    body: r.get(6)?,
                    html: r.get(7)?,
                    mode: r.get(8)?,
                    in_reply_to: r.get(9)?,
                    references: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
                    attachments: serde_json::from_str::<Vec<DraftAttachment>>(&r.get::<_, String>(11)?).unwrap_or_default(),
                    created_at: r.get(12)?,
                    updated_at: r.get(13)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(drafts)
    }

    pub fn insert_draft(&self, d: &SavedDraft) -> Result<u32> {
        let conn = self.0.lock().unwrap();
        conn.execute(
            "INSERT INTO drafts (from_addr, to_addr, cc, bcc, subject, body, html, mode, in_reply_to, refs, attachments, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                d.from,
                d.to,
                d.cc,
                d.bcc,
                d.subject,
                d.body,
                d.html,
                d.mode,
                d.in_reply_to,
                serde_json::to_string(&d.references)?,
                serde_json::to_string(&d.attachments)?,
                d.created_at,
                d.updated_at,
            ],
        )?;
        Ok(conn.last_insert_rowid() as u32)
    }

    pub fn update_draft(&self, d: &SavedDraft) -> Result<bool> {
        let changed = self.0.lock().unwrap().execute(
            "UPDATE drafts SET from_addr = ?2, to_addr = ?3, cc = ?4, bcc = ?5, subject = ?6, body = ?7,
                html = ?8, mode = ?9, in_reply_to = ?10, refs = ?11, attachments = ?12, updated_at = ?13
             WHERE id = ?1",
            params![
                d.id,
                d.from,
                d.to,
                d.cc,
                d.bcc,
                d.subject,
                d.body,
                d.html,
                d.mode,
                d.in_reply_to,
                serde_json::to_string(&d.references)?,
                serde_json::to_string(&d.attachments)?,
                d.updated_at,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_draft(&self, id: u32) -> Result<bool> {
        let changed = self.0.lock().unwrap().execute("DELETE FROM drafts WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    /// Новые письма; уже известные (тот же ящик, папка и UID) не трогаем — у них может быть загружено тело.
    pub fn insert(&self, messages: &[&Message]) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO messages (account, folder, uid, unread, starred, from_name, from_addr, subject,
                    timestamp, auth, has_attachments, html, message_id, refs, attachments, unavailable, recipients)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            )?;
            for m in messages {
                let (Some(account), Some(uid)) = (&m.account, m.uid) else { continue };
                stmt.execute(params![
                    account,
                    folder_to(m.folder),
                    uid,
                    m.unread,
                    m.starred,
                    m.from_name,
                    m.from_addr,
                    m.subject,
                    m.timestamp,
                    auth_to(m.auth),
                    m.has_attachments,
                    m.html,
                    m.message_id,
                    serde_json::to_string(&m.references)?,
                    serde_json::to_string(&m.attachments)?,
                    m.unavailable,
                    recipients_to(&m.recipients)?,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Заголовок, который сервер наконец отдал, — вместо заглушки (или с получателями).
    pub fn replace_headers(&self, m: &Message) -> Result<()> {
        let (Some(account), Some(uid)) = (&m.account, m.uid) else { return Ok(()) };
        self.0.lock().unwrap().execute(
            "UPDATE messages SET from_name = ?4, from_addr = ?5, subject = ?6, timestamp = ?7, has_attachments = ?8,
                unread = ?9, starred = ?10, unavailable = 0, recipients = ?11
             WHERE account = ?1 AND folder = ?2 AND uid = ?3",
            params![account, folder_to(m.folder), uid, m.from_name, m.from_addr, m.subject, m.timestamp, m.has_attachments, m.unread, m.starred, recipients_to(&m.recipients)?],
        )?;
        Ok(())
    }

    /// Флаги: `(uid, непрочитано, важное)`.
    pub fn set_flags(&self, account: &str, folder: Folder, flags: &[(u32, bool, bool)]) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE messages SET unread = ?4, starred = ?5 WHERE account = ?1 AND folder = ?2 AND uid = ?3")?;
            for &(uid, unread, starred) in flags {
                stmt.execute(params![account, folder_to(folder), uid, unread, starred])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_opened(&self, account: &str, folder: Folder, uid: u32, opened: &Opened) -> Result<()> {
        let changed = self.0.lock().unwrap().execute(
            "UPDATE messages SET html = ?4, auth = ?5, message_id = ?6, refs = ?7, attachments = ?8, has_attachments = ?9,
                recipients = ?10
             WHERE account = ?1 AND folder = ?2 AND uid = ?3",
            params![
                account,
                folder_to(folder),
                uid,
                opened.html,
                auth_to(opened.auth),
                opened.message_id,
                serde_json::to_string(&opened.references)?,
                serde_json::to_string(&opened.attachments)?,
                !opened.attachments.is_empty(),
                serde_json::to_string(&opened.recipients)?,
            ],
        )?;
        // UPDATE по несуществующей строке — не ошибка для SQLite, но тело тогда пропадёт
        // молча: в памяти оно не остаётся (store решает по Ok), а в кэше его нет.
        if changed == 0 {
            return Err(format!("письма {}:{} {uid} нет в кэше — тело не сохранено", account, folder.key()).into());
        }
        Ok(())
    }

    /// Стирает содержимое писем старше `cutoff` (или всех) и ужимает файл. Возвращает размер на диске.
    /// Содержимое письма из кэша (`None` — не скачано или стёрто по сроку хранения).
    pub fn body(&self, account: &str, folder: Folder, uid: u32) -> Result<Option<String>> {
        let conn = self.0.lock().unwrap();
        let html = conn
            .query_row(
                "SELECT html FROM messages WHERE account = ?1 AND folder = ?2 AND uid = ?3",
                params![account, folder_to(folder), uid],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(html.flatten())
    }

    /// Исходник письма (`None` — не скачан или стёрт по сроку хранения). Нужен, чтобы
    /// сохранить вложение, не скачивая всё письмо с сервера заново.
    pub fn raw(&self, account: &str, folder: Folder, uid: u32) -> Result<Option<Vec<u8>>> {
        let conn = self.0.lock().unwrap();
        let raw = conn
            .query_row(
                "SELECT raw FROM messages WHERE account = ?1 AND folder = ?2 AND uid = ?3",
                params![account, folder_to(folder), uid],
                |r| r.get::<_, Option<Vec<u8>>>(0),
            )
            .optional()?;
        Ok(raw.flatten())
    }

    /// Кладёт исходник письма рядом с телом: из него достаются вложения.
    pub fn set_raw(&self, account: &str, folder: Folder, uid: u32, raw: &[u8]) -> Result<()> {
        self.0.lock().unwrap().execute(
            "UPDATE messages SET raw = ?4 WHERE account = ?1 AND folder = ?2 AND uid = ?3",
            params![account, folder_to(folder), uid, raw],
        )?;
        Ok(())
    }

    pub fn clear_bodies(&self, cutoff: i64) -> Result<u64> {
        let conn = self.0.lock().unwrap();
        let cleared = conn.execute(
            "UPDATE messages SET html = NULL, raw = NULL WHERE (html IS NOT NULL OR raw IS NOT NULL) AND timestamp < ?1",
            [cutoff],
        )?;
        let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        // Очистка по сроку идёт при каждом запуске; если стирать нечего, базу не трогаем.
        if cleared > 0 || free > 0 {
            // Без сжатия SQLite лишь пометит страницы свободными, и файл не уменьшится.
            // Полный VACUUM строит копию базы в памяти (SQLCipher не пишет временные файлы
            // открытыми) — на гигабайтном кэше это гигабайт ОЗУ. Поэтому один раз переводим
            // базу в режим incremental, а дальше просто отдаём свободные страницы.
            let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
            if mode == 2 {
                conn.execute_batch("PRAGMA incremental_vacuum;")?;
            } else {
                conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
            }
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        Ok(self.size_of(&conn))
    }

    /// Сколько кэш занимает на диске (база и журнал).
    pub fn size(&self) -> u64 {
        self.size_of(&self.0.lock().unwrap())
    }

    fn size_of(&self, conn: &Connection) -> u64 {
        let Some(path) = conn.path() else { return 0 };
        ["", "-wal"].iter().filter_map(|suffix| fs::metadata(format!("{path}{suffix}")).ok()).map(|m| m.len()).sum()
    }

    /// Письма папки, которых больше нет на сервере.
    pub fn delete(&self, account: &str, folder: Folder, uids: &[u32]) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare("DELETE FROM messages WHERE account = ?1 AND folder = ?2 AND uid = ?3")?;
            for uid in uids {
                stmt.execute(params![account, folder_to(folder), uid])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// UIDVALIDITY сменился — прежние UID папки ничего не значат: очищаем её и запоминаем новый.
    pub fn reset_folder(&self, account: &str, folder: Folder, validity: u32) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE account = ?1 AND folder = ?2", params![account, folder_to(folder)])?;
        tx.execute(
            "INSERT OR REPLACE INTO folders (account, folder, uidvalidity) VALUES (?1, ?2, ?3)",
            params![account, folder_to(folder), validity],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_folder(&self, account: &str, folder: Folder) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE account = ?1 AND folder = ?2", params![account, folder_to(folder)])?;
        tx.execute("DELETE FROM folders WHERE account = ?1 AND folder = ?2", params![account, folder_to(folder)])?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_account(&self, account: &str) -> Result<()> {
        let conn = self.0.lock().unwrap();
        conn.execute("DELETE FROM messages WHERE account = ?1", [account])?;
        conn.execute("DELETE FROM folders WHERE account = ?1", [account])?;
        conn.execute("DELETE FROM drafts WHERE lower(from_addr) = lower(?1)", [account])?;
        Ok(())
    }

    #[cfg(test)]
    fn validity(&self, account: &str, folder: Folder) -> Option<u32> {
        use rusqlite::OptionalExtension;
        let conn = self.0.lock().unwrap();
        conn.query_row(
            "SELECT uidvalidity FROM folders WHERE account = ?1 AND folder = ?2",
            params![account, folder_to(folder)],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
    }
}

fn migrate(conn: &Connection) -> Result<()> {
    let mut version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    if version == 0 {
        create_schema(conn)?;
        return Ok(());
    }
    if version == 1 {
        // v2: папка — текстовый ключ (`inbox`, `f:<имя>`) вместо номера из четырёх стандартных.
        let to_key = "CASE folder WHEN 0 THEN 'inbox' WHEN 1 THEN 'sent' WHEN 2 THEN 'drafts' ELSE 'trash' END";
        conn.execute_batch(&format!(
            "BEGIN;
             UPDATE messages SET folder = {to_key} WHERE typeof(folder) = 'integer';
             UPDATE folders SET folder = {to_key} WHERE typeof(folder) = 'integer';
             PRAGMA user_version = 2;
             COMMIT;"
        ))?;
        version = 2;
    }
    if version == 2 {
        // v3: заглушки писем, чей заголовок сервер не отдал (Яндекс: NO [UNAVAILABLE]).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN unavailable INTEGER NOT NULL DEFAULT 0;
             PRAGMA user_version = 3;
             COMMIT;",
        )?;
        version = 3;
    }
    if version == 3 {
        // v4: получатели (NULL — письмо из кэша до v4; в отправленных дозапрашиваются).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN recipients TEXT;
             PRAGMA user_version = 4;
             COMMIT;",
        )?;
        version = 4;
    }
    if version == 4 {
        // v5: исходник письма — чтобы «Сохранить вложение» не скачивало письмо с сервера заново.
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE messages ADD COLUMN raw BLOB;
             PRAGMA user_version = 5;
             COMMIT;",
        )?;
        version = 5;
    }
    if version == 5 {
        // v6: черновики с полями письма, разметкой и вложениями, сохранёнными в приватном каталоге.
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE drafts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                from_addr TEXT NOT NULL,
                to_addr TEXT NOT NULL,
                cc TEXT NOT NULL,
                bcc TEXT NOT NULL,
                subject TEXT NOT NULL,
                body TEXT NOT NULL,
                html TEXT,
                mode TEXT NOT NULL,
                in_reply_to TEXT,
                refs TEXT NOT NULL,
                attachments TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
             );
             PRAGMA user_version = 6;
             COMMIT;",
        )?;
    }
    Ok(())
}

fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE messages (
            account TEXT NOT NULL,
            folder TEXT NOT NULL,
            uid INTEGER NOT NULL,
            unread INTEGER NOT NULL,
            starred INTEGER NOT NULL,
            from_name TEXT NOT NULL,
            from_addr TEXT NOT NULL,
            subject TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            auth TEXT NOT NULL,
            has_attachments INTEGER NOT NULL,
            html TEXT,
            message_id TEXT,
            refs TEXT NOT NULL,
            attachments TEXT NOT NULL,
            unavailable INTEGER NOT NULL DEFAULT 0,
            recipients TEXT,
            raw BLOB,
            PRIMARY KEY (account, folder, uid)
        ) WITHOUT ROWID;
        CREATE TABLE folders (
            account TEXT NOT NULL,
            folder TEXT NOT NULL,
            uidvalidity INTEGER NOT NULL,
            PRIMARY KEY (account, folder)
        ) WITHOUT ROWID;
        CREATE TABLE drafts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            from_addr TEXT NOT NULL,
            to_addr TEXT NOT NULL,
            cc TEXT NOT NULL,
            bcc TEXT NOT NULL,
            subject TEXT NOT NULL,
            body TEXT NOT NULL,
            html TEXT,
            mode TEXT NOT NULL,
            in_reply_to TEXT,
            refs TEXT NOT NULL,
            attachments TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        PRAGMA user_version = 6;",
    )?;
    Ok(())
}

fn recipients_to(r: &Option<Recipients>) -> serde_json::Result<Option<String>> {
    r.as_ref().map(serde_json::to_string).transpose()
}

fn folder_to(folder: Folder) -> String {
    folder.key()
}

fn folder_from(key: String) -> Folder {
    Folder::from_key(&key).unwrap_or(Folder::Inbox)
}

fn auth_to(auth: Auth) -> &'static str {
    match auth {
        Auth::Pass => "pass",
        Auth::Fail => "fail",
        Auth::Unknown => "unknown",
    }
}

fn auth_from(s: &str) -> Auth {
    match s {
        "pass" => Auth::Pass,
        "fail" => Auth::Fail,
        _ => Auth::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Mailbox;

    fn message(uid: u32) -> Message {
        Message {
            account: Some("me@ya.ru".into()),
            folder: Folder::Inbox,
            uid: Some(uid),
            starred: false,
            unread: true,
            from_name: "Секретный отправитель".into(),
            from_addr: "a@b.example".into(),
            subject: "Совершенно секретная тема".into(),
            timestamp: 1_700_000_000,
            auth: Auth::Unknown,
            html: None,
            message_id: None,
            references: Vec::new(),
            has_attachments: false,
            attachments: Vec::new(),
            unavailable: false,
            recipients: Some(Recipients { to: vec![Mailbox { name: "Получатель".into(), addr: "to@b.example".into() }], cc: Vec::new() }),
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mmail-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn file_is_encrypted_and_round_trips() {
        let dir = temp_dir("roundtrip");
        let key = [7u8; 32];
        let db = Db::open(&dir, &key).unwrap();
        db.insert(&[&message(1), &message(2)]).unwrap();
        db.set_flags("me@ya.ru", Folder::Inbox, &[(2, false, true)]).unwrap();
        db.reset_folder("me@ya.ru", Folder::Sent, 42).unwrap();
        drop(db);

        let bytes = fs::read(dir.join("mail.db")).unwrap();
        let wal = fs::read(dir.join("mail.db-wal")).unwrap_or_default();
        for haystack in [&bytes, &wal] {
            assert!(!haystack.windows(6).any(|w| w == b"SQLite"), "нет открытого заголовка SQLite");
            let needle = "секретная".as_bytes();
            assert!(!haystack.windows(needle.len()).any(|w| w == needle), "тема письма не видна на диске");
        }
        for file in ["mail.db", "mail.db-wal"] {
            let path = dir.join(file);
            if path.exists() {
                assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "{file}");
            }
        }

        let db = Db::open(&dir, &key).unwrap();
        let (messages, _) = db.load().unwrap();
        assert_eq!(messages.len(), 2);
        let second = &messages.iter().find(|(m, _)| m.uid == Some(2)).unwrap().0;
        assert!(!second.unread && second.starred);
        assert_eq!(db.validity("me@ya.ru", Folder::Sent), Some(42));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Тело, сохранённое GUI, должно сразу читаться отдельным read-only соединением —
    /// именно так его читает `mmail read`, не дожидаясь закрытия mMail.
    #[test]
    fn opened_body_is_visible_to_read_only_connection() {
        let dir = temp_dir("ro-reader");
        let key = [4u8; 32];
        let db = Db::open(&dir, &key).unwrap();
        db.insert(&[&message(1)]).unwrap();
        let opened = Opened {
            html: "<p>Тело письма</p>".into(),
            recipients: Recipients::default(),
            auth: Auth::Pass,
            message_id: Some("<id@b.example>".into()),
            references: Vec::new(),
            attachments: Vec::new(),
        };
        db.set_opened("me@ya.ru", Folder::Inbox, 1, &opened).unwrap();

        // Второе соединение, как headless.rs: READ_ONLY, WAL остаётся в работе у первого.
        let path = dir.join("mail.db");
        let ro = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        ro.execute_batch(&format!("PRAGMA key = \"x'{hex}'\";")).unwrap();
        ro.busy_timeout(std::time::Duration::from_secs(3)).unwrap();
        let html: Option<String> = ro
            .query_row("SELECT html FROM messages WHERE account = ?1 AND folder = ?2 AND uid = ?3", params!["me@ya.ru", "inbox", 1], |r| r.get(0))
            .unwrap();
        assert_eq!(html.as_deref(), Some("<p>Тело письма</p>"));
        drop(ro);
        let _ = fs::remove_dir_all(&dir);
    }

    /// UPDATE, не нашедший строку, — ошибка: иначе тело «сохранится» только в памяти
    /// и пропадёт при перезапуске, а в кэше останется NULL.
    #[test]
    fn saving_body_for_unknown_message_fails() {
        let dir = temp_dir("missing-row");
        let db = Db::open(&dir, &[6u8; 32]).unwrap();
        db.insert(&[&message(1)]).unwrap();
        let opened = Opened {
            html: "<p>Тело</p>".into(),
            recipients: Recipients::default(),
            auth: Auth::Unknown,
            message_id: None,
            references: Vec::new(),
            attachments: Vec::new(),
        };
        let err = db.set_opened("me@ya.ru", Folder::Inbox, 2, &opened).unwrap_err();
        assert!(err.to_string().contains("тело не сохранено"), "{err}");
        assert_eq!(db.body("me@ya.ru", Folder::Inbox, 2).unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clearing_keeps_headers_and_drops_old_bodies() {
        let dir = temp_dir("clear");
        let db = Db::open(&dir, &[3u8; 32]).unwrap();
        let mut old = message(1);
        old.html = Some("старое".into());
        let mut new = message(2);
        new.html = Some("новое".into());
        new.timestamp += 1000;
        db.insert(&[&old, &new]).unwrap();
        db.clear_bodies(old.timestamp + 1).unwrap();
        let (messages, _) = db.load().unwrap();
        assert_eq!(messages.len(), 2, "заголовки остаются");
        assert!(messages.iter().all(|(m, _)| m.html.is_none()), "тела в память не грузятся");
        let on_disk = |uid| messages.iter().find(|(m, _)| m.uid == Some(uid)).unwrap().1;
        assert!(!on_disk(1) && on_disk(2));
        assert_eq!(db.body("me@ya.ru", Folder::Inbox, 1).unwrap(), None);
        assert_eq!(db.body("me@ya.ru", Folder::Inbox, 2).unwrap().as_deref(), Some("новое"));
        let mode: i64 = db.0.lock().unwrap().query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 2, "после первой очистки база сжимается по частям");
        db.clear_bodies(0).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_numbered_folders_to_keys() {
        let dir = temp_dir("migrate");
        let key = [5u8; 32];
        fs::create_dir_all(&dir).unwrap();
        {
            // Кэш версии 1: папки — числа 0–3.
            let conn = Connection::open(dir.join("mail.db")).unwrap();
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            conn.execute_batch(&format!("PRAGMA key = \"x'{hex}'\";")).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (account TEXT NOT NULL, folder INTEGER NOT NULL, uid INTEGER NOT NULL,
                    unread INTEGER NOT NULL, starred INTEGER NOT NULL, from_name TEXT NOT NULL, from_addr TEXT NOT NULL,
                    subject TEXT NOT NULL, timestamp INTEGER NOT NULL, auth TEXT NOT NULL, has_attachments INTEGER NOT NULL,
                    html TEXT, message_id TEXT, refs TEXT NOT NULL, attachments TEXT NOT NULL,
                    PRIMARY KEY (account, folder, uid)) WITHOUT ROWID;
                 CREATE TABLE folders (account TEXT NOT NULL, folder INTEGER NOT NULL, uidvalidity INTEGER NOT NULL,
                    PRIMARY KEY (account, folder)) WITHOUT ROWID;
                 INSERT INTO messages VALUES ('me@ya.ru', 1, 7, 0, 0, 'a', 'a@b', 's', 1, 'unknown', 0, NULL, NULL, '[]', '[]');
                 INSERT INTO folders VALUES ('me@ya.ru', 3, 99);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let db = Db::open(&dir, &key).unwrap();
        let (messages, validity) = db.load().unwrap();
        assert_eq!(messages.len(), 1, "кэш не потерян");
        assert_eq!(messages[0].0.folder, Folder::Sent);
        assert_eq!(messages[0].0.recipients, None, "получатели старого кэша неизвестны — их дозапросят");
        assert_eq!(validity, vec![("me@ya.ru".to_string(), Folder::Trash, 99)]);
        db.insert(&[&Message { folder: Folder::other("Работа"), ..message(8) }]).unwrap();
        assert!(db.load().unwrap().0.iter().any(|(m, _)| m.folder == Folder::other("Работа") && m.recipients == message(8).recipients));
        // Миграция с версии 1 сразу создаёт и таблицу черновиков.
        assert!(db.load_drafts().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_key_starts_a_fresh_cache() {
        let dir = temp_dir("wrongkey");
        Db::open(&dir, &[1u8; 32]).unwrap().insert(&[&message(1)]).unwrap();
        let db = Db::open(&dir, &[2u8; 32]).unwrap();
        assert!(db.load().unwrap().0.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlinked_cache_does_not_overwrite_its_target() {
        let dir = temp_dir("symlink");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.txt");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("mail.db")).unwrap();

        let db = Db::open(&dir, &[7u8; 32]);
        assert_eq!(fs::read(&target).unwrap(), b"keep", "запись ушла по symlink");
        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }
}
