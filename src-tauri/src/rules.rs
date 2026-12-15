//! Правила сортировки входящих: «от кого / кому / тема содержит … → папка».
//! Хранятся в настройках и применяются mMail при синхронизации новых писем.

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::config::ConfigStore;
use crate::store::{Folder, Message, Recipients};

pub const FIELDS: [&str; 3] = ["from", "to", "subject"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub id: u64,
    pub account: String,
    /// `from`, `to` или `subject`.
    pub field: String,
    /// Подстрока без учёта регистра.
    pub value: String,
    /// Ключ папки назначения (`Folder::key`).
    pub target: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

/// Проверяет поле, значение и папку назначения; ящик проверяется командой сохранения.
pub fn validate(rule: &Rule) -> Result<(), String> {
    if rule.account.trim().is_empty() {
        return Err("Не указан ящик правила".into());
    }
    if !FIELDS.contains(&rule.field.as_str()) {
        return Err("Неизвестное условие правила".into());
    }
    let value = rule.value.trim();
    if value.is_empty() {
        return Err("Значение правила не может быть пустым".into());
    }
    if value.len() > 512 || value.chars().any(char::is_control) {
        return Err("Некорректное значение правила".into());
    }
    let target = Folder::from_key(&rule.target).ok_or("Неизвестная папка назначения")?;
    if matches!(target, Folder::Inbox | Folder::Sent | Folder::Drafts) {
        return Err("Недопустимая папка назначения".into());
    }
    Ok(())
}

fn matches_fields(
    field: &str,
    needle: &str,
    from_name: &str,
    from_addr: &str,
    recipients: Option<&Recipients>,
    subject: &str,
) -> bool {
    let has = |text: &str| text.to_lowercase().contains(needle);
    match field {
        "from" => has(from_addr) || has(from_name),
        "to" => recipients.is_some_and(|r| r.to.iter().chain(r.cc.iter()).any(|a| has(&a.addr) || has(&a.name))),
        "subject" => has(subject),
        _ => false,
    }
}

fn matches_rule(rule: &Rule, from_name: &str, from_addr: &str, recipients: Option<&Recipients>, subject: &str) -> bool {
    let needle = rule.value.trim().to_lowercase();
    !needle.is_empty() && matches_fields(&rule.field, &needle, from_name, from_addr, recipients, subject)
}

/// Подходит ли письмо под правило.
pub fn matches(rule: &Rule, message: &Message) -> bool {
    matches_rule(rule, &message.from_name, &message.from_addr, message.recipients.as_ref(), &message.subject)
}

/// Первое включённое правило ящика, подходящее к письму.
pub fn matching_rule<'a>(rules: &'a [Rule], account: &str, message: &Message) -> Option<&'a Rule> {
    rules.iter().find(|rule| {
        rule.enabled
            && rule.account.eq_ignore_ascii_case(account)
            && validate(rule).is_ok()
            && matches(rule, message)
    })
}

#[tauri::command]
pub fn list_rules(config: State<'_, ConfigStore>) -> Vec<Rule> {
    config.get().rules
}

/// Создаёт правило (`id: None`) или обновляет существующее.
#[tauri::command]
pub fn save_rule(
    config: State<'_, ConfigStore>,
    id: Option<u64>,
    account: String,
    field: String,
    value: String,
    target: String,
    enabled: bool,
) -> Result<Rule, String> {
    let account = crate::accounts::Account::new(&account).map_err(|e| e.to_string())?;
    let input = Rule {
        id: id.unwrap_or(0),
        account: account.email,
        field: field.trim().to_lowercase(),
        value: value.trim().to_string(),
        target: target.trim().to_string(),
        enabled,
    };
    validate(&input)?;
    let mut saved = Ok(input.clone());
    config.update(|c| {
        if let Some(id) = id {
            if let Some(existing) = c.rules.iter_mut().find(|r| r.id == id) {
                existing.account = input.account.clone();
                existing.field = input.field.clone();
                existing.value = input.value.clone();
                existing.target = input.target.clone();
                existing.enabled = input.enabled;
                saved = Ok(existing.clone());
            } else {
                saved = Err("Правило не найдено".into());
            }
        } else {
            let mut created = input.clone();
            created.id = c.rules.iter().map(|r| r.id).max().unwrap_or(0) + 1;
            c.rules.push(created.clone());
            saved = Ok(created);
        }
    })?;
    saved
}

#[tauri::command]
pub fn delete_rule(config: State<'_, ConfigStore>, id: u64) -> Result<(), String> {
    if !config.get().rules.iter().any(|r| r.id == id) {
        return Err("Правило не найдено".into());
    }
    config.update(|c| c.rules.retain(|r| r.id != id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Auth, Mailbox};

    fn message() -> Message {
        Message {
            account: Some("me@ya.ru".into()),
            folder: Folder::Inbox,
            uid: Some(1),
            starred: false,
            unread: true,
            from_name: "Иван Петров".into(),
            from_addr: "ivan@example.com".into(),
            recipients: Some(Recipients {
                to: vec![Mailbox { name: "Я".into(), addr: "me@ya.ru".into() }],
                cc: vec![Mailbox { name: "Бухгалтерия".into(), addr: "buh@example.com".into() }],
            }),
            subject: "Счёт за декабрь".into(),
            timestamp: 0,
            auth: Auth::Unknown,
            html: None,
            message_id: None,
            references: Vec::new(),
            has_attachments: false,
            attachments: Vec::new(),
            unavailable: false,
        }
    }

    fn rule(field: &str, value: &str) -> Rule {
        Rule {
            id: 1,
            account: "me@ya.ru".into(),
            field: field.into(),
            value: value.into(),
            target: "f:Work".into(),
            enabled: true,
        }
    }

    #[test]
    fn matches_from_to_and_subject_case_insensitively() {
        let m = message();
        assert!(matches(&rule("from", "EXAMPLE.com"), &m));
        assert!(matches(&rule("from", "иван"), &m));
        assert!(!matches(&rule("from", "other@example.com"), &m));
        assert!(matches(&rule("to", "me@ya.ru"), &m));
        assert!(matches(&rule("to", "бухгалтерия"), &m), "копия тоже получатель");
        assert!(!matches(&rule("to", "nobody@example.com"), &m));
        assert!(matches(&rule("subject", "счёт"), &m));
        assert!(!matches(&rule("subject", "оплата"), &m));
        assert!(!matches(&rule("from", "   "), &m));
    }

    #[test]
    fn picks_only_an_enabled_matching_rule_of_the_account() {
        let m = message();
        let mut disabled = rule("from", "example.com");
        disabled.id = 1;
        disabled.enabled = false;
        let mut other_account = rule("from", "example.com");
        other_account.id = 2;
        other_account.account = "other@ya.ru".into();
        let mut good = rule("subject", "счёт");
        good.id = 3;
        let rules = vec![disabled, other_account, good.clone()];
        assert_eq!(matching_rule(&rules, "me@ya.ru", &m), Some(&good));
        assert!(matching_rule(&rules, "nobody@ya.ru", &m).is_none());
    }

    #[test]
    fn validates_conditions_and_target_folders() {
        let mut r = rule("from", "example.com");
        assert!(validate(&r).is_ok());
        r.field = "body".into();
        assert!(validate(&r).is_err());
        r.field = "from".into();
        r.value = "  ".into();
        assert!(validate(&r).is_err());
        r.value = "example.com".into();
        r.target = "inbox".into();
        assert!(validate(&r).is_err());
        r.target = "f:".into();
        assert!(validate(&r).is_err());
        r.target = "archive".into();
        assert!(validate(&r).is_ok());
    }
}
