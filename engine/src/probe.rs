use std::time::Duration;

use reqwest::header::{
    HeaderMap, HeaderName, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
    RANGE,
};
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode};

use crate::filename::sanitize_filename;
use crate::model::MAX_CONNECTIONS;

#[derive(Debug)]
pub struct Probe {
    pub final_url: String,
    pub total_bytes: Option<u64>,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub filename: String,
}

pub fn http_client() -> Client {
    build_client(MAX_CONNECTIONS)
}

/// 不复用空闲连接。卡住重试和切出来的新段用它，避免拿到刚才那条变慢的连接。
pub fn fresh_http_client() -> Client {
    build_client(0)
}

fn build_client(idle_per_host: usize) -> Client {
    Client::builder()
        .redirect(Policy::limited(10))
        .connect_timeout(Duration::from_secs(15))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .use_rustls_tls()
        // 大文件分段下载用多条 HTTP/1.1 连接。HTTP/2 会把这些请求复用到同一条 TCP 上，速度上不去。
        .http1_only()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(idle_per_host)
        .build()
        .expect("构建 HTTP 客户端失败")
}

pub async fn probe(client: &Client, url: &str) -> Result<Probe, String> {
    let head = client.head(url).send().await;
    let (mut response, mut from_head) = match head {
        Ok(response) if rejected_head(response.status()) => (range_get(client, url).await?, false),
        Ok(response) => (response, true),
        Err(_) => (range_get(client, url).await?, false),
    };

    let mut status = response.status();
    // 有些签名链接拒绝 HEAD，原因写在随后的 GET 正文里。只再请求 1 个字节，避免把大文件读进来。
    if status.as_u16() >= 400 && from_head {
        response = range_get(client, url).await?;
        status = response.status();
        from_head = false;
    }
    if status.as_u16() >= 400 {
        let detail = short_error_text(response).await;
        return Err(server_status(status, &detail));
    }

    let headers = response.headers().clone();
    let mut final_url = response.url().to_string();
    let mut accept_ranges = accepts_ranges(status, &headers);
    let mut total_bytes = total_bytes(status, &headers);
    let etag = header_text(&headers, ETAG);
    if !from_head {
        discard_body(response).await?;
    }

    if from_head && !header_has_bytes(&headers) {
        let ranged = range_get(client, url).await?;
        let ranged_status = ranged.status();
        if ranged_status.as_u16() >= 400 {
            let detail = short_error_text(ranged).await;
            return Err(server_status(ranged_status, &detail));
        }
        let ranged_headers = ranged.headers().clone();
        final_url = ranged.url().to_string();
        if ranged_status == StatusCode::PARTIAL_CONTENT {
            accept_ranges = true;
            if let Some(total) = content_range_total(&ranged_headers) {
                total_bytes = Some(total);
            }
        } else if ranged_status == StatusCode::OK {
            accept_ranges = false;
        }
        discard_body(ranged).await?;
    }

    let filename = sanitize_filename(&raw_filename(&headers, &final_url));
    Ok(Probe {
        final_url,
        total_bytes,
        accept_ranges,
        etag,
        filename,
    })
}

fn rejected_head(status: StatusCode) -> bool {
    status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_IMPLEMENTED
}

fn server_status(status: StatusCode, detail: &str) -> String {
    if detail.is_empty() {
        format!("服务器返回 {}", status.as_u16())
    } else {
        format!("服务器返回 {}：{detail}", status.as_u16())
    }
}

async fn short_error_text(mut response: Response) -> String {
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while buf.len() < 256 {
        let rest = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rest.is_zero() {
            break;
        }
        let chunk = match tokio::time::timeout(rest, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            _ => break,
        };
        if chunk.is_empty() {
            continue;
        }
        let room = 256 - buf.len();
        let take = chunk.len().min(room);
        buf.extend_from_slice(&chunk[..take]);
    }
    let text = String::from_utf8_lossy(&buf);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.chars().any(|ch| ch.is_control()) {
        return String::new();
    }
    collapsed.chars().take(120).collect()
}

async fn range_get(client: &Client, url: &str) -> Result<Response, String> {
    client
        .get(url)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|err| format!("无法连接：{err}"))
}

async fn discard_body(mut response: Response) -> Result<(), String> {
    while response
        .chunk()
        .await
        .map_err(|err| format!("无法连接：{err}"))?
        .is_some()
    {}
    Ok(())
}

fn accepts_ranges(status: StatusCode, headers: &HeaderMap) -> bool {
    header_has_bytes(headers) || status == StatusCode::PARTIAL_CONTENT
}

fn header_has_bytes(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("bytes"))
}

fn total_bytes(status: StatusCode, headers: &HeaderMap) -> Option<u64> {
    let length = header_u64(headers, CONTENT_LENGTH);
    let range_total = content_range_total(headers);
    // 206 的 Content-Length 只是切片长度，文件总长在 Content-Range 的 / 后面。
    if status == StatusCode::PARTIAL_CONTENT {
        range_total.or(length)
    } else {
        length.or(range_total)
    }
}

fn content_range_total(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let rest = value.trim().strip_prefix("bytes ")?;
    let total = rest.split('/').nth(1)?.trim();
    total.parse().ok()
}

fn header_u64(headers: &HeaderMap, name: HeaderName) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

fn header_text(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn raw_filename(headers: &HeaderMap, url: &str) -> String {
    header_text(headers, CONTENT_DISPOSITION)
        .and_then(|value| disposition_filename(&value))
        .filter(|name| !name.is_empty())
        .or_else(|| url_filename(url))
        .unwrap_or_default()
}

fn disposition_filename(value: &str) -> Option<String> {
    filename_star(value).or_else(|| filename_quoted(value))
}

fn filename_star(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let key = "filename*=utf-8''";
    let index = lower.find(key)?;
    let encoded = value[index + key.len()..]
        .split(';')
        .next()?
        .trim()
        .trim_matches('"');
    if encoded.is_empty() {
        None
    } else {
        Some(percent_decode(encoded))
    }
}

fn filename_quoted(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let mut start = 0;
    while let Some(rel) = lower[start..].find("filename=") {
        let index = start + rel;
        let preceded_by_star = index > 0 && lower.as_bytes()[index - 1] == b'*';
        start = index + "filename=".len();
        if preceded_by_star {
            continue;
        }
        let rest = value[start..].trim_start();
        let name = if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"').unwrap_or(quoted.len());
            quoted[..end].to_string()
        } else {
            let end = rest.find(';').unwrap_or(rest.len());
            rest[..end].trim().to_string()
        };
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

fn url_filename(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    parsed
        .path_segments()?
        .rev()
        .find(|segment| !segment.is_empty())
        .map(str::to_string)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                decoded.push((hi << 4) | lo);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
