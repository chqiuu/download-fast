mod common;

use engine::probe::{http_client, probe};

#[tokio::test]
async fn head_reads_length_ranges_and_filename() {
    let server = common::TestServer::spawn(b"hello".to_vec(), "range").await;
    let found = probe(&http_client(), &format!("{}/demo.bin", server.base))
        .await
        .unwrap();
    assert_eq!(found.total_bytes, Some(5));
    assert!(found.accept_ranges);
    assert_eq!(found.etag.as_deref(), Some("\"v1\""));
    assert_eq!(found.filename, "demo.bin");
}

#[tokio::test]
async fn falls_back_when_head_is_405() {
    let server = common::TestServer::spawn(b"abcdef".to_vec(), "head405").await;
    let found = probe(&http_client(), &server.base).await.unwrap();
    assert_eq!(found.total_bytes, Some(6));
    assert!(found.accept_ranges);
}

#[tokio::test]
async fn missing_file_is_an_error() {
    let server = common::TestServer::spawn(Vec::new(), "missing").await;
    let err = probe(&http_client(), &server.base).await.unwrap_err();
    assert!(err.contains("404"), "{err}");
}

#[tokio::test]
async fn forbidden_error_includes_short_body() {
    let server = common::TestServer::spawn(Vec::new(), "expired").await;
    let err = probe(&http_client(), &server.base).await.unwrap_err();
    assert_eq!(err, "服务器返回 403：Auth failed: credentials expired");
}
