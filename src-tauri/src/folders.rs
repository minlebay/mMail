//! Папки ящика на сервере: какие синхронизировать, как называть в дереве.

use async_imap::types::{Name, NameAttribute};
use base64::Engine;

use crate::store::Folder;

/// Папка на сервере: роль или имя, имя для команд IMAP и имя для людей.
#[derive(Clone)]
pub struct ServerFolder {
    pub folder: Folder,
    pub server_name: String,
    pub display: String,
}

/// Роль папки по атрибутам LIST; `None` — папку не показываем и не синхронизируем.
pub fn classify(name: &Name) -> Option<Folder> {
    let attributes = name.attributes();
    let has = |wanted: &NameAttribute| attributes.iter().any(|a| a == wanted);
    // \All (Gmail «Вся почта»), \Flagged и \Important — повторяют письма других папок:
    // синхронизировать их — качать всё дважды. «Важные» у нас и так есть по флагу.
    if has(&NameAttribute::NoSelect) || has(&NameAttribute::All) || has(&NameAttribute::Flagged) {
        return None;
    }
    if attributes.iter().any(|a| matches!(a, NameAttribute::Extension(e) if e.eq_ignore_ascii_case("\\NonExistent") || e.eq_ignore_ascii_case("\\Important"))) {
        return None;
    }
    if name.name().eq_ignore_ascii_case("INBOX") {
        return Some(Folder::Inbox);
    }
    Some(attributes.iter().find_map(|a| match a {
        NameAttribute::Sent => Some(Folder::Sent),
        NameAttribute::Drafts => Some(Folder::Drafts),
        NameAttribute::Trash => Some(Folder::Trash),
        NameAttribute::Junk => Some(Folder::Junk),
        NameAttribute::Archive => Some(Folder::Archive),
        _ => None,
    }).unwrap_or_else(|| Folder::other(name.name())))
}

/// Имя для дерева: декодированное, с вложенностью через « / ».
pub fn display_name(server_name: &str, delimiter: Option<&str>) -> String {
    let decoded = decode_mutf7(server_name);
    match delimiter.filter(|d| !d.is_empty()) {
        Some(d) => decoded.split(d).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" / "),
        None => decoded,
    }
}

/// Название стандартной папки (ключ каталога переводов); `None` у своих папок.
pub fn special_name(folder: Folder) -> Option<&'static str> {
    Some(match folder {
        Folder::Inbox => "Входящие",
        Folder::Sent => "Отправленные",
        Folder::Drafts => "Черновики",
        Folder::Junk => "Спам",
        Folder::Trash => "Корзина",
        Folder::Archive => "Архив",
        Folder::Other(_) => return None,
    })
}

/// Порядок в дереве и при синхронизации: стандартные папки первыми, остальные по имени.
pub fn rank(folder: Folder) -> u8 {
    match folder {
        Folder::Inbox => 0,
        Folder::Sent => 1,
        Folder::Drafts => 2,
        Folder::Junk => 3,
        Folder::Trash => 4,
        Folder::Archive => 5,
        Folder::Other(_) => 6,
    }
}

/// Кодирует имя папки в «modified UTF-7» (RFC 3501, 5.1.3): не-ASCII символы — в base64
/// от UTF-16BE с `,` вместо `/`, `&` — как `&-`. Обратное к [`decode_mutf7`].
pub fn encode_mutf7(name: &str) -> String {
    fn flush(buf: &mut Vec<u16>, out: &mut String) {
        if buf.is_empty() {
            return;
        }
        let mut bytes = Vec::with_capacity(buf.len() * 2);
        for unit in buf.drain(..) {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        out.push('&');
        out.push_str(&base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes).replace('/', ","));
        out.push('-');
    }

    let mut out = String::with_capacity(name.len());
    let mut buf = Vec::new();
    for c in name.chars() {
        if c == '&' {
            flush(&mut buf, &mut out);
            out.push_str("&-");
        } else if (' '..='~').contains(&c) {
            flush(&mut buf, &mut out);
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            buf.extend_from_slice(c.encode_utf16(&mut units));
        }
    }
    flush(&mut buf, &mut out);
    out
}

/// Имя новой папки для IMAP из введённого человеком пути: части можно разделять `/`
/// или разделителем сервера, пробелы по краям убираются, каждая часть кодируется
/// в modified UTF-7. Пустые части и `INBOX` запрещены.
pub fn new_folder_name(input: &str, delimiter: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Имя папки не может быть пустым".into());
    }
    let delimiter = if delimiter.is_empty() { "/" } else { delimiter };
    let mut parts = Vec::new();
    for chunk in input.split('/') {
        let chunks: Vec<&str> = if delimiter != "/" { chunk.split(delimiter).collect() } else { vec![chunk] };
        for raw in chunks {
            let part = raw.trim();
            if part.is_empty() {
                return Err("Имя папки не должно содержать пустых частей".into());
            }
            if part.chars().any(char::is_control) {
                return Err("Имя папки содержит недопустимые символы".into());
            }
            if part.len() > 255 {
                return Err("Слишком длинное имя папки".into());
            }
            parts.push(part);
        }
    }
    if parts[0].eq_ignore_ascii_case("INBOX") || parts[0].eq_ignore_ascii_case("[Gmail]") {
        return Err("Нельзя создать папку INBOX".into());
    }
    let name = parts.iter().map(|part| encode_mutf7(part)).collect::<Vec<_>>().join(delimiter);
    if name.len() > 1024 {
        return Err("Слишком длинное имя папки".into());
    }
    Ok(name)
}

/// Имена папок IMAP — «modified UTF-7» (RFC 3501, 5.1.3): `&` открывает base64 от UTF-16BE,
/// с `,` вместо `/`; `&-` — сам амперсанд. Битые последовательности оставляем как есть.
pub fn decode_mutf7(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let encoded = &after[..end];
        if encoded.is_empty() {
            out.push('&');
        } else {
            let decoded = base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(encoded.replace(',', "/"))
                .ok()
                .filter(|bytes| bytes.len() % 2 == 0)
                .and_then(|bytes| {
                    let units: Vec<u16> = bytes.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    String::from_utf16(&units).ok()
                });
            match decoded {
                Some(text) => out.push_str(&text),
                None => out.push_str(&rest[start..start + 1 + end + 1]),
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_modified_utf7() {
        assert_eq!(decode_mutf7("INBOX"), "INBOX");
        assert_eq!(decode_mutf7("&BB4EQgQ,BEAEMAQyBDsENQQ9BD0ESwQ1-"), "Отправленные");
        assert_eq!(decode_mutf7("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_mutf7("&BCAEMAQxBD4EQgQw-/2026"), "Работа/2026");
        assert_eq!(decode_mutf7("broken&@@@-"), "broken&@@@-");
    }

    #[test]
    fn nested_names_use_the_server_delimiter() {
        assert_eq!(display_name("Work|Projects", Some("|")), "Work / Projects");
        assert_eq!(display_name("[Gmail]/Spam", Some("/")), "[Gmail] / Spam");
    }

    #[test]
    fn encodes_modified_utf7_and_round_trips() {
        for name in ["INBOX", "Работа", "Работа/2026", "Tom & Jerry", "Проекты 🚀", "a&b-в"] {
            assert_eq!(decode_mutf7(&encode_mutf7(name)), name, "{name}");
        }
        assert_eq!(encode_mutf7("Tom & Jerry"), "Tom &- Jerry");
        assert_eq!(encode_mutf7("Работа"), "&BCAEMAQxBD4EQgQw-");
    }

    #[test]
    fn builds_creation_names_for_different_folder_delimiters() {
        let name = new_folder_name(" Работа / 2026 ", "/").unwrap();
        assert_eq!(decode_mutf7(&name), "Работа/2026");
        let yandex = new_folder_name("Работа/Проекты", "|").unwrap();
        assert_eq!(yandex, format!("{}|{}", encode_mutf7("Работа"), encode_mutf7("Проекты")));
        assert!(new_folder_name("", "/").is_err());
        assert!(new_folder_name("Работа//Проекты", "/").is_err());
        assert!(new_folder_name("INBOX", "/").is_err());
        assert!(new_folder_name("Работа\n2026", "/").is_err());
    }
}
