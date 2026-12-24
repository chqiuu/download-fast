mod common;

use engine::engine::{Engine, EngineConfig, RemoveMode};
use engine::model::{Piece, Task, TaskStatus, Validator};
use engine::store::save_tasks;
use sha2::{Digest, Sha256};
use std::fs;

#[tokio::test]
async fn ftp_does_not_create_a_task() {
    let (engine, dir) = common::test_engine().await;
    let err = engine
        .add_task("ftp://example.com/a.bin")
        .await
        .unwrap_err();
    assert_eq!(err, "只支持 HTTP 和 HTTPS 链接");
    assert!(engine.list_tasks().await.is_empty());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn no_range_download_matches_hash() {
    let body = vec![7u8; 64 * 1024];
    let server = common::TestServer::spawn(body.clone(), "nobody").await;
    let (engine, dir) = common::test_engine().await;
    engine
        .add_task(&format!("{}/file.bin", server.base))
        .await
        .unwrap();
    let task = common::wait_status(&engine, "completed").await;
    engine.pause_task(&task.id).await.unwrap();
    let after_pause = engine
        .list_tasks()
        .await
        .into_iter()
        .find(|item| item.id == task.id)
        .expect("任务仍在");
    assert_eq!(after_pause.status, TaskStatus::Completed);
    let saved = fs::read(dir.join("downloads").join(&task.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    assert!(!dir
        .join("downloads")
        .join(format!("{}.part", task.filename))
        .exists());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn no_range_partial_failure_keeps_part_bytes() {
    let body = vec![7u8; 8192];
    let keep = (body.len() / 2) as u64;
    let server = common::TestServer::spawn(body, "drop-partial").await;
    let (engine, dir) = common::test_engine().await;
    engine
        .add_task(&format!("{}/file.bin", server.base))
        .await
        .unwrap();
    let task = common::wait_status(&engine, "failed").await;
    let err = task.error.expect("失败原因");
    assert!(err.starts_with("下载失败："), "{err}");
    let part = dir
        .join("downloads")
        .join(format!("{}.part", task.filename));
    let len = fs::metadata(&part).expect("part file").len();
    assert_eq!(len, keep);
    assert_eq!(task.bytes_received, keep);
    assert!(!dir.join("downloads").join(&task.filename).exists());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn ranged_eight_mib_matches_hash() {
    let body = (0..8 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "range").await;
    let (engine, dir) = common::test_engine().await;
    engine
        .add_task(&format!("{}/model.bin", server.base))
        .await
        .unwrap();
    let task = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&task.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    // 片数取决于运行时切分，这里只确认覆盖完整且没有重叠。
    // 切分出来的新片会追加到末尾，所以先按起点排序再检查连续性。
    let mut spans: Vec<(u64, u64)> = task
        .pieces
        .iter()
        .map(|piece| (piece.start, piece.end.expect("分段下载每片都应有终点")))
        .collect();
    spans.sort_unstable();
    let mut cursor = 0u64;
    for (start, end) in spans {
        assert_eq!(start, cursor, "分片之间不该有断层或重叠");
        cursor = end;
    }
    assert_eq!(cursor, body.len() as u64);
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

/// 回归测试：HEAD 与 GET 的 ETag 不同、且不接受 If-Range 的服务器。
/// 这类服务器过去会被判成「未按分段响应」，任务直接失败。
#[tokio::test]
async fn split_etag_server_downloads_with_ranges() {
    // 略大于 4 MiB 的 MIN_PIECE，足够触发分段，又不会因为测试服务器的
    // 限速写入把用例拖过等待窗口。
    let body = (0..5 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "split-etag").await;
    let (engine, dir) = common::test_engine().await;
    engine
        .add_task(&format!("{}/model.bin", server.base))
        .await
        .unwrap();
    let task = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&task.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn pause_then_resume_matches_hash() {
    let body = (0..8 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "slow").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine
        .add_task(&format!("{}/slow.bin", server.base))
        .await
        .unwrap();
    common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.pause_task(&created.id).await.unwrap();
    let paused = common::wait_until(&engine, &created.id, |t| {
        t.status == engine::model::TaskStatus::Paused
    })
    .await;
    assert!(paused.bytes_received > 0);
    assert!(paused.bytes_received < body.len() as u64);
    engine.resume_task(&created.id).await.unwrap();
    let done = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&done.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn persisted_running_tasks_do_not_block_new_download() {
    let dir = common::scratch_dir();
    let downloads = dir.join("downloads");
    fs::create_dir_all(&downloads).unwrap();
    fs::create_dir_all(dir.join("state")).unwrap();
    let state_path = dir.join("state").join("tasks.json");
    save_tasks(
        &state_path,
        &[
            stale_running("stale-1", &downloads, 1),
            stale_running("stale-2", &downloads, 2),
        ],
    )
    .unwrap();

    let engine = Engine::open(EngineConfig {
        download_dir: downloads.clone(),
        state_path,
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    let server = common::TestServer::spawn(vec![9u8; 1024], "nobody").await;
    let created = engine
        .add_task(&format!("{}/fresh.bin", server.base))
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let new_task = loop {
        let task = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == created.id);
        if let Some(task) = task {
            if matches!(task.status, TaskStatus::Running | TaskStatus::Completed) {
                break task;
            }
            if task.status == TaskStatus::Failed {
                panic!("新任务失败: {:?}", task.error);
            }
        }
        if tokio::time::Instant::now() > deadline {
            panic!("新任务没有启动: {:?}", engine.list_tasks().await);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };

    let tasks = {
        // stale 任务要先失败才会让位。探测不存在的域名要等连接超时，
        // 给它一点时间，别在探测途中就断言状态。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(40);
        loop {
            let tasks = engine.list_tasks().await;
            let settled = ["stale-1", "stale-2"].iter().all(|id| {
                tasks
                    .iter()
                    .find(|task| task.id == *id)
                    .is_some_and(|task| task.status != TaskStatus::Running)
            });
            if settled {
                break tasks;
            }
            if tokio::time::Instant::now() > deadline {
                break tasks;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    };
    for id in ["stale-1", "stale-2"] {
        let stale = tasks.iter().find(|task| task.id == id).expect(id);
        assert_eq!(stale.status, engine::model::TaskStatus::Failed);
        let err = stale.error.as_deref().unwrap_or("");
        assert!(
            err.starts_with("磁盘写入失败："),
            "重新打开后应尝试续传，临时文件不存在时失败: {err}"
        );
    }
    assert!(matches!(
        new_task.status,
        TaskStatus::Running | TaskStatus::Completed
    ));
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn pause_promotes_queued_task() {
    let body = (0..8 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "slow").await;
    let (engine, dir) = common::test_engine().await;
    let mut created = Vec::new();
    for name in ["a.bin", "b.bin", "c.bin"] {
        created.push(
            engine
                .add_task(&format!("{}/{name}", server.base))
                .await
                .unwrap(),
        );
    }
    let queued = created
        .iter()
        .find(|task| task.status == TaskStatus::Queued)
        .expect("第三个任务应排队")
        .clone();
    let running: Vec<_> = created
        .iter()
        .filter(|task| task.status == TaskStatus::Running)
        .cloned()
        .collect();
    assert_eq!(running.len(), 2, "同时只能有两个任务在下载");

    let before = engine.list_tasks().await;
    for task in &running {
        let current = before.iter().find(|item| item.id == task.id).unwrap();
        assert_eq!(current.status, TaskStatus::Running);
        assert!(current.bytes_received < body.len() as u64);
    }
    assert_eq!(
        before
            .iter()
            .find(|item| item.id == queued.id)
            .unwrap()
            .status,
        TaskStatus::Queued
    );

    engine.pause_task(&running[0].id).await.unwrap();

    let after = engine.list_tasks().await;
    let paused = after.iter().find(|item| item.id == running[0].id).unwrap();
    let sibling = after.iter().find(|item| item.id == running[1].id).unwrap();
    let promoted = after.iter().find(|item| item.id == queued.id).unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    assert_eq!(
        sibling.status,
        TaskStatus::Running,
        "另一个下载不应已经自己结束"
    );
    assert!(
        sibling.bytes_received < body.len() as u64,
        "另一个下载不应已经写完"
    );
    assert!(
        matches!(promoted.status, TaskStatus::Running | TaskStatus::Completed),
        "暂停后排队任务应立刻开始，实际 {:?}",
        promoted.status
    );

    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn new_engine_resumes_running_task() {
    let body = (0..8 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "slow").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine
        .add_task(&format!("{}/resume.bin", server.base))
        .await
        .unwrap();
    common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.shutdown().await;

    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    let done = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&done.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn paused_task_stays_paused_across_open() {
    let body = vec![1u8; 8 * 1024 * 1024];
    let server = common::TestServer::spawn(body, "slow").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine
        .add_task(&format!("{}/stay.bin", server.base))
        .await
        .unwrap();
    common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.pause_task(&created.id).await.unwrap();
    engine.shutdown().await;

    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let tasks = engine.list_tasks().await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, engine::model::TaskStatus::Paused);
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn no_range_partial_reopen_does_not_send_range() {
    let body = vec![7u8; 8 * 1024 * 1024];
    let server = common::TestServer::spawn(body, "slow-nobody").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine
        .add_task(&format!("{}/nobody.bin", server.base))
        .await
        .unwrap();
    common::wait_until(&engine, &created.id, |task| task.bytes_received > 0).await;
    engine.shutdown().await;

    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let task = loop {
        if let Some(task) = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == created.id)
        {
            if task.status == TaskStatus::Failed {
                break task;
            }
        }
        if tokio::time::Instant::now() > deadline {
            panic!("等待失败超时: {:?}", engine.list_tasks().await);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(
        task.error.as_deref(),
        Some("下载失败：已有部分数据且无法续传，已停止重试")
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn missing_accept_ranges_is_reprobed() {
    let body = (0..8 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "slow").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine
        .add_task(&format!("{}/reprobe.bin", server.base))
        .await
        .unwrap();
    common::wait_until(&engine, &created.id, |task| task.bytes_received > 0).await;
    engine.shutdown().await;

    let state_path = dir.join("state").join("tasks.json");
    let text = fs::read_to_string(&state_path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    for task in value.as_array_mut().unwrap() {
        task.as_object_mut().unwrap().remove("accept_ranges");
    }
    fs::write(&state_path, serde_json::to_vec(&value).unwrap()).unwrap();

    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path,
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    let done = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&done.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn resume_with_200_does_not_grow_part() {
    let body = vec![9u8; 8 * 1024 * 1024];
    let (server, flag) = common::TestServer::spawn_flip200(body).await;
    let (engine, dir) = common::test_engine().await;
    let created = engine
        .add_task(&format!("{}/flip.bin", server.base))
        .await
        .unwrap();
    let mid = common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.pause_task(&created.id).await.unwrap();
    let part = dir.join("downloads").join(format!("{}.part", mid.filename));
    let len_before = fs::metadata(&part).unwrap().len();
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    engine.resume_task(&created.id).await.unwrap();
    let failed = common::wait_status(&engine, "failed").await;
    assert_eq!(
        failed.error.as_deref(),
        Some("服务器未按分段响应或文件已变化，请重新下载")
    );
    assert_eq!(fs::metadata(&part).unwrap().len(), len_before);
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn third_task_stays_queued_until_a_slot_frees() {
    let body = vec![3u8; 1024];
    let (server, release) = common::TestServer::spawn_hang(body).await;
    let (engine, dir) = common::test_engine().await;
    let a = engine
        .add_task(&format!("{}/a.bin", server.base))
        .await
        .unwrap();
    let b = engine
        .add_task(&format!("{}/b.bin", server.base))
        .await
        .unwrap();
    let c = engine
        .add_task(&format!("{}/c.bin", server.base))
        .await
        .unwrap();
    common::wait_until(&engine, &a.id, |t| {
        t.status == engine::model::TaskStatus::Running
    })
    .await;
    common::wait_until(&engine, &b.id, |t| {
        t.status == engine::model::TaskStatus::Running
    })
    .await;
    let third = common::wait_until(&engine, &c.id, |t| {
        t.status == engine::model::TaskStatus::Queued
    })
    .await;
    assert_eq!(third.status, engine::model::TaskStatus::Queued);
    engine.remove_task(&c.id).await.unwrap();
    assert!(engine.list_tasks().await.iter().all(|t| t.id != c.id));
    release.notify_waiters();
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn remove_running_task_promotes_queued() {
    let body = vec![3u8; 1024];
    let (server, release) = common::TestServer::spawn_hang(body).await;
    let (engine, dir) = common::test_engine().await;
    let a = engine
        .add_task(&format!("{}/a.bin", server.base))
        .await
        .unwrap();
    let b = engine
        .add_task(&format!("{}/b.bin", server.base))
        .await
        .unwrap();
    let c = engine
        .add_task(&format!("{}/c.bin", server.base))
        .await
        .unwrap();
    let running = common::wait_until(&engine, &a.id, |t| {
        t.status == engine::model::TaskStatus::Running
    })
    .await;
    common::wait_until(&engine, &b.id, |t| {
        t.status == engine::model::TaskStatus::Running
    })
    .await;
    common::wait_until(&engine, &c.id, |t| {
        t.status == engine::model::TaskStatus::Queued
    })
    .await;
    let part = dir
        .join("downloads")
        .join(format!("{}.part", running.filename));
    engine
        .remove_task_with_mode(&a.id, RemoveMode::Delete)
        .await
        .unwrap();
    let tasks = engine.list_tasks().await;
    assert!(tasks.iter().all(|task| task.id != a.id));
    let third = tasks
        .iter()
        .find(|task| task.id == c.id)
        .expect("排队任务仍在");
    assert!(
        matches!(
            third.status,
            engine::model::TaskStatus::Running | engine::model::TaskStatus::Completed
        ),
        "第三个任务状态是 {:?}",
        third.status
    );
    assert!(!part.exists());
    release.notify_waiters();
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

fn stale_running(id: &str, downloads: &std::path::Path, created_at_ms: u64) -> Task {
    Task {
        id: id.to_string(),
        url: format!("http://127.0.0.1:9/{id}.bin"),
        filename: format!("{id}.bin"),
        part_path: downloads
            .join(format!("{id}.bin.part"))
            .to_string_lossy()
            .into_owned(),
        final_path: downloads
            .join(format!("{id}.bin"))
            .to_string_lossy()
            .into_owned(),
        status: TaskStatus::Running,
        error: None,
        total_bytes: Some(100),
        validator: Validator::Disabled,
        created_at_ms,
        pieces: vec![Piece {
            start: 0,
            end: Some(100),
            received: 40,
        }],
        accept_ranges: Some(true),
        completed_at_ms: None,
        speed_limit_bps: 0,
        request_headers: Default::default(),
        auto_retries: 0,
        last_failure_retryable: false,
        auto_retry_at_ms: None,
        provider: "http-range".into(),
        hls_segments_total: None,
        hls_segments_completed: 0,
    }
}

#[tokio::test]
async fn running_task_emits_speed() {
    let body = vec![4u8; 8 * 1024 * 1024];
    let server = common::TestServer::spawn(body, "slow").await;
    let (engine, dir) = common::test_engine().await;
    let mut rx = engine.subscribe();
    engine
        .add_task(&format!("{}/speed.bin", server.base))
        .await
        .unwrap();
    let mut saw_speed = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("进度超时")
            .unwrap();
        if ev.speed_bps > 0 && ev.status == engine::model::TaskStatus::Running {
            saw_speed = true;
            break;
        }
    }
    assert!(saw_speed);
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn idle_worker_splits_a_large_remainder() {
    let head = 64 * 1024;
    let total = head + 16 * 1024 * 1024;
    let body = (0..total).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let (server, ranges) = common::TestServer::spawn_slow_after(body.clone(), head as u64).await;
    let dir = common::scratch_dir();
    fs::create_dir_all(dir.join("downloads")).unwrap();
    fs::create_dir_all(dir.join("state")).unwrap();
    let part = dir.join("downloads").join("split.bin.part");
    let final_path = dir.join("downloads").join("split.bin");
    fs::File::create(&part)
        .unwrap()
        .set_len(total as u64)
        .unwrap();
    save_tasks(
        &dir.join("state").join("tasks.json"),
        &[Task {
            id: "split-1".into(),
            url: format!("{}/split.bin", server.base),
            filename: "split.bin".into(),
            part_path: part.to_string_lossy().into_owned(),
            final_path: final_path.to_string_lossy().into_owned(),
            status: TaskStatus::Running,
            error: None,
            total_bytes: Some(total as u64),
            validator: Validator::Disabled,
            created_at_ms: 1,
            pieces: vec![
                Piece {
                    start: 0,
                    end: Some(head as u64),
                    received: 0,
                },
                Piece {
                    start: head as u64,
                    end: Some(total as u64),
                    received: 0,
                },
            ],
            accept_ranges: Some(true),
            completed_at_ms: None,
            speed_limit_bps: 0,
            request_headers: Default::default(),
            auto_retries: 0,
            last_failure_retryable: false,
            auto_retry_at_ms: None,
            provider: "http-range".into(),
            hls_segments_total: None,
            hls_segments_completed: 0,
        }],
    )
    .unwrap();
    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
        stall_timeout: std::time::Duration::from_secs(2),
    })
    .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Some(task) = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == "split-1")
        {
            if task.status == TaskStatus::Failed {
                panic!("任务失败: {:?}", task.error);
            }
            if task.status == TaskStatus::Completed {
                break;
            }
        }
        if tokio::time::Instant::now() > deadline {
            panic!("切分下载超时, ranges={:?}", ranges.lock().unwrap().clone());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let saved = fs::read(&final_path).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    let starts = ranges.lock().unwrap().clone();
    assert!(
        starts
            .iter()
            .any(|start| *start != 0 && *start != head as u64),
        "应切开大段后从中间续传，实际 Range 起点 {starts:?}"
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn stalled_connection_resumes_on_a_new_request() {
    let total = 1024 * 1024;
    let body = (0..total).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let (server, ranges) = common::TestServer::spawn_stall_first(body.clone()).await;
    let (engine, dir) = common::test_engine().await;
    let started = tokio::time::Instant::now();
    let created = engine
        .add_task(&format!("{}/stall.bin", server.base))
        .await
        .unwrap();
    let deadline = started + std::time::Duration::from_secs(22);
    loop {
        if let Some(task) = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == created.id)
        {
            if task.status == TaskStatus::Failed {
                panic!("任务失败: {:?}", task.error);
            }
            if task.status == TaskStatus::Completed {
                break;
            }
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "卡住后续传超时, ranges={:?}",
                ranges.lock().unwrap().clone()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(22),
        "应在 15 秒无数据后换连接，而不是干等到原连接恢复"
    );
    let saved = fs::read(dir.join("downloads").join(&created.filename)).unwrap();
    assert_eq!(
        Sha256::digest(&saved).as_slice(),
        Sha256::digest(&body).as_slice()
    );
    let starts = ranges.lock().unwrap().clone();
    assert!(
        starts.iter().any(|start| *start > 0),
        "卡住后应从已收到的位置重开请求，实际 Range 起点 {starts:?}"
    );
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}
