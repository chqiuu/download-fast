use std::time::Duration;

use reqwest::header::{
    HeaderMap, HeaderName, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE,
    LAST_MODIFIED, RANGE,
};
use reqwest::redirect::Policy;
use reqwest::{Client, Proxy, Response, StatusCode};

use crate::filename::sanitize_filename;
use crate::model::{Validator, MAX_CONNECTIONS};

#[derive(Debug)]
pub struct Probe {
    pub final_url: String,
    pub total_bytes: Option<u64>,
    pub accept_ranges: bool,
    pub validator: Validator,
    pub filename: String,
}

pub fn http_client() -> Client {
    build_client(MAX_CONNECTIONS, None, &HeaderMap::new())
}

/// 不复用空闲连接。卡住重试和切出来的新段用它，避免拿到刚才那条变慢的连接。
pub fn fresh_http_client() -> Client {
    build_client(0, None, &HeaderMap::new())
}

/// Build a client with an optional explicit proxy and default headers. When
/// `proxy` is `None`/empty, environment proxies are ignored so behaviour is
/// predictable and loopback requests never accidentally pass through a proxy.
pub fn configured_client(proxy: Option<&str>, headers: &HeaderMap, idle_per_host: usize) -> Client {
    build_client(idle_per_host, proxy, headers)
}

fn build_client(idle_per_host: usize, proxy: Option<&str>, headers: &HeaderMap) -> Client {
    let mut builder = Client::builder()
        .redirect(Policy::limited(10))
        .connect_timeout(Duration::from_secs(15))
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .use_rustls_tls()
        // 大文件分段下载用多条 HTTP/1.1 连接。HTTP/2 会把这些请求复用到同一条 TCP 上，速度上不去。
        .http1_only()
        .tcp_nodelay(true)
        .default_headers(headers.clone())
        .pool_max_idle_per_host(idle_per_host);
    if let Some(proxy) = proxy.filter(|value| !value.trim().is_empty()) {
        let parsed = Proxy::all(proxy).expect("代理地址已在设置校验阶段确认有效");
        builder = builder.proxy(parsed);
    }
    builder.build().expect("构建 HTTP 客户端失败")
}

pub async fn probe(client: &Client, url: &str) -> Result<Probe, String> {
    probe_with_headers(client, url, &HeaderMap::new()).await
}

pub async fn probe_with_headers(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
) -> Result<Probe, String> {
    // HEAD 只用来补元数据。能否分段、续传用哪个校验器，一律以 GET 的 206 响应为准：
    // 有些反向代理（带 X-Accel 的 nginx 之类）对 HEAD 与 GET 返回的 ETag 并不相同，
    // 只信 HEAD 会得出错误结论。
    let head = match client.head(url).headers(headers.clone()).send().await {
        Ok(response) if response.status().is_success() => Some(response),
        _ => None,
    };
    let head_headers = head.as_ref().map(|response| response.headers().clone());

    let ranged = client
        .get(url)
        .headers(headers.clone())
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|err| format!("无法连接：{err}"))?;

    let status = ranged.status();
    if status.as_u16() >= 400 {
        let detail = short_error_text(ranged).await;
        return Err(server_status(status, &detail));
    }

    // 响应头只用于提取校验器、文件名和长度；请求头必须保留调用方传入的认证/Cookie/Referer，
    // 不能把响应头（Content-Range、Server 等）误当成下一次请求的请求头。
    let response_headers = ranged.headers().clone();
    let final_url = ranged.url().to_string();
    let accept_ranges = status == StatusCode::PARTIAL_CONTENT;
    let total_bytes = if accept_ranges {
        // 206 的 Content-Length 只是切片长度，文件总长在 Content-Range 的 / 后面。
        content_range_total(&response_headers)
    } else {
        header_u64(&response_headers, CONTENT_LENGTH)
    };
    // 不支持分段时这里是 200，正文可能是整个文件，直接断开连接，不要读进来。
    drop(ranged);

    let etag = header_text(&response_headers, ETAG);
    let head_etag = head_headers.as_ref().and_then(|map| header_text(map, ETAG));
    let last_modified = header_text(&response_headers, LAST_MODIFIED);
    let validator = if accept_ranges {
        pick_validator(
            client,
            url,
            etag.as_deref(),
            head_etag.as_deref(),
            last_modified.as_deref(),
            headers,
        )
        .await
    } else {
        Validator::Disabled
    };

    let filename = sanitize_filename(&raw_filename(
        &response_headers,
        head_headers.as_ref(),
        &final_url,
    ));
    Ok(Probe {
        final_url,
        total_bytes,
        accept_ranges,
        validator,
        filename,
    })
}

/// 挑一个真能拿到 206 的 `If-Range` 校验器。都不行就退化为不发 `If-Range`。
async fn pick_validator(
    client: &Client,
    url: &str,
    etag: Option<&str>,
    head_etag: Option<&str>,
    last_modified: Option<&str>,
    headers: &HeaderMap,
) -> Validator {
    if let Some(etag) = etag {
        // HEAD 与 GET 的 ETag 不同，说明这个服务器按请求方法改写 ETag，
        // 拿它发 If-Range 一定退回 200，跳过，省一次请求。
        let stable = head_etag.is_none_or(|head| head == etag);
        if stable && if_range_yields_partial(client, url, etag, headers).await {
            return Validator::Etag(etag.to_string());
        }
    }
    if let Some(last_modified) = last_modified {
        if if_range_yields_partial(client, url, last_modified, headers).await {
            return Validator::LastModified(last_modified.to_string());
        }
    }
    Validator::Disabled
}

async fn if_range_yields_partial(
    client: &Client,
    url: &str,
    value: &str,
    headers: &HeaderMap,
) -> bool {
    match client
        .get(url)
        .headers(headers.clone())
        .header(RANGE, "bytes=0-0")
        .header(IF_RANGE, value)
        .send()
        .await
    {
        Ok(response) => {
            let partial = response.status() == StatusCode::PARTIAL_CONTENT;
            // 退回 200 时正文是整份文件，读都不读，直接断开。
            drop(response);
            partial
        }
        Err(_) => false,
    }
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

fn disposition_name(headers: &HeaderMap) -> Option<String> {
    header_text(headers, CONTENT_DISPOSITION)
        .and_then(|value| disposition_filename(&value))
        .filter(|name| !name.is_empty())
}

fn raw_filename(headers: &HeaderMap, head: Option<&HeaderMap>, url: &str) -> String {
    disposition_name(headers)
        .or_else(|| head.and_then(disposition_name))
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

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderValue, COOKIE, REFERER};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn probe_keeps_request_headers_and_never_echoes_response_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_captured = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                server_captured.lock().unwrap().push(request.clone());
                let response = if request.starts_with("HEAD ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 32\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/32\r\nContent-Length: 1\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\na".to_string()
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let mut request_headers = HeaderMap::new();
        request_headers.insert(COOKIE, HeaderValue::from_static("session=test-cookie"));
        request_headers.insert(
            REFERER,
            HeaderValue::from_static("https://example.com/article"),
        );
        let client = configured_client(None, &request_headers, 0);
        let found = probe_with_headers(
            &client,
            &format!("http://{address}/fixture.bin"),
            &request_headers,
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert!(found.accept_ranges);
        assert_eq!(found.total_bytes, Some(32));
        assert_eq!(found.validator, Validator::Etag("\"v1\"".into()));
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            let lower = request.to_ascii_lowercase();
            assert!(lower.contains("cookie: session=test-cookie"), "{request}");
            assert!(
                lower.contains("referer: https://example.com/article"),
                "{request}"
            );
            assert!(
                !lower.contains("\r\ncontent-range:"),
                "响应头泄露进请求：{request}"
            );
            assert!(
                !lower.contains("\r\nserver:"),
                "响应头泄露进请求：{request}"
            );
        }
    }
}
