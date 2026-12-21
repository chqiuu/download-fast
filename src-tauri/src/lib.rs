use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use engine::engine::{Engine, EngineConfig, TaskSnapshot};
use tauri::{Emitter, Manager, RunEvent};

#[derive(Debug)]
struct StartupError(String);

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartupError {}

struct ExitGate {
    started: AtomicBool,
    allow: AtomicBool,
}

fn open_engine() -> Result<Engine, StartupError> {
    let download_dir =
        dirs::download_dir().ok_or_else(|| StartupError("找不到系统下载文件夹".to_string()))?;
    let data_dir =
        dirs::data_dir().ok_or_else(|| StartupError("找不到应用数据目录".to_string()))?;
    // 数据目录沿用 download-fast 这个内部标识，不随中文名「穿云梭」变化：
    // 改名会让老用户的 tasks.json 变成孤儿文件，正在续传的任务全部丢失。
    Engine::open(EngineConfig::new(
        download_dir,
        data_dir.join("download-fast").join("tasks.json"),
    ))
    .map_err(StartupError)
}

fn shutdown_on_exit(
    app: &tauri::AppHandle,
    api: Option<tauri::ExitRequestApi>,
    gate: &Arc<ExitGate>,
) {
    if gate.allow.load(Ordering::SeqCst) {
        return;
    }
    let in_async = tokio::runtime::Handle::try_current().is_ok();
    if in_async {
        if let Some(api) = api {
            api.prevent_exit();
        }
        if gate.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let engine = app.state::<Engine>().inner().clone();
        let app = app.clone();
        let gate = Arc::clone(gate);
        tauri::async_runtime::spawn(async move {
            engine.shutdown().await;
            gate.allow.store(true, Ordering::SeqCst);
            app.exit(0);
        });
        return;
    }
    if gate.started.swap(true, Ordering::SeqCst) {
        return;
    }
    let engine = app.state::<Engine>().inner().clone();
    tauri::async_runtime::block_on(engine.shutdown());
}

#[tauri::command]
async fn add_task(engine: tauri::State<'_, Engine>, url: String) -> Result<TaskSnapshot, String> {
    engine.add_task(&url).await
}

#[tauri::command]
async fn pause_task(engine: tauri::State<'_, Engine>, id: String) -> Result<(), String> {
    engine.pause_task(&id).await
}

#[tauri::command]
async fn resume_task(engine: tauri::State<'_, Engine>, id: String) -> Result<(), String> {
    engine.resume_task(&id).await
}

#[tauri::command]
async fn remove_task(engine: tauri::State<'_, Engine>, id: String) -> Result<(), String> {
    engine.remove_task(&id).await
}

#[tauri::command]
async fn list_tasks(engine: tauri::State<'_, Engine>) -> Result<Vec<TaskSnapshot>, String> {
    Ok(engine.list_tasks().await)
}

pub fn run() {
    let gate = Arc::new(ExitGate {
        started: AtomicBool::new(false),
        allow: AtomicBool::new(false),
    });
    let exit_gate = Arc::clone(&gate);

    let app = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            add_task,
            pause_task,
            resume_task,
            remove_task,
            list_tasks
        ])
        .setup(|app| {
            let engine = open_engine()?;
            app.manage(engine.clone());
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut progress = engine.subscribe();
                loop {
                    match progress.recv().await {
                        Ok(snapshot) => {
                            let _ = handle.emit("download://progress", snapshot);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            #[cfg(debug_assertions)]
            if let Some(window) = app.get_webview_window("main") {
                window.open_devtools();
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .unwrap_or_else(|err| {
            eprintln!("{err}");
            std::process::exit(1);
        });

    app.run(move |app, event| match event {
        RunEvent::ExitRequested { api, .. } => shutdown_on_exit(app, Some(api), &exit_gate),
        RunEvent::Exit => shutdown_on_exit(app, None, &exit_gate),
        _ => {}
    });
}
