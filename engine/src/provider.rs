//! URL routing and the capability boundary for download providers.
//!
//! `http`/`https` downloads use the original multi-connection Range engine,
//! except VOD `.m3u8` URLs which use the native best-effort HLS provider.
//! Other protocol families are intentionally not advertised as supported. The
//! optional command-line tools below are only *detected* for diagnostics;
//! Dartline does not silently execute them or upload local media to them.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use reqwest::header::HeaderMap;
use serde::Serialize;

use crate::hls::{probe_hls, HlsError};
use crate::probe::probe_with_headers;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    HttpRange,
    Hls,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCapabilities {
    pub id: &'static str,
    pub protocol: &'static str,
    pub native: bool,
    pub multi_connection: bool,
    /// True when interruption can continue from already-written output bytes.
    pub resumable: bool,
    pub external_dependency: Option<&'static str>,
    pub boundary: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderProbe {
    pub provider: ProviderKind,
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub accept_ranges: Option<bool>,
    pub segments_total: Option<u32>,
}

pub struct ProviderRequest<'a> {
    pub client: &'a reqwest::Client,
    pub url: &'a str,
    pub headers: &'a HeaderMap,
}

/// Read-only provider interface for probing a URL before a task is created.
/// Download execution remains in the engine's scheduler so there is one source
/// of truth for persistence, rate limits, retries and completion handling.
#[async_trait]
pub trait DownloadProvider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn capabilities(&self) -> ProviderCapabilities;
    async fn probe(&self, request: ProviderRequest<'_>) -> Result<ProviderProbe, String>;
}

pub struct HttpRangeProvider;

#[async_trait]
impl DownloadProvider for HttpRangeProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::HttpRange
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            id: "http-range",
            protocol: "http/https",
            native: true,
            multi_connection: true,
            resumable: true,
            external_dependency: None,
            boundary: "HTTP Range 多连接下载与断点续传；不支持的服务端能力自动降级为单连接",
        }
    }

    async fn probe(&self, request: ProviderRequest<'_>) -> Result<ProviderProbe, String> {
        let found = probe_with_headers(request.client, request.url, request.headers).await?;
        Ok(ProviderProbe {
            provider: ProviderKind::HttpRange,
            filename: found.filename,
            total_bytes: found.total_bytes,
            accept_ranges: Some(found.accept_ranges),
            segments_total: None,
        })
    }
}

pub struct HlsProvider;

#[async_trait]
impl DownloadProvider for HlsProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Hls
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            id: "hls",
            protocol: "http/https VOD .m3u8",
            native: true,
            multi_connection: false,
            resumable: false,
            external_dependency: None,
            boundary: "原生顺序下载明文或身份 AES-128-CBC 的 VOD 分片；DRM/SAMPLE-AES/直播/LL-HLS/BYTERANGE/分离音轨明确拒绝；暂停或重启后从头开始",
        }
    }

    async fn probe(&self, request: ProviderRequest<'_>) -> Result<ProviderProbe, String> {
        let (_, probe) = probe_hls(request.client, request.url, request.headers)
            .await
            .map_err(|err: HlsError| err.user_message())?;
        Ok(ProviderProbe {
            provider: ProviderKind::Hls,
            filename: probe.filename,
            total_bytes: None,
            accept_ranges: Some(false),
            segments_total: Some(probe.segments_total),
        })
    }
}

/// Route only the protocols Dartline itself implements. Extension-based HLS
/// detection is deliberately conservative: a plain HTTP endpoint that merely
/// returns an m3u8 body is still treated as an ordinary file.
pub fn route_url(url: &str) -> Result<ProviderKind, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "下载地址格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("应用内原生下载暂不支持 {} 协议", parsed.scheme()));
    }
    if parsed.path().to_ascii_lowercase().ends_with(".m3u8") {
        Ok(ProviderKind::Hls)
    } else {
        Ok(ProviderKind::HttpRange)
    }
}

/// Capability metadata shared by the host and documentation. Tools are reported
/// as optional integration points, never as installed or executable providers.
pub fn registered_providers() -> Vec<ProviderCapabilities> {
    vec![HttpRangeProvider.capabilities(), HlsProvider.capabilities()]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalTool {
    pub name: &'static str,
    pub available: bool,
    pub path: Option<PathBuf>,
    pub purpose: &'static str,
    pub boundary: &'static str,
}

const EXTERNAL_TOOLS: [(&str, &str, &str); 3] = [
    (
        "ffmpeg",
        "可选：HLS 转封装/转码、DASH 与其他容器处理",
        "仅探测；当前未自动调用，不负责 DRM 或媒体合并",
    ),
    (
        "yt-dlp",
        "可选：站点提取、DASH 及需登录的网页视频",
        "仅探测；当前未自动调用，Cookie 与第三方站点策略由用户自行管理",
    ),
    (
        "aria2c",
        "可选：BT、Metalink、磁力链接等外部下载引擎",
        "仅探测；当前未自动调用或提供 JSON-RPC 调度",
    ),
];

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_paths(name: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates = [
        format!("{name}.exe"),
        format!("{name}.cmd"),
        format!("{name}.bat"),
    ];
    #[cfg(not(windows))]
    let candidates = [name.to_string()];
    paths
        .iter()
        .flat_map(|directory| candidates.iter().map(move |file| directory.join(file)))
        .find(|candidate| is_executable(candidate))
}

/// Probe PATH without launching anything. Missing tools are normal, not errors.
pub fn discover_external_tools() -> Vec<ExternalTool> {
    let paths: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    EXTERNAL_TOOLS
        .iter()
        .map(|(name, purpose, boundary)| {
            let path = find_in_paths(name, &paths);
            ExternalTool {
                name,
                available: path.is_some(),
                path,
                purpose,
                boundary,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_only_native_http_and_hls() {
        assert_eq!(
            route_url("https://example.test/file.zip?token=1").unwrap(),
            ProviderKind::HttpRange
        );
        assert_eq!(
            route_url("https://example.test/VOD/PLAY.M3U8?token=1").unwrap(),
            ProviderKind::Hls
        );
        assert!(route_url("magnet:?xt=urn:btih:abcdef").is_err());
        assert!(route_url("ftp://example.test/a.iso").is_err());
        assert!(route_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn capabilities_are_honest_about_limits() {
        let providers = registered_providers();
        assert_eq!(providers.len(), 2);
        let hls = providers
            .iter()
            .find(|provider| provider.id == "hls")
            .unwrap();
        assert!(hls.native && !hls.multi_connection && !hls.resumable);
        assert!(hls.boundary.contains("明确拒绝"));
        assert!(providers
            .iter()
            .all(|provider| provider.external_dependency.is_none()));
    }

    #[test]
    fn tool_detection_checks_real_executables_without_running_them() {
        let dir = std::env::temp_dir().join(format!("dartline-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("ffprobe");
        std::fs::write(&tool, b"#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(find_in_paths("ffprobe", &[dir.clone()]), Some(tool.clone()));
            let not_exec = dir.join("aria2c");
            std::fs::write(&not_exec, b"plain text").unwrap();
            assert_eq!(find_in_paths("aria2c", std::slice::from_ref(&dir)), None);
        }
        let detected = discover_external_tools();
        assert_eq!(detected.len(), 3);
        assert!(detected
            .iter()
            .all(|entry| entry.boundary.contains("仅探测")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
