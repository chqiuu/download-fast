# download-fast 第一版 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 做一个 macOS / Windows 桌面下载器：粘贴 HTTP(S) 直链，多连接分段下载，任务可暂停、继续、删除，重启后自动续传正在进行的任务。

**Architecture:** `engine` 是纯 Rust 库，跑在自己的 tokio 线程里，用命令通道改任务状态。Tauri 窗口只调用这个库，并用事件把进度推到一页中文界面。界面不发下载请求。

**Tech Stack:** Rust 2021、reqwest（rustls，关闭默认特性）、tokio、serde、Tauri 2、Vite、原生 TypeScript。

## Global Constraints

- 只接受 `http://` 与 `https://`。其他协议不创建任务，错误文案为「只支持 HTTP 和 HTTPS 链接」。
- 重定向最多 10 次。先 `HEAD`；405 或 501 时再发 `Range: bytes=0-0` 的 `GET`。
- `MIN_PIECE = 4 * 1024 * 1024`。每个文件最多 16 条连接、最多 256 块。同时最多 2 个任务为 `running`。
- 有 `Content-Length`、服务器接受分段、且长度大于 4 MiB 时，块大小 = `max(4 MiB, ceil(长度 / 256))`，连接数 = `min(16, 块数)`。其余情况 1 条连接、1 块。
- `pieces[].end` 是不含在内的结束偏移。未知长度时 `end` 为 `null`。
- 有结束位置的块必须收到 `206`。续传时期望 `206` 却收到 `200` 时，任务失败，不把响应体写入 `.part`，错误为「服务器未按分段响应或文件已变化，请重新下载」。
- 每一块最多重试 3 次。连续 30 秒没有新字节算一次失败。失败后取消同一任务的其他连接，保留已写入字节。
- 进度事件名 `download://progress`，约每 200 毫秒一次。`tasks.json` 约每 1 秒写一次，暂停、继续、完成、失败、退出时额外写一次。
- JSON 损坏时改名为 `tasks.json.bak`，从空列表启动。
- 文件名去掉路径分隔符、控制字符和 `\ / : * ? " < > |`，最长 200 个字符。空则 `download`。重名在扩展名前加 ` (1)`、` (2)`。
- 保存位置是系统「下载」文件夹。状态文件是应用数据目录下的 `download-fast/tasks.json`。
- 下载使用 `reqwest` + `rustls`，关闭自动解压（否则 `Content-Length` 与正文不一致）。
- 第一版没有浏览器扩展、yt-dlp、ffmpeg、分类、限速、保存目录选择器。
- 库代码不写 `#[cfg(windows)]` / `#[cfg(target_os)]` 分支。
- 提交说明使用中文。

## File Structure

| 文件 | 职责 |
| --- | --- |
| `Cargo.toml` | workspace，成员 `engine` 与 `src-tauri` |
| `engine/src/model.rs` | 任务、分块、切块纯函数 |
| `engine/src/filename.rs` | 文件名清理与避让重名 |
| `engine/src/urlcheck.rs` | 协议校验 |
| `engine/src/probe.rs` | HEAD / Range 探测 |
| `engine/src/store.rs` | `tasks.json` 读写 |
| `engine/src/engine.rs` | 调度、下载、暂停、续传、进度 |
| `engine/src/lib.rs` | 公开上述类型与 `Engine` |
| `engine/tests/common/mod.rs` | 本机 HTTP 测试服务 |
| `engine/tests/download.rs` | 规格里的 7 项引擎测试 |
| `src-tauri/` | Tauri 进程，把命令转给 `Engine` |
| `ui/` | 一页中文界面 |

引擎在 Task 10 结束时就可以单独测完。窗口从 Task 11 开始。

---

### Task 1: 切块规划

**Files:**
- Create: `Cargo.toml`
- Create: `engine/Cargo.toml`
- Create: `engine/src/lib.rs`
- Create: `engine/src/model.rs`
- Test: `engine/src/model.rs`（模块内单元测试）

**Interfaces:**
- Consumes: 无
- Produces:
  - `pub const MIN_PIECE: u64`
  - `pub const MAX_CONNECTIONS: usize`
  - `pub const MAX_PIECES: usize`
  - `pub const MAX_ACTIVE_TASKS: usize`
  - `pub struct Piece { pub start: u64, pub end: Option<u64>, pub received: u64 }`
  - `pub fn plan_pieces(total_bytes: Option<u64>, accept_ranges: bool) -> Vec<Piece>`
  - `pub fn connection_count(pieces: &[Piece]) -> usize`

- [ ] **Step 1: 建立 workspace 并写失败测试**

`Cargo.toml`:

```toml
[workspace]
resolver = "2"
members = ["engine"]
```

`engine/Cargo.toml`:

```toml
[package]
name = "engine"
version = "0.1.0"
edition = "2021"

[dependencies]
```

`engine/src/lib.rs`:

```rust
pub mod model;
```

在 `engine/src/model.rs` 底部先只放测试，函数尚未存在：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_or_unknown_or_no_range_is_one_piece() {
        assert_eq!(
            plan_pieces(None, true),
            vec![Piece { start: 0, end: None, received: 0 }]
        );
        assert_eq!(
            plan_pieces(Some(MIN_PIECE), true),
            vec![Piece { start: 0, end: Some(MIN_PIECE), received: 0 }]
        );
        assert_eq!(
            plan_pieces(Some(MIN_PIECE * 8), false),
            vec![Piece { start: 0, end: Some(MIN_PIECE * 8), received: 0 }]
        );
        assert_eq!(connection_count(&plan_pieces(Some(MIN_PIECE), true)), 1);
    }

    #[test]
    fn eight_mib_ranges_split_into_two_pieces() {
        let pieces = plan_pieces(Some(MIN_PIECE * 2), true);
        assert_eq!(
            pieces,
            vec![
                Piece { start: 0, end: Some(MIN_PIECE), received: 0 },
                Piece { start: MIN_PIECE, end: Some(MIN_PIECE * 2), received: 0 },
            ]
        );
        assert_eq!(connection_count(&pieces), 2);
    }

    #[test]
    fn piece_count_never_exceeds_256_and_connections_cap_at_16() {
        let total = MIN_PIECE * 1000;
        let pieces = plan_pieces(Some(total), true);
        assert!(pieces.len() <= MAX_PIECES);
        assert_eq!(pieces.first().unwrap().start, 0);
        assert_eq!(pieces.last().unwrap().end, Some(total));
        let mut cursor = 0u64;
        for piece in &pieces {
            assert_eq!(piece.start, cursor);
            cursor = piece.end.unwrap();
        }
        assert_eq!(connection_count(&pieces), MAX_CONNECTIONS);
    }
}
```

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine plan_pieces -- --nocapture`

Expected: FAIL，编译错误 `cannot find function plan_pieces`。

- [ ] **Step 3: 实现切块**

把 `engine/src/model.rs` 换成：

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub start: u64,
    pub end: Option<u64>,
    pub received: u64,
}

pub const MIN_PIECE: u64 = 4 * 1024 * 1024;
pub const MAX_CONNECTIONS: usize = 16;
pub const MAX_PIECES: usize = 256;
pub const MAX_ACTIVE_TASKS: usize = 2;

pub fn plan_pieces(total_bytes: Option<u64>, accept_ranges: bool) -> Vec<Piece> {
    let Some(total) = total_bytes else {
        return vec![Piece { start: 0, end: None, received: 0 }];
    };
    if !accept_ranges || total <= MIN_PIECE {
        return vec![Piece { start: 0, end: Some(total), received: 0 }];
    }
    let piece_size = MIN_PIECE.max(total.div_ceil(MAX_PIECES as u64));
    let mut pieces = Vec::new();
    let mut start = 0u64;
    while start < total {
        let end = (start + piece_size).min(total);
        pieces.push(Piece { start, end: Some(end), received: 0 });
        start = end;
    }
    pieces
}

pub fn connection_count(pieces: &[Piece]) -> usize {
    pieces.len().clamp(1, MAX_CONNECTIONS)
}
```

测试模块接在文件末尾，内容与 Step 1 相同。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --lib -- --nocapture`

Expected: PASS，3 个测试通过。

- [ ] **Step 5: 提交**

```bash
git add Cargo.toml engine
git commit -m "$(cat <<'EOF'
添加下载库骨架和切块规划。

大文件按 4 MiB 下限拆块，块数不超过 256，连接数不超过 16。

EOF
)"
```

---

### Task 2: 文件名

**Files:**
- Create: `engine/src/filename.rs`
- Modify: `engine/src/lib.rs`

**Interfaces:**
- Consumes: 无
- Produces:
  - `pub fn sanitize_filename(raw: &str) -> String`
  - `pub fn allocate_paths(dir: &std::path::Path, filename: &str) -> (std::path::PathBuf, std::path::PathBuf)`
  - 返回值是 `(final_path, part_path)`，`part_path` 为 `final_path` 加后缀 `.part`

- [ ] **Step 1: 写失败测试**

`engine/src/filename.rs`:

```rust
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch() -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("download-fast-name-{n}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn strips_path_and_controls_and_falls_back() {
        assert_eq!(sanitize_filename("a/b\\c:d*?.bin"), "abcd.bin");
        assert_eq!(sanitize_filename("  \u{0001}  "), "download");
        assert_eq!(sanitize_filename(""), "download");
        let long = "字".repeat(250);
        assert!(sanitize_filename(&long).chars().count() <= 200);
    }

    #[test]
    fn avoids_existing_file_and_part() {
        let dir = scratch();
        fs::write(dir.join("a.bin"), b"x").unwrap();
        let (final_path, part_path) = allocate_paths(&dir, "a.bin");
        assert_eq!(final_path, dir.join("a (1).bin"));
        assert_eq!(part_path, dir.join("a (1).bin.part"));
        fs::write(&part_path, b"y").unwrap();
        let (final_path, _) = allocate_paths(&dir, "a.bin");
        assert_eq!(final_path, dir.join("a (2).bin"));
        let _ = fs::remove_dir_all(&dir);
    }
}
```

`engine/src/lib.rs` 增加 `pub mod filename;`

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine sanitize_filename -- --nocapture`

Expected: FAIL，`cannot find function sanitize_filename`。

- [ ] **Step 3: 实现文件名函数**

在测试模块之前插入：

```rust
pub fn sanitize_filename(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= 200 {
            break;
        }
    }
    let trimmed = out.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn allocate_paths(dir: &Path, filename: &str) -> (PathBuf, PathBuf) {
    let clean = sanitize_filename(filename);
    let mut index = 0usize;
    loop {
        let candidate = numbered(&clean, index);
        let final_path = dir.join(&candidate);
        let part_path = dir.join(format!("{candidate}.part"));
        if !final_path.exists() && !part_path.exists() {
            return (final_path, part_path);
        }
        index += 1;
    }
}

fn numbered(filename: &str, index: usize) -> String {
    if index == 0 {
        return filename.to_string();
    }
    match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.contains(['/', '\\']) => {
            format!("{stem} ({index}).{ext}")
        }
        _ => format!("{filename} ({index})"),
    }
}
```

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --lib filename -- --nocapture`

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine/src/filename.rs engine/src/lib.rs
git commit -m "$(cat <<'EOF'
添加文件名清理和重名避让。

下载文件名去掉路径字符，遇到已有文件或 .part 时自动编号。

EOF
)"
```

---

### Task 3: 协议校验

**Files:**
- Create: `engine/src/urlcheck.rs`
- Modify: `engine/src/lib.rs`

**Interfaces:**
- Consumes: 无
- Produces: `pub fn validate_url(url: &str) -> Result<(), String>`

- [ ] **Step 1: 写失败测试**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_only() {
        assert_eq!(validate_url("https://example.com/a.bin"), Ok(()));
        assert_eq!(validate_url("http://127.0.0.1/a"), Ok(()));
        assert_eq!(
            validate_url("ftp://example.com/a"),
            Err("只支持 HTTP 和 HTTPS 链接".to_string())
        );
        assert_eq!(validate_url("not a url"), Err("链接格式不正确".to_string()));
    }
}
```

`lib.rs` 增加 `pub mod urlcheck;`。此测试在实现 `validate_url` 之前会编译失败。先只提交测试函数和 `use` 所在文件，函数体留到 Step 3。Step 1 的文件里不要定义 `validate_url`。

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine accepts_http_and_https_only -- --nocapture`

Expected: FAIL，编译错误 `cannot find function validate_url`。

- [ ] **Step 3: 实现校验**

`engine/Cargo.toml` 增加依赖。Run:

```bash
cargo add --package engine reqwest --no-default-features --features rustls-tls,stream,http2
```

`engine/src/urlcheck.rs` 在测试之前：

```rust
pub fn validate_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "链接格式不正确".to_string())?;
    match parsed.scheme() {
        "http" | "https" => Ok(()),
        _ => Err("只支持 HTTP 和 HTTPS 链接".to_string()),
    }
}
```

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine accepts_http_and_https_only -- --nocapture`

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
拒绝 HTTP 和 HTTPS 以外的下载链接。

ftp 和其他无法解析的地址在创建任务前就返回中文错误。

EOF
)"
```

---

### Task 4: 探测

**Files:**
- Create: `engine/src/probe.rs`
- Create: `engine/tests/common/mod.rs`
- Create: `engine/tests/probe.rs`
- Modify: `engine/src/lib.rs`

**Interfaces:**
- Consumes: `filename::sanitize_filename`
- Produces:
  - `pub struct Probe { pub final_url: String, pub total_bytes: Option<u64>, pub accept_ranges: bool, pub etag: Option<String>, pub filename: String }`
  - `pub async fn probe(client: &reqwest::Client, url: &str) -> Result<Probe, String>`
  - `pub fn http_client() -> reqwest::Client`
  - 测试服务 `common::TestServer`：`range_file`、`no_range`、`missing`。`base` 字段是 `http://127.0.0.1:{port}`

- [ ] **Step 1: 写测试服务和失败测试**

`engine/tests/common/mod.rs` 放一个只支持本测试需要的 HTTP/1.1 服务。监听 `127.0.0.1:0`。`HEAD` 与 `GET` 都读请求头。查询参数 `mode`：

- `range`：`Accept-Ranges: bytes`，`Content-Length` 为正文长度，`ETag: "v1"`，`Content-Disposition: attachment; filename="demo.bin"`。带 `Range: bytes=start-end` 时返回 `206` 和对应切片；不带 Range 时返回 `200` 和全文。
- `nobody`：`200`，无 `Accept-Ranges`，无 `Content-Length`，`GET` 忽略 `Range`，正文是全文，然后关闭连接。
- `missing`：`404`，正文 `nope`。

响应头必须含 `Connection: close`。读请求时最多读 8 KiB 头。

`engine/tests/probe.rs`:

```rust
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
```

`head405` 模式：`HEAD` 返回 `405` 且无正文；随后的 `GET Range: bytes=0-0` 返回 `206`，`Content-Range: bytes 0-0/6`。

`engine/Cargo.toml` 的 `[dev-dependencies]` 需要 tokio。Run:

```bash
cargo add --package engine --dev tokio --features macros,rt-multi-thread,time,io-util,net,sync
cargo add --package engine tokio --features macros,rt-multi-thread,time,io-util,sync
```

`lib.rs` 增加 `pub mod probe;`。

`engine/tests/common/mod.rs` 的第一版实现如下。后面的任务只追加模式，不改已有 `range` / `head405` / `nobody` / `missing` 的响应。

```rust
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
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let head = text.lines().next().unwrap_or("");
                    let is_head = head.starts_with("HEAD ");
                    let range = text.lines().find_map(|line| {
                        let rest = line.strip_prefix("Range:").or_else(|| line.strip_prefix("range:"))?;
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
        Self { base: format!("http://127.0.0.1:{port}") }
    }
}

fn headers(status: &str, extra: &str, body_len: usize) -> Vec<u8> {
    format!("{status}\r\nContent-Length: {body_len}\r\n{extra}Connection: close\r\n\r\n").into_bytes()
}

fn full(body: &[u8], ranges: bool) -> Vec<u8> {
    let mut extra = "Content-Disposition: attachment; filename=\"demo.bin\"\r\nETag: \"v1\"\r\n".to_string();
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
    let slice = if start < body.len() { &body[start..=end] } else { &[] };
    let extra = format!(
        "Content-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nContent-Disposition: attachment; filename=\"demo.bin\"\r\nETag: \"v1\"\r\n",
        body.len()
    );
    let mut out = headers("HTTP/1.1 206 Partial Content", &extra, slice.len());
    out.extend_from_slice(slice);
    out
}
```

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test probe -- --nocapture`

Expected: FAIL，`cannot find probe` 或模块不存在。

- [ ] **Step 3: 实现 client 与 probe**

`http_client`：`reqwest::Client::builder()`，`redirect(Policy::limited(10))`，`connect_timeout(15s)`，`no_gzip()`，`no_brotli()`，`no_deflate()`，`use_rustls_tls()`。不要设置整体 `timeout`，否则大文件会被截断。

`probe` 顺序：

1. `HEAD`。状态是 405 或 501，或网络层失败且还没有可用头时，改发 `GET`，头 `Range: bytes=0-0`。
2. 状态码 `>= 400`：返回 `服务器返回 {status}`。连接失败返回 `无法连接：{error}`。
3. `accept_ranges`：响应头 `Accept-Ranges` 含 `bytes`（不区分大小写），或者状态是 `206`。
4. 若 `HEAD` 成功但 `Accept-Ranges` 不含 `bytes`，再发一次 `GET Range: bytes=0-0`。`206` 则 `accept_ranges = true`，总长度取 `Content-Range` 里 `/` 后面的数字。`200` 则 `accept_ranges = false`。读完并丢弃这次探测正文，不写入文件。
5. `total_bytes` 优先 `Content-Length`，其次 `Content-Range` 的总长度。都没有则为 `None`。
6. `etag` 原样保留头的值。
7. 文件名用 `filename::sanitize_filename`。来源顺序：`Content-Disposition` 的 `filename*=UTF-8''` 百分号解码，然后是 `filename="..."`，然后是 URL 路径最后一段。

`Content-Range` 示例：`bytes 0-0/6`。只解析这一种 `bytes` 形式。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --test probe -- --nocapture`

Expected: PASS，3 个测试通过。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
探测文件大小、分段支持和文件名。

HEAD 被拒绝时改用单字节范围请求，避免把不支持分段误判成支持。

EOF
)"
```

---

### Task 5: 任务 JSON

**Files:**
- Modify: `engine/src/model.rs`
- Create: `engine/src/store.rs`
- Modify: `engine/src/lib.rs`

**Interfaces:**
- Consumes: `Piece`
- Produces:
  - `pub enum TaskStatus { Queued, Running, Paused, Completed, Failed }`，serde rename 为小写
  - `pub struct Task`，字段与规格 JSON 一致：`id` `url` `filename` `part_path` `final_path` `status` `error` `total_bytes` `etag` `created_at_ms` `pieces`
  - `impl Task { pub fn bytes_received(&self) -> u64 }`
  - `pub fn load_tasks(path: &Path) -> Result<Vec<Task>, String>`
  - `pub fn save_tasks(path: &Path, tasks: &[Task]) -> Result<(), String>`

- [ ] **Step 1: 写失败测试**

在 `engine/src/store.rs`：

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Piece, Task, TaskStatus};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch() -> std::path::PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("download-fast-store-{n}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample() -> Task {
        Task {
            id: "id-1".into(),
            url: "https://example.com/a.bin".into(),
            filename: "a.bin".into(),
            part_path: "/tmp/a.bin.part".into(),
            final_path: "/tmp/a.bin".into(),
            status: TaskStatus::Running,
            error: None,
            total_bytes: Some(10),
            etag: Some("\"abc\"".into()),
            created_at_ms: 1,
            pieces: vec![Piece { start: 0, end: Some(10), received: 4 }],
        }
    }

    #[test]
    fn round_trip_and_corrupt_backup() {
        let dir = scratch();
        let path = dir.join("tasks.json");
        save_tasks(&path, &[sample()]).unwrap();
        let loaded = load_tasks(&path).unwrap();
        assert_eq!(loaded[0].bytes_received(), 4);
        assert_eq!(loaded[0].status, TaskStatus::Running);
        fs::write(&path, b"{").unwrap();
        let loaded = load_tasks(&path).unwrap();
        assert!(loaded.is_empty());
        assert!(dir.join("tasks.json.bak").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
```

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine round_trip_and_corrupt_backup -- --nocapture`

Expected: FAIL，类型或函数不存在。

- [ ] **Step 3: 实现模型与存储**

Run: `cargo add --package engine serde --features derive && cargo add --package engine serde_json`

`TaskStatus` 使用 `#[serde(rename_all = "lowercase")]`。`Task` 与 `Piece` 派生 `Debug, Clone, PartialEq, Serialize, Deserialize`。`Piece` 已存在，补上派生宏，不要改字段名。

`save_tasks` 先把目录创建出来，再把 JSON 写到同目录的 `tasks.json.tmp`，然后 `rename` 覆盖目标，避免写到一半。

`load_tasks`：文件不存在返回空 `Vec`。解析失败时 `set_extension("json.bak")` 并 `rename`，返回空 `Vec`。IO 错误返回 `Err`，内容损坏不是 `Err`。

`bytes_received` 是各块 `received` 之和。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine round_trip_and_corrupt_backup -- --nocapture`

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
把任务进度写入 JSON，损坏时保留备份。

原子替换避免写到一半的进度文件，解析失败则改名为 tasks.json.bak。

EOF
)"
```

---

### Task 6: 单连接下载与拒绝 ftp

**Files:**
- Create: `engine/src/engine.rs`
- Modify: `engine/src/lib.rs`
- Modify: `engine/tests/common/mod.rs`
- Modify: `engine/tests/download.rs`（新建）

**Interfaces:**
- Consumes: `validate_url`、`probe`、`http_client`、`plan_pieces`、`allocate_paths`、`load_tasks`、`save_tasks`、`Task`、`MAX_ACTIVE_TASKS`
- Produces:
  - `pub struct EngineConfig { pub download_dir: PathBuf, pub state_path: PathBuf }`
  - `pub struct TaskSnapshot { pub id: String, pub url: String, pub filename: String, pub status: TaskStatus, pub error: Option<String>, pub total_bytes: Option<u64>, pub bytes_received: u64, pub speed_bps: u64 }`
  - `pub struct Engine`
  - `Engine::open(config) -> Result<Engine, String>`：自己起线程和 tokio runtime
  - `async fn add_task(&self, url: &str) -> Result<TaskSnapshot, String>`
  - `async fn list_tasks(&self) -> Vec<TaskSnapshot>`
  - `async fn shutdown(&self)`：取消进行中的请求，但 `running` 保持 `running`，并写盘
  - `Engine` 是 `Clone + Send + Sync`

- [ ] **Step 1: 写失败测试**

`common::test_engine`、`wait_status`、`wait_until` 放在 `engine/tests/common/mod.rs`：

```rust
use engine::engine::{Engine, EngineConfig};
use engine::model::{TaskSnapshot, TaskStatus};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub async fn test_engine() -> (Engine, PathBuf) {
    let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("download-fast-run-{n}"));
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
    })
    .unwrap();
    (engine, dir)
}

pub async fn wait_until(
    engine: &Engine,
    id: &str,
    mut pred: impl FnMut(&TaskSnapshot) -> bool,
) -> TaskSnapshot {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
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

pub async fn wait_status(engine: &Engine, want: &str) -> TaskSnapshot {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let tasks = engine.list_tasks().await;
        if let Some(task) = tasks.into_iter().find(|t| status_name(&t.status) == want) {
            if want != "failed" && task.status == TaskStatus::Failed {
                panic!("任务失败: {:?}", task.error);
            }
            return task;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("等待状态 {want} 超时");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

fn status_name(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Queued => "queued",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Completed => "completed",
        TaskStatus::Failed => "failed",
    }
}
```

`wait_until` 在断言「已经失败」的测试里不能把 `Failed` 当成 panic。`resume_with_200_does_not_grow_part` 使用 `wait_status(..., "failed")`，不要用 `wait_until`。

`engine/tests/download.rs`：

```rust
mod common;

use engine::engine::{Engine, EngineConfig};
use sha2::{Digest, Sha256};
use std::fs;

#[tokio::test]
async fn ftp_does_not_create_a_task() {
    let (engine, dir) = common::test_engine().await;
    let err = engine.add_task("ftp://example.com/a.bin").await.unwrap_err();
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
    engine.add_task(&format!("{}/file.bin", server.base)).await.unwrap();
    let task = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&task.filename)).unwrap();
    assert_eq!(Sha256::digest(&saved).as_slice(), Sha256::digest(&body).as_slice());
    assert!(!dir.join("downloads").join(format!("{}.part", task.filename)).exists());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}
```

`common::test_engine` 创建临时目录，`download_dir = dir/downloads`，`state_path = dir/state/tasks.json`，调用 `Engine::open`。

`common::wait_status` 每 50 毫秒 `list_tasks`，直到该状态或 10 秒超时。失败状态带 `error` 时 panic 并打印 error。

Run: `cargo add --package engine --dev sha2`

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test download -- --nocapture`

Expected: FAIL，`Engine` 不存在。

- [ ] **Step 3: 实现单连接引擎**

`Engine::open` 用 `std::thread` 启动名为 `download-engine` 的线程，线程内 `tokio::runtime::Builder::new_multi_thread().enable_all().build()`。外部用 `std::sync::mpsc::sync_channel(1)` 取回 `Engine` 手柄。手柄内部是 `tokio::sync::mpsc::Sender<Cmd>`。

`Cmd` 至少包含 `Add`、`List`、`Shutdown`，每个带 `tokio::sync::oneshot` 回复。公开方法把命令发进通道并 `await` 回复。这些方法可在 Tauri 的 runtime 上调用，真正的下载跑在引擎线程。

引擎循环拥有 `Vec<Task>`。`Add` 调用 `validate_url` 和 `probe`。探测失败只通过 oneshot 返回错误，不插入任务。成功则 `allocate_paths`、`plan_pieces`、`File::create(part_path)`、状态 `queued`、`id` 用 `uuid` v4、`created_at_ms` 用系统时间。然后写盘，并在 running 数量小于 `MAX_ACTIVE_TASKS` 时把最早的 `queued` 改成 `running` 并开始下载。

Run: `cargo add --package engine uuid --features v4 && cargo add --package engine tokio-util`

这一任务的下载只处理 `pieces.len() == 1`。请求：

- `end` 是 `Some` 且 `accept_ranges` 为真：`Range: bytes={start+received}-{end-1}`，期望 `206`。
- 否则不带 `Range`，期望 `200`，并且 `received` 必须还是 0。从偏移 0 写入。

有 `etag` 时加 `If-Range`。正文用 `bytes_stream`，每读到一块就 `seek` 到 `piece.start + received` 再写入。`Mutex<tokio::fs::File>` 保护这个文件。每段读用 `tokio::time::timeout(Duration::from_secs(30), ...)`。超时或 IO 错误重试，最多 3 次，只请求剩余字节。3 次后状态 `failed`，`error` 为 `下载失败：{原因}`。磁盘错误的 `error` 为 `磁盘写入失败：{原因}`。

写完且 `received` 等于块长度（未知长度则流正常结束）后，`rename` part 为 `final_path`，状态 `completed`，`total_bytes` 若原来为空则写成实际字节数。`shutdown` 取消 token，不把 `running` 改成 `paused`，并 `save_tasks`。

`list_tasks` 把 `Task` 映射成 `TaskSnapshot`，此任务里 `speed_bps` 固定为 0。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --test download ftp_does_not_create_a_task no_range_download_matches_hash -- --nocapture`

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
用单连接完成不支持分段的下载。

非法协议不会进入任务列表，下完后 .part 会改成正式文件。

EOF
)"
```

---

### Task 7: 分段并行下载

**Files:**
- Modify: `engine/src/engine.rs`
- Modify: `engine/tests/download.rs`

**Interfaces:**
- Consumes: Task 6 的 `Engine::add_task`
- Produces: 同一 `add_task`。一个任务内按 `connection_count` 启动这么多个 worker，每个 worker 从尚未完成的块里领取下一块。

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn ranged_eight_mib_matches_hash() {
    let body = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "range").await;
    let (engine, dir) = common::test_engine().await;
    engine.add_task(&format!("{}/model.bin", server.base)).await.unwrap();
    let task = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&task.filename)).unwrap();
    assert_eq!(Sha256::digest(&saved).as_slice(), Sha256::digest(&body).as_slice());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}
```

8 MiB 按 Task 1 会分成 2 块。测试服务必须能同时处理两个 `Range` 请求。

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test download ranged_eight_mib_matches_hash -- --nocapture`

Expected: FAIL。只支持单块时，第二块不会被下载，哈希不一致或任务失败。

- [ ] **Step 3: 并行领取分块**

用下面的行为替换 Task 6 里「只下载第一块」的路径：

- 进行中的块索引用 `Mutex<Vec<bool>>` 或一个 `tokio::sync::Mutex<usize>` 游标表示下一未领块。
- worker 数量是 `connection_count(&pieces)`。
- 每个 worker 循环领取 `received < length` 的块。块长是 `end - start`，`end` 为 `None` 时只有一个 worker 读到流结束。
- 每个请求的 Range 起点是 `start + received`，终点是 `end - 1`。
- `206` 的 `Content-Range` 起点必须等于请求起点。不相等则这一次尝试失败。
- 任一 worker 在 3 次重试后失败：`CancellationToken::cancel()`，其他 worker 退出，任务 `failed`，不 `rename`。
- 全部块完成后只 `rename` 一次。

文件写入仍经过同一个 `Mutex<File>`。不要把任务 `Vec` 的锁留在 `seek`/`write` 期间。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --test download -- --nocapture`

Expected: PASS，包含 Task 6 的两个测试和本测试。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
按分块并行下载并校验完整文件。

空闲连接领取下一块，单块失败三次后取消同一任务的其他连接。

EOF
)"
```

---

### Task 8: 暂停与继续

**Files:**
- Modify: `engine/src/engine.rs`
- Modify: `engine/tests/common/mod.rs`
- Modify: `engine/tests/download.rs`

**Interfaces:**
- Consumes: `Engine`
- Produces:
  - `async fn pause_task(&self, id: &str) -> Result<(), String>`
  - `async fn resume_task(&self, id: &str) -> Result<(), String>`
  - `pause_task` 把 `running` 改成 `paused` 并写盘
  - `resume_task` 接受 `paused` 或 `failed`，改成 `queued`，有空位则启动

- [ ] **Step 1: 写失败测试**

测试服务增加 `slow` 模式：与 `range` 相同，但每写出 64 KiB 后 `sleep` 30 毫秒。

```rust
#[tokio::test]
async fn pause_then_resume_matches_hash() {
    let body = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let server = common::TestServer::spawn(body.clone(), "slow").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine.add_task(&format!("{}/slow.bin", server.base)).await.unwrap();
    common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.pause_task(&created.id).await.unwrap();
    let paused = common::wait_until(&engine, &created.id, |t| t.status == engine::model::TaskStatus::Paused).await;
    assert!(paused.bytes_received > 0);
    assert!(paused.bytes_received < body.len() as u64);
    engine.resume_task(&created.id).await.unwrap();
    let done = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&done.filename)).unwrap();
    assert_eq!(Sha256::digest(&saved).as_slice(), Sha256::digest(&body).as_slice());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}
```

`wait_until` 在 `common` 里，10 秒超时。

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test download pause_then_resume_matches_hash -- --nocapture`

Expected: FAIL，`pause_task` 不存在。

- [ ] **Step 3: 实现暂停与继续**

`pause_task`：找到任务，取消它的 `CancellationToken`，状态设为 `paused`，`error` 清空，立刻 `save_tasks`。worker 看到取消后退出，且不得把状态改回 `failed` 或 `completed`。

`resume_task`：只接受 `paused` 和 `failed`。其他状态返回 `当前状态不能继续`。把状态设为 `queued`，`error` 清空，写盘，然后走 Task 6 的调度。继续下载时 Range 起点使用已经持久化的 `received`。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --test download pause_then_resume_matches_hash -- --nocapture`

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
支持在同一进程内暂停并继续下载。

继续时从每块已收到的偏移请求剩余字节，完成后哈希与源文件一致。

EOF
)"
```

---

### Task 9: 退出后从 JSON 续传

**Files:**
- Modify: `engine/src/engine.rs`
- Modify: `engine/tests/download.rs`

**Interfaces:**
- Consumes: `Engine::shutdown` 保持 `running`，`Engine::open` 会加载 JSON
- Produces: 新进程打开同一 `state_path` 时，`running` 自动启动，`paused` 保持 `paused`

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn new_engine_resumes_running_task() {
    let body = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect::<Vec<_>>();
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
    })
    .unwrap();
    let done = common::wait_status(&engine, "completed").await;
    let saved = fs::read(dir.join("downloads").join(&done.filename)).unwrap();
    assert_eq!(Sha256::digest(&saved).as_slice(), Sha256::digest(&body).as_slice());
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn paused_task_stays_paused_across_open() {
    let body = vec![1u8; 8 * 1024 * 1024];
    let server = common::TestServer::spawn(body, "slow").await;
    let (engine, dir) = common::test_engine().await;
    let created = engine.add_task(&format!("{}/stay.bin", server.base)).await.unwrap();
    common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.pause_task(&created.id).await.unwrap();
    engine.shutdown().await;

    let engine = Engine::open(EngineConfig {
        download_dir: dir.join("downloads"),
        state_path: dir.join("state").join("tasks.json"),
    })
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let tasks = engine.list_tasks().await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, engine::model::TaskStatus::Paused);
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}
```

测试里的状态类型一律写 `engine::model::TaskStatus`。不要再导出一份别名。

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test download new_engine_resumes_running_task paused_task_stays_paused_across_open -- --nocapture`

Expected: FAIL。若 `shutdown` 把任务改成 `paused`，第一个测试不会自动下完。

- [ ] **Step 3: 打开时恢复 running**

`open` 在进入循环前加载 `load_tasks`。加载后的 `running` 任务立即重新 spawn，不要先改成 `queued`。`paused`、`failed`、`completed` 不动。`queued` 仅在 running 数量小于 2 时启动。

`shutdown` 的取消路径如果看到「这是进程退出而不是用户暂停」，写盘时保留 `running`。实现方式：`CancellationToken` 之外再放一个 `AtomicBool shutting_down`。worker 退出时，若 `shutting_down` 为真，不修改状态。

进度在 `shutdown` 里一定 `save_tasks` 一次。下载循环每收到数据也更新内存中的 `received`，并且至少每 1 秒 `save_tasks`，否则退出前的最后一秒可能丢进度。丢进度会导致续传重下这一秒，哈希仍然必须正确，所以 Range 起点以最后一次成功写入的 `received` 为准。写文件成功之后再更新 `received`。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --test download new_engine_resumes_running_task paused_task_stays_paused_across_open -- --nocapture`

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
重启后自动续传正在下载的任务。

用户暂停的任务保持暂停，退出时不把 running 改写成 paused。

EOF
)"
```

---

### Task 10: 错误的分段响应、队列上限、删除

**Files:**
- Modify: `engine/src/engine.rs`
- Modify: `engine/tests/common/mod.rs`
- Modify: `engine/tests/download.rs`

**Interfaces:**
- Consumes: `pause_task`、`resume_task`、`add_task`
- Produces:
  - `async fn remove_task(&self, id: &str) -> Result<(), String>`
  - 未完成时删除 `.part`；`completed` 不删除正式文件
  - 续传收到 `200` 时 `error == "服务器未按分段响应或文件已变化，请重新下载"`

- [ ] **Step 1: 写失败测试**

`common` 增加 `flip200`：前若干次带 Range 的 `GET` 正常返回 `206`，`Arc<AtomicBool>` 被测试设为 `true` 后，后续带 Range 的 `GET` 返回 `200` 和全文。`HEAD` 始终返回长度、`Accept-Ranges` 和 `ETag`。

```rust
#[tokio::test]
async fn resume_with_200_does_not_grow_part() {
    let body = vec![9u8; 8 * 1024 * 1024];
    let (server, flag) = common::TestServer::spawn_flip200(body).await;
    let (engine, dir) = common::test_engine().await;
    let created = engine.add_task(&format!("{}/flip.bin", server.base)).await.unwrap();
    let mid = common::wait_until(&engine, &created.id, |t| t.bytes_received > 0).await;
    engine.pause_task(&created.id).await.unwrap();
    let part = dir.join("downloads").join(format!("{}.part", mid.filename));
    let len_before = fs::metadata(&part).unwrap().len();
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    engine.resume_task(&created.id).await.unwrap();
    let failed = common::wait_status(&engine, "failed").await;
    assert_eq!(failed.error.as_deref(), Some("服务器未按分段响应或文件已变化，请重新下载"));
    assert_eq!(fs::metadata(&part).unwrap().len(), len_before);
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn third_task_stays_queued_until_a_slot_frees() {
    let body = vec![3u8; 1024];
    let (server, release) = common::TestServer::spawn_hang(body).await;
    let (engine, dir) = common::test_engine().await;
    let a = engine.add_task(&format!("{}/a.bin", server.base)).await.unwrap();
    let b = engine.add_task(&format!("{}/b.bin", server.base)).await.unwrap();
    let c = engine.add_task(&format!("{}/c.bin", server.base)).await.unwrap();
    common::wait_until(&engine, &a.id, |t| t.status == engine::model::TaskStatus::Running).await;
    common::wait_until(&engine, &b.id, |t| t.status == engine::model::TaskStatus::Running).await;
    let third = common::wait_until(&engine, &c.id, |t| t.status == engine::model::TaskStatus::Queued).await;
    assert_eq!(third.status, engine::model::TaskStatus::Queued);
    engine.remove_task(&c.id).await.unwrap();
    assert!(engine.list_tasks().await.iter().all(|t| t.id != c.id));
    release.notify_waiters();
    engine.shutdown().await;
    let _ = fs::remove_dir_all(dir);
}
```

`spawn_hang`：`HEAD` 立即返回 `Content-Length` 和 `Accept-Ranges`。`GET` 在 `Notify` 被通知前不写正文。这样前两个任务会停在 `running`，第三个保持 `queued`。文件只有 1 KiB，所以每个任务只有 1 条连接，不会因为连接数干扰「2 个 running」的断言。

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test download resume_with_200_does_not_grow_part third_task_stays_queued_until_a_slot_frees -- --nocapture`

Expected: FAIL。

- [ ] **Step 3: 实现这三条规则**

收到响应后、写入之前判断：

- 这块请求带了 `Range`，且（`received > 0` 或 `start > 0` 或 `end` 不是整个文件）时期望 `206`。
- 实际是 `200`：不要读入正文去写文件。把任务设为 `failed`，`error` 精确等于 `服务器未按分段响应或文件已变化，请重新下载`，取消其他 worker。

调度在 `add_task` 和 `resume_task` 之后都检查 `running < MAX_ACTIVE_TASKS`。第三个任务保持 `queued`。

`remove_task`：从 `Vec` 删除。状态不是 `completed` 时 `std::fs::remove_file(part_path)`，文件已经不存在则忽略。`completed` 不删除 `final_path`。若任务正在 `running`，先取消 token。写盘。

- [ ] **Step 4: 运行全部引擎测试**

Run: `cargo test -p engine -- --nocapture`

Expected: PASS。规格中的 7 项都在 `engine/tests/download.rs` 或 `urlcheck` 的直接调用链上：哈希、暂停继续、不支持分段、新实例续传、200 不增长、第三个 queued、ftp 不入列表。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
限制同时下载的任务数，并拒绝不可用的分段响应。

续传若收到整文件响应就停止写入，删除未完成任务时一并去掉 .part。

EOF
)"
```

---

### Task 11: 进度速度

**Files:**
- Modify: `engine/src/engine.rs`
- Modify: `engine/tests/download.rs`

**Interfaces:**
- Consumes: `TaskSnapshot.speed_bps`
- Produces:
  - `fn subscribe(&self) -> tokio::sync::broadcast::Receiver<TaskSnapshot>`
  - 约每 200 毫秒为每个 `running` 任务发送一次
  - `speed_bps` 是最近 1 秒内 `bytes_received` 的增量。不足 1 秒时用这段时间的平均速率，时间用毫秒，避免除零

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn running_task_emits_speed() {
    let body = vec![4u8; 8 * 1024 * 1024];
    let server = common::TestServer::spawn(body, "slow").await;
    let (engine, dir) = common::test_engine().await;
    let mut rx = engine.subscribe();
    engine.add_task(&format!("{}/speed.bin", server.base)).await.unwrap();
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
```

- [ ] **Step 2: 运行测试，确认失败**

Run: `cargo test -p engine --test download running_task_emits_speed -- --nocapture`

Expected: FAIL，`subscribe` 不存在或速度一直是 0。

- [ ] **Step 3: 实现速度与广播**

`broadcast::channel(64)`。引擎循环里 `tokio::time::interval(Duration::from_millis(200))`。每个 running 任务记录 `(Instant, bytes_received)` 样本，丢掉早于 1 秒前的样本。`speed_bps = delta_bytes * 1000 / delta_ms`。发出 `TaskSnapshot`。状态变成 `paused`、`completed` 或 `failed` 时立刻再发一次，不等到下一个 200 毫秒。`list_tasks` 填入当前 `speed_bps`，没有样本时为 0。

- [ ] **Step 4: 运行测试，确认通过**

Run: `cargo test -p engine --test download running_task_emits_speed -- --nocapture`

Expected: PASS。然后再 Run: `cargo test -p engine -- --nocapture`，Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add engine
git commit -m "$(cat <<'EOF'
按最近一秒的增量计算下载速度。

运行中的任务大约每 200 毫秒广播一次进度，暂停和完成会立刻再发一次。

EOF
)"
```

---

### Task 12: Tauri 窗口

**Files:**
- Create: `ui/package.json`
- Create: `ui/index.html`
- Create: `ui/src/main.ts`
- Create: `ui/src/styles.css`
- Create: `ui/vite.config.ts`
- Create: `src-tauri/Cargo.toml`
- Create: `src-tauri/tauri.conf.json`
- Create: `src-tauri/build.rs`
- Create: `src-tauri/src/main.rs`
- Create: `src-tauri/src/lib.rs`
- Create: `src-tauri/capabilities/default.json`
- Modify: `Cargo.toml` 的 workspace members，加入 `src-tauri`

**Interfaces:**
- Consumes: `Engine`、`EngineConfig`、`TaskSnapshot`、`subscribe`、`add_task`、`pause_task`、`resume_task`、`remove_task`、`list_tasks`、`shutdown`
- Produces: Tauri 命令 `add_task` `pause_task` `resume_task` `remove_task` `list_tasks`，事件 `download://progress`，载荷就是 `TaskSnapshot`

- [ ] **Step 1: 写界面，先不连真实下载**

`ui/package.json` 依赖 `vite`、`typescript`、`@tauri-apps/api`、`@tauri-apps/cli`（dev）。脚本：`dev` = `vite`，`build` = `vite build`。`vite.config.ts` 端口 `1420`，`strictPort: true`，`clearScreen: false`。

`ui/index.html` 包含：

- 一个文本输入，placeholder `粘贴 HTTP 或 HTTPS 链接`
- 按钮文字 `下载`
- 输入框下方一个空的 `<p id="form-error">`
- `<ul id="tasks">`

`ui/src/main.ts` 定义并导出纯函数，方便以后用 `node` 做类型检查，但第一版不引入测试框架：

```ts
export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

export function formatSpeed(bps: number): string {
  return `${formatBytes(bps)}/s`;
}

export function progressText(received: number, total: number | null): string {
  if (total == null) return formatBytes(received);
  const pct = total === 0 ? 0 : Math.floor((received / total) * 100);
  return `${pct}% · ${formatBytes(received)} / ${formatBytes(total)}`;
}
```

状态中文：`queued` 排队，`running` 下载中，`paused` 已暂停，`completed` 已完成，`failed` 失败。`running` 按钮文字是 `暂停`，`paused` 和 `failed` 是 `继续`，`completed` 与 `queued` 不显示暂停/继续。每行都有 `删除`。

`form-error` 在调用失败时显示命令返回的字符串，成功时清空。

- [ ] **Step 2: 确认类型检查命令存在**

Run: `npm install --prefix ui && npm run build --prefix ui`

Expected: 生成 `ui/dist/index.html`。此时还没有 Tauri 注入，`main.ts` 里对 `@tauri-apps/api/core` 的 `invoke` 和对 `@tauri-apps/api/event` 的 `listen` 只放在 `window.__TAURI_INTERNALS__` 存在时调用。`vite build` 必须成功。

- [ ] **Step 3: 接上 Tauri 命令**

`src-tauri/Cargo.toml` 依赖 workspace 里的 `engine`（`path = "../engine"`）、`tauri` 2、`tauri-build` 2、`serde`、`serde_json`、`dirs`。

Run: `cargo add --package src-tauri --path engine` 若包名不是 `src-tauri`，把包名写成 `download-fast`，`path` 仍是 `src-tauri`。workspace members 使用目录 `src-tauri`。

`EngineConfig`：

- `download_dir`：`dirs::download_dir()`，没有则返回启动错误 `找不到系统下载文件夹`
- `state_path`：`dirs::data_dir().join("download-fast").join("tasks.json")`

`setup` 里 `Engine::open`，`app.manage(engine.clone())`。再 `tauri::async_runtime::spawn`，循环 `engine.subscribe().recv()`，对每个快照 `app.emit("download://progress", snapshot)`。

`RunEvent::ExitRequested` 或 `Exit` 时 `tauri::async_runtime::block_on(engine.shutdown())`。若当前已经在异步上下文里不能 `block_on`，就在 `ExitRequested` 里 `api.prevent_exit()`，spawn `shutdown().await`，完成后再 `app.exit(0)`。不要在退出时把 `running` 改成 `paused`，这由 `Engine::shutdown` 保证。

命令是 async，`Result<T, String>`。`add_task` 的参数名是 `url`。

`src-tauri/capabilities/default.json` 允许 `core:default` 以及这五个命令。窗口标题 `download-fast`，宽 960，高 640。

`beforeDevCommand` 是 `npm run dev --prefix ui`，`beforeBuildCommand` 是 `npm run build --prefix ui`，`devUrl` 是 `http://localhost:1420`，`frontendDist` 是 `../ui/dist`。

图标：把一张正方形 PNG 存成 `ui/app-icon.png`，然后 Run: `npm exec --prefix ui -- tauri icon ../ui/app-icon.png`。工作目录是 `src-tauri` 时改成 CLI 要求的输出路径 `src-tauri/icons`。

- [ ] **Step 4: 编译窗口进程**

Run: `cargo build -p download-fast`

Expected: 编译成功。这一步不打开窗口。

- [ ] **Step 5: 提交**

```bash
git add Cargo.toml ui src-tauri
git commit -m "$(cat <<'EOF'
加上粘贴链接即可下载的桌面窗口。

窗口把暂停、继续和删除交给下载库，进度从 download://progress 事件更新。

EOF
)"
```

---

### Task 13: macOS 手工验收

**Files:**
- 不改代码，除非验收失败。失败则回到对应任务修，不在这一任务里加新功能。

**Interfaces:**
- Consumes: Task 12 的可运行窗口
- Produces: 无新接口

- [ ] **Step 1: 启动**

Run: `cargo tauri dev`，工作目录 `src-tauri`。若 CLI 只装在 `ui` 里，则 Run: `npm exec --prefix ui -- tauri dev`。

Expected: 打开标题为 `download-fast` 的窗口。输入框和「下载」按钮可见。

- [ ] **Step 2: 走规格里的窗口场景**

用本机起一个只在验收时使用的静态文件服务，不要依赖外网：

```bash
mkdir -p /tmp/download-fast-manual && dd if=/dev/zero of=/tmp/download-fast-manual/sample.bin bs=1048576 count=8
python3 -m http.server 8765 --bind 127.0.0.1 --directory /tmp/download-fast-manual
```

在窗口粘贴 `http://127.0.0.1:8765/sample.bin` 并下载。

Expected:

- 列表出现 `sample.bin`，状态变为下载中，能看到速度和百分比。
- 点「暂停」后状态变为已暂停，速度不再增加。
- 完全退出进程后再执行 Step 1。若退出前是下载中，任务自动继续并最终变为已完成，正式文件出现在系统「下载」文件夹，旁边没有残留 `.part`。
- 再下一个文件，先点「暂停」，退出再打开。该任务保持已暂停，不会自己开始。
- 粘贴 `ftp://example.com/a.bin`。不出现新任务，输入框下方是「只支持 HTTP 和 HTTPS 链接」。

Python 的 `http.server` 对 `Range` 的支持不稳定。若它不返回 `206`，引擎应退回单连接并仍能下完。验收记录这一点即可，不要为此改规格。分段并行已经由 Task 7 的引擎测试覆盖。

- [ ] **Step 3: 确认安装包内容没有视频工具**

Run: `cargo tauri build`，工作目录与 Step 1 相同。

Expected: 构建成功。产物里没有名为 `yt-dlp` 或 `ffmpeg` 的文件。不要求在这一任务里把安装包拷到 Windows。

- [ ] **Step 4: 提交验收修复（仅当 Step 2 或 Step 3 改了代码）**

```bash
git add -u
git commit -m "$(cat <<'EOF'
修正窗口验收里暴露的下载状态问题。

EOF
)"
```

没有改代码就不要做空提交。
