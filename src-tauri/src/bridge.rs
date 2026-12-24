use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use engine::engine::{AddOutcome, Engine, TaskAddOptions};
use engine::settings::{AppSettings, ConflictPolicy};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const MAX_BODY: usize = 64 * 1024;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatus {
    pub enabled: bool,
    pub bound: bool,
    pub port: u16,
    pub token: String,
    pub last_error: Option<String>,
}

impl BridgeStatus {
    pub fn disabled(token: String) -> Self {
        Self {
            enabled: false,
            bound: false,
            port: 0,
            token,
            last_error: None,
        }
    }
}

pub struct BridgeState {
    cancel: Mutex<Option<CancellationToken>>,
    status: Mutex<BridgeStatus>,
}

impl BridgeState {
    pub fn new(token: String) -> Arc<Self> {
        Arc::new(Self {
            cancel: Mutex::new(None),
            status: Mutex::new(BridgeStatus::disabled(token)),
        })
    }

    pub fn snapshot(&self) -> BridgeStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

pub fn restart(app: AppHandle, engine: Engine, bridge: Arc<BridgeState>, settings: &AppSettings) {
    if let Some(old) = bridge
        .cancel
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        old.cancel();
    }
    let mut status = BridgeStatus {
        enabled: settings.bridge_enabled,
        bound: false,
        port: settings.bridge_port as u16,
        token: settings.bridge_token.clone(),
        last_error: None,
    };
    if !settings.bridge_enabled {
        *bridge.status.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
        let _ = app.emit("bridge://status", status);
        return;
    }
    let token = settings.bridge_token.clone();
    let port = settings.bridge_port as u16;
    let cancel = CancellationToken::new();
    *bridge.cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel.clone());
    *bridge.status.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
    tauri::async_runtime::spawn(async move {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                status.bound = true;
                *bridge.status.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
                let _ = app.emit("bridge://status", status);
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        accepted = listener.accept() => {
                            let Ok((mut socket, _)) = accepted else { break };
                            let engine = engine.clone();
                            let expected = token.clone();
                            tokio::spawn(async move {
                                let response = match tokio::time::timeout(
                                    Duration::from_secs(12),
                                    handle_connection(&mut socket, &engine, &expected),
                                ).await {
                                    Ok(response) => response,
                                    Err(_) => response("408 Request Timeout", &json!({"ok": false, "error": "请求超时"})),
                                };
                                let _ = socket.write_all(&response).await;
                                let _ = socket.shutdown().await;
                            });
                        }
                    }
                }
            }
            Err(err) => {
                status.last_error = Some(format!("无法监听 127.0.0.1:{port}：{err}"));
                *bridge.status.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
                let _ = app.emit("bridge://status", status);
            }
        }
    });
}

fn response(status: &str, body: &Value) -> Vec<u8> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Content-Type, X-Dartline-Token, Authorization\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut out = header.into_bytes();
    out.extend_from_slice(&payload);
    out
}

fn token_ok(present: Option<&str>, expected: &str) -> bool {
    let Some(present) = present else { return false };
    let a = present.as_bytes();
    let b = expected.as_bytes();
    let mut diff = (a.len() ^ b.len()) as u8;
    for index in 0..a.len().max(b.len()) {
        let x = a.get(index).copied().unwrap_or(0);
        let y = b.get(index).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

async fn handle_connection(
    socket: &mut tokio::net::TcpStream,
    engine: &Engine,
    expected: &str,
) -> Vec<u8> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        if raw.len() > MAX_BODY + 8192 {
            return response(
                "431 Request Header Fields Too Large",
                &json!({"ok": false, "error": "请求头过大"}),
            );
        }
        let read = match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => {
                return response(
                    "400 Bad Request",
                    &json!({"ok": false, "error": "请求无效"}),
                )
            }
            Ok(read) => read,
        };
        raw.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    if method == "OPTIONS" {
        return response("204 No Content", &json!({}));
    }
    let supplied = header_value(&headers, "x-dartline-token").or_else(|| {
        header_value(&headers, "authorization").and_then(|value| value.strip_prefix("Bearer "))
    });
    if !token_ok(supplied, expected) {
        return response(
            "401 Unauthorized",
            &json!({"ok": false, "error": "令牌无效或缺失"}),
        );
    }
    if method == "GET" && path == "/v1/status" {
        return response(
            "200 OK",
            &json!({"ok": true, "name": "穿云梭 Dartline", "version": env!("CARGO_PKG_VERSION"), "tasks": engine.list_tasks().await.len()}),
        );
    }
    if method != "POST" || path != "/v1/download" {
        return response(
            "405 Method Not Allowed",
            &json!({"ok": false, "error": "不支持的接口"}),
        );
    }
    let body_start = header_end;
    let content_length = header_value(&headers, "content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(raw.len().saturating_sub(body_start));
    if content_length > MAX_BODY {
        return response(
            "413 Payload Too Large",
            &json!({"ok": false, "error": "请求体超过 64 KiB"}),
        );
    }
    if content_length == 0 {
        return response(
            "400 Bad Request",
            &json!({"ok": false, "error": "缺少请求体"}),
        );
    }
    while raw.len() < body_start + content_length {
        let read = match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => {
                return response(
                    "400 Bad Request",
                    &json!({"ok": false, "error": "请求体不完整"}),
                )
            }
            Ok(read) => read,
        };
        if raw.len() + read > body_start + MAX_BODY + 1 {
            return response(
                "413 Payload Too Large",
                &json!({"ok": false, "error": "请求体超过 64 KiB"}),
            );
        }
        raw.extend_from_slice(&chunk[..read]);
    }
    let body = &raw[body_start..body_start + content_length];
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DownloadRequest {
        url: String,
        filename: Option<String>,
        referer: Option<String>,
        cookies: Option<String>,
        user_agent: Option<String>,
        headers: Option<BTreeMap<String, String>>,
    }
    let Ok(request) = serde_json::from_slice::<DownloadRequest>(body) else {
        return response(
            "400 Bad Request",
            &json!({"ok": false, "error": "JSON 请求无效"}),
        );
    };
    if !(request.url.starts_with("http://") || request.url.starts_with("https://")) {
        return response(
            "400 Bad Request",
            &json!({"ok": false, "error": "只支持 HTTP 和 HTTPS 链接"}),
        );
    }
    let mut task_headers = request.headers.unwrap_or_default();
    if let Some(referer) = request.referer.filter(|value| !value.trim().is_empty()) {
        task_headers.insert("Referer".into(), referer);
    }
    if let Some(cookies) = request.cookies.filter(|value| !value.trim().is_empty()) {
        task_headers.insert("Cookie".into(), cookies);
    }
    if let Some(ua) = request.user_agent.filter(|value| !value.trim().is_empty()) {
        task_headers.insert("User-Agent".into(), ua);
    }
    let options = TaskAddOptions {
        filename: request.filename.filter(|value| !value.trim().is_empty()),
        conflict_policy: Some(ConflictPolicy::Rename),
        request_headers: task_headers,
        ..TaskAddOptions::default()
    };
    match engine.add_task_with_options(&request.url, options).await {
        Ok(AddOutcome::Added { task }) => response(
            "201 Created",
            &json!({"ok": true, "status": "added", "task": task}),
        ),
        Ok(AddOutcome::Conflict { message }) => response(
            "409 Conflict",
            &json!({"ok": false, "status": "conflict", "error": message}),
        ),
        Err(error) => response("400 Bad Request", &json!({"ok": false, "error": error})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::engine::EngineConfig;
    use engine::model::TaskStatus;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::net::TcpStream;

    const TOKEN: &str = "dartline-bridge-test-token-0123456789";

    fn temp_engine(label: &str) -> (Engine, PathBuf) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dartline-bridge-{label}-{}-{stamp}",
            std::process::id()
        ));
        let engine = Engine::open(EngineConfig::new(
            dir.join("downloads"),
            dir.join("state").join("tasks.json"),
        ))
        .unwrap();
        (engine, dir)
    }

    async fn send(raw: Vec<u8>, engine: &Engine) -> (String, Value) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(&raw).await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            reply
        });
        let (mut server, _) = listener.accept().await.unwrap();
        let response = handle_connection(&mut server, engine, TOKEN).await;
        drop(server);
        let received = client.await.unwrap();
        assert_eq!(
            &received[..received.len().min(response.len())],
            &response[..received.len().min(response.len())]
        );
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8_lossy(&response[..split]).to_string();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string();
        let body: Value = serde_json::from_slice(&response[split + 4..]).unwrap();
        (status, body)
    }

    fn request(method: &str, path: &str, token: Option<&str>, body: &str) -> Vec<u8> {
        let mut raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(token) = token {
            raw.push_str(&format!("X-Dartline-Token: {token}\r\n"));
        }
        raw.push_str("\r\n");
        raw.push_str(body);
        raw.into_bytes()
    }

    #[test]
    fn constant_time_comparison_rejects_missing_wrong_and_prefix_tokens() {
        assert!(token_ok(Some(TOKEN), TOKEN));
        assert!(!token_ok(None, TOKEN));
        assert!(!token_ok(Some(""), TOKEN));
        assert!(!token_ok(
            Some("dartline-bridge-test-token-012345678"),
            TOKEN
        ));
        assert!(!token_ok(
            Some("dartline-bridge-test-token-01234567890"),
            TOKEN
        ));
        assert!(!token_ok(
            Some("dartline-bridge-test-token-x123456789"),
            TOKEN
        ));
    }

    #[tokio::test]
    async fn bridge_authenticates_before_dispatch_and_reports_protocol_errors() {
        let (engine, dir) = temp_engine("protocol");
        let (status, body) = send(request("GET", "/v1/status", None, ""), &engine).await;
        assert_eq!(status, "401");
        assert_eq!(body["ok"], false);
        let (status, _) = send(
            request(
                "POST",
                "/v1/download",
                Some("wrong"),
                "{\"url\":\"https://example.test/a\"}",
            ),
            &engine,
        )
        .await;
        assert_eq!(status, "401");
        // CORS preflight does not require or reveal the token, and no task is created.
        let (status, _) = send(b"OPTIONS /v1/download HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://test\r\n\r\n".to_vec(), &engine).await;
        assert_eq!(status, "204");
        let (status, body) = send(request("GET", "/v1/status", Some(TOKEN), ""), &engine).await;
        assert_eq!(status, "200");
        assert_eq!(body["ok"], true);
        assert_eq!(body["tasks"], 0);
        let (status, _) = send(request("GET", "/v1/download", Some(TOKEN), ""), &engine).await;
        assert_eq!(status, "405");
        let (status, _) = send(request("POST", "/v1/other", Some(TOKEN), "{}"), &engine).await;
        assert_eq!(status, "405");
        let (status, _) = send(
            request("POST", "/v1/download", Some(TOKEN), "not json"),
            &engine,
        )
        .await;
        assert_eq!(status, "400");
        let (status, body) = send(
            request(
                "POST",
                "/v1/download",
                Some(TOKEN),
                "{\"url\":\"file:///etc/passwd\"}",
            ),
            &engine,
        )
        .await;
        assert_eq!(status, "400");
        assert_eq!(body["ok"], false);
        assert!(engine.list_tasks().await.is_empty());

        let oversized = "POST /v1/download HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nX-Dartline-Token: dartline-bridge-test-token-0123456789\r\nContent-Length: 65537\r\n\r\n{}".as_bytes().to_vec();
        let (status, body) = send(oversized, &engine).await;
        assert_eq!(status, "413");
        assert_eq!(body["ok"], false);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn bridge_download_request_is_added_with_filename_and_browser_headers() {
        let (engine, dir) = temp_engine("download");
        let downloads = dir.join("downloads");
        let stub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = stub.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stub_seen = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = stub.accept().await else {
                    break;
                };
                let stub_seen = stub_seen.clone();
                tokio::spawn(async move {
                    let mut header = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !header.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = socket.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        header.extend_from_slice(&buf[..n]);
                    }
                    let request_head = String::from_utf8_lossy(&header).to_string();
                    let is_head = request_head.starts_with("HEAD ");
                    stub_seen
                        .lock()
                        .unwrap()
                        .push(request_head.to_ascii_lowercase());
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: 12\r\nContent-Disposition: attachment; filename=\"fallback.bin\"\r\nETag: \"bridge-v1\"\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(head.as_bytes()).await;
                    if !is_head {
                        let _ = socket.write_all(b"bridge-bytes").await;
                    }
                });
            }
        });
        let payload = json!({
            "url": format!("http://{addr}/file.bin"),
            "filename": "browser-picked.bin",
            "referer": "https://site.test/page",
            "cookies": "session=bridge-cookie",
            "userAgent": "BridgeUA/1.0",
            "headers": {"X-Custom": "bridge-custom"}
        })
        .to_string();
        let (status, body) = send(
            request("POST", "/v1/download", Some(TOKEN), &payload),
            &engine,
        )
        .await;
        assert_eq!(status, "201", "bridge response: {body}");
        assert_eq!(body["status"], "added");
        assert_eq!(body["task"]["filename"], "browser-picked.bin");
        let id = body["task"]["id"].as_str().unwrap();
        let mut completed = false;
        for _ in 0..200 {
            let task = engine
                .list_tasks()
                .await
                .into_iter()
                .find(|task| task.id == id)
                .unwrap();
            if task.status == TaskStatus::Completed {
                completed = true;
                break;
            }
            if task.status == TaskStatus::Failed {
                panic!("bridge task failed: {:?}", task.error);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(completed, "bridge download did not finish");
        assert_eq!(
            std::fs::read(downloads.join("browser-picked.bin")).unwrap(),
            b"bridge-bytes"
        );
        let recorded = seen.lock().unwrap().clone();
        assert!(!recorded.is_empty());
        assert!(
            recorded
                .iter()
                .all(|head| head.contains("cookie: session=bridge-cookie")),
            "cookie missing: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .all(|head| head.contains("referer: https://site.test/page")),
            "referer missing: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .all(|head| head.contains("user-agent: bridgeua/1.0")),
            "UA missing: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .all(|head| head.contains("x-custom: bridge-custom")),
            "custom header missing: {recorded:?}"
        );
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
