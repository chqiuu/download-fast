use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub struct TestServer {
    pub base: String,
}

impl TestServer {
    pub async fn spawn(body: Vec<u8>, mode: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let head = text.lines().next().unwrap_or("");
                    let is_head = head.starts_with("HEAD ");
                    let range = text.lines().find_map(|line| {
                        let rest = line
                            .strip_prefix("Range:")
                            .or_else(|| line.strip_prefix("range:"))?;
                        Some(rest.trim().to_string())
                    });
                    let mut response = match mode {
                        "missing" => b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope".to_vec(),
                        "head405" if is_head => b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                        "head405" => ranged(&body, range.as_deref()),
                        "nobody" => full(&body, false),
                        _ => ranged(&body, range.as_deref()),
                    };
                    if is_head {
                        if let Some(pos) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                            response.truncate(pos + 4);
                        }
                    }
                    let _ = socket.write_all(&response).await;
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
        }
    }
}

fn headers(status: &str, extra: &str, body_len: usize) -> Vec<u8> {
    format!("{status}\r\nContent-Length: {body_len}\r\n{extra}Connection: close\r\n\r\n")
        .into_bytes()
}

fn full(body: &[u8], ranges: bool) -> Vec<u8> {
    let mut extra =
        "Content-Disposition: attachment; filename=\"demo.bin\"\r\nETag: \"v1\"\r\n".to_string();
    if ranges {
        extra.push_str("Accept-Ranges: bytes\r\n");
    }
    let mut out = headers("HTTP/1.1 200 OK", &extra, body.len());
    out.extend_from_slice(body);
    out
}

fn ranged(body: &[u8], range: Option<&str>) -> Vec<u8> {
    let Some(spec) = range.and_then(|h| h.strip_prefix("bytes=")) else {
        return full(body, true);
    };
    let mut parts = spec.split('-');
    let start: usize = parts.next().unwrap_or("0").parse().unwrap_or(0);
    let end: usize = parts
        .next()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok())
        .unwrap_or(body.len().saturating_sub(1));
    let end = end.min(body.len().saturating_sub(1));
    let slice = if start < body.len() {
        &body[start..=end]
    } else {
        &[]
    };
    let extra = format!(
        "Content-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nContent-Disposition: attachment; filename=\"demo.bin\"\r\nETag: \"v1\"\r\n",
        body.len()
    );
    let mut out = headers("HTTP/1.1 206 Partial Content", &extra, slice.len());
    out.extend_from_slice(slice);
    out
}
