use engine::engine::{Engine, EngineConfig};
use engine::model::{TaskSnapshot, TaskStatus};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

pub struct TestServer {
    pub base: String,
}

impl TestServer {
    pub async fn spawn(body: Vec<u8>, mode: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let plain_gets = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let plain_gets = plain_gets.clone();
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
                    let has_if_range = text.lines().any(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower.starts_with("if-range:")
                    });
                    if mode == "drop-partial" && !is_head && range.is_none() {
                        let attempt = plain_gets.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            let keep = body.len() / 2;
                            let header = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Disposition: attachment; filename=\"demo.bin\"\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n";
                            let mut payload = format!("{keep:x}\r\n").into_bytes();
                            payload.extend_from_slice(&body[..keep]);
                            payload.extend_from_slice(b"\r\n0\r\n\r\n");
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&payload).await;
                            return;
                        }
                    }
                    let mut response = match mode {
                        "missing" => b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope".to_vec(),
                        "expired" => b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 32\r\nConnection: close\r\n\r\nAuth failed: credentials expired".to_vec(),
                        "head405" if is_head => b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                        "head405" => ranged(&body, range.as_deref()),
                        // HEAD 与 GET 的 ETag 不同，而且不接受任何 If-Range：
                        // 模拟带缓存代理的 nginx（X-Accel），它的 HEAD 与 GET 会走不同的 ETag。
                        "split-etag" if is_head => head_meta_etag(body.len(), "\"head-etag\""),
                        "split-etag" => {
                            ranged_with_if_range(&body, range.as_deref(), "\"get-etag\"", false, has_if_range)
                        }
                        "nobody" | "drop-partial" | "slow-nobody" => full(&body, false),
                        _ => ranged(&body, range.as_deref()),
                    };
                    if is_head {
                        if let Some(pos) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                            response.truncate(pos + 4);
                        }
                    }
                    if mode == "slow" || mode == "slow-nobody" {
                        write_slow(&mut socket, &response).await;
                    } else {
                        let _ = socket.write_all(&response).await;
                    }
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
        }
    }

    #[allow(dead_code)]
    pub async fn spawn_flip200(body: Vec<u8>) -> (Self, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let flag = Arc::new(AtomicBool::new(false));
        let flag_task = flag.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let flag = flag_task.clone();
                tokio::spawn(async move {
                    let (is_head, range) = read_request(&mut socket).await;
                    if is_head {
                        let _ = socket.write_all(&head_meta(body.len())).await;
                        return;
                    }
                    let flip = flag.load(Ordering::SeqCst);
                    if range.is_some() && !flip {
                        let response = ranged(&body, range.as_deref());
                        write_slow(&mut socket, &response).await;
                        return;
                    }
                    let response = full(&body, true);
                    let _ = socket.write_all(&response).await;
                });
            }
        });
        (
            Self {
                base: format!("http://127.0.0.1:{port}"),
            },
            flag,
        )
    }

    #[allow(dead_code)]
    pub async fn spawn_hang(body: Vec<u8>) -> (Self, Arc<Notify>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let release = Arc::new(Notify::new());
        let release_task = release.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let release = release_task.clone();
                tokio::spawn(async move {
                    let (is_head, range) = read_request(&mut socket).await;
                    if is_head {
                        let _ = socket.write_all(&head_meta(body.len())).await;
                        return;
                    }
                    let response = if range.is_some() {
                        ranged(&body, range.as_deref())
                    } else {
                        full(&body, true)
                    };
                    let (headers, payload) = split_http(response);
                    let _ = socket.write_all(&headers).await;
                    release.notified().await;
                    let _ = socket.write_all(&payload).await;
                });
            }
        });
        (
            Self {
                base: format!("http://127.0.0.1:{port}"),
            },
            release,
        )
    }

    /// 起点等于 `slow_start` 的分段慢慢写，其余立刻写完。记录每个 GET 的 Range 起点。
    #[allow(dead_code)]
    pub async fn spawn_slow_after(body: Vec<u8>, slow_start: u64) -> (Self, Arc<Mutex<Vec<u64>>>) {
        Self::spawn_logged(body, Logged::SlowAfter(slow_start)).await
    }

    /// 第一次从 0 开始的 GET 先写 32 KiB，然后停 60 秒。后续 Range 立刻写完。
    #[allow(dead_code)]
    pub async fn spawn_stall_first(body: Vec<u8>) -> (Self, Arc<Mutex<Vec<u64>>>) {
        Self::spawn_logged(body, Logged::StallFirst).await
    }

    #[allow(dead_code)]
    async fn spawn_logged(body: Vec<u8>, mode: Logged) -> (Self, Arc<Mutex<Vec<u64>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let ranges_task = ranges.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let ranges = ranges_task.clone();
                let mode = mode.clone();
                tokio::spawn(async move {
                    let (is_head, range) = read_request(&mut socket).await;
                    if is_head {
                        let _ = socket.write_all(&head_meta(body.len())).await;
                        return;
                    }
                    let start = range_start(range.as_deref()).unwrap_or(0);
                    ranges.lock().unwrap().push(start);
                    let response = if range.is_some() {
                        ranged(&body, range.as_deref())
                    } else {
                        full(&body, true)
                    };
                    match mode {
                        Logged::SlowAfter(slow_start) if start == slow_start => {
                            write_slow(&mut socket, &response).await;
                        }
                        Logged::StallFirst if start == 0 => {
                            let (headers, payload) = split_http(response);
                            let _ = socket.write_all(&headers).await;
                            let prefix = (32 * 1024).min(payload.len());
                            let _ = socket.write_all(&payload[..prefix]).await;
                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                            let _ = socket.write_all(&payload[prefix..]).await;
                        }
                        _ => {
                            let _ = socket.write_all(&response).await;
                        }
                    }
                });
            }
        });
        (
            Self {
                base: format!("http://127.0.0.1:{port}"),
            },
            ranges,
        )
    }
}

#[allow(dead_code)]
#[derive(Clone)]
enum Logged {
    SlowAfter(u64),
    StallFirst,
}

#[allow(dead_code)]
async fn read_request(socket: &mut tokio::net::TcpStream) -> (bool, Option<String>) {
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
    (is_head, range)
}

#[allow(dead_code)]
fn head_meta(len: usize) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[allow(dead_code)]
fn head_meta_etag(len: usize, etag: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nLast-Modified: Fri, 04 Nov 2022 17:19:49 GMT\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[allow(dead_code)]
fn split_http(mut response: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
    match response.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(pos) => {
            let split = pos + 4;
            let body = response.split_off(split);
            (response, body)
        }
        None => (response, Vec::new()),
    }
}

async fn write_slow(socket: &mut tokio::net::TcpStream, response: &[u8]) {
    const CHUNK: usize = 64 * 1024;
    let mut offset = 0;
    while offset < response.len() {
        let end = (offset + CHUNK).min(response.len());
        let wrote = end - offset;
        if socket.write_all(&response[offset..end]).await.is_err() {
            return;
        }
        offset = end;
        if wrote == CHUNK {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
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

#[allow(dead_code)]
fn range_start(range: Option<&str>) -> Option<u64> {
    let spec = range?.strip_prefix("bytes=")?;
    let start = spec.split('-').next()?.trim();
    if start.is_empty() {
        Some(0)
    } else {
        start.parse().ok()
    }
}

fn ranged(body: &[u8], range: Option<&str>) -> Vec<u8> {
    ranged_with_etag(body, range, "\"v1\"", true)
}

/// `if_range_ok` 为 false 时，只要请求带了 If-Range 就退回 200 全量响应，
/// 用来模拟不接受校验器的服务器。
fn ranged_with_etag(body: &[u8], range: Option<&str>, etag: &str, if_range_ok: bool) -> Vec<u8> {
    ranged_with_if_range(body, range, etag, if_range_ok, true)
}

/// `if_range_ok` 为 false 时，只要请求带了 If-Range 就退回 200 全量响应，
/// 用来模拟不接受校验器的服务器。
fn ranged_with_if_range(
    body: &[u8],
    range: Option<&str>,
    etag: &str,
    if_range_ok: bool,
    has_if_range: bool,
) -> Vec<u8> {
    if !if_range_ok && range.is_some() && has_if_range {
        return full_with_etag(body, true, etag);
    }
    let Some(spec) = range.and_then(|h| h.strip_prefix("bytes=")) else {
        return full_with_etag(body, true, etag);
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
        "Content-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nContent-Disposition: attachment; filename=\"demo.bin\"\r\nETag: {etag}\r\n",
        body.len()
    );
    let mut out = headers("HTTP/1.1 206 Partial Content", &extra, slice.len());
    out.extend_from_slice(slice);
    out
}

#[allow(dead_code)]
fn full_with_etag(body: &[u8], ranges: bool, etag: &str) -> Vec<u8> {
    let mut extra =
        format!("Content-Disposition: attachment; filename=\"demo.bin\"\r\nETag: {etag}\r\n");
    if ranges {
        extra.push_str("Accept-Ranges: bytes\r\n");
    }
    let mut out = headers("HTTP/1.1 200 OK", &extra, body.len());
    out.extend_from_slice(body);
    out
}

#[allow(dead_code)]
pub fn scratch_dir() -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("download-fast-run-{t}-{n}"))
}

#[allow(dead_code)]
pub async fn test_engine() -> (Engine, PathBuf) {
    let dir = scratch_dir();
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
        // 测试服务器靠「停滞」触发重连，把超时缩短到 2 秒，用例才跑得快。
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    (engine, dir)
}

#[allow(dead_code)]
pub async fn wait_until(
    engine: &Engine,
    id: &str,
    mut pred: impl FnMut(&TaskSnapshot) -> bool,
) -> TaskSnapshot {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(task) = engine.list_tasks().await.into_iter().find(|t| t.id == id) {
            if task.status == TaskStatus::Failed {
                panic!("任务失败: {:?}", task.error);
            }
            if pred(&task) {
                return task;
            }
        }
        if tokio::time::Instant::now() > deadline {
            panic!("等待任务 {id} 超时");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[allow(dead_code)]
pub async fn wait_status(engine: &Engine, want: &str) -> TaskSnapshot {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let tasks = engine.list_tasks().await;
        if want != "failed" {
            if let Some(failed) = tasks.iter().find(|t| t.status == TaskStatus::Failed) {
                panic!("任务失败: {:?}", failed.error);
            }
        }
        if let Some(task) = tasks.iter().find(|t| status_name(&t.status) == want) {
            return task.clone();
        }
        if tokio::time::Instant::now() > deadline {
            // 保留超时瞬间的任务/分段快照，避免并发区间调度回归只能看到一句超时。
            panic!("等待状态 {want} 超时；未完成的快照: {tasks:#?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[allow(dead_code)]
fn status_name(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Queued => "queued",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
    }
}
