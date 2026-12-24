mod bridge;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bridge::{BridgeState, BridgeStatus};
use engine::engine::{AddOutcome, Engine, EngineConfig, RemoveMode, TaskAddOptions, TaskSnapshot};
use engine::model::TaskStatus;
use engine::settings::{is_newer_version, AppSettings, ConflictPolicy, SettingsStore, UpdateInfo};
use rand::distributions::{Alphanumeric, DistString};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;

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

struct HostState {
    settings: Mutex<SettingsStore>,
    bridge: Arc<BridgeState>,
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
    gate.allow.store(true, Ordering::SeqCst);
}

fn launch_trusted(program: &str, args: &[String]) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        if program == "cmd" {
            command.creation_flags(0x08000000);
        }
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("无法打开：{err}"))
}

#[tauri::command]
async fn add_task(engine: tauri::State<'_, Engine>, url: String) -> Result<TaskSnapshot, String> {
    engine.add_task(&url).await
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn add_task_detailed(
    engine: tauri::State<'_, Engine>,
    url: String,
    directory: Option<String>,
    conflict_policy: Option<ConflictPolicy>,
    filename: Option<String>,
    speed_limit_bps: Option<u64>,
    request_headers: Option<BTreeMap<String, String>>,
) -> Result<AddOutcome, String> {
    let options = TaskAddOptions {
        directory: directory
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        conflict_policy,
        filename: filename.filter(|value| !value.trim().is_empty()),
        speed_limit_bps: speed_limit_bps.unwrap_or(0),
        request_headers: request_headers.unwrap_or_default(),
    };
    engine.add_task_with_options(&url, options).await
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
async fn remove_task_with_mode(
    engine: tauri::State<'_, Engine>,
    id: String,
    mode: RemoveMode,
) -> Result<(), String> {
    engine.remove_task_with_mode(&id, mode).await
}

#[tauri::command]
async fn clear_finished(
    engine: tauri::State<'_, Engine>,
    mode: Option<RemoveMode>,
) -> Result<usize, String> {
    engine
        .clear_finished(mode.unwrap_or(RemoveMode::Detach))
        .await
}

#[tauri::command]
async fn move_task(engine: tauri::State<'_, Engine>, id: String, delta: i32) -> Result<(), String> {
    engine.move_task(&id, delta).await
}

#[tauri::command]
async fn set_task_speed_limit(
    engine: tauri::State<'_, Engine>,
    id: String,
    bps: u64,
) -> Result<(), String> {
    engine.set_task_speed_limit(&id, bps).await
}

#[tauri::command]
async fn pause_all_tasks(engine: tauri::State<'_, Engine>) -> Result<usize, String> {
    engine.pause_all().await
}

#[tauri::command]
async fn resume_all_tasks(engine: tauri::State<'_, Engine>) -> Result<usize, String> {
    engine.resume_all().await
}

#[tauri::command]
async fn retry_failed_tasks(engine: tauri::State<'_, Engine>) -> Result<usize, String> {
    engine.retry_failed().await
}

#[tauri::command]
async fn list_tasks(engine: tauri::State<'_, Engine>) -> Result<Vec<TaskSnapshot>, String> {
    Ok(engine.list_tasks().await)
}

#[tauri::command]
fn get_settings(host: tauri::State<'_, HostState>) -> AppSettings {
    host.settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get()
        .clone()
}

#[tauri::command]
async fn choose_download_dir(
    app: AppHandle,
    host: tauri::State<'_, HostState>,
) -> Result<Option<String>, String> {
    let current = get_settings(host).download_dir;
    let handle = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        handle
            .dialog()
            .file()
            .set_directory(current)
            .blocking_pick_folder()
    })
    .await
    .map_err(|err| format!("无法打开目录选择器：{err}"))?;
    Ok(picked.map(|folder| folder.to_string()))
}

fn extension_directory(app: &AppHandle) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(resource_dir) = app.path().resource_dir() {
        candidates.push(resource_dir.join("extension"));
        candidates.push(resource_dir.join("_up_").join("extension"));
        candidates.push(resource_dir.join("resources").join("extension"));
    }
    if let Ok(executable) = std::env::current_exe() {
        if let Some(directory) = executable.parent() {
            candidates.push(directory.join("extension"));
            candidates.push(directory.join("resources").join("extension"));
        }
    }
    if let Ok(current) = std::env::current_dir() {
        candidates.push(current.join("extension"));
        candidates.push(current.join("..").join("extension"));
    }
    let directory = candidates
        .into_iter()
        .find(|directory| directory.join("manifest.json").is_file())
        .ok_or_else(|| "找不到随应用提供的浏览器扩展文件夹".to_string())?;
    directory
        .canonicalize()
        .map_err(|err| format!("无法定位浏览器扩展文件夹：{err}"))
}

#[tauri::command]
fn open_extension_folder(app: AppHandle) -> Result<(), String> {
    let directory = extension_directory(&app)?;
    let text = directory.to_string_lossy().into_owned();
    #[cfg(target_os = "macos")]
    return launch_trusted("open", &[text]);
    #[cfg(target_os = "windows")]
    return launch_trusted("explorer", &[text]);
    #[cfg(all(unix, not(target_os = "macos")))]
    return launch_trusted("xdg-open", &[text]);
}

fn regenerate_token() -> String {
    Alphanumeric
        .sample_string(&mut rand::thread_rng(), 64)
        .to_lowercase()
}

async fn apply_settings(
    app: &AppHandle,
    host: &HostState,
    engine: &Engine,
    candidate: AppSettings,
) -> Result<AppSettings, String> {
    let old = host
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get()
        .clone();
    let autostart = app.autolaunch();
    let auto_changed = old.autostart != candidate.autostart;
    if auto_changed {
        let result = if candidate.autostart {
            autostart.enable()
        } else {
            autostart.disable()
        };
        result.map_err(|err| format!("无法更新开机自启动：{err}"))?;
    }
    let previous = old.clone();
    let applied = match engine.update_settings(candidate).await {
        Ok(applied) => applied,
        Err(error) => {
            if auto_changed {
                let _ = if old.autostart {
                    autostart.enable()
                } else {
                    autostart.disable()
                };
            }
            return Err(error);
        }
    };
    let replaced = host
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(applied.clone());
    if let Err(error) = replaced {
        let _ = engine.update_settings(previous).await;
        if auto_changed {
            let _ = if old.autostart {
                autostart.enable()
            } else {
                autostart.disable()
            };
        }
        return Err(format!("保存设置失败：{error}"));
    }
    bridge::restart(
        app.clone(),
        engine.clone(),
        Arc::clone(&host.bridge),
        &applied,
    );
    Ok(applied)
}

#[tauri::command]
async fn update_settings(
    app: AppHandle,
    host: tauri::State<'_, HostState>,
    engine: tauri::State<'_, Engine>,
    settings: AppSettings,
) -> Result<AppSettings, String> {
    apply_settings(&app, &host, &engine, settings).await
}

#[tauri::command]
async fn rotate_bridge_token(
    app: AppHandle,
    host: tauri::State<'_, HostState>,
    engine: tauri::State<'_, Engine>,
) -> Result<AppSettings, String> {
    let mut candidate = get_settings(host.clone());
    candidate.bridge_token = regenerate_token();
    apply_settings(&app, &host, &engine, candidate).await
}

#[tauri::command]
fn bridge_status(host: tauri::State<'_, HostState>) -> BridgeStatus {
    host.bridge.snapshot()
}

fn completed_path(engine: &Engine, id: &str) -> Result<PathBuf, String> {
    let tasks = tauri::async_runtime::block_on(engine.list_tasks());
    let task = tasks
        .into_iter()
        .find(|task| task.id == id)
        .ok_or_else(|| "任务不存在".to_string())?;
    if task.status != TaskStatus::Completed {
        return Err("只有已完成的任务可以打开文件".to_string());
    }
    let path = PathBuf::from(&task.final_path);
    if !path.exists() {
        return Err(format!(
            "文件已不存在（可能被移动或删除）：{}",
            path.display()
        ));
    }
    Ok(path)
}

#[tauri::command]
fn reveal_task(engine: tauri::State<'_, Engine>, id: String) -> Result<(), String> {
    let path = completed_path(&engine, &id)?;
    let text = path.to_string_lossy().into_owned();
    #[cfg(target_os = "macos")]
    return launch_trusted("open", &["-R".into(), text]);
    #[cfg(target_os = "windows")]
    return launch_trusted("explorer", &[format!("/select,{text}")]);
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let parent = path
            .parent()
            .ok_or_else(|| "找不到文件所在文件夹".to_string())?;
        return launch_trusted("xdg-open", &[parent.to_string_lossy().into_owned()]);
    }
}

#[tauri::command]
fn open_task(_app: AppHandle, engine: tauri::State<'_, Engine>, id: String) -> Result<(), String> {
    let path = completed_path(&engine, &id)?;
    let text = path.to_string_lossy().into_owned();
    #[cfg(target_os = "macos")]
    return launch_trusted("open", &[text]);
    #[cfg(target_os = "windows")]
    return launch_trusted("cmd", &["/C".into(), "start".into(), "".into(), text]);
    #[cfg(all(unix, not(target_os = "macos")))]
    return launch_trusted("xdg-open", &[text]);
}

#[tauri::command]
fn open_external_url(_app: AppHandle, url: String) -> Result<(), String> {
    if !url.starts_with("https://github.com/chqiuu/download-fast/") {
        return Err("只能打开穿云梭的 GitHub 页面".to_string());
    }
    #[cfg(target_os = "macos")]
    return launch_trusted("open", &[url]);
    #[cfg(target_os = "windows")]
    return launch_trusted("cmd", &["/C".into(), "start".into(), "".into(), url]);
    #[cfg(all(unix, not(target_os = "macos")))]
    return launch_trusted("xdg-open", &[url]);
}

#[tauri::command]
async fn check_for_updates(
    host: tauri::State<'_, HostState>,
    _force: Option<bool>,
) -> Result<UpdateInfo, String> {
    let settings = get_settings(host);
    let proxy = settings.proxy_url.trim().trim_end();
    let proxy = if proxy.is_empty() { None } else { Some(proxy) };
    if let Some(proxy) = proxy {
        engine::settings::validate_proxy(proxy)?;
    }
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_str(&format!("Dartline/{}", env!("CARGO_PKG_VERSION")))
            .unwrap(),
    );
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/vnd.github+json"),
    );
    let client = engine::probe::configured_client(proxy, &headers, 0);
    let response = tokio::time::timeout(
        Duration::from_secs(20),
        client
            .get("https://api.github.com/repos/chqiuu/download-fast/releases/latest")
            .send(),
    )
    .await
    .map_err(|_| "检查更新超时，请检查代理或网络连接".to_string())?
    .map_err(|err| format!("检查更新失败：{err}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "检查更新失败：GitHub 返回 HTTP {}",
            response.status().as_u16()
        ));
    }
    let payload: serde_json::Value = response
        .json()
        .await
        .map_err(|err| format!("检查更新失败：响应无法解析（{err}）"))?;
    let latest = payload
        .get("tag_name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "检查更新失败：发布信息缺少版本号".to_string())?;
    let html_url = payload
        .get("html_url")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if !html_url.starts_with("https://github.com/chqiuu/download-fast/releases/") {
        return Err("检查更新失败：发布地址不属于穿云梭仓库".to_string());
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    Ok(UpdateInfo {
        has_update: is_newer_version(&current, latest),
        current_version: current,
        latest_version: latest.trim_start_matches(['v', 'V']).to_string(),
        html_url: html_url.to_string(),
        notes: payload
            .get("body")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .chars()
            .take(4000)
            .collect(),
        published_at: payload
            .get("published_at")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        checked_with_proxy: proxy.is_some(),
    })
}

#[tauri::command]
fn list_provider_capabilities() -> Vec<engine::provider::ProviderCapabilities> {
    engine::provider::registered_providers()
}

#[tauri::command]
fn list_external_tools() -> Vec<engine::provider::ExternalTool> {
    engine::provider::discover_external_tools()
}

#[tauri::command]
fn read_clipboard_text() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    let output = Command::new("pbpaste").output();
    #[cfg(target_os = "windows")]
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Clipboard -Raw",
        ])
        .output();
    #[cfg(all(unix, not(target_os = "macos")))]
    let output = Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .output();
    let output = output.map_err(|err| format!("无法读取剪贴板：{err}"))?;
    if !output.status.success() {
        return Err("无法读取剪贴板".to_string());
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim_end_matches('\0').to_string())
        .map_err(|_| "剪贴板内容不是 UTF-8 文本".to_string())
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn build_tray(app: &tauri::App, exit_gate: Arc<ExitGate>) -> tauri::Result<()> {
    let show = MenuItemBuilder::with_id("show", "显示主窗口").build(app)?;
    let pause = MenuItemBuilder::with_id("pause_all", "全部暂停").build(app)?;
    let resume = MenuItemBuilder::with_id("resume_all", "全部继续").build(app)?;
    let retry = MenuItemBuilder::with_id("retry_failed", "重试失败").build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "退出穿云梭").build(app)?;
    let menu = MenuBuilder::new(app)
        .item(&show)
        .separator()
        .item(&pause)
        .item(&resume)
        .item(&retry)
        .separator()
        .item(&quit)
        .build()?;
    let mut builder = TrayIconBuilder::new()
        .tooltip("穿云梭 Dartline")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "pause_all" => {
                let engine = app.state::<Engine>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    let _ = engine.pause_all().await;
                });
            }
            "resume_all" => {
                let engine = app.state::<Engine>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    let _ = engine.resume_all().await;
                });
            }
            "retry_failed" => {
                let engine = app.state::<Engine>().inner().clone();
                tauri::async_runtime::spawn(async move {
                    let _ = engine.retry_failed().await;
                });
            }
            "quit" => {
                let handle = app.clone();
                let engine = app.state::<Engine>().inner().clone();
                let gate = Arc::clone(&exit_gate);
                tauri::async_runtime::spawn(async move {
                    engine.shutdown().await;
                    gate.allow.store(true, Ordering::SeqCst);
                    handle.exit(0);
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

pub fn run() {
    let gate = Arc::new(ExitGate {
        started: AtomicBool::new(false),
        allow: AtomicBool::new(false),
    });
    let exit_gate = Arc::clone(&gate);

    let tray_exit_gate = Arc::clone(&exit_gate);
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            add_task,
            add_task_detailed,
            pause_task,
            resume_task,
            remove_task,
            remove_task_with_mode,
            clear_finished,
            move_task,
            set_task_speed_limit,
            pause_all_tasks,
            resume_all_tasks,
            retry_failed_tasks,
            list_tasks,
            get_settings,
            choose_download_dir,
            open_extension_folder,
            update_settings,
            rotate_bridge_token,
            bridge_status,
            reveal_task,
            open_task,
            open_external_url,
            check_for_updates,
            list_provider_capabilities,
            list_external_tools,
            read_clipboard_text
        ])
        .setup(move |app| {
            let download_dir = dirs::download_dir()
                .ok_or_else(|| StartupError("找不到系统下载文件夹".to_string()))?;
            let data_dir =
                dirs::data_dir().ok_or_else(|| StartupError("找不到应用数据目录".to_string()))?;
            let data_root = data_dir.join("download-fast");
            let mut store = SettingsStore::open(data_root.join("settings.json"))
                .map_err(|err| StartupError(format!("读取设置失败：{err:?}")))?;
            if store.get().download_dir.trim().is_empty() {
                let mut defaults = store.get().clone();
                defaults.download_dir = download_dir.to_string_lossy().into_owned();
                store
                    .replace(defaults)
                    .map_err(|err| StartupError(format!("保存默认设置失败：{err:?}")))?;
            }
            let settings = store.get().clone();
            // 数据目录沿用 download-fast 这个内部标识，不随中文名变化，保护旧 tasks.json。
            let engine = Engine::open_with_settings(
                EngineConfig::new(download_dir, data_root.join("tasks.json")),
                settings.clone(),
            )
            .map_err(StartupError)?;
            let bridge_state = BridgeState::new(settings.bridge_token.clone());
            app.manage(HostState {
                settings: Mutex::new(store),
                bridge: Arc::clone(&bridge_state),
            });
            app.manage(engine.clone());
            build_tray(app, Arc::clone(&tray_exit_gate))?;
            bridge::restart(
                app.handle().clone(),
                engine.clone(),
                Arc::clone(&bridge_state),
                &settings,
            );

            let handle = app.handle().clone();
            let notify_engine = engine.clone();
            tauri::async_runtime::spawn(async move {
                let mut progress = notify_engine.subscribe();
                let mut previous: HashMap<String, TaskStatus> = notify_engine
                    .list_tasks()
                    .await
                    .into_iter()
                    .map(|task| (task.id, task.status))
                    .collect();
                loop {
                    match progress.recv().await {
                        Ok(snapshot) => {
                            let was_completed = previous
                                .insert(snapshot.id.clone(), snapshot.status.clone())
                                == Some(TaskStatus::Completed);
                            if snapshot.status == TaskStatus::Completed && !was_completed {
                                let enabled = handle
                                    .state::<HostState>()
                                    .settings
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get()
                                    .notify_on_complete;
                                if enabled {
                                    let _ = handle
                                        .notification()
                                        .builder()
                                        .title("下载完成")
                                        .body(format!(
                                            "{} 已保存到 {}",
                                            snapshot.filename, snapshot.final_path
                                        ))
                                        .show();
                                }
                            }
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
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() != "main" {
                    return;
                }
                let hide = window
                    .app_handle()
                    .state::<HostState>()
                    .settings
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get()
                    .close_to_tray;
                if hide {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .unwrap_or_else(|err| {
            eprintln!("{err}");
            std::process::exit(1);
        });

    app.run(move |app, event| match event {
        RunEvent::ExitRequested { api, .. } => shutdown_on_exit(app, Some(api), &exit_gate),
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } => show_main(app),
        RunEvent::Exit => shutdown_on_exit(app, None, &exit_gate),
        _ => {}
    });
}
