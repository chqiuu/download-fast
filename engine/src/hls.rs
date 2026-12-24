//! Native, deliberately small HLS (m3u8) provider.
//!
//! Scope: VOD media playlists, one selected variant from a master playlist,
//! optional fMP4 initialization segment, and clear or identity AES-128-CBC
//! segments. DRM, SAMPLE-AES, live playlists, byte-range playlists and
//! separate audio/subtitle renditions are rejected instead of producing a
//! broken file. Downloads are sequential and restart from the first segment
//! after pause/resume; the existing HTTP Range engine is untouched.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use futures_util::StreamExt;
use reqwest::header::HeaderMap;
use reqwest::StatusCode;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::ratelimit::{retry_delay, RateGate};

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

pub const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SEGMENT_BYTES: usize = 512 * 1024 * 1024;
const MAX_MASTER_DEPTH: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsError {
    /// Valid HLS feature which this best-effort provider intentionally does not implement.
    Unsupported(String),
    /// Malformed playlist, key or container.
    Invalid(String),
    Network(String),
    Http {
        status: u16,
        retryable: bool,
        message: String,
    },
    Disk(String),
    Cancelled,
}

impl HlsError {
    pub fn retryable(&self) -> bool {
        matches!(self, HlsError::Network(_))
            || matches!(
                self,
                HlsError::Http {
                    retryable: true,
                    ..
                }
            )
    }

    pub fn user_message(&self) -> String {
        match self {
            HlsError::Unsupported(msg) => format!("暂不支持此 HLS 流：{msg}"),
            HlsError::Invalid(msg) => format!("HLS 清单或媒体无效：{msg}"),
            HlsError::Network(msg) => format!("HLS 网络请求失败：{msg}"),
            HlsError::Http {
                status, message, ..
            } => format!("HLS 请求失败：{message}（HTTP {status}）"),
            HlsError::Disk(msg) => format!("HLS 磁盘写入失败：{msg}"),
            HlsError::Cancelled => "HLS 下载已取消".to_string(),
        }
    }

    fn http(status: StatusCode, context: &str) -> Self {
        Self::Http {
            status: status.as_u16(),
            retryable: status.is_server_error()
                || status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::REQUEST_TIMEOUT,
            message: format!("{context}返回 {status}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variant {
    pub uri: String,
    pub bandwidth: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentEncryption {
    None,
    Aes128 { uri: String, iv: [u8; 16] },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSegment {
    pub uri: String,
    pub encryption: SegmentEncryption,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPlaylist {
    pub segments: Vec<HlsSegment>,
    pub map: Option<String>,
    /// "mp4" for fMP4 (EXT-X-MAP) or "ts" for MPEG-TS/unknown.
    pub container: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playlist {
    Master { variants: Vec<Variant> },
    Media(MediaPlaylist),
}

#[derive(Debug, Clone)]
pub struct PreparedPlaylist {
    pub playlist_url: String,
    pub playlist: MediaPlaylist,
    pub selected_bandwidth: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct HlsProbe {
    pub filename: String,
    pub container: String,
    pub segments_total: u32,
    pub encrypted: bool,
    pub selected_bandwidth: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HlsProgress {
    pub segments_completed: u32,
    pub segments_total: u32,
    pub bytes_downloaded: u64,
    pub bytes_written: u64,
}

#[derive(Debug, Clone)]
pub struct HlsDownloadSummary {
    pub playlist_url: String,
    pub segments: u32,
    pub bytes_downloaded: u64,
    pub bytes_written: u64,
    pub encrypted_segments: u32,
}

#[derive(Clone, Default)]
pub struct HlsDownloadOptions {
    pub gates: Vec<Arc<RateGate>>,
    pub cancel: CancellationToken,
    pub max_retries: u32,
    pub retry_base: Duration,
    pub progress: Option<Arc<dyn Fn(HlsProgress) + Send + Sync>>,
}

fn parse_attributes(input: &str) -> Result<BTreeMap<String, String>, HlsError> {
    let mut attrs = BTreeMap::new();
    let mut chars = input.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(',')) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&ch) = chars.peek() {
            if ch == '=' {
                break;
            }
            if ch == ',' {
                return Err(HlsError::Invalid(format!("清单属性缺少等号：{input}")));
            }
            key.push(ch);
            chars.next();
        }
        if chars.next() != Some('=') {
            return Err(HlsError::Invalid(format!("清单属性缺少等号：{input}")));
        }
        let key = key.trim().to_string();
        if key.is_empty() {
            return Err(HlsError::Invalid("清单属性名为空".to_string()));
        }
        let mut value = String::new();
        if matches!(chars.peek(), Some('"')) {
            chars.next();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '"' {
                    closed = true;
                    break;
                }
                value.push(ch);
            }
            if !closed {
                return Err(HlsError::Invalid(format!("清单属性引号未闭合：{key}")));
            }
            // Only a comma or end-of-line may follow a quoted value.
            match chars.peek() {
                None | Some(',') => {
                    if matches!(chars.peek(), Some(',')) {
                        chars.next();
                    }
                }
                _ => {
                    return Err(HlsError::Invalid(format!(
                        "清单属性引号后存在意外字符：{key}"
                    )))
                }
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch == ',' {
                    chars.next();
                    break;
                }
                value.push(ch);
                chars.next();
            }
        }
        attrs.insert(key, value);
    }
    Ok(attrs)
}

fn resolve_uri(base: &str, reference: &str) -> Result<String, HlsError> {
    if reference.trim().is_empty() {
        return Err(HlsError::Invalid("播放列表引用了空 URI".to_string()));
    }
    let base = reqwest::Url::parse(base)
        .map_err(|err| HlsError::Invalid(format!("播放列表地址无效：{err}")))?;
    let joined = base
        .join(reference.trim())
        .map_err(|err| HlsError::Invalid(format!("无法解析相对 URI `{reference}`：{err}")))?;
    if joined.scheme() != "http" && joined.scheme() != "https" {
        return Err(HlsError::Unsupported(format!(
            "不安全的媒体 URI 协议：{}",
            joined.scheme()
        )));
    }
    Ok(joined.to_string())
}

fn parse_iv(raw: &str) -> Result<[u8; 16], HlsError> {
    let hex = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .ok_or_else(|| HlsError::Invalid("AES-128 IV 必须为 0x 前缀的十六进制数".into()))?;
    if hex.is_empty() || hex.len() > 32 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(HlsError::Invalid(
            "AES-128 IV 不是有效的 128 位十六进制数".into(),
        ));
    }
    let mut bytes = [0u8; 16];
    let padded = format!("{hex:0>32}");
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&padded[index * 2..index * 2 + 2], 16)
            .map_err(|_| HlsError::Invalid("AES-128 IV 无法解析".into()))?;
    }
    Ok(bytes)
}

#[derive(Debug, Clone)]
enum PendingEncryption {
    None,
    Aes128 { uri: String, iv: Option<[u8; 16]> },
}

/// Parse a master or media playlist. All URIs in the returned value are absolute.
pub fn parse_playlist(text: &str, base_url: &str) -> Result<Playlist, HlsError> {
    if text.len() > MAX_PLAYLIST_BYTES {
        return Err(HlsError::Unsupported("播放列表过大".to_string()));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err(HlsError::Invalid(
            "缺少 #EXTM3U 文件头，不是有效的 m3u8 播放列表".to_string(),
        ));
    }
    let lines: Vec<&str> = lines.collect();
    let mut variants: Vec<Variant> = Vec::new();
    let mut media_lines = false;
    let mut pending_bandwidth: Option<u64> = None;
    let mut saw_endlist = false;
    let mut pending_encryption = PendingEncryption::None;
    let mut media_sequence: u64 = 0;
    let mut map: Option<String> = None;
    let mut segments: Vec<HlsSegment> = Vec::new();
    let mut saw_extinf = false;
    for (line_index, line) in lines.iter().enumerate() {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let attrs = parse_attributes(rest)?;
            let bandwidth = attrs
                .get("BANDWIDTH")
                .ok_or_else(|| HlsError::Invalid("EXT-X-STREAM-INF 缺少 BANDWIDTH".into()))?
                .parse::<u64>()
                .map_err(|_| HlsError::Invalid("EXT-X-STREAM-INF 的 BANDWIDTH 无效".into()))?;
            pending_bandwidth = Some(bandwidth);
            continue;
        }
        if line.starts_with('#') {
            if let Some(value) = line.strip_prefix("#EXTINF:") {
                let duration = value.split(',').next().unwrap_or("").trim();
                if duration.parse::<f64>().map(|v| v.is_finite() && v >= 0.0) != Ok(true) {
                    return Err(HlsError::Invalid("EXTINF 时长无效".into()));
                }
                saw_extinf = true;
            } else if line.starts_with("#EXT-X-KEY:") {
                let attrs = parse_attributes(&line["#EXT-X-KEY:".len()..])?;
                let method = attrs
                    .get("METHOD")
                    .ok_or_else(|| HlsError::Unsupported("EXT-X-KEY 缺少 METHOD".into()))?;
                match method.as_str() {
                    "NONE" => pending_encryption = PendingEncryption::None,
                    "AES-128" => {
                        let key_format = attrs
                            .get("KEYFORMAT")
                            .map(String::as_str)
                            .unwrap_or("identity");
                        if key_format != "identity" {
                            return Err(HlsError::Unsupported(format!(
                                "加密密钥格式 {key_format} 不属于受支持的身份 AES-128"
                            )));
                        }
                        let uri = attrs.get("URI").ok_or_else(|| {
                            HlsError::Invalid("AES-128 EXT-X-KEY 缺少 URI".into())
                        })?;
                        let uri = resolve_uri(base_url, uri)?;
                        let iv = attrs.get("IV").map(|value| parse_iv(value)).transpose()?;
                        pending_encryption = PendingEncryption::Aes128 { uri, iv };
                    }
                    other => {
                        return Err(HlsError::Unsupported(format!(
                            "加密方式 {other}（仅支持明文与身份 AES-128）"
                        )))
                    }
                }
            } else if line.starts_with("#EXT-X-MAP:") {
                let attrs = parse_attributes(&line["#EXT-X-MAP:".len()..])?;
                if attrs.contains_key("BYTERANGE") {
                    return Err(HlsError::Unsupported(
                        "EXT-X-MAP 的 BYTERANGE 暂不支持".into(),
                    ));
                }
                let uri = attrs
                    .get("URI")
                    .ok_or_else(|| HlsError::Invalid("EXT-X-MAP 缺少 URI".into()))?;
                let resolved = resolve_uri(base_url, uri)?;
                if map.as_ref().is_some_and(|existing| existing != &resolved) {
                    return Err(HlsError::Unsupported(
                        "不支持中途切换 EXT-X-MAP 初始化段".into(),
                    ));
                }
                map = Some(resolved);
            } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = value
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| HlsError::Invalid("EXT-X-MEDIA-SEQUENCE 不是非负整数".into()))?;
            } else if line.starts_with("#EXT-X-BYTERANGE") {
                return Err(HlsError::Unsupported("EXT-X-BYTERANGE 分片暂不支持".into()));
            } else if line.starts_with("#EXT-X-GAP") {
                return Err(HlsError::Unsupported(
                    "清单包含缺失的 EXT-X-GAP 分片".into(),
                ));
            } else if line.starts_with("#EXT-X-I-FRAMES-ONLY") {
                return Err(HlsError::Unsupported(
                    "仅关键帧的 I-FRAME 播放列表暂不支持".into(),
                ));
            } else if line.starts_with("#EXT-X-PART:") || line.starts_with("#EXT-X-PRELOAD-HINT:") {
                return Err(HlsError::Unsupported(
                    "低延迟 HLS（LL-HLS）分片暂不支持".into(),
                ));
            } else if line == &"#EXT-X-ENDLIST" {
                saw_endlist = true;
            } else if line.starts_with("#EXT-X-SESSION-KEY:") {
                // Session keys are advisory; the media playlist's EXT-X-KEY is checked separately.
            }
            continue;
        }
        if let Some(bandwidth) = pending_bandwidth.take() {
            media_lines = true;
            variants.push(Variant {
                uri: resolve_uri(base_url, line)?,
                bandwidth,
            });
        } else if line.starts_with('#') {
            continue;
        } else {
            if !saw_extinf {
                return Err(HlsError::Invalid(format!(
                    "第 {} 行媒体分片前缺少 EXTINF",
                    line_index + 2
                )));
            }
            let uri = resolve_uri(base_url, line)?;
            let sequence = media_sequence.saturating_add(segments.len() as u64);
            let encryption = match &pending_encryption {
                PendingEncryption::None => SegmentEncryption::None,
                PendingEncryption::Aes128 { uri, iv } => {
                    let iv = iv.unwrap_or_else(|| {
                        let mut bytes = [0u8; 16];
                        bytes[8..].copy_from_slice(&sequence.to_be_bytes());
                        bytes
                    });
                    SegmentEncryption::Aes128 {
                        uri: uri.clone(),
                        iv,
                    }
                }
            };
            segments.push(HlsSegment { uri, encryption });
            saw_extinf = false;
        }
    }
    if pending_bandwidth.is_some() {
        return Err(HlsError::Invalid("主播放列表末尾缺少子播放列表 URI".into()));
    }
    if media_lines && !variants.is_empty() {
        return Ok(Playlist::Master { variants });
    }
    if segments.is_empty() {
        return Err(HlsError::Invalid("播放列表中没有媒体分片".into()));
    }
    if !saw_endlist {
        return Err(HlsError::Unsupported(
            "直播或尚未结束的播放列表（缺少 EXT-X-ENDLIST）".into(),
        ));
    }
    Ok(Playlist::Media(MediaPlaylist {
        segments,
        container: if map.is_some() { "mp4" } else { "ts" }.to_string(),
        map,
    }))
}

async fn send_get(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, HlsError> {
    let request = client.get(url).headers(headers.clone());
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(HlsError::Cancelled),
        result = tokio::time::timeout(Duration::from_secs(30), request.send()) => match result {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => return Err(HlsError::Network(err.to_string())),
            Err(_) => return Err(HlsError::Network("等待响应超时".to_string())),
        }
    };
    if !response.status().is_success() {
        return Err(HlsError::http(response.status(), "源站"));
    }
    Ok(response)
}

async fn fetch_limited(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    cancel: &CancellationToken,
    limit: usize,
    context: &str,
) -> Result<Vec<u8>, HlsError> {
    let response = send_get(client, url, headers, cancel).await?;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(HlsError::Unsupported(format!(
            "{context}超过允许的 {} MiB 上限",
            limit / (1024 * 1024)
        )));
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(HlsError::Cancelled),
            next = stream.next() => next,
        };
        match next {
            Some(Ok(chunk)) => {
                if bytes.len().saturating_add(chunk.len()) > limit {
                    return Err(HlsError::Unsupported(format!(
                        "{context}超过允许的 {} MiB 上限",
                        limit / (1024 * 1024)
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(err)) => return Err(HlsError::Network(err.to_string())),
            None => break,
        }
    }
    Ok(bytes)
}

async fn fetch_playlist_text(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    cancel: &CancellationToken,
) -> Result<String, HlsError> {
    let bytes = fetch_limited(client, url, headers, cancel, MAX_PLAYLIST_BYTES, "播放列表").await?;
    String::from_utf8(bytes)
        .map_err(|_| HlsError::Invalid("播放列表不是有效的 UTF-8 文本".to_string()))
}

/// Fetch and validate a playlist, following a master playlist to its highest-bandwidth variant.
pub async fn prepare_playlist(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    cancel: &CancellationToken,
) -> Result<PreparedPlaylist, HlsError> {
    let mut current = url.to_string();
    let mut selected_bandwidth = None;
    for depth in 0..=MAX_MASTER_DEPTH {
        let text = fetch_playlist_text(client, &current, headers, cancel).await?;
        match parse_playlist(&text, &current)? {
            Playlist::Media(playlist) => {
                return Ok(PreparedPlaylist {
                    playlist_url: current,
                    playlist,
                    selected_bandwidth,
                })
            }
            Playlist::Master { variants } => {
                if depth == MAX_MASTER_DEPTH {
                    return Err(HlsError::Invalid("主播放列表嵌套层数过深".into()));
                }
                let variant = variants
                    .into_iter()
                    .max_by_key(|variant| variant.bandwidth)
                    .ok_or_else(|| HlsError::Invalid("主播放列表没有变体".into()))?;
                selected_bandwidth = Some(variant.bandwidth);
                current = variant.uri;
            }
        }
    }
    Err(HlsError::Invalid("无法解析主播放列表".into()))
}

fn filename_from_url(url: &str, container: &str) -> String {
    let parsed = reqwest::Url::parse(url).ok();
    let stem = parsed
        .as_ref()
        .and_then(|url| url.path_segments())
        .and_then(|mut segments| segments.next_back())
        .filter(|name| !name.is_empty())
        .map(|name| {
            name.strip_suffix(".m3u8")
                .or_else(|| name.strip_suffix(".M3U8"))
                .unwrap_or(name)
                .to_string()
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "stream".to_string());
    let base = crate::filename::sanitize_filename(&stem);
    format!("{base}.{container}")
}

impl PreparedPlaylist {
    pub fn probe(&self) -> HlsProbe {
        let encrypted = self
            .playlist
            .segments
            .iter()
            .any(|segment| matches!(segment.encryption, SegmentEncryption::Aes128 { .. }));
        let fallback = if self.playlist.container == "mp4" {
            "stream.mp4"
        } else {
            "stream.ts"
        };
        let derived = filename_from_url(&self.playlist_url, &self.playlist.container);
        let filename = if derived == format!(".{}", self.playlist.container) {
            fallback.to_string()
        } else {
            derived
        };
        HlsProbe {
            filename,
            container: self.playlist.container.clone(),
            segments_total: self.playlist.segments.len().min(u32::MAX as usize) as u32,
            encrypted,
            selected_bandwidth: self.selected_bandwidth,
        }
    }
}

pub async fn probe_hls(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
) -> Result<(PreparedPlaylist, HlsProbe), HlsError> {
    let prepared = prepare_playlist(client, url, headers, &CancellationToken::new()).await?;
    let probe = prepared.probe();
    Ok((prepared, probe))
}

fn decrypt_aes128(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Result<Vec<u8>, HlsError> {
    let mut buffer = data.to_vec();
    let plain = Aes128CbcDec::new(key.into(), iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| HlsError::Invalid("AES-128 分片无法解密（密钥、IV 或填充无效）".into()))?;
    Ok(plain.to_vec())
}

async fn throttle(
    gates: &[Arc<RateGate>],
    bytes: usize,
    cancel: &CancellationToken,
) -> Result<(), HlsError> {
    if bytes == 0 || gates.is_empty() {
        return Ok(());
    }
    for gate in gates {
        if gate.has_limit() {
            gate.consume(bytes as u64, cancel)
                .await
                .map_err(|_| HlsError::Cancelled)?;
        }
    }
    Ok(())
}

async fn fetch_segment_with_retries(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    options: &HlsDownloadOptions,
    context: &str,
) -> Result<Vec<u8>, HlsError> {
    let mut attempt = 0u32;
    loop {
        match fetch_limited(
            client,
            url,
            headers,
            &options.cancel,
            MAX_SEGMENT_BYTES,
            context,
        )
        .await
        {
            Ok(bytes) => return Ok(bytes),
            Err(err) if err.retryable() && attempt < options.max_retries => {
                let delay = retry_delay(attempt, None, options.retry_base);
                attempt += 1;
                if !delay.is_zero() {
                    tokio::select! {
                        _ = options.cancel.cancelled() => return Err(HlsError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Download a prepared VOD playlist sequentially into `part_path`.
///
/// The file is created/truncated only after all playlists have parsed
/// successfully. A completed call flushes and fsyncs the file; callers own
/// the final atomic rename and conflict handling.
pub async fn download_hls_to_part(
    prepared: &PreparedPlaylist,
    part_path: &Path,
    client: &reqwest::Client,
    headers: &HeaderMap,
    options: &HlsDownloadOptions,
) -> Result<HlsDownloadSummary, HlsError> {
    let playlist = &prepared.playlist;
    let total = playlist.segments.len() as u32;
    let report = |progress: HlsProgress| {
        if let Some(callback) = &options.progress {
            callback(progress);
        }
    };
    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|err| HlsError::Disk(err.to_string()))?;
    let mut progress = HlsProgress {
        segments_completed: 0,
        segments_total: total,
        bytes_downloaded: 0,
        bytes_written: 0,
    };
    report(progress);
    if let Some(map_url) = &playlist.map {
        let init =
            fetch_segment_with_retries(client, map_url, headers, options, "初始化分片").await?;
        throttle(&options.gates, init.len(), &options.cancel).await?;
        file.write_all(&init)
            .await
            .map_err(|err| HlsError::Disk(err.to_string()))?;
        progress.bytes_downloaded += init.len() as u64;
        progress.bytes_written += init.len() as u64;
        report(progress);
    }
    let mut keys: HashMap<String, [u8; 16]> = HashMap::new();
    let mut encrypted_segments = 0u32;
    for (index, segment) in playlist.segments.iter().enumerate() {
        let encrypted = match &segment.encryption {
            SegmentEncryption::None => None,
            SegmentEncryption::Aes128 { uri, iv } => Some((uri, *iv)),
        };
        // Obtaining/validating a key before consuming bytes ensures unknown key
        // failures are clear rather than silently written as ciphertext.
        if let Some((key_uri, _)) = encrypted {
            if !keys.contains_key(key_uri) {
                let raw =
                    fetch_segment_with_retries(client, key_uri, headers, options, "AES-128 密钥")
                        .await?;
                let key: [u8; 16] = raw.as_slice().try_into().map_err(|_| {
                    HlsError::Invalid(format!(
                        "AES-128 密钥长度应为 16 字节，实际为 {} 字节",
                        raw.len()
                    ))
                })?;
                keys.insert(key_uri.clone(), key);
            }
        }
        let response = send_get(client, &segment.uri, headers, &options.cancel).await?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_SEGMENT_BYTES as u64)
        {
            return Err(HlsError::Unsupported(format!(
                "分片 {} 超过 512 MiB 上限",
                index + 1
            )));
        }
        let mut stream = response.bytes_stream();
        let mut encrypted_bytes = Vec::new();
        loop {
            let next = tokio::select! {
                biased;
                _ = options.cancel.cancelled() => return Err(HlsError::Cancelled),
                next = stream.next() => next,
            };
            match next {
                Some(Ok(chunk)) => {
                    if encrypted_bytes.len().saturating_add(chunk.len()) > MAX_SEGMENT_BYTES {
                        return Err(HlsError::Unsupported(format!(
                            "分片 {} 超过 512 MiB 上限",
                            index + 1
                        )));
                    }
                    throttle(&options.gates, chunk.len(), &options.cancel).await?;
                    progress.bytes_downloaded += chunk.len() as u64;
                    encrypted_bytes.extend_from_slice(&chunk);
                    report(progress);
                }
                Some(Err(err)) => return Err(HlsError::Network(err.to_string())),
                None => break,
            }
        }
        let plain = if let Some((key_uri, iv)) = encrypted {
            let key = keys
                .get(key_uri)
                .ok_or_else(|| HlsError::Invalid("AES-128 密钥缓存缺失".into()))?;
            encrypted_segments += 1;
            decrypt_aes128(&encrypted_bytes, key, &iv)?
        } else {
            encrypted_bytes
        };
        if plain.is_empty() {
            return Err(HlsError::Invalid(format!("分片 {} 内容为空", index + 1)));
        }
        file.write_all(&plain)
            .await
            .map_err(|err| HlsError::Disk(err.to_string()))?;
        progress.segments_completed = index as u32 + 1;
        progress.bytes_written += plain.len() as u64;
        report(progress);
    }
    file.flush()
        .await
        .map_err(|err| HlsError::Disk(err.to_string()))?;
    file.sync_all()
        .await
        .map_err(|err| HlsError::Disk(err.to_string()))?;
    Ok(HlsDownloadSummary {
        playlist_url: prepared.playlist_url.clone(),
        segments: total,
        bytes_downloaded: progress.bytes_downloaded,
        bytes_written: progress.bytes_written,
        encrypted_segments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_attributes_with_quoted_commas_and_colons() {
        let attrs = parse_attributes(
            "BANDWIDTH=1280000,CODECS=\"avc1.4d401f,mp4a.40.2\",RESOLUTION=1280x720,URI=\"https://k.example/key?a=1,2\"",
        )
        .unwrap();
        assert_eq!(attrs.get("BANDWIDTH").unwrap(), "1280000");
        assert_eq!(attrs.get("CODECS").unwrap(), "avc1.4d401f,mp4a.40.2");
        assert_eq!(attrs.get("URI").unwrap(), "https://k.example/key?a=1,2");
        assert!(parse_attributes("A=\"unterminated").is_err());
    }

    #[test]
    fn selects_highest_bandwidth_and_rejects_bad_media() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=640x360\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900,RESOLUTION=1920x1080\nhigh/index.m3u8\n";
        let parsed = parse_playlist(master, "https://cdn.test/path/master.m3u8").unwrap();
        let Playlist::Master { variants } = parsed else {
            panic!("应识别为主播放列表");
        };
        let best = variants.into_iter().max_by_key(|v| v.bandwidth).unwrap();
        assert_eq!(best.uri, "https://cdn.test/path/high/index.m3u8");
        assert!(
            parse_playlist("#EXTM3U\n#EXTINF:4,\nseg.ts\n", "https://cdn.test/a.m3u8").is_err()
        );
        assert!(parse_playlist("not a playlist", "https://cdn.test/a.m3u8").is_err());
        assert!(parse_playlist(
            "#EXTM3U\n#EXTINF:NaN,\nseg.ts\n#EXT-X-ENDLIST\n",
            "https://cdn.test/a.m3u8"
        )
        .is_err());
    }

    #[test]
    fn resolves_media_segments_map_and_encryption_sequence() {
        let text = "#EXTM3U\r\n#EXT-X-VERSION:7\r\n#EXT-X-MEDIA-SEQUENCE:9\r\n#EXT-X-MAP:URI=\"init.mp4\"\r\n#EXTINF:4.0,\r\n#EXT-X-KEY:METHOD=AES-128,URI=\"../key.bin\"\r\nseg0.m4s\r\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.test/k2\",IV=0x0000000000000000000000000000000A\r\n#EXTINF:4,\r\nseg1.m4s\r\n#EXT-X-ENDLIST\r\n";
        let Playlist::Media(media) =
            parse_playlist(text, "https://cdn.test/a/b/index.m3u8").unwrap()
        else {
            panic!("应为媒体播放列表");
        };
        assert_eq!(media.container, "mp4");
        assert_eq!(media.map.as_deref(), Some("https://cdn.test/a/b/init.mp4"));
        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].uri, "https://cdn.test/a/b/seg0.m4s");
        let first_iv = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9];
        assert_eq!(
            media.segments[0].encryption,
            SegmentEncryption::Aes128 {
                uri: "https://cdn.test/a/key.bin".into(),
                iv: first_iv
            }
        );
        let second_iv = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10];
        // Explicit IV overrides the sequence-derived value.
        assert!(matches!(
            &media.segments[1].encryption,
            SegmentEncryption::Aes128 { iv, .. } if iv == &second_iv
        ));
    }

    #[test]
    fn rejects_drm_unknown_methods_byteranges_live_and_gaps() {
        let base = "https://cdn.test/media.m3u8";
        let cases = [
            "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\",KEYFORMAT=\"com.apple.streamingkeydelivery\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-BYTERANGE:100@0\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXTINF:1,\na.ts\n",
            "#EXTM3U\n#EXT-X-GAP\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"10@0\"\n#EXTINF:1,\na.m4s\n#EXT-X-ENDLIST\n",
        ];
        for text in cases {
            assert!(parse_playlist(text, base).is_err(), "应拒绝：{text}");
        }
    }

    #[test]
    fn decrypts_aes128_pkcs7_with_sequence_iv() {
        use aes::cipher::{block_padding::Pkcs7 as Pad, BlockEncryptMut, KeyIvInit as EncryptInit};
        type Enc = cbc::Encryptor<aes::Aes128>;
        let key = [7u8; 16];
        let iv = [3u8; 16];
        let plain = b"dartline encrypted hls segment payload";
        let cipher = Enc::new((&key).into(), (&iv).into()).encrypt_padded_vec_mut::<Pad>(plain);
        assert_eq!(decrypt_aes128(&cipher, &key, &iv).unwrap(), plain);
        assert!(decrypt_aes128(&cipher[..cipher.len() - 1], &key, &iv).is_err());
    }

    #[test]
    fn derives_safe_filename_from_playlist_url() {
        let prepared = PreparedPlaylist {
            playlist_url: "https://cdn.test/VOD/%E8%A7%86%E9%A2%91.m3u8?token=secret".into(),
            playlist: MediaPlaylist {
                segments: vec![HlsSegment {
                    uri: "a.ts".into(),
                    encryption: SegmentEncryption::None,
                }],
                map: None,
                container: "ts".into(),
            },
            selected_bandwidth: None,
        };
        let probe = prepared.probe();
        assert!(probe.filename.ends_with(".ts"));
        assert!(!probe.filename.contains('/'));
        assert!(!probe.filename.contains('?'));
    }
}
