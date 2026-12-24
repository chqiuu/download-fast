//! User preferences shared by the desktop shell and the download engine.
//!
//! Settings are intentionally stored as a plain JSON file so users can inspect
//! or back them up. Unknown fields are tolerated for forward compatibility.
//! The desktop host owns the store; the engine only validates and normalises.

use std::fs;
use std::path::{Path, PathBuf};

use rand::distributions::{Alphanumeric, DistString};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};

const FORBIDDEN_HEADERS: &[&str] = &[
    "range",
    "if-range",
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
    "upgrade",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
];

/// What to do when the destination path already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictPolicy {
    /// Return a conflict and wait for an explicit decision from the caller.
    Ask,
    /// Create a non-conflicting sibling such as `file (1).zip`.
    Rename,
    /// Atomically replace the existing file when the download completes.
    Overwrite,
}

fn default_download_dir() -> String {
    dirs::download_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
        .to_string_lossy()
        .into_owned()
}

fn default_conflict_policy() -> ConflictPolicy {
    ConflictPolicy::Ask
}

fn default_max_active_tasks() -> u32 {
    2
}

fn default_max_connections() -> u32 {
    32
}

fn default_max_retries() -> u32 {
    5
}

fn default_auto_resume() -> bool {
    true
}

fn default_notify_on_complete() -> bool {
    true
}

fn default_theme() -> String {
    "system".into()
}

fn default_history_limit() -> u32 {
    200
}

fn default_close_to_tray() -> bool {
    true
}

fn default_bridge_enabled() -> bool {
    true
}

fn default_bridge_port() -> u32 {
    17860
}

fn default_bridge_token() -> String {
    Alphanumeric.sample_string(&mut rand::thread_rng(), 48)
}

/// Persisted application settings. Field defaults keep older settings files
/// readable when new preferences are introduced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub download_dir: String,
    pub conflict_policy: ConflictPolicy,
    pub max_active_tasks: u32,
    pub max_connections: u32,
    /// Bytes per second. Zero means unlimited.
    pub global_speed_limit_bps: u64,
    pub max_retries: u32,
    pub auto_resume_network: bool,
    /// Empty disables the explicit proxy.
    pub proxy_url: String,
    pub user_agent: String,
    pub cookie: String,
    pub request_headers: std::collections::BTreeMap<String, String>,
    pub notify_on_complete: bool,
    pub theme: String,
    pub history_limit: u32,
    pub close_to_tray: bool,
    pub check_updates_on_start: bool,
    pub bridge_enabled: bool,
    pub bridge_port: u32,
    pub bridge_token: String,
    /// Clipboard monitoring is opt-in because it reads the system clipboard.
    pub watch_clipboard: bool,
    pub autostart: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            download_dir: default_download_dir(),
            conflict_policy: default_conflict_policy(),
            max_active_tasks: default_max_active_tasks(),
            max_connections: default_max_connections(),
            global_speed_limit_bps: 0,
            max_retries: default_max_retries(),
            auto_resume_network: default_auto_resume(),
            proxy_url: String::new(),
            user_agent: String::new(),
            cookie: String::new(),
            request_headers: Default::default(),
            notify_on_complete: default_notify_on_complete(),
            theme: default_theme(),
            history_limit: default_history_limit(),
            close_to_tray: default_close_to_tray(),
            check_updates_on_start: false,
            bridge_enabled: default_bridge_enabled(),
            bridge_port: default_bridge_port(),
            bridge_token: default_bridge_token(),
            watch_clipboard: false,
            autostart: false,
        }
    }
}

impl AppSettings {
    /// Validate all user-controllable inputs before they are persisted or used.
    pub fn validate(&self) -> Result<(), String> {
        if self.download_dir.trim().is_empty() {
            return Err("下载目录不能为空".into());
        }
        if !(1..=16).contains(&self.max_active_tasks) {
            return Err("同时下载任务数必须在 1 到 16 之间".into());
        }
        if !(1..=32).contains(&self.max_connections) {
            return Err("单任务连接数必须在 1 到 32 之间".into());
        }
        if self.max_retries > 20 {
            return Err("最大重试次数必须在 0 到 20 之间".into());
        }
        if self.history_limit > 1000 {
            return Err("历史记录保留数量必须在 0 到 1000 之间".into());
        }
        if !(1024..=65535).contains(&self.bridge_port) {
            return Err("浏览器扩展端口必须在 1024 到 65535 之间".into());
        }
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            return Err("未知主题".into());
        }
        if self.bridge_token.len() < 16 {
            return Err("浏览器扩展令牌至少需要 16 个字符".into());
        }
        if !self.proxy_url.trim().is_empty() {
            validate_proxy(&self.proxy_url)?;
        }
        if !self.user_agent.trim().is_empty() {
            HeaderValue::from_str(&self.user_agent)
                .map_err(|_| "User-Agent 包含非法字符".to_string())?;
        }
        if !self.cookie.trim().is_empty() {
            HeaderValue::from_str(&self.cookie).map_err(|_| "Cookie 包含非法字符".to_string())?;
        }
        validate_header_map(self.request_headers.iter())?;
        Ok(())
    }

    pub fn download_path(&self) -> PathBuf {
        PathBuf::from(&self.download_dir)
    }
}

/// Validate an explicit HTTP(S)/SOCKS proxy URL. Missing ports use standard
/// defaults; credentials embedded in the URL are accepted by reqwest.
pub fn validate_proxy(proxy: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(proxy.trim()).map_err(|_| "代理地址格式无效".to_string())?;
    let scheme = url.scheme();
    if !matches!(scheme, "http" | "https" | "socks5" | "socks5h") {
        return Err("代理仅支持 http、https、socks5、socks5h".into());
    }
    if url.host_str().is_none() || url.port_or_known_default().is_none() {
        return Err("代理地址缺少主机或端口".into());
    }
    Ok(())
}

fn validate_header_map<'a>(
    headers: impl Iterator<Item = (&'a String, &'a String)>,
) -> Result<(), String> {
    for (name, value) in headers {
        let lower = name.trim().to_ascii_lowercase();
        let parsed_name = HeaderName::from_bytes(lower.as_bytes())
            .map_err(|_| format!("请求头名称无效：{name}"))?;
        if FORBIDDEN_HEADERS.contains(&parsed_name.as_str()) {
            return Err(format!("请求头 {name} 由下载引擎管理，不能手动设置"));
        }
        HeaderValue::from_str(value).map_err(|_| format!("请求头 {name} 的值无效"))?;
    }
    Ok(())
}

/// Combine global headers with per-task overrides. Task headers win by name
/// (case-insensitive); values are never logged by this function.
pub fn build_headers(
    global: &AppSettings,
    task: &std::collections::BTreeMap<String, String>,
) -> Result<HeaderMap, String> {
    validate_header_map(task.iter())?;
    let mut out = HeaderMap::new();
    let mut set = |name: &str, value: &str| -> Result<(), String> {
        if value.trim().is_empty() {
            return Ok(());
        }
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| "请求头名称无效".to_string())?;
        let value = HeaderValue::from_str(value).map_err(|_| "请求头的值无效".to_string())?;
        out.insert(name, value);
        Ok(())
    };
    for (name, value) in &global.request_headers {
        set(name.trim(), value)?;
    }
    set(USER_AGENT.as_str(), &global.user_agent)?;
    set(COOKIE.as_str(), &global.cookie)?;
    for (name, value) in task {
        set(name.trim(), value)?;
    }
    Ok(out)
}

/// Result of comparing the installed version with the latest GitHub release.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub html_url: String,
    pub notes: String,
    pub published_at: String,
    pub checked_with_proxy: bool,
}

/// Strip an optional leading `v` and parse a semantic version triple.
pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let raw = raw.trim().trim_start_matches(['v', 'V']);
    let core = raw.split(['-', '+']).next().unwrap_or(raw);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// An error while reading the settings file. Callers should keep using
/// defaults in the UI when loading fails, and must not silently write over an
/// unrelated valid file.
#[derive(Debug)]
pub enum StoreError {
    Io(String),
    Invalid(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) | StoreError::Invalid(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for StoreError {}

/// Small JSON-backed store with atomic replacement on save.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
    current: AppSettings,
    /// A readable message when an invalid file was moved aside.
    pub recovered_from: Option<String>,
}

impl SettingsStore {
    pub fn open(path: PathBuf) -> Result<Self, StoreError> {
        let (mut settings, recovered_from) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<AppSettings>(&bytes) {
                Ok(settings) => (settings, None),
                Err(error) => {
                    let backup = backup_path(&path);
                    if let Err(rename_error) = fs::rename(&path, &backup) {
                        return Err(StoreError::Invalid(format!(
                            "配置文件损坏（{error}），且无法备份：{rename_error}"
                        )));
                    }
                    (
                        AppSettings::default(),
                        Some(format!(
                            "配置文件无法解析（{error}），已备份到 {}",
                            backup.display()
                        )),
                    )
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (AppSettings::default(), None)
            }
            Err(error) => return Err(StoreError::Io(error.to_string())),
        };
        if settings.bridge_token.trim().is_empty() {
            settings.bridge_token = default_bridge_token();
        }
        settings.validate().map_err(StoreError::Invalid)?;
        let store = Self {
            path,
            current: settings,
            recovered_from,
        };
        // Persist first-run defaults so the generated bridge token is stable.
        store.save().map_err(|e| StoreError::Io(e.to_string()))?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> &AppSettings {
        &self.current
    }

    /// Atomically save a validated candidate. On any error the previous
    /// in-memory settings remain in effect.
    pub fn replace(&mut self, candidate: AppSettings) -> Result<AppSettings, StoreError> {
        candidate.validate().map_err(StoreError::Invalid)?;
        let previous = self.current.clone();
        self.current = candidate;
        if let Err(error) = self.save() {
            self.current = previous;
            return Err(StoreError::Io(error.to_string()));
        }
        Ok(self.current.clone())
    }

    fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.current)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, bytes)?;
        if let Err(error) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
        Ok(())
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("settings");
    path.with_file_name(format!("{name}.corrupt-{stamp}.bak"))
}
