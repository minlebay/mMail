//! Обновление mMail из GitHub Releases.
//!
//! Проверка идёт только в ядре; интерфейс читает состояние командой `update_status`,
//! а событие `update-changed` — лишь сигнал перечитать его. Приватный репозиторий
//! читается с токеном из `GITHUB_TOKEN`/`GH_TOKEN` или `gh auth token`; секрет не
//! сохраняется в конфиг и не попадает в логи. Пакет `.deb` скачивается только из
//! релиза фиксированного репозитория, сверяется по SHA-256 из GitHub API и
//! устанавливается через `pkexec apt-get install` после выхода приложения.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager, State};
use url::Url;
use zeroize::Zeroizing;

use crate::remote;

const REPO: &str = "minlebay/mMail";
const LATEST_URL: &str = "https://api.github.com/repos/minlebay/mMail/releases/latest";
/// GitHub отдаёт файл релиза редиректом на временный подписанный адрес.
const ASSET_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MAX_DEB_BYTES: u64 = 200 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
/// Автоматическая проверка обновлений — раз в полчаса.
pub const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);
const STARTUP_DELAY: Duration = Duration::from_secs(3);

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    current_version: String,
    latest_version: Option<String>,
    available: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct ReadyUpdate {
    version: String,
    url: String,
    size: u64,
    /// SHA-256 в нижнем регистре без префикса `sha256:`.
    digest: String,
}

pub struct UpdateState {
    status: Mutex<UpdateStatus>,
    ready: Mutex<Option<ReadyUpdate>>,
    installing: AtomicBool,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            status: Mutex::new(UpdateStatus {
                current_version: current_version().into(),
                latest_version: None,
                available: false,
            }),
            ready: Mutex::new(None),
            installing: AtomicBool::new(false),
        }
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u64, u64, u64);

fn parse_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version(major, minor, patch))
}

fn sha256_hex(digest: &str) -> Option<String> {
    let value = digest.trim();
    let hex = value
        .strip_prefix("sha256:")
        .or_else(|| value.strip_prefix("SHA256:"))?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hex.to_ascii_lowercase())
}

fn select_update(release: &Release, current: &str) -> Result<Option<ReadyUpdate>, String> {
    let latest = parse_version(&release.tag_name).ok_or("не удалось разобрать версию последнего релиза")?;
    let current_version = parse_version(current).ok_or("не удалось разобрать текущую версию")?;
    if latest <= current_version {
        return Ok(None);
    }
    let version = format!("{}.{}.{}", latest.0, latest.1, latest.2);
    let expected = format!("mMail_{version}_amd64.deb");
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == expected)
        .or_else(|| release.assets.iter().find(|asset| asset.name.ends_with(".deb")))
        .ok_or("в последнем релизе нет .deb-пакета")?;
    let expected_url = format!("https://api.github.com/repos/{REPO}/releases/assets/");
    if !asset.url.starts_with(&expected_url) {
        return Err("ссылка на .deb не из GitHub Releases".into());
    }
    if asset.size == 0 || asset.size > MAX_DEB_BYTES {
        return Err("недопустимый размер обновления".into());
    }
    let digest = asset
        .digest
        .as_deref()
        .and_then(sha256_hex)
        .ok_or("в последнем релизе нет SHA-256 для .deb")?;
    Ok(Some(ReadyUpdate {
        version,
        url: asset.url.clone(),
        size: asset.size,
        digest,
    }))
}

/// Токен только для чтения релизов. Сначала окружение, затем уже выполненный
/// `gh auth login`: так приложение работает и с приватным репозиторием без
/// хранения второй копии секрета на диске.
fn github_token() -> Option<Zeroizing<String>> {
    for key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(Zeroizing::new(value.to_string()));
            }
        }
    }
    let mut candidates = vec![PathBuf::from("gh")];
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join(".local/bin/gh"));
        candidates.push(home.join("bin/gh"));
    }
    candidates.push(PathBuf::from("/usr/local/bin/gh"));
    candidates.push(PathBuf::from("/usr/bin/gh"));
    for gh in candidates {
        let Ok(output) = Command::new(&gh)
            .args(["auth", "token"])
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !token.is_empty() {
            return Some(Zeroizing::new(token));
        }
    }
    None
}

fn github_get_json(url: &str, token: Option<&str>) -> Result<(u16, String), String> {
    let agent = remote::public_agent(Duration::from_secs(20), "mMail");
    let mut request = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "mMail");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let mut response = request
        .call()
        .map_err(|e| format!("GitHub недоступен: {e}"))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("GitHub вернул ошибку: {e}"))?;
    Ok((status, body))
}

fn fetch_latest() -> Result<Option<ReadyUpdate>, String> {
    let token = github_token();
    let mut response = github_get_json(LATEST_URL, token.as_ref().map(|t| t.as_str()))?;
    // Просроченный или ненужный токен не должен ломать проверку публичного репозитория.
    if matches!(response.0, 401 | 403) && token.is_some() {
        response = github_get_json(LATEST_URL, None)?;
    }
    let (status, body) = response;
    if status == 404 {
        return Err(if token.is_some() {
            "репозиторий обновлений недоступен — проверьте gh auth login или GITHUB_TOKEN".into()
        } else {
            "нет доступа к репозиторию обновлений — выполните gh auth login или задайте GITHUB_TOKEN".into()
        });
    }
    if status != 200 {
        return Err(format!("GitHub вернул HTTP {status}"));
    }
    let release: Release = serde_json::from_str(&body)
        .map_err(|_| "GitHub вернул неожиданный ответ о релизе".to_string())?;
    select_update(&release, current_version())
}

fn status_for(found: Option<ReadyUpdate>) -> (UpdateStatus, Option<ReadyUpdate>) {
    match found {
        Some(update) => (
            UpdateStatus {
                current_version: current_version().into(),
                latest_version: Some(update.version.clone()),
                available: true,
            },
            Some(update),
        ),
        None => (
            UpdateStatus {
                current_version: current_version().into(),
                latest_version: None,
                available: false,
            },
            None,
        ),
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn create_temp_dir() -> Result<PathBuf, String> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| e.to_string())?;
    let dir = std::env::temp_dir().join(format!("mmail-update-{}", hex(&random)));
    fs::create_dir(&dir).map_err(|e| format!("не удалось создать каталог обновления: {e}"))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn progress_percent(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    ((done.min(total) * 100) / total) as u8
}

fn download_into(
    url: &str,
    token: Option<&str>,
    path: &Path,
    asset: &ReadyUpdate,
    on_progress: &mut dyn FnMut(u8),
) -> Result<(), String> {
    let agent = remote::public_agent(Duration::from_secs(300), "mMail");
    let mut current = Url::parse(url).map_err(|_| "некорректная ссылка на обновление")?;
    for _ in 0..=MAX_REDIRECTS {
        if current.scheme() != "https" {
            return Err("обновление можно скачать только по HTTPS".into());
        }
        if current.port().is_some_and(|port| port != 443) {
            return Err("недопустимый порт в ссылке на обновление".into());
        }
        let host = current.host_str().unwrap_or_default();
        if !ASSET_HOSTS.contains(&host) {
            return Err("ссылка на обновление ведёт на чужой сайт".into());
        }
        let mut request = agent
            .get(current.as_str())
            .header("Accept", "application/octet-stream")
            .header("User-Agent", "mMail");
        // Заголовок с токеном отправляем только GitHub API, но не подписанному хранилищу.
        if host == "api.github.com" {
            if let Some(token) = token {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
        }
        let mut response = request
            .call()
            .map_err(|e| format!("не удалось скачать обновление: {e}"))?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .ok_or("GitHub не прислал адрес загрузки")?;
            current = current
                .join(location)
                .map_err(|_| "GitHub прислал некорректный адрес загрузки")?;
            continue;
        }
        if status != 200 {
            return Err(format!("не удалось скачать обновление: GitHub ответил HTTP {status}"));
        }
        let mut reader = response
            .body_mut()
            .with_config()
            .limit(MAX_DEB_BYTES + 1)
            .reader();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("не удалось создать файл обновления: {e}"))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut last_percent = u8::MAX;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|e| format!("ошибка загрузки обновления: {e}"))?;
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > MAX_DEB_BYTES {
                return Err("обновление больше допустимого размера".into());
            }
            file.write_all(&buffer[..read])
                .map_err(|e| format!("не удалось записать обновление: {e}"))?;
            hasher.update(&buffer[..read]);
            let percent = progress_percent(total, asset.size);
            if percent != last_percent {
                last_percent = percent;
                on_progress(percent);
            }
        }
        file.sync_all()
            .map_err(|e| format!("не удалось сохранить обновление: {e}"))?;
        if total != asset.size {
            return Err("размер скачанного обновления не совпадает с релизом".into());
        }
        let actual = hex(&hasher.finalize());
        if actual != asset.digest {
            return Err("контрольная сумма обновления не совпала".into());
        }
        return Ok(());
    }
    Err("слишком много перенаправлений при загрузке обновления".into())
}

fn download_and_prepare(
    asset: &ReadyUpdate,
    token: Option<&str>,
    on_progress: &mut dyn FnMut(u8),
) -> Result<(PathBuf, PathBuf), String> {
    let dir = create_temp_dir()?;
    let deb = dir.join(format!("mMail_{}_amd64.deb", asset.version));
    on_progress(0);
    match download_into(&asset.url, token, &deb, asset, on_progress) {
        Ok(()) => Ok((dir, deb)),
        Err(error) => {
            let _ = fs::remove_dir_all(&dir);
            Err(error)
        }
    }
}

fn find_tool(candidates: &[&str], missing: &str) -> Result<PathBuf, String> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .ok_or_else(|| missing.to_string())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn install_script(
    pid: u32,
    binary: &Path,
    deb: &Path,
    dir: &Path,
    pkexec: &Path,
    apt_get: &Path,
) -> String {
    format!(
        "#!/bin/sh\n\
         pid={pid}\n\
         bin={bin}\n\
         deb={deb}\n\
         dir={dir}\n\
         while kill -0 \"$pid\" 2>/dev/null; do sleep 0.2; done\n\
         sleep 0.4\n\
         if {pkexec} /usr/bin/env DEBIAN_FRONTEND=noninteractive {apt} install -y --no-install-recommends -o Dpkg::Lock::Timeout=60 \"$deb\" >/dev/null 2>&1; then\n\
         \x20 rm -rf \"$dir\"\n\
         \x20 exec \"$bin\"\n\
         fi\n\
         rm -rf \"$dir\"\n\
         if command -v notify-send >/dev/null 2>&1; then\n\
         \x20 notify-send 'mMail' 'Не удалось установить обновление' >/dev/null 2>&1 || true\n\
         fi\n\
         exec \"$bin\"\n",
        pid = pid,
        bin = shell_quote(&binary.to_string_lossy()),
        deb = shell_quote(&deb.to_string_lossy()),
        dir = shell_quote(&dir.to_string_lossy()),
        pkexec = shell_quote(&pkexec.to_string_lossy()),
        apt = shell_quote(&apt_get.to_string_lossy()),
    )
}

fn relaunch_binary() -> PathBuf {
    let installed = PathBuf::from("/usr/bin/mmail");
    if installed.is_file() {
        installed
    } else {
        std::env::current_exe().unwrap_or(installed)
    }
}

#[tauri::command]
pub fn update_status(state: State<'_, UpdateState>) -> UpdateStatus {
    state.status.lock().unwrap().clone()
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<UpdateStatus, String> {
    let found = tauri::async_runtime::spawn_blocking(fetch_latest)
        .await
        .map_err(|e| e.to_string())??;
    let (status, ready) = status_for(found);
    {
        let state = app.state::<UpdateState>();
        *state.status.lock().unwrap() = status.clone();
        *state.ready.lock().unwrap() = ready;
    }
    let _ = app.emit_to("main", "update-changed", ());
    Ok(status)
}

#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    let ready = {
        let state = app.state::<UpdateState>();
        if state.installing.swap(true, Ordering::SeqCst) {
            return Err("обновление уже устанавливается".into());
        }
        let available = state.status.lock().unwrap().available;
        let ready = state.ready.lock().unwrap().clone();
        if available {
            ready
        } else {
            None
        }
    };
    let result = async {
        let ready = match ready {
            Some(ready) => ready,
            None => {
                let found = tauri::async_runtime::spawn_blocking(fetch_latest)
                    .await
                    .map_err(|e| e.to_string())??;
                let (status, ready) = status_for(found);
                let ready = ready.ok_or("обновлений нет")?;
                let state = app.state::<UpdateState>();
                *state.status.lock().unwrap() = status;
                *state.ready.lock().unwrap() = Some(ready.clone());
                ready
            }
        };
        let pkexec = find_tool(&["/usr/bin/pkexec", "/bin/pkexec"], "не найден pkexec (polkit)")?;
        let apt_get = find_tool(&["/usr/bin/apt-get", "/bin/apt-get"], "не найден apt-get")?;
        let binary = relaunch_binary();
        let token = github_token();
        let app_progress = app.clone();
        let prepared = tauri::async_runtime::spawn_blocking(move || {
            let mut last_percent = u8::MAX;
            download_and_prepare(&ready, token.as_ref().map(|t| t.as_str()), &mut |percent| {
                if percent != last_percent {
                    last_percent = percent;
                    crate::tray::set_download_progress(&app_progress, Some(percent));
                }
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        let (dir, deb) = prepared;
        let script = install_script(std::process::id(), &binary, &deb, &dir, &pkexec, &apt_get);
        if let Err(error) = crate::attachments::write_private(&dir.join("install.sh"), script.as_bytes(), true) {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("не удалось подготовить установку: {error}"));
        }
        let mut command = Command::new("/bin/sh");
        command
            .arg(dir.join("install.sh"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.process_group(0);
        if let Err(error) = command.spawn() {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!("не удалось запустить установку: {error}"));
        }
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            handle.exit(0);
        });
        Ok(())
    }
    .await;
    if result.is_err() {
        crate::tray::set_download_progress(&app, None);
        app.state::<UpdateState>().installing.store(false, Ordering::SeqCst);
    }
    result
}

/// Пункт «Проверить обновления» в меню трея: проверить сейчас и показать результат.
pub fn check_from_tray(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        match check_update(app.clone()).await {
            Ok(status) if status.available => {
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || crate::tray::show_main(&handle));
            }
            Ok(status) => {
                let message = crate::i18n::text(&app, "Установлена последняя версия ({version})")
                    .replace("{version}", &status.current_version);
                crate::notify::info(&app, "mMail", &message);
            }
            Err(error) => crate::notify::info(&app, "mMail", &error),
        }
    });
}

/// Тихая проверка обновлений при запуске и раз в полчаса; ошибки сети не беспокоят пользователя.
pub async fn auto_check_loop(app: AppHandle) {
    tokio::time::sleep(STARTUP_DELAY).await;
    loop {
        if let Ok(Ok(found)) = tauri::async_runtime::spawn_blocking(fetch_latest).await {
            let changed = {
                let state = app.state::<UpdateState>();
                let (status, ready) = status_for(found);
                let mut current = state.status.lock().unwrap();
                let changed = current.latest_version != status.latest_version || current.available != status.available;
                *current = status;
                drop(current);
                *state.ready.lock().unwrap() = ready;
                changed
            };
            if changed {
                let _ = app.emit_to("main", "update-changed", ());
            }
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, name: &str, size: u64, digest: Option<&str>) -> Release {
        Release {
            tag_name: tag.into(),
            assets: vec![Asset {
                name: name.into(),
                url: format!("https://api.github.com/repos/{REPO}/releases/assets/42"),
                size,
                digest: digest.map(str::to_string),
            }],
        }
    }

    #[test]
    fn versions_compare_by_numbers_not_strings() {
        assert!(parse_version("v0.1.24") > parse_version("0.1.23"));
        assert!(parse_version("0.2.0") > parse_version("0.1.99"));
        assert_eq!(parse_version("v0.1.24-rc.1"), parse_version("0.1.24"));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.x.3"), None);
    }

    #[test]
    fn selects_newer_deb_with_verified_digest_only() {
        let digest = "sha256:".to_string() + &"AB".repeat(32);
        let found = select_update(&release("v0.1.24", "mMail_0.1.24_amd64.deb", 1234, Some(&digest)), "0.1.23")
            .unwrap()
            .expect("обновление есть");
        assert_eq!(found.version, "0.1.24");
        assert_eq!(found.digest, "ab".repeat(32));
        assert_eq!(found.size, 1234);

        assert!(select_update(&release("v0.1.23", "mMail_0.1.23_amd64.deb", 1234, Some(&digest)), "0.1.23")
            .unwrap()
            .is_none(), "та же версия — не обновление");
        assert!(select_update(&release("v0.1.24", "mMail_0.1.24_amd64.deb", 1234, None), "0.1.23").is_err());
        assert!(select_update(&release("v0.1.24", "mMail_0.1.24_amd64.deb", 1234, Some("md5:abc")), "0.1.23").is_err());
        assert!(select_update(&release("v0.1.24", "notes.txt", 10, Some(&digest)), "0.1.23").is_err());
        let mut bad = release("v0.1.24", "mMail_0.1.24_amd64.deb", 1234, Some(&digest));
        bad.assets[0].url = "https://evil.example/mMail.deb".into();
        assert!(select_update(&bad, "0.1.23").is_err(), "ссылка не из GitHub Releases");
    }

    #[test]
    fn download_progress_is_bounded_percent() {
        assert_eq!(progress_percent(0, 100), 0);
        assert_eq!(progress_percent(50, 100), 50);
        assert_eq!(progress_percent(100, 100), 100);
        assert_eq!(progress_percent(200, 100), 100);
        assert_eq!(progress_percent(1, 0), 0);
    }

    #[test]
    fn install_script_waits_for_exit_prompts_once_and_restarts() {
        let script = install_script(
            4321,
            Path::new("/usr/bin/mmail"),
            Path::new("/tmp/mmail-update-1/mMail_0.1.24_amd64.deb"),
            Path::new("/tmp/mmail-update-1"),
            Path::new("/usr/bin/pkexec"),
            Path::new("/usr/bin/apt-get"),
        );
        assert!(script.contains("pid=4321"));
        assert!(script.contains("kill -0 \"$pid\""));
        assert!(script.contains("pkexec"));
        assert!(script.contains("apt-get"));
        assert!(script.contains("install -y"));
        assert!(script.contains("exec \"$bin\""));
        assert!(script.contains("notify-send"));
        assert!(!script.contains("sudo"));
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}
