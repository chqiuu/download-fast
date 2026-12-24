use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use engine::engine::{AddOutcome, Engine, EngineConfig, TaskAddOptions};
use engine::model::TaskStatus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Enc = cbc::Encryptor<aes::Aes128>;

#[derive(Clone)]
struct Route {
    content_type: &'static str,
    body: Vec<u8>,
    delay: Duration,
}

struct HlsServer {
    base: String,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl HlsServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes: Arc<Mutex<HashMap<String, Route>>> = Arc::new(Mutex::new(HashMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_routes = routes.clone();
        let server_requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = server_routes.clone();
                let requests = server_requests.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let mut read = 0;
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while !buf[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) =
                            tokio::time::timeout_at(deadline, socket.read(&mut buf[read..])).await
                        else {
                            return;
                        };
                        let Ok(n) = n else { return };
                        if n == 0 {
                            return;
                        }
                        read += n;
                        if read == buf.len() {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                    let target = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    requests.lock().unwrap().push(format!(
                        "{} cookie={}",
                        target,
                        request
                            .to_ascii_lowercase()
                            .contains("cookie: session=hls-test")
                    ));
                    let path = target.split('?').next().unwrap_or("").to_string();
                    let route = routes.lock().unwrap().get(&path).cloned();
                    let Some(route) = route else {
                        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    };
                    if !route.delay.is_zero() {
                        tokio::time::sleep(route.delay).await;
                    }
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        route.content_type,
                        route.body.len()
                    );
                    if socket.write_all(header.as_bytes()).await.is_ok() {
                        let _ = socket.write_all(&route.body).await;
                    }
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            routes,
            requests,
        }
    }

    fn route(&self, path: &str, content_type: &'static str, body: impl Into<Vec<u8>>) {
        self.routes.lock().unwrap().insert(
            path.to_string(),
            Route {
                content_type,
                body: body.into(),
                delay: Duration::ZERO,
            },
        );
    }

    fn delayed(
        &self,
        path: &str,
        content_type: &'static str,
        body: impl Into<Vec<u8>>,
        delay: Duration,
    ) {
        self.routes.lock().unwrap().insert(
            path.to_string(),
            Route {
                content_type,
                body: body.into(),
                delay,
            },
        );
    }

    fn hits(&self, target: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.split_whitespace().next() == Some(target))
            .count()
    }

    fn requested(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn encrypt(plain: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    Enc::new(key.into(), iv.into()).encrypt_padded_vec_mut::<Pkcs7>(plain)
}

async fn wait_completed(engine: &Engine, id: &str) -> engine::model::TaskSnapshot {
    for _ in 0..200 {
        let task = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == id)
            .unwrap();
        if task.status == TaskStatus::Completed {
            return task;
        }
        if task.status == TaskStatus::Failed {
            panic!("HLS task failed unexpectedly: {:?}", task.error);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("HLS task did not complete in time");
}

#[tokio::test]
async fn engine_downloads_best_variant_with_map_and_aes128_and_headers() {
    let server = HlsServer::start().await;
    let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=200,CODECS=\"avc1.4d401f,mp4a.40.2\"\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2400,CODECS=\"avc1.640028,mp4a.40.2\"\nhigh.m3u8\n";
    let media = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:5\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg0.m4s\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x0000000000000000000000000000000A\n#EXTINF:4.0,\nseg1.m4s\n#EXT-X-ENDLIST\n";
    let key = [9u8; 16];
    let first_iv = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5];
    let second_iv = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10];
    let init = b"FMP4-INIT-HEADER-0123456789".to_vec();
    let plain0 = b"first encrypted segment plaintext with PKCS7 padding".to_vec();
    let plain1 = b"second encrypted segment explicit IV payload".to_vec();
    let encrypted0 = encrypt(&plain0, &key, &first_iv);
    let encrypted1 = encrypt(&plain1, &key, &second_iv);
    assert_ne!(plain0, encrypted0);
    server.route("/master.m3u8", "application/vnd.apple.mpegurl", master);
    server.route("/high.m3u8", "application/vnd.apple.mpegurl", media);
    server.route("/init.mp4", "video/mp4", init.clone());
    server.route("/key.bin", "application/octet-stream", key.to_vec());
    server.route("/seg0.m4s", "video/iso.segment", encrypted0.clone());
    server.route("/seg1.m4s", "video/iso.segment", encrypted1.clone());

    let dir = std::env::temp_dir().join(format!("dartline-hls-{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(EngineConfig::new(
        dir.join("downloads"),
        dir.join("state").join("tasks.json"),
    ))
    .unwrap();
    // A non-default request header should reach playlists, init, key and media segments.
    engine
        .update_settings(engine::settings::AppSettings {
            download_dir: dir.join("downloads").to_string_lossy().into_owned(),
            cookie: "session=hls-test".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let outcome = engine
        .add_task_with_options(
            &format!("{}/master.m3u8?token=secret", server.base),
            TaskAddOptions::default(),
        )
        .await
        .unwrap();
    let AddOutcome::Added { task } = outcome else {
        panic!("expected HLS task to be accepted");
    };
    assert_eq!(task.provider, "hls");
    assert_eq!(task.filename, "high.mp4");
    assert_eq!(task.hls_segments_total, Some(2));
    assert_eq!(task.hls_segments_completed, 0);
    let completed = wait_completed(&engine, &task.id).await;
    let expected = [init, plain0.clone(), plain1.clone()].concat();
    assert_eq!(completed.provider, "hls");
    assert_eq!(completed.hls_segments_total, Some(2));
    assert_eq!(completed.hls_segments_completed, 2);
    assert_eq!(completed.total_bytes, Some(expected.len() as u64));
    assert_eq!(completed.bytes_received, expected.len() as u64);
    assert_eq!(std::fs::read(&completed.final_path).unwrap(), expected);
    assert!(!std::path::Path::new(&format!("{}.part", completed.final_path)).exists());
    assert_eq!(
        server.hits("/low.m3u8"),
        0,
        "lower-bandwidth variant must not be fetched"
    );
    assert_eq!(server.hits("/seg0.m4s"), 1);
    assert_eq!(server.hits("/seg1.m4s"), 1);
    // One request per playlist/init/key/segment, plus the initial add-time playlist probe.
    assert_eq!(server.hits("/master.m3u8?token=secret"), 2);
    assert_eq!(server.hits("/high.m3u8"), 2);
    let requests = server.requested();
    assert!(!requests.is_empty());
    assert!(
        requests.iter().all(|line| line.ends_with("cookie=true")),
        "cookie missing from a media-plane request: {requests:?}"
    );
    assert!(requests.iter().any(|line| line.starts_with("/key.bin ")));
    assert!(requests.iter().any(|line| line.starts_with("/init.mp4 ")));
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn unsupported_or_live_hls_is_rejected_before_task_creation() {
    let server = HlsServer::start().await;
    server.route(
        "/drm.m3u8",
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST\n",
    );
    server.route(
        "/live.m3u8",
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXTINF:4,\na.ts\n",
    );
    let dir = std::env::temp_dir().join(format!("dartline-hls-reject-{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(EngineConfig::new(
        dir.join("downloads"),
        dir.join("state").join("tasks.json"),
    ))
    .unwrap();
    for (path, needle) in [
        ("drm.m3u8", "暂不支持此 HLS 流"),
        ("live.m3u8", "暂不支持此 HLS 流"),
    ] {
        let error = engine
            .add_task_with_options(
                &format!("{}/{path}", server.base),
                TaskAddOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(error.contains(needle), "unexpected error: {error}");
    }
    assert!(engine.list_tasks().await.is_empty());
    assert_eq!(server.hits("/a.ts"), 0);
    let downloads = dir.join("downloads");
    if downloads.exists() {
        assert_eq!(std::fs::read_dir(downloads).unwrap().count(), 0);
    }
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn paused_hls_restarts_cleanly_from_first_segment() {
    let server = HlsServer::start().await;
    server.route(
        "/restart.m3u8",
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nslow.m4s\n#EXTINF:4,\nend.m4s\n#EXT-X-ENDLIST\n",
    );
    let init = b"INIT:BODY:".to_vec();
    let slow = vec![b'S'; 70_000];
    let end = vec![b'E'; 64];
    server.route("/init.mp4", "video/mp4", init.clone());
    server.delayed(
        "/slow.m4s",
        "video/iso.segment",
        slow.clone(),
        Duration::from_millis(450),
    );
    server.route("/end.m4s", "video/iso.segment", end.clone());

    let dir = std::env::temp_dir().join(format!("dartline-hls-pause-{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(EngineConfig::new(
        dir.join("downloads"),
        dir.join("state").join("tasks.json"),
    ))
    .unwrap();
    let AddOutcome::Added { task } = engine
        .add_task_with_options(
            &format!("{}/restart.m3u8", server.base),
            TaskAddOptions::default(),
        )
        .await
        .unwrap()
    else {
        panic!("expected HLS task");
    };
    for _ in 0..100 {
        if server.hits("/slow.m4s") >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        server.hits("/slow.m4s"),
        1,
        "download should have reached the slow segment"
    );
    engine.pause_task(&task.id).await.unwrap();
    let paused = engine
        .list_tasks()
        .await
        .into_iter()
        .find(|t| t.id == task.id)
        .unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    assert_eq!(paused.hls_segments_completed, 0);
    assert_eq!(server.hits("/end.m4s"), 0);
    // A pause must not leave a falsely completed file behind.
    assert!(!std::path::Path::new(&task.final_path).exists());

    engine.resume_task(&task.id).await.unwrap();
    let completed = wait_completed(&engine, &task.id).await;
    let expected = [init, slow.clone(), end.clone()].concat();
    assert_eq!(
        std::fs::read(&completed.final_path).unwrap(),
        expected,
        "restart must truncate previously written segments"
    );
    assert_eq!(completed.bytes_received, expected.len() as u64);
    assert_eq!(completed.hls_segments_total, Some(2));
    assert_eq!(completed.hls_segments_completed, 2);
    assert_eq!(
        server.hits("/init.mp4"),
        2,
        "restart re-fetches the initialization segment after truncation"
    );
    assert!(server.hits("/slow.m4s") >= 2);
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}
