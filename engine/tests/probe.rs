mod common;

use engine::model::Validator;
use engine::probe::{http_client, probe};

#[tokio::test]
async fn head_reads_length_ranges_and_filename() {
    let server = common::TestServer::spawn(b"hello".to_vec(), "range").await;
    let found = probe(&http_client(), &format!("{}/demo.bin", server.base))
        .await
        .unwrap();
    assert_eq!(found.total_bytes, Some(5));
    assert!(found.accept_ranges);
    assert_eq!(found.validator, Validator::Etag("\"v1\"".into()));
    assert_eq!(found.filename, "demo.bin");
}

/// HEAD 与 GET 返回不同 ETag、且不接受 If-Range 的服务器（带缓存代理的 nginx 常见）。
/// 探测必须照样认出支持分段，并且不能选一个会让请求退回 200 的校验器。
#[tokio::test]
async fn split_etag_server_still_probes_as_ranged() {
    let server = common::TestServer::spawn(vec![1u8; 4096], "split-etag").await;
    let found = probe(&http_client(), &format!("{}/demo.bin", server.base))
        .await
        .unwrap();
    assert_eq!(found.total_bytes, Some(4096));
    assert!(found.accept_ranges, "GET 返回 206，就该认定支持分段");
    assert!(
        found.validator != Validator::Etag("\"head-etag\"".into())
            && found.validator != Validator::Etag("\"get-etag\"".into()),
        "这个服务器不接受任何 ETag 校验器，不该选它：{:?}",
        found.validator
    );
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
