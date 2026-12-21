//! dfast — 穿云梭 Dartline（download-fast）的命令行入口
//!
//! 复用 engine 的 16 连接分片下载能力，供脚本/终端使用。
//!
//! 用法:
//!   dfast <URL> [更多URL...]     下载并等待完成
//!   dfast --dir <目录> <URL>...  指定下载目录
//!   dfast --list                 列出任务状态文件中的任务
//!
//! 下载完成后打印每个文件的最终路径、大小和耗时。

use engine::engine::{Engine, EngineConfig};
use engine::model::TaskStatus;
use std::path::PathBuf;
use std::process::exit;
use std::time::{Duration, Instant};

fn default_download_dir() -> PathBuf {
    dirs_fallback()
}

fn dirs_fallback() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join("Downloads")
}

fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", v, U[i])
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut dir: Option<PathBuf> = None;

    // 解析 --dir 与 --list
    let mut urls: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" | "-d" => {
                if i + 1 < args.len() {
                    dir = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                } else {
                    eprintln!("--dir 需要参数");
                    exit(2);
                }
            }
            "--list" | "-l" => {
                list_only().await;
                return;
            }
            "--help" | "-h" => {
                println!("穿云梭 Dartline · dfast — 多连接并行下载");
                println!();
                println!("用法: dfast [--dir <目录>] <URL> [URL...]");
                println!("      dfast --list");
                println!();
                println!("选项:");
                println!("  -d, --dir <目录>  指定下载目录（默认为 ~/Downloads）");
                println!("  -l, --list        列出状态文件中的任务");
                println!("  -h, --help        显示本帮助");
                return;
            }
            other => {
                urls.push(other.to_string());
                i += 1;
            }
        }
    }

    if urls.is_empty() {
        eprintln!("没有提供 URL。用法: dfast [--dir <目录>] <URL> [URL...]");
        exit(2);
    }

    let download_dir = dir.unwrap_or_else(default_download_dir);
    if let Err(e) = std::fs::create_dir_all(&download_dir) {
        eprintln!("无法创建目录 {}: {e}", download_dir.display());
        exit(1);
    }
    let state_path = download_dir.join(".dfast-state.json");

    let engine = match Engine::open(EngineConfig::new(download_dir.clone(), state_path)) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("引擎启动失败: {e}");
            exit(1);
        }
    };

    println!("下载目录: {}", download_dir.display());

    let mut ids: Vec<(String, String)> = Vec::new(); // (task_id, url)
    for url in &urls {
        match engine.add_task(url).await {
            Ok(snap) => {
                println!("已添加: {} -> {}", snap.filename, url);
                ids.push((snap.id, url.clone()));
            }
            Err(e) => eprintln!("添加失败 {url}: {e}"),
        }
    }

    if ids.is_empty() {
        eprintln!("没有成功添加任何任务");
        engine.shutdown().await;
        exit(1);
    }

    // 订阅进度并等待全部完成
    let mut rx = engine.subscribe();
    let started = Instant::now();
    let mut last_print = Instant::now() - Duration::from_secs(5);
    let total = ids.len();

    loop {
        // 每 2 秒查询一次全部任务状态
        tokio::time::sleep(Duration::from_millis(800)).await;

        let snapshots = engine.list_tasks().await;
        let mut done = 0usize;
        let mut failed = 0usize;

        for (id, _url) in &ids {
            if let Some(s) = snapshots.iter().find(|s| &s.id == id) {
                match s.status {
                    TaskStatus::Completed => done += 1,
                    TaskStatus::Failed => failed += 1,
                    _ => {}
                }
            }
        }

        if last_print.elapsed() >= Duration::from_secs(2) && (done + failed) < total {
            let mut line = String::new();
            for (id, _u) in &ids {
                if let Some(s) = snapshots.iter().find(|s| &s.id == id) {
                    let pct = s
                        .total_bytes
                        .filter(|t| *t > 0)
                        .map(|t| (s.bytes_received as f64 / t as f64 * 100.0) as u32)
                        .unwrap_or(0);
                    line.push_str(&format!(
                        "{} {}% ({}) ",
                        s.filename,
                        pct,
                        human(s.speed_bps) + "/s"
                    ));
                }
            }
            eprintln!("[{:.0}s] {}", started.elapsed().as_secs_f64(), line);
            last_print = Instant::now();
        }

        if done + failed >= total {
            println!();
            let mut all_ok = true;
            for (id, url) in &ids {
                if let Some(s) = snapshots.iter().find(|s| &s.id == id) {
                    match s.status {
                        TaskStatus::Completed => {
                            let path = download_dir.join(&s.filename);
                            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            println!("✅ 完成: {} ({})", path.display(), human(size));
                        }
                        TaskStatus::Failed => {
                            all_ok = false;
                            println!(
                                "❌ 失败: {} — {}",
                                url,
                                s.error.clone().unwrap_or_else(|| "未知错误".into())
                            );
                        }
                        _ => {}
                    }
                }
            }
            println!("耗时 {:.1}s", started.elapsed().as_secs_f64());
            engine.shutdown().await;
            let _ = rx.try_recv();
            exit(if all_ok { 0 } else { 1 });
        }
    }
}

async fn list_only() {
    let dir = default_download_dir();
    let state = dir.join(".dfast-state.json");
    if !state.exists() {
        println!("(没有任务记录: {})", state.display());
        return;
    }
    match std::fs::read_to_string(&state) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("读取失败: {e}"),
    }
}
