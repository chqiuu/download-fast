mod common;

#[allow(unused_imports)]
use engine::engine::{Engine, EngineConfig};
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
