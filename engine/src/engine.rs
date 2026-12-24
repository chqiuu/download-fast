use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::header::{HeaderMap, CONNECTION, CONTENT_RANGE, IF_RANGE, RANGE};
use reqwest::StatusCode;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::filename::allocate_paths;
use crate::hls::{
    download_hls_to_part, prepare_playlist, probe_hls, HlsDownloadOptions, HlsError, HlsProgress,
};
pub use crate::model::TaskSnapshot;
use crate::model::{
    connection_count, plan_pieces, split_largest_remainder, Task, TaskStatus, Validator,
};
use crate::probe::{configured_client, probe_with_headers};
use crate::provider::{route_url, ProviderKind};
use crate::ratelimit::{retry_delay, RateGate};
use crate::settings::{build_headers, validate_proxy, AppSettings, ConflictPolicy};
use crate::store::{load_tasks, save_tasks};
use crate::urlcheck::validate_url;

pub struct EngineConfig {
    pub download_dir: PathBuf,
    pub state_path: PathBuf,
    /// 连接彻底没有数据多久后判定失效并换连接。默认 [`DEFAULT_STALL_TIMEOUT`]。
    pub stall_timeout: Duration,
}

impl EngineConfig {
    /// 生产配置：使用默认的停滞超时。
    pub fn new(download_dir: PathBuf, state_path: PathBuf) -> Self {
        Self {
            download_dir,
            state_path,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
        }
    }
}

/// Per-add overrides. The default uses the directory, conflict policy and
/// headers from application settings.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TaskAddOptions {
    pub directory: Option<PathBuf>,
    pub conflict_policy: Option<ConflictPolicy>,
    /// Optional preferred file name (for example from the browser extension).
    pub filename: Option<String>,
    pub speed_limit_bps: u64,
    pub request_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum AddOutcome {
    Added { task: TaskSnapshot },
    Conflict { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoveMode {
    /// Remove only the history entry, leaving all files on disk untouched.
    Detach,
    /// Move a completed file to the system trash, or delete our own partial
    /// file for an unfinished task.
    Delete,
}

pub fn recycle_or_remove(path: &Path) -> Result<(), String> {
    match trash::delete(path) {
        Ok(()) => Ok(()),
        Err(error) => Err(format!("无法将文件移到系统回收站：{error}")),
    }
}

#[derive(Clone)]
pub struct Engine {
    tx: mpsc::Sender<Cmd>,
    progress: broadcast::Sender<TaskSnapshot>,
}

enum Cmd {
    Add {
        url: String,
        options: TaskAddOptions,
        reply: oneshot::Sender<Result<AddOutcome, String>>,
    },
    List {
        reply: oneshot::Sender<Vec<TaskSnapshot>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    Pause {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Resume {
        id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Remove {
        id: String,
        mode: RemoveMode,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ClearFinished {
        mode: RemoveMode,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    Move {
        id: String,
        delta: i32,
        reply: oneshot::Sender<Result<(), String>>,
    },
    UpdateSettings {
        settings: AppSettings,
        reply: oneshot::Sender<Result<AppSettings, String>>,
    },
    SetTaskSpeed {
        id: String,
        bps: u64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Promote,
}

struct State {
    tasks: Vec<Task>,
    accept_ranges: HashMap<String, bool>,
    started: HashSet<String>,
    download_dir: PathBuf,
    state_path: PathBuf,
    client: reqwest::Client,
    fresh_client: reqwest::Client,
    stall_timeout: Duration,
    cancel: CancellationToken,
    shutting_down: Arc<AtomicBool>,
    inflight: HashMap<String, Inflight>,
    cmd_tx: mpsc::Sender<Cmd>,
    last_saved: Instant,
    samples: HashMap<String, VecDeque<(Instant, u64)>>,
    progress: broadcast::Sender<TaskSnapshot>,
    settings: AppSettings,
    global_gate: Arc<RateGate>,
    task_gates: HashMap<String, Arc<RateGate>>,
    retry_base: Duration,
}

struct Inflight {
    token: CancellationToken,
    done: Option<oneshot::Receiver<()>>,
}

type Shared = Arc<Mutex<State>>;

struct Start {
    id: String,
    accept_ranges: bool,
    cancel: CancellationToken,
    done_tx: oneshot::Sender<()>,
}

struct PieceView {
    url: String,
    start: u64,
    end: Option<u64>,
    received: u64,
    validator: Validator,
    status: TaskStatus,
    total_bytes: Option<u64>,
    headers: reqwest::header::HeaderMap,
    limited: bool,
}

enum Transfer {
    Done,
    Cancelled,
    Stalled,
}

struct Assignment {
    index: usize,
    fresh: bool,
}

enum WorkerExit {
    Finished,
    Cancelled,
}

enum DlError {
    Net(String),
    Disk(String),
    Http {
        status: u16,
        message: String,
        retry_after: Option<String>,
        retryable: bool,
    },
    InvalidRequest(String),
    /// A provider rejected the media or requested an unsupported feature.
    Provider(String),
    SegmentMismatch,
    /// 校验器被服务器拒绝（`If-Range` 不匹配退回 200）。
    /// 先把校验器降级重试，别急着判成文件已变化。
    ValidatorRejected,
}

impl DlError {
    fn is_retryable(&self) -> bool {
        matches!(
            self,
            DlError::Net(_)
                | DlError::Http {
                    retryable: true,
                    ..
                }
        )
    }

    fn retry_after(&self) -> Option<&str> {
        match self {
            DlError::Http { retry_after, .. } => retry_after.as_deref(),
            _ => None,
        }
    }
}

impl Engine {
    pub fn open(config: EngineConfig) -> Result<Engine, String> {
        let mut settings = AppSettings::default();
        settings.download_dir = config.download_dir.to_string_lossy().into_owned();
        Engine::open_configured(config, settings, Duration::from_millis(500))
    }

    pub fn open_with_settings(
        mut config: EngineConfig,
        mut settings: AppSettings,
    ) -> Result<Engine, String> {
        if settings.download_dir.trim().is_empty() {
            settings.download_dir = config.download_dir.to_string_lossy().into_owned();
        }
        config.download_dir = PathBuf::from(&settings.download_dir);
        Engine::open_configured(config, settings, Duration::from_millis(500))
    }

    /// Full constructor used by integration tests to shorten retry delays.
    pub fn open_configured(
        config: EngineConfig,
        settings: AppSettings,
        retry_base: Duration,
    ) -> Result<Engine, String> {
        settings.validate()?;
        let (progress, _) = broadcast::channel(64);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("download-engine".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("构建下载运行时失败：{err}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    let (cmd_tx, cmd_rx) = mpsc::channel(32);
                    let state = match State::load(
                        config,
                        settings,
                        retry_base,
                        cmd_tx.clone(),
                        progress.clone(),
                    ) {
                        Ok(state) => state,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err));
                            return;
                        }
                    };
                    if ready_tx
                        .send(Ok(Engine {
                            tx: cmd_tx,
                            progress,
                        }))
                        .is_err()
                    {
                        return;
                    }
                    run_loop(Arc::new(Mutex::new(state)), cmd_rx).await;
                });
            })
            .map_err(|err| format!("启动下载线程失败：{err}"))?;
        match ready_rx.recv() {
            Ok(result) => result,
            Err(_) => Err("下载线程已退出".to_string()),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TaskSnapshot> {
        self.progress.subscribe()
    }

    pub async fn add_task(&self, url: &str) -> Result<TaskSnapshot, String> {
        // v1.1 的 add_task 自动编号避免覆盖；交互式调用走 add_task_with_options 的 ask 默认。
        let options = TaskAddOptions {
            conflict_policy: Some(ConflictPolicy::Rename),
            ..TaskAddOptions::default()
        };
        match self.add_task_with_options(url, options).await? {
            AddOutcome::Added { task } => Ok(task),
            AddOutcome::Conflict { message } => Err(message),
        }
    }

    pub async fn add_task_with_options(
        &self,
        url: &str,
        options: TaskAddOptions,
    ) -> Result<AddOutcome, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Add {
                url: url.to_string(),
                options,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn list_tasks(&self) -> Vec<TaskSnapshot> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.tx.send(Cmd::List { reply: reply_tx }).await.is_err() {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    pub async fn pause_task(&self, id: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Pause {
                id: id.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn resume_task(&self, id: &str) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Resume {
                id: id.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn remove_task(&self, id: &str) -> Result<(), String> {
        self.remove_task_with_mode(id, RemoveMode::Detach).await
    }

    pub async fn remove_task_with_mode(&self, id: &str, mode: RemoveMode) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Remove {
                id: id.to_string(),
                mode,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn clear_finished(&self, mode: RemoveMode) -> Result<usize, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::ClearFinished {
                mode,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn move_task(&self, id: &str, delta: i32) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Move {
                id: id.to_string(),
                delta,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn update_settings(&self, settings: AppSettings) -> Result<AppSettings, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::UpdateSettings {
                settings,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn set_task_speed_limit(&self, id: &str, bps: u64) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::SetTaskSpeed {
                id: id.to_string(),
                bps,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
    }

    pub async fn pause_all(&self) -> Result<usize, String> {
        let ids: Vec<String> = self
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| matches!(task.status, TaskStatus::Running | TaskStatus::Queued))
            .map(|task| task.id)
            .collect();
        let mut count = 0;
        for id in ids {
            if self.pause_task(&id).await.is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn resume_all(&self) -> Result<usize, String> {
        let ids: Vec<String> = self
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| task.status == TaskStatus::Paused)
            .map(|task| task.id)
            .collect();
        let mut count = 0;
        for id in ids {
            if self.resume_task(&id).await.is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn retry_failed(&self) -> Result<usize, String> {
        let ids: Vec<String> = self
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| task.status == TaskStatus::Failed)
            .map(|task| task.id)
            .collect();
        let mut count = 0;
        for id in ids {
            if self.resume_task(&id).await.is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(Cmd::Shutdown { reply: reply_tx })
            .await
            .is_err()
        {
            return;
        }
        let _ = reply_rx.await;
    }
}

impl State {
    fn load(
        config: EngineConfig,
        settings: AppSettings,
        retry_base: Duration,
        cmd_tx: mpsc::Sender<Cmd>,
        progress: broadcast::Sender<TaskSnapshot>,
    ) -> Result<Self, String> {
        let tasks = load_tasks(&config.state_path)?;
        let proxy = settings.proxy_url.trim();
        let client = configured_client(
            (!proxy.is_empty()).then_some(proxy),
            &reqwest::header::HeaderMap::new(),
            settings.max_connections as usize,
        );
        let fresh_client = configured_client(
            (!proxy.is_empty()).then_some(proxy),
            &reqwest::header::HeaderMap::new(),
            0,
        );
        let global_gate = RateGate::new(settings.global_speed_limit_bps);
        let mut task_gates = HashMap::new();
        for task in &tasks {
            if task.speed_limit_bps > 0 {
                task_gates.insert(task.id.clone(), RateGate::new(task.speed_limit_bps));
            }
        }
        Ok(Self {
            tasks,
            accept_ranges: HashMap::new(),
            started: HashSet::new(),
            download_dir: config.download_dir,
            state_path: config.state_path,
            stall_timeout: config.stall_timeout,
            client,
            fresh_client,
            cancel: CancellationToken::new(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            inflight: HashMap::new(),
            cmd_tx,
            last_saved: Instant::now(),
            samples: HashMap::new(),
            progress,
            settings,
            global_gate,
            task_gates,
            retry_base,
        })
    }
}

async fn run_loop(shared: Shared, mut rx: mpsc::Receiver<Cmd>) {
    resume_persisted(shared.clone()).await;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else {
                    shutdown_state(&shared).await;
                    break;
                };
                match cmd {
                    Cmd::Add { url, options, reply } => {
                        let result = handle_add(&shared, url, options).await;
                        let _ = reply.send(result);
                    }
                    Cmd::List { reply } => {
                        let snapshots = {
                            let mut state = shared.lock().await;
                            snapshots_now(&mut state)
                        };
                        let _ = reply.send(snapshots);
                    }
                    Cmd::Shutdown { reply } => {
                        shutdown_state(&shared).await;
                        let _ = reply.send(());
                        break;
                    }
                    Cmd::Pause { id, reply } => {
                        let result = handle_pause(&shared, id).await;
                        let _ = reply.send(result);
                    }
                    Cmd::Resume { id, reply } => {
                        let result = handle_resume(&shared, id).await;
                        let _ = reply.send(result);
                    }
                    Cmd::Remove { id, mode, reply } => {
                        let result = handle_remove(&shared, id, mode).await;
                        let _ = reply.send(result);
                    }
                    Cmd::ClearFinished { mode, reply } => {
                        let result = handle_clear_finished(&shared, mode).await;
                        let _ = reply.send(result);
                    }
                    Cmd::Move { id, delta, reply } => {
                        let result = handle_move(&shared, id, delta).await;
                        let _ = reply.send(result);
                    }
                    Cmd::UpdateSettings { settings, reply } => {
                        let result = handle_update_settings(&shared, settings).await;
                        let _ = reply.send(result);
                    }
                    Cmd::SetTaskSpeed { id, bps, reply } => {
                        let result = handle_set_task_speed(&shared, id, bps).await;
                        let _ = reply.send(result);
                    }
                    Cmd::Promote => promote(shared.clone()).await,
                }
            }
            _ = tick.tick() => {
                process_auto_retries(&shared).await;
                publish_running(&shared).await;
            },
        }
    }
}

fn snapshots_now(state: &mut State) -> Vec<TaskSnapshot> {
    let now = Instant::now();
    prune_sample_map(state, now);
    let speeds: HashMap<String, u64> = state
        .samples
        .iter()
        .map(|(id, window)| (id.clone(), speed_from_samples(window)))
        .collect();
    state
        .tasks
        .iter()
        .map(|task| snapshot_of(task, speeds.get(&task.id).copied().unwrap_or(0)))
        .collect()
}

async fn publish_running(shared: &Shared) {
    let mut state = shared.lock().await;
    let now = Instant::now();
    let running: Vec<(String, u64)> = state
        .tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Running)
        .map(|task| (task.id.clone(), task.bytes_received()))
        .collect();
    for (id, bytes) in &running {
        let window = state.samples.entry(id.clone()).or_default();
        window.push_back((now, *bytes));
        prune_samples(window, now);
    }
    let speeds: HashMap<String, u64> = state
        .samples
        .iter()
        .map(|(id, window)| (id.clone(), speed_from_samples(window)))
        .collect();
    let snapshots = state
        .tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Running)
        .map(|task| snapshot_of(task, speeds.get(&task.id).copied().unwrap_or(0)))
        .collect::<Vec<_>>();
    prune_sample_map(&mut state, now);
    for snapshot in snapshots {
        let still_running = state
            .tasks
            .iter()
            .any(|task| task.id == snapshot.id && task.status == TaskStatus::Running);
        if still_running {
            let _ = state.progress.send(snapshot);
        }
    }
}

fn publish_existing(state: &mut State, id: &str) {
    let now = Instant::now();
    if let Some(window) = state.samples.get_mut(id) {
        prune_samples(window, now);
    }
    let speed_bps = state.samples.get(id).map(speed_from_samples).unwrap_or(0);
    if state
        .samples
        .get(id)
        .is_some_and(|window| window.is_empty())
    {
        state.samples.remove(id);
    }
    let snapshot = {
        let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
            return;
        };
        snapshot_of(task, speed_bps)
    };
    let _ = state.progress.send(snapshot);
}

fn prune_sample_map(state: &mut State, now: Instant) {
    let live: HashSet<String> = state.tasks.iter().map(|task| task.id.clone()).collect();
    state.samples.retain(|id, window| {
        if !live.contains(id) {
            return false;
        }
        prune_samples(window, now);
        !window.is_empty()
    });
}

fn prune_samples(samples: &mut VecDeque<(Instant, u64)>, now: Instant) {
    let Some(horizon) = now.checked_sub(Duration::from_secs(1)) else {
        return;
    };
    while samples.front().is_some_and(|(at, _)| *at < horizon) {
        samples.pop_front();
    }
}

fn speed_from_samples(samples: &VecDeque<(Instant, u64)>) -> u64 {
    let (Some(&(start, start_bytes)), Some(&(end, end_bytes))) = (samples.front(), samples.back())
    else {
        return 0;
    };
    let delta_ms = end.saturating_duration_since(start).as_millis();
    if delta_ms == 0 {
        return 0;
    }
    end_bytes.saturating_sub(start_bytes).saturating_mul(1000) / delta_ms as u64
}

async fn shutdown_state(shared: &Shared) {
    let waiters = {
        let mut state = shared.lock().await;
        state.shutting_down.store(true, Ordering::SeqCst);
        state.cancel.cancel();
        state
            .inflight
            .iter_mut()
            .filter_map(|(_, job)| job.done.take())
            .collect::<Vec<_>>()
    };
    for waiter in waiters {
        let _ = waiter.await;
    }
    let state = shared.lock().await;
    let _ = save_tasks(&state.state_path, &state.tasks);
}

async fn handle_add(
    shared: &Shared,
    url: String,
    options: TaskAddOptions,
) -> Result<AddOutcome, String> {
    validate_url(&url)?;
    let provider = route_url(&url)?;
    let (client, global_settings) = {
        let state = shared.lock().await;
        (state.client.clone(), state.settings.clone())
    };
    let headers = build_headers(&global_settings, &options.request_headers)?;
    let (found_filename, found_total, found_validator, found_accept_ranges, hls_total) =
        if provider == ProviderKind::Hls {
            let (_, found) = probe_hls(&client, &url, &headers)
                .await
                .map_err(|err| err.user_message())?;
            (
                found.filename,
                None,
                Validator::Disabled,
                false,
                Some(found.segments_total),
            )
        } else {
            let found = probe_with_headers(&client, &url, &headers).await?;
            (
                found.filename,
                found.total_bytes,
                found.validator,
                found.accept_ranges,
                None,
            )
        };
    let requested_name = options
        .filename
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&found_filename);
    let filename = crate::filename::sanitize_filename(requested_name);
    let directory = options
        .directory
        .clone()
        .unwrap_or_else(|| global_settings.download_path());
    if directory.as_os_str().is_empty() {
        return Err("下载目录不能为空".into());
    }
    std::fs::create_dir_all(&directory).map_err(|err| format!("无法创建下载目录：{err}"))?;

    let id = {
        let mut state = shared.lock().await;
        let policy = options
            .conflict_policy
            .unwrap_or(state.settings.conflict_policy);
        let Some((final_path, part_path)) = choose_paths(&state, &directory, &filename, policy)?
        else {
            let proposed = directory.join(&filename);
            return Ok(AddOutcome::Conflict {
                message: format!("目标文件已存在：{}", proposed.display()),
            });
        };
        std::fs::File::create(&part_path).map_err(|err| format!("磁盘写入失败：{err}"))?;
        let task_name = final_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".to_string());
        let id = Uuid::new_v4().to_string();
        let task = Task {
            id: id.clone(),
            url,
            filename: task_name,
            part_path: part_path.to_string_lossy().into_owned(),
            final_path: final_path.to_string_lossy().into_owned(),
            status: TaskStatus::Queued,
            error: None,
            total_bytes: found_total,
            validator: found_validator,
            created_at_ms: now_ms(),
            pieces: if provider == ProviderKind::Hls {
                vec![crate::model::Piece {
                    start: 0,
                    end: None,
                    received: 0,
                }]
            } else {
                plan_pieces(found_total, found_accept_ranges)
            },
            accept_ranges: Some(found_accept_ranges),
            completed_at_ms: None,
            speed_limit_bps: options.speed_limit_bps,
            request_headers: options.request_headers,
            auto_retries: 0,
            last_failure_retryable: false,
            auto_retry_at_ms: None,
            provider: match provider {
                ProviderKind::Hls => "hls".to_string(),
                ProviderKind::HttpRange => "http-range".to_string(),
            },
            hls_segments_total: hls_total,
            hls_segments_completed: 0,
        };
        state.accept_ranges.insert(id.clone(), found_accept_ranges);
        if options.speed_limit_bps > 0 {
            state
                .task_gates
                .insert(id.clone(), RateGate::new(options.speed_limit_bps));
        }
        state.tasks.push(task);
        if let Err(err) = save_tasks(&state.state_path, &state.tasks) {
            state.tasks.pop();
            state.accept_ranges.remove(&id);
            state.task_gates.remove(&id);
            let _ = std::fs::remove_file(&part_path);
            return Err(err);
        }
        id
    };

    promote(shared.clone()).await;
    let state = shared.lock().await;
    let speed_bps = state.samples.get(&id).map(speed_from_samples).unwrap_or(0);
    let task = state
        .tasks
        .iter()
        .find(|task| task.id == id)
        .map(|task| snapshot_of(task, speed_bps))
        .ok_or_else(|| "任务创建失败".to_string())?;
    Ok(AddOutcome::Added { task })
}

/// `Ok(None)` means the user must decide because the destination exists.
fn choose_paths(
    state: &State,
    directory: &Path,
    filename: &str,
    policy: ConflictPolicy,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let clean = crate::filename::sanitize_filename(filename);
    let desired_final = directory.join(&clean);
    let desired_part = directory.join(format!("{clean}.part"));
    let desired_final_text = desired_final.to_string_lossy();
    let desired_part_text = desired_part.to_string_lossy();
    let owned = |final_text: &str, part_text: &str| {
        state
            .tasks
            .iter()
            .any(|task| task.final_path == final_text || task.part_path == part_text)
    };
    match policy {
        ConflictPolicy::Ask => {
            if desired_final.exists()
                || desired_part.exists()
                || owned(&desired_final_text, &desired_part_text)
            {
                Ok(None)
            } else {
                Ok(Some((desired_final, desired_part)))
            }
        }
        ConflictPolicy::Overwrite => {
            if desired_part.exists() || owned(&desired_final_text, &desired_part_text) {
                return Err(format!(
                    "目标临时文件已存在或被其他任务占用：{}",
                    desired_part.display()
                ));
            }
            Ok(Some((desired_final, desired_part)))
        }
        ConflictPolicy::Rename => {
            let (final_path, part_path) = allocate_paths(directory, &clean);
            let final_text = final_path.to_string_lossy().into_owned();
            let part_text = part_path.to_string_lossy().into_owned();
            if state
                .tasks
                .iter()
                .any(|task| task.final_path == final_text || task.part_path == part_text)
            {
                return Err("无法分配未被任务占用的文件名".into());
            }
            Ok(Some((final_path, part_path)))
        }
    }
}

fn snapshot_of(task: &Task, speed_bps: u64) -> TaskSnapshot {
    TaskSnapshot {
        id: task.id.clone(),
        url: task.url.clone(),
        filename: task.filename.clone(),
        status: task.status.clone(),
        error: task.error.clone(),
        total_bytes: task.total_bytes,
        bytes_received: task.bytes_received(),
        speed_bps,
        pieces: task.pieces.clone(),
        final_path: task.final_path.clone(),
        completed_at_ms: task.completed_at_ms,
        speed_limit_bps: task.speed_limit_bps,
        auto_retry_at_ms: task.auto_retry_at_ms,
        auto_retries: task.auto_retries,
        provider: task.provider.clone(),
        hls_segments_total: task.hls_segments_total,
        hls_segments_completed: task.hls_segments_completed,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

async fn handle_pause(shared: &Shared, id: String) -> Result<(), String> {
    let (done, paused_now) = {
        let mut state = shared.lock().await;
        let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) else {
            return Err("任务不存在".to_string());
        };
        let mut paused_now = false;
        if matches!(task.status, TaskStatus::Running | TaskStatus::Queued) {
            let previous = task.status.clone();
            let previous_error = task.error.clone();
            let previous_auto_at = task.auto_retry_at_ms;
            let previous_retryable = task.last_failure_retryable;
            task.status = TaskStatus::Paused;
            task.error = None;
            task.auto_retry_at_ms = None;
            task.last_failure_retryable = false;
            if let Err(err) = save_tasks(&state.state_path, &state.tasks) {
                if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
                    task.status = previous;
                    task.error = previous_error;
                    task.auto_retry_at_ms = previous_auto_at;
                    task.last_failure_retryable = previous_retryable;
                }
                return Err(err);
            }
            paused_now = true;
        }
        let done = state.inflight.get_mut(&id).and_then(|job| {
            job.token.cancel();
            job.done.take()
        });
        (done, paused_now)
    };
    if let Some(done) = done {
        let _ = done.await;
        {
            let mut state = shared.lock().await;
            let still_paused = state
                .tasks
                .iter()
                .any(|task| task.id == id && task.status == TaskStatus::Paused);
            if still_paused && paused_now {
                publish_existing(&mut state, &id);
            }
            if still_paused {
                save_tasks(&state.state_path, &state.tasks)?;
            }
        }
        promote(shared.clone()).await;
    } else if paused_now {
        let mut state = shared.lock().await;
        publish_existing(&mut state, &id);
    }
    Ok(())
}

async fn handle_resume(shared: &Shared, id: String) -> Result<(), String> {
    let probe_request = {
        let state = shared.lock().await;
        let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
            return Err("任务不存在".to_string());
        };
        if task.status != TaskStatus::Paused && task.status != TaskStatus::Failed {
            return Err("当前状态不能继续".to_string());
        }
        if task.accept_ranges.is_none() {
            Some((
                state.client.clone(),
                task.url.clone(),
                build_headers(&state.settings, &task.request_headers)?,
            ))
        } else {
            None
        }
    };
    let probed = if let Some((client, url, headers)) = probe_request {
        Some(probe_with_headers(&client, &url, &headers).await?)
    } else {
        None
    };
    {
        let mut state = shared.lock().await;
        let flag = {
            let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) else {
                return Err("任务不存在".to_string());
            };
            if task.status != TaskStatus::Paused && task.status != TaskStatus::Failed {
                return Err("当前状态不能继续".to_string());
            }
            let flag = probed.as_ref().map(|found| found.accept_ranges);
            if let Some(flag) = flag {
                task.accept_ranges = Some(flag);
            }
            task.status = TaskStatus::Queued;
            task.error = None;
            task.auto_retries = 0;
            task.last_failure_retryable = false;
            task.auto_retry_at_ms = None;
            flag
        };
        if let Some(flag) = flag {
            state.accept_ranges.insert(id.clone(), flag);
        }
        save_tasks(&state.state_path, &state.tasks)?;
    }
    promote(shared.clone()).await;
    Ok(())
}

async fn handle_remove(shared: &Shared, id: String, mode: RemoveMode) -> Result<(), String> {
    let waiter = {
        let mut state = shared.lock().await;
        let running = state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| task.status == TaskStatus::Running);
        let Some(running) = running else {
            return Err("任务不存在".to_string());
        };
        if running {
            state.inflight.get_mut(&id).and_then(|job| {
                job.token.cancel();
                job.done.take()
            })
        } else {
            None
        }
    };
    if let Some(waiter) = waiter {
        let _ = waiter.await;
    }

    let (status, final_path, part_path) = {
        let state = shared.lock().await;
        let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
            return Err("任务不存在".to_string());
        };
        (
            task.status.clone(),
            PathBuf::from(&task.final_path),
            PathBuf::from(&task.part_path),
        )
    };
    if mode == RemoveMode::Delete {
        if status == TaskStatus::Completed {
            if final_path.exists() {
                recycle_or_remove(&final_path)?;
            }
        } else {
            match std::fs::remove_file(&part_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("磁盘写入失败：{err}")),
            }
        }
    }
    let mut state = shared.lock().await;
    let Some(index) = state.tasks.iter().position(|task| task.id == id) else {
        return Err("任务不存在".to_string());
    };
    state.tasks.remove(index);
    state.accept_ranges.remove(&id);
    state.started.remove(&id);
    state.inflight.remove(&id);
    state.samples.remove(&id);
    state.task_gates.remove(&id);
    save_tasks(&state.state_path, &state.tasks)?;
    drop(state);
    promote(shared.clone()).await;
    Ok(())
}

async fn handle_clear_finished(shared: &Shared, mode: RemoveMode) -> Result<usize, String> {
    let ids: Vec<String> = {
        let state = shared.lock().await;
        state
            .tasks
            .iter()
            .filter(|task| matches!(task.status, TaskStatus::Completed | TaskStatus::Failed))
            .map(|task| task.id.clone())
            .collect()
    };
    let mut removed = 0;
    for id in ids {
        handle_remove(shared, id, mode).await?;
        removed += 1;
    }
    Ok(removed)
}

async fn handle_move(shared: &Shared, id: String, delta: i32) -> Result<(), String> {
    let mut state = shared.lock().await;
    let Some(index) = state.tasks.iter().position(|task| task.id == id) else {
        return Err("任务不存在".to_string());
    };
    let len = state.tasks.len();
    let target = (index as i64 + delta as i64).clamp(0, len.saturating_sub(1) as i64) as usize;
    if target != index {
        let task = state.tasks.remove(index);
        state.tasks.insert(target, task);
        save_tasks(&state.state_path, &state.tasks)?;
    }
    Ok(())
}

async fn handle_set_task_speed(shared: &Shared, id: String, bps: u64) -> Result<(), String> {
    if bps > 1024 * 1024 * 1024 {
        return Err("单任务限速过大".into());
    }
    let gate = {
        let mut state = shared.lock().await;
        let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) else {
            return Err("任务不存在".to_string());
        };
        task.speed_limit_bps = bps;
        save_tasks(&state.state_path, &state.tasks)?;
        let gate = if bps == 0 {
            None
        } else {
            let gate = state
                .task_gates
                .entry(id.clone())
                .or_insert_with(|| RateGate::new(bps))
                .clone();
            Some(gate)
        };
        if bps == 0 {
            state.task_gates.remove(&id);
        }
        publish_existing(&mut state, &id);
        gate
    };
    if let Some(gate) = gate {
        gate.set_rate(bps).await;
    }
    Ok(())
}

async fn handle_update_settings(
    shared: &Shared,
    mut settings: AppSettings,
) -> Result<AppSettings, String> {
    settings.validate()?;
    settings.download_dir = settings.download_dir.trim().to_string();
    let proxy = settings.proxy_url.trim().to_string();
    validate_proxy(&proxy).or_else(|e| if proxy.is_empty() { Ok(()) } else { Err(e) })?;
    let client = configured_client(
        (!proxy.is_empty()).then_some(proxy.as_str()),
        &reqwest::header::HeaderMap::new(),
        settings.max_connections as usize,
    );
    let fresh_client = configured_client(
        (!proxy.is_empty()).then_some(proxy.as_str()),
        &reqwest::header::HeaderMap::new(),
        0,
    );
    let mut state = shared.lock().await;
    state.client = client;
    state.fresh_client = fresh_client;
    state.download_dir = PathBuf::from(&settings.download_dir);
    state
        .global_gate
        .set_rate(settings.global_speed_limit_bps)
        .await;
    let mut dirty = false;
    if !settings.auto_resume_network {
        for task in &mut state.tasks {
            if task.auto_retry_at_ms.is_some() {
                task.auto_retry_at_ms = None;
                task.last_failure_retryable = false;
                dirty = true;
            }
        }
    } else {
        for task in &mut state.tasks {
            if task.auto_retry_at_ms.is_some() && task.auto_retries > settings.max_retries {
                task.auto_retry_at_ms = None;
                task.last_failure_retryable = false;
                dirty = true;
            }
        }
    }
    state.settings = settings.clone();
    if dirty {
        let _ = save_tasks(&state.state_path, &state.tasks);
    }
    drop(state);
    promote(shared.clone()).await;
    Ok(settings)
}

async fn process_auto_retries(shared: &Shared) {
    let mut woke = false;
    {
        let mut state = shared.lock().await;
        let now = now_ms();
        let auto_enabled = state.settings.auto_resume_network;
        let max_retries = state.settings.max_retries;
        let mut dirty = false;
        for task in &mut state.tasks {
            if task.status == TaskStatus::Failed
                && task.last_failure_retryable
                && task.auto_retry_at_ms.is_some_and(|at| at <= now)
            {
                if auto_enabled && task.auto_retries <= max_retries {
                    task.status = TaskStatus::Queued;
                    task.error = None;
                    task.auto_retry_at_ms = None;
                    task.last_failure_retryable = false;
                    woke = true;
                    dirty = true;
                } else {
                    task.auto_retry_at_ms = None;
                    task.last_failure_retryable = false;
                    dirty = true;
                }
            }
        }
        if dirty {
            let _ = save_tasks(&state.state_path, &state.tasks);
        }
    }
    if woke {
        promote(shared.clone()).await;
    }
}

async fn resume_persisted(shared: Shared) {
    let pending = {
        let mut state = shared.lock().await;
        if state.cancel.is_cancelled() || state.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let known: Vec<(String, bool)> = state
            .tasks
            .iter()
            .filter_map(|task| task.accept_ranges.map(|flag| (task.id.clone(), flag)))
            .collect();
        for (id, flag) in known {
            state.accept_ranges.insert(id, flag);
        }
        state
            .tasks
            .iter()
            .filter(|task| {
                matches!(task.status, TaskStatus::Running | TaskStatus::Queued)
                    && task.accept_ranges.is_none()
            })
            .map(|task| {
                (
                    task.id.clone(),
                    task.url.clone(),
                    task.request_headers.clone(),
                )
            })
            .collect::<Vec<_>>()
    };

    let (client, settings) = {
        let state = shared.lock().await;
        (state.client.clone(), state.settings.clone())
    };
    let mut probed = Vec::with_capacity(pending.len());
    for (id, url, task_headers) in pending {
        if shared.lock().await.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let result = match build_headers(&settings, &task_headers) {
            Ok(headers) => probe_with_headers(&client, &url, &headers).await,
            Err(error) => Err(error),
        };
        probed.push((id, result));
    }

    let starts = {
        let mut state = shared.lock().await;
        if state.cancel.is_cancelled() || state.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let mut dirty = false;
        let mut failed_now = Vec::new();
        for (id, result) in probed {
            match result {
                Ok(found) => {
                    let flag = found.accept_ranges;
                    let still_open = state
                        .tasks
                        .iter_mut()
                        .find(|task| task.id == id)
                        .is_some_and(|task| {
                            if matches!(task.status, TaskStatus::Running | TaskStatus::Queued) {
                                task.accept_ranges = Some(flag);
                                true
                            } else {
                                false
                            }
                        });
                    if still_open {
                        state.accept_ranges.insert(id, flag);
                        dirty = true;
                    }
                }
                Err(err) => {
                    if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
                        if matches!(task.status, TaskStatus::Running | TaskStatus::Queued) {
                            task.status = TaskStatus::Failed;
                            task.error = Some(err);
                            dirty = true;
                            failed_now.push(id);
                        }
                    }
                }
            }
        }
        if dirty {
            let _ = save_tasks(&state.state_path, &state.tasks);
        }
        for id in &failed_now {
            publish_existing(&mut state, id);
        }
        let running_ids: Vec<String> = state
            .tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Running)
            .map(|task| task.id.clone())
            .collect();
        let mut starts = Vec::new();
        for id in running_ids {
            if let Some(start) = arm_task(&mut state, &id, false) {
                starts.push(start);
            }
        }
        starts
    };
    launch_all(shared.clone(), starts);
    promote(shared).await;
}

fn arm_task(state: &mut State, id: &str, set_running: bool) -> Option<Start> {
    if state
        .inflight
        .get(id)
        .and_then(|job| job.done.as_ref())
        .is_some()
    {
        return None;
    }
    let accept_ranges = state.accept_ranges.get(id).copied()?;
    if set_running {
        let task = state.tasks.iter_mut().find(|task| task.id == id)?;
        if task.status != TaskStatus::Queued {
            return None;
        }
        task.status = TaskStatus::Running;
    } else if !state
        .tasks
        .iter()
        .any(|task| task.id == id && task.status == TaskStatus::Running)
    {
        return None;
    }
    let cancel = state.cancel.child_token();
    let (done_tx, done_rx) = oneshot::channel();
    state.started.insert(id.to_string());
    state.inflight.insert(
        id.to_string(),
        Inflight {
            token: cancel.clone(),
            done: Some(done_rx),
        },
    );
    Some(Start {
        id: id.to_string(),
        accept_ranges,
        cancel,
        done_tx,
    })
}

fn launch_all(shared: Shared, starts: Vec<Start>) {
    for start in starts {
        let shared = shared.clone();
        tokio::spawn(async move {
            run_download(
                shared,
                start.id,
                start.accept_ranges,
                start.cancel,
                start.done_tx,
            )
            .await;
        });
    }
}

async fn promote(shared: Shared) {
    let starts = {
        let mut state = shared.lock().await;
        if state.cancel.is_cancelled() || state.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let running = state
            .tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Running && state.started.contains(&task.id))
            .count();
        let mut slots = (state.settings.max_active_tasks as usize).saturating_sub(running);
        let queued: Vec<String> = state
            .tasks
            .iter()
            .filter(|task| {
                task.status == TaskStatus::Queued && state.accept_ranges.contains_key(&task.id)
            })
            .map(|task| task.id.clone())
            .collect();
        let mut starts = Vec::new();
        for id in queued {
            if slots == 0 {
                break;
            }
            if let Some(start) = arm_task(&mut state, &id, true) {
                starts.push(start);
                slots -= 1;
            }
        }
        starts
    };
    launch_all(shared, starts);
}

async fn run_download(
    shared: Shared,
    id: String,
    accept_ranges: bool,
    cancel: CancellationToken,
    _done_tx: oneshot::Sender<()>,
) {
    let provider = {
        let state = shared.lock().await;
        state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| task.provider.clone())
    };
    if provider.as_deref() == Some("hls") {
        run_hls_download(shared, id, cancel).await;
        return;
    }
    let file = match open_part(&shared, &id).await {
        Ok(file) => file,
        Err(err) => {
            if !is_shutting_down(&shared).await && is_running(&shared, &id).await {
                mark_failed(&shared, &id, err).await;
                notify_promote(&shared).await;
            }
            return;
        }
    };

    let workers = {
        let state = shared.lock().await;
        let max_connections = state.settings.max_connections as usize;
        state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| connection_count(&task.pieces).min(max_connections).max(1))
            .unwrap_or(1)
    };
    let next = Arc::new(Mutex::new(0usize));
    let mut joins = Vec::with_capacity(workers);
    for _ in 0..workers {
        let shared = shared.clone();
        let id = id.clone();
        let file = file.clone();
        let next = next.clone();
        let cancel = cancel.clone();
        joins.push(tokio::spawn(async move {
            download_worker(shared, id, accept_ranges, cancel, file, next).await
        }));
    }

    let mut failure = None;
    let mut cancelled = false;
    for join in joins {
        match join.await {
            Ok(Ok(WorkerExit::Finished)) => {}
            Ok(Ok(WorkerExit::Cancelled)) => cancelled = true,
            Ok(Err(err)) => {
                if failure.is_none() {
                    failure = Some(err);
                }
            }
            Err(err) => {
                cancel.cancel();
                if failure.is_none() {
                    failure = Some(DlError::Net(format!("下载线程异常：{err}")));
                }
            }
        }
    }

    if is_shutting_down(&shared).await {
        return;
    }
    if let Some(err) = failure {
        if is_running(&shared, &id).await {
            mark_failed(&shared, &id, err).await;
            notify_promote(&shared).await;
        }
        return;
    }
    if cancelled || cancel.is_cancelled() || !is_running(&shared, &id).await {
        return;
    }
    if !all_pieces_received(&shared, &id).await {
        if is_running(&shared, &id).await {
            mark_failed(&shared, &id, DlError::Net("分块未全部完成".to_string())).await;
            notify_promote(&shared).await;
        }
        return;
    }
    match finish_file(&shared, &id, file, &cancel).await {
        Ok(true) => notify_promote(&shared).await,
        Ok(false) => {}
        Err(err) => {
            if !is_shutting_down(&shared).await && is_running(&shared, &id).await {
                mark_failed(&shared, &id, err).await;
                notify_promote(&shared).await;
            }
        }
    }
}

fn hls_failure(err: HlsError) -> Option<DlError> {
    match err {
        HlsError::Cancelled => None,
        HlsError::Disk(message) => Some(DlError::Disk(message)),
        HlsError::Network(message) => Some(DlError::Net(message)),
        HlsError::Http {
            message,
            retryable: true,
            ..
        } => Some(DlError::Net(message)),
        HlsError::Http {
            message,
            status,
            retryable: false,
        } => Some(DlError::Provider(format!(
            "下载失败：{message}（HTTP {status}）"
        ))),
        HlsError::Invalid(message) => {
            Some(DlError::Provider(format!("HLS 清单或媒体无效：{message}")))
        }
        HlsError::Unsupported(message) => {
            Some(DlError::Provider(format!("暂不支持此 HLS 流：{message}")))
        }
    }
}

/// Sequential VOD HLS execution. Like the HTTP path, this owns only the
/// transfer and finalization; the scheduler still owns queuing, limits,
/// pause/cancel, automatic retry counters, persistence and completion.
async fn run_hls_download(shared: Shared, id: String, cancel: CancellationToken) {
    let setup = {
        let state = shared.lock().await;
        state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| {
                (
                    task.url.clone(),
                    PathBuf::from(&task.part_path),
                    build_headers(&state.settings, &task.request_headers),
                )
            })
            .map(|(url, part_path, headers)| {
                (
                    url,
                    part_path,
                    headers,
                    state.client.clone(),
                    state.global_gate.clone(),
                    state.task_gates.get(&id).cloned(),
                    state.settings.max_retries,
                    state.retry_base,
                )
            })
    };
    let Some((url, part_path, headers, client, global_gate, task_gate, max_retries, retry_base)) =
        setup
    else {
        return;
    };
    let headers = match headers {
        Ok(headers) => headers,
        Err(err) => {
            if is_running(&shared, &id).await {
                mark_failed(&shared, &id, DlError::InvalidRequest(err)).await;
                notify_promote(&shared).await;
            }
            return;
        }
    };
    let prepared = match prepare_playlist(&client, &url, &headers, &cancel).await {
        Ok(prepared) => prepared,
        Err(err) => {
            fail_hls_if_active(&shared, &id, err, &cancel).await;
            return;
        }
    };
    let progress_shared = shared.clone();
    let progress_id = id.clone();
    let progress: Arc<dyn Fn(HlsProgress) + Send + Sync> = Arc::new(move |progress| {
        if let Ok(mut state) = progress_shared.try_lock() {
            if let Some(task) = state.tasks.iter_mut().find(|task| task.id == progress_id) {
                task.hls_segments_total = Some(progress.segments_total);
                task.hls_segments_completed = progress.segments_completed;
                if let Some(piece) = task.pieces.first_mut() {
                    piece.received = progress.bytes_downloaded;
                }
            }
        }
    });
    let mut gates = vec![global_gate];
    if let Some(gate) = task_gate {
        gates.push(gate);
    }
    let options = HlsDownloadOptions {
        gates,
        cancel: cancel.clone(),
        max_retries,
        retry_base,
        progress: Some(progress),
    };
    let summary =
        match download_hls_to_part(&prepared, &part_path, &client, &headers, &options).await {
            Ok(summary) => summary,
            Err(err) => {
                fail_hls_if_active(&shared, &id, err, &cancel).await;
                return;
            }
        };
    if is_shutting_down(&shared).await || cancel.is_cancelled() {
        return;
    }
    {
        let mut state = shared.lock().await;
        let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) else {
            return;
        };
        if task.status != TaskStatus::Running {
            return;
        }
        if let Some(piece) = task.pieces.first_mut() {
            piece.received = summary.bytes_written;
        }
        task.hls_segments_total = Some(summary.segments);
        task.hls_segments_completed = summary.segments;
    }
    let reopened = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part_path)
        .await
        .map(|file| Arc::new(Mutex::new(file)))
        .map_err(|err| DlError::Disk(err.to_string()));
    let file = match reopened {
        Ok(file) => file,
        Err(err) => {
            if is_running(&shared, &id).await {
                mark_failed(&shared, &id, err).await;
                notify_promote(&shared).await;
            }
            return;
        }
    };
    match finish_file(&shared, &id, file, &cancel).await {
        Ok(true) => notify_promote(&shared).await,
        Ok(false) => {}
        Err(err) => {
            if is_running(&shared, &id).await {
                mark_failed(&shared, &id, err).await;
                notify_promote(&shared).await;
            }
        }
    }
}

async fn fail_hls_if_active(shared: &Shared, id: &str, err: HlsError, cancel: &CancellationToken) {
    if cancel.is_cancelled() || is_shutting_down(shared).await || !is_running(shared, id).await {
        return;
    }
    let Some(err) = hls_failure(err) else {
        return;
    };
    mark_failed(shared, id, err).await;
    notify_promote(shared).await;
}

async fn is_shutting_down(shared: &Shared) -> bool {
    shared.lock().await.shutting_down.load(Ordering::SeqCst)
}

async fn is_running(shared: &Shared, id: &str) -> bool {
    let state = shared.lock().await;
    state
        .tasks
        .iter()
        .find(|task| task.id == id)
        .is_some_and(|task| task.status == TaskStatus::Running)
}

async fn download_worker(
    shared: Shared,
    id: String,
    accept_ranges: bool,
    cancel: CancellationToken,
    file: Arc<Mutex<tokio::fs::File>>,
    next: Arc<Mutex<usize>>,
) -> Result<WorkerExit, DlError> {
    loop {
        if cancel.is_cancelled() {
            return Ok(WorkerExit::Cancelled);
        }
        let Some(assignment) = claim_piece(&shared, &id, &next).await else {
            return Ok(WorkerExit::Finished);
        };
        let mut fresh = assignment.fresh;
        let mut request_failures = 0u32;
        loop {
            if cancel.is_cancelled() {
                return Ok(WorkerExit::Cancelled);
            }
            let before = piece_received(&shared, &id, assignment.index).await;
            let outcome = transfer(
                &shared,
                &id,
                assignment.index,
                accept_ranges,
                &cancel,
                &file,
                fresh,
            )
            .await;
            let (err, retry_after, was_stall) = match outcome {
                Ok(Transfer::Done) => break,
                Ok(Transfer::Cancelled) => return Ok(WorkerExit::Cancelled),
                Ok(Transfer::Stalled) => (DlError::Net("等待数据超时".to_string()), None, true),
                Err(
                    err @ (DlError::Disk(_)
                    | DlError::InvalidRequest(_)
                    | DlError::Provider(_)
                    | DlError::SegmentMismatch),
                ) => {
                    cancel.cancel();
                    return Err(err);
                }
                Err(DlError::ValidatorRejected) => {
                    if !downgrade_validator(&shared, &id).await {
                        cancel.cancel();
                        return Err(DlError::SegmentMismatch);
                    }
                    fresh = true;
                    continue;
                }
                Err(DlError::Net(message)) => (DlError::Net(message), None, false),
                Err(DlError::Http {
                    status,
                    message,
                    retry_after,
                    retryable,
                }) => (
                    DlError::Http {
                        status,
                        message,
                        retry_after: retry_after.clone(),
                        retryable,
                    },
                    retry_after,
                    false,
                ),
            };
            if cancel.is_cancelled() {
                return Ok(WorkerExit::Cancelled);
            }
            if !err.is_retryable() {
                cancel.cancel();
                return Err(err);
            }
            let after = piece_received(&shared, &id, assignment.index).await;
            let progressed = after > before;
            if progressed {
                // 有真实进度就不能把慢源站判死；发送限速造成的低速也已通过限速门控处理。
                request_failures = 0;
            }
            if was_stall && progressed {
                fresh = true;
                continue;
            }
            let (max_retries, base) = {
                let state = shared.lock().await;
                (state.settings.max_retries, state.retry_base)
            };
            if request_failures >= max_retries {
                cancel.cancel();
                return Err(err);
            }
            let delay = retry_delay(request_failures, retry_after.as_deref(), base);
            request_failures += 1;
            fresh = true;
            if !delay.is_zero() {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(WorkerExit::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

async fn claim_piece(shared: &Shared, id: &str, next: &Mutex<usize>) -> Option<Assignment> {
    let mut cursor = next.lock().await;
    let mut state = shared.lock().await;
    let task = state.tasks.iter_mut().find(|task| task.id == id)?;
    while *cursor < task.pieces.len() {
        let index = *cursor;
        *cursor += 1;
        let piece = &task.pieces[index];
        let take = match piece.end {
            Some(end) if end >= piece.start && piece.received < end - piece.start => true,
            Some(end) if end < piece.start => true,
            None => true,
            _ => false,
        };
        if take {
            return Some(Assignment {
                index,
                fresh: false,
            });
        }
    }
    // 已认领的分片都跑完了，手里没活了。把在途的最大剩余段切开，认领后半段：
    // 这样空闲连接不会干等着，能帮着一起啃任务尾声的慢速分段。
    let index = split_largest_remainder(&mut task.pieces, *cursor)?;
    // 新片追加在末尾。游标推到末尾之后，下一个 worker 会从「切分」分支再切一片，
    // 而不是重复认领这一片；本 worker 直接用返回的下标去下。
    *cursor = task.pieces.len();
    Some(Assignment { index, fresh: true })
}

/// 把任务的续传校验器降级为「不发 If-Range」。
///
/// 探测阶段已经验证过这个校验器能拿到 206，走到这里说明服务器行为变了，
/// 再退到 Last-Modified 也是同样的赌，不如直接不发 If-Range：
/// 分段请求照常，只是少一层「文件是否变化」的保护。
/// 返回 false 表示本来就没在用校验器。
async fn downgrade_validator(shared: &Shared, id: &str) -> bool {
    let mut state = shared.lock().await;
    let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) else {
        return false;
    };
    if task.validator == Validator::Disabled {
        return false;
    }
    task.validator = Validator::Disabled;
    let _ = save_tasks(&state.state_path, &state.tasks);
    true
}

async fn piece_received(shared: &Shared, id: &str, index: usize) -> u64 {
    let state = shared.lock().await;
    state
        .tasks
        .iter()
        .find(|task| task.id == id)
        .and_then(|task| task.pieces.get(index))
        .map(|piece| piece.received)
        .unwrap_or(0)
}

async fn all_pieces_received(shared: &Shared, id: &str) -> bool {
    let state = shared.lock().await;
    let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
        return false;
    };
    !task.pieces.is_empty()
        && task.pieces.iter().all(|piece| match piece.end {
            Some(end) if end >= piece.start => piece.received == end - piece.start,
            Some(_) => false,
            None => true,
        })
}

async fn notify_promote(shared: &Shared) {
    let tx = shared.lock().await.cmd_tx.clone();
    let _ = tx.send(Cmd::Promote).await;
}

async fn open_part(shared: &Shared, id: &str) -> Result<Arc<Mutex<tokio::fs::File>>, DlError> {
    let part_path = {
        let state = shared.lock().await;
        state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| PathBuf::from(&task.part_path))
    };
    let Some(part_path) = part_path else {
        return Err(DlError::Disk("临时文件不存在".to_string()));
    };
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(part_path)
        .await
        .map_err(|err| DlError::Disk(err.to_string()))?;
    Ok(Arc::new(Mutex::new(file)))
}

async fn transfer(
    shared: &Shared,
    id: &str,
    index: usize,
    accept_ranges: bool,
    cancel: &CancellationToken,
    file: &Arc<Mutex<tokio::fs::File>>,
    fresh: bool,
) -> Result<Transfer, DlError> {
    let Some(info) = load_piece(shared, id, index).await else {
        return Ok(Transfer::Cancelled);
    };
    if info.status != TaskStatus::Running {
        return Ok(Transfer::Cancelled);
    }

    let expected = match info.end {
        Some(end) if end < info.start => return Err(DlError::Net("分块范围无效".to_string())),
        Some(end) => Some(end - info.start),
        None => None,
    };
    if let Some(expected) = expected {
        if info.received > expected {
            return Err(DlError::Net("已接收字节超出文件长度".to_string()));
        }
        if info.received == expected {
            return Ok(Transfer::Done);
        }
    }

    let mut received = info.received;
    let request_start = info.start + received;
    let ranged = info.end.is_some() && accept_ranges;
    let mut sent_range = false;
    if !ranged {
        let part_len = {
            let guard = file.lock().await;
            guard
                .metadata()
                .await
                .map_err(|err| DlError::Disk(err.to_string()))?
                .len()
        };
        if received != 0 || part_len != 0 {
            return Err(DlError::Net(
                "已有部分数据且无法续传，已停止重试".to_string(),
            ));
        }
    }

    let client = {
        let state = shared.lock().await;
        if fresh {
            state.fresh_client.clone()
        } else {
            state.client.clone()
        }
    };
    let (stall_timeout, global_gate, task_gate) = {
        let state = shared.lock().await;
        (
            state.stall_timeout,
            state.global_gate.clone(),
            state.task_gates.get(id).cloned(),
        )
    };
    // The global limiter can be enabled while a task itself has no per-task cap.
    // In that case we must still pass through the gate (and must not mistake
    // deliberate throttling for a slow origin connection).
    let speed_limited = info.limited || task_gate.is_some() || global_gate.has_limit();
    let mut request = client.get(&info.url);
    if fresh {
        request = request.header(CONNECTION, "close");
    }
    request = request.headers(info.headers.clone());
    if let Some(end) = info.end.filter(|_| ranged) {
        let last = end - 1;
        if request_start > last {
            return Ok(Transfer::Done);
        }
        request = request.header(RANGE, format!("bytes={request_start}-{last}"));
        sent_range = true;
        if let Some(value) = info.validator.header_value() {
            request = request.header(IF_RANGE, value);
        }
    }

    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(Transfer::Cancelled),
        result = tokio::time::timeout(Duration::from_secs(30), request.send()) => {
            match result {
                Ok(Ok(response)) => response,
                Ok(Err(err)) if err.is_redirect() || err.is_builder() || err.is_decode() => {
                    return Err(DlError::InvalidRequest(err.to_string()));
                }
                Ok(Err(err)) => return Err(DlError::Net(err.to_string())),
                Err(_) => return Err(DlError::Net("等待数据超时".to_string())),
            }
        }
    };

    let status = response.status();
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        let message = format!("服务器返回 {}", status.as_u16());
        let retryable = status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT;
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        return Err(DlError::Http {
            status: status.as_u16(),
            message,
            retry_after,
            retryable,
        });
    }
    if sent_range {
        let end_is_whole_file = matches!(
            (info.end, info.total_bytes),
            (Some(end), Some(total)) if end == total
        );
        if status == StatusCode::OK && (received > 0 || info.start > 0 || !end_is_whole_file) {
            // 服务器没按 Range 返回。若这次带了 If-Range，先怀疑是校验器不被接受，
            // 让上层把校验器降级后重试；没带校验器还这样才是文件真的变了。
            if info.validator != Validator::Disabled {
                return Err(DlError::ValidatorRejected);
            }
            cancel.cancel();
            return Err(DlError::SegmentMismatch);
        }
        if status != StatusCode::PARTIAL_CONTENT {
            return Err(DlError::Net(format!("服务器返回 {}", status.as_u16())));
        }
        let range_start = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_range_start);
        if range_start != Some(request_start) {
            return Err(DlError::Net("Content-Range 起点与请求不一致".to_string()));
        }
    } else if status != StatusCode::OK {
        return Err(DlError::Net(format!("服务器返回 {}", status.as_u16())));
    }

    let mut stream = Box::pin(response.bytes_stream());
    let mut pending = Vec::with_capacity(WRITE_CHUNK);
    // 慢速连接的判定窗口：窗口内速度明显低于本次传输的平均速度，才放弃这条连接。
    // 换连接只对「单连接被限速」有用；源站整体慢时换连接只会白费握手。
    let transfer_start = Instant::now();
    let mut window_start = transfer_start;
    let mut window_bytes = 0u64;
    let mut total_bytes = 0u64;
    loop {
        let expected = match piece_expected(shared, id, index).await {
            Span::Ready(expected) => expected,
            Span::Cancelled => return Ok(Transfer::Cancelled),
            Span::Invalid => return Err(DlError::Net("分块范围无效".to_string())),
        };
        if pending_reaches(&mut pending, received, expected) {
            break;
        }
        let have = received + pending.len() as u64;
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(Transfer::Cancelled),
            result = tokio::time::timeout(stall_timeout, stream.next()) => result,
        };
        let chunk = match item {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(err))) => return Err(DlError::Net(err.to_string())),
            Ok(None) => break,
            Err(_) => {
                let expected = match piece_expected(shared, id, index).await {
                    Span::Ready(expected) => expected,
                    Span::Cancelled => return Ok(Transfer::Cancelled),
                    Span::Invalid => return Err(DlError::Net("分块范围无效".to_string())),
                };
                pending_reaches(&mut pending, received, expected);
                flush_pending(shared, id, index, file, info.start, received, &mut pending).await?;
                return Ok(Transfer::Stalled);
            }
        };
        if chunk.is_empty() {
            continue;
        }
        let mut bytes = chunk.as_ref();
        if let Some(expected) = expected {
            let room = expected.saturating_sub(have);
            if room == 0 {
                break;
            }
            if bytes.len() as u64 > room {
                bytes = &bytes[..room as usize];
            }
        }
        if speed_limited {
            let mut gates: Vec<Arc<RateGate>> = vec![global_gate.clone()];
            if let Some(gate) = &task_gate {
                gates.push(gate.clone());
            }
            futures_util::future::try_join_all(
                gates
                    .iter()
                    .map(|gate| gate.consume(bytes.len() as u64, cancel)),
            )
            .await
            .map_err(|_| DlError::Net("任务已取消".to_string()))?;
        }
        pending.extend_from_slice(bytes);
        window_bytes += bytes.len() as u64;
        total_bytes += bytes.len() as u64;
        if pending.len() >= WRITE_CHUNK {
            let expected = match piece_expected(shared, id, index).await {
                Span::Ready(expected) => expected,
                Span::Cancelled => return Ok(Transfer::Cancelled),
                Span::Invalid => return Err(DlError::Net("分块范围无效".to_string())),
            };
            pending_reaches(&mut pending, received, expected);
            received =
                flush_pending(shared, id, index, file, info.start, received, &mut pending).await?;
        }
        // 连接还活着但明显慢于本次传输自身的平均速度：窗口到期就主动断开换连接。
        // 只在「比自己的平均水平还慢一大截」时才换，避免源站整体慢时越换越糟。
        // 需要已经跑过至少两个窗口才有可信基准，否则慢连接会被自己的慢速当成正常。
        if !speed_limited
            && window_start.elapsed() >= SLOW_CONNECTION_WINDOW
            && transfer_start.elapsed() >= SLOW_CONNECTION_WINDOW * 2
        {
            let elapsed = window_start.elapsed().as_secs_f64().max(0.001);
            let window_bps = (window_bytes as f64 / elapsed) as u64;
            let overall = transfer_start.elapsed().as_secs_f64().max(0.001);
            let avg_bps = (total_bytes as f64 / overall) as u64;
            let too_slow = avg_bps > 0 && window_bps < avg_bps * SLOW_RATIO_PERCENT / 100;
            if too_slow {
                pending_reaches(&mut pending, received, expected);
                flush_pending(shared, id, index, file, info.start, received, &mut pending).await?;
                return Ok(Transfer::Stalled);
            }
            window_start = Instant::now();
            window_bytes = 0;
        }
    }
    let expected = match piece_expected(shared, id, index).await {
        Span::Ready(expected) => expected,
        Span::Cancelled => return Ok(Transfer::Cancelled),
        Span::Invalid => return Err(DlError::Net("分块范围无效".to_string())),
    };
    pending_reaches(&mut pending, received, expected);
    received = flush_pending(shared, id, index, file, info.start, received, &mut pending).await?;

    if let Some(expected) = expected {
        if received > expected {
            return Err(DlError::Net("已接收字节超出文件长度".to_string()));
        }
        if received != expected {
            return Err(DlError::Net(format!("数据不完整：{received}/{expected}")));
        }
    }
    Ok(Transfer::Done)
}

enum Span {
    Ready(Option<u64>),
    Cancelled,
    Invalid,
}

async fn piece_expected(shared: &Shared, id: &str, index: usize) -> Span {
    let state = shared.lock().await;
    let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
        return Span::Cancelled;
    };
    if task.status != TaskStatus::Running {
        return Span::Cancelled;
    }
    let Some(piece) = task.pieces.get(index) else {
        return Span::Cancelled;
    };
    match piece.end {
        Some(end) if end < piece.start => Span::Invalid,
        Some(end) => Span::Ready(Some(end - piece.start)),
        None => Span::Ready(None),
    }
}

fn pending_reaches(pending: &mut Vec<u8>, received: u64, expected: Option<u64>) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    if received >= expected {
        pending.clear();
        return true;
    }
    let room = (expected - received) as usize;
    if pending.len() > room {
        pending.truncate(room);
    }
    received + pending.len() as u64 >= expected
}

const WRITE_CHUNK: usize = 1024 * 1024;
/// 多久收不到任何字节就认为这条连接废了，换一条重试。
///
/// 这个超时管的是「彻底没有数据」，不是「慢」。慢速源站上单连接可能只有几十 KB/s，
/// 但字节仍在陆续到达，不该被切断——换连接只会重做握手，越换越慢。
/// 所以这个值放得比较宽松，只用来兜住真正卡死的连接。
/// 测试里通过 `EngineConfig::stall_timeout` 缩短，避免用例等太久。
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(45);
/// 慢速连接的观察窗口。窗口到期仍明显慢于任务平均水平，才换连接。
///
/// 这个机制只用来甩掉「单连接被限速」的情况，不能拿绝对阈值判断：
/// 源站整体就慢的时候（实测有镜像单连接只有 60 KB/s），按绝对阈值换连接
/// 只会不断重做握手，越换越慢。所以这里比的是任务自身的平均速度。
const SLOW_CONNECTION_WINDOW: Duration = Duration::from_secs(30);
/// 窗口内速度低于任务平均速度的这个比例，才算「这条连接有问题」。
const SLOW_RATIO_PERCENT: u64 = 25;

async fn flush_pending(
    shared: &Shared,
    id: &str,
    index: usize,
    file: &Arc<Mutex<tokio::fs::File>>,
    piece_start: u64,
    received: u64,
    pending: &mut Vec<u8>,
) -> Result<u64, DlError> {
    if pending.is_empty() {
        return Ok(received);
    }
    // 空闲连接会把在途分片的 end 从右侧切开。分片边界、已落盘字节数和
    // 文件位置必须在同一个状态锁临界区里推进：否则旧连接按切分前的
    // end 写入的部分会覆盖新尾部片段，甚至让原片段 received > end-start。
    // 网络读取和限速等待仍在锁外；这里只在提交一块数据时短暂串行化。
    let mut state = shared.lock().await;
    let (current, expected) = {
        let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
            pending.clear();
            return Ok(received);
        };
        let Some(piece) = task.pieces.get(index) else {
            pending.clear();
            return Ok(received);
        };
        (
            piece.received,
            piece.end.map(|end| end.saturating_sub(piece_start)),
        )
    };
    if let Some(expected) = expected {
        if current > expected {
            pending.clear();
            return Err(DlError::Net("已接收字节超出文件长度".to_string()));
        }
        let room = (expected - current) as usize;
        if room == 0 {
            pending.clear();
            return Ok(current);
        }
        if pending.len() > room {
            pending.truncate(room);
        }
    }
    let pos = piece_start + current;
    {
        let mut guard = file.lock().await;
        guard
            .seek(SeekFrom::Start(pos))
            .await
            .map_err(|err| DlError::Disk(err.to_string()))?;
        guard
            .write_all(pending)
            .await
            .map_err(|err| DlError::Disk(err.to_string()))?;
    }
    let received = current + pending.len() as u64;
    pending.clear();
    if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
        if let Some(piece) = task.pieces.get_mut(index) {
            piece.received = received;
        }
    }
    if state.last_saved.elapsed() >= Duration::from_secs(1)
        && save_tasks(&state.state_path, &state.tasks).is_ok()
    {
        state.last_saved = Instant::now();
    }
    Ok(received)
}

async fn load_piece(shared: &Shared, id: &str, index: usize) -> Option<PieceView> {
    let state = shared.lock().await;
    let task = state.tasks.iter().find(|task| task.id == id)?;
    let piece = task.pieces.get(index)?;
    Some(PieceView {
        url: task.url.clone(),
        start: piece.start,
        end: piece.end,
        received: piece.received,
        validator: task.validator.clone(),
        status: task.status.clone(),
        total_bytes: task.total_bytes,
        headers: build_headers(&state.settings, &task.request_headers)
            .unwrap_or_else(|_| HeaderMap::new()),
        limited: task.speed_limit_bps > 0
            || state.task_gates.contains_key(id)
            || state.global_gate.has_limit(),
    })
}

fn content_range_start(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let start = rest.split(['-', '/']).next()?.trim();
    if start.is_empty() || start == "*" {
        None
    } else {
        start.parse().ok()
    }
}

async fn finish_file(
    shared: &Shared,
    id: &str,
    file: Arc<Mutex<tokio::fs::File>>,
    cancel: &CancellationToken,
) -> Result<bool, DlError> {
    {
        let guard = file.lock().await;
        guard
            .sync_all()
            .await
            .map_err(|err| DlError::Disk(err.to_string()))?;
    }
    drop(file);
    let paths = {
        let state = shared.lock().await;
        if state.shutting_down.load(Ordering::SeqCst) || cancel.is_cancelled() {
            return Ok(false);
        }
        let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
            return Err(DlError::Disk("任务不存在".to_string()));
        };
        if task.status != TaskStatus::Running {
            return Ok(false);
        }
        Some((
            PathBuf::from(&task.part_path),
            PathBuf::from(&task.final_path),
        ))
    };
    let Some((part_path, final_path)) = paths else {
        return Ok(false);
    };
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|err| DlError::Disk(err.to_string()))?;

    let mut state = shared.lock().await;
    let still_running = !state.shutting_down.load(Ordering::SeqCst)
        && !cancel.is_cancelled()
        && state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .is_some_and(|task| task.status == TaskStatus::Running);
    if !still_running {
        drop(state);
        let _ = tokio::fs::rename(&final_path, &part_path).await;
        return Ok(false);
    }
    if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
        if task.total_bytes.is_none() {
            task.total_bytes = Some(task.bytes_received());
        }
        task.status = TaskStatus::Completed;
        task.error = None;
        task.completed_at_ms = Some(now_ms());
        task.auto_retry_at_ms = None;
        task.last_failure_retryable = false;
    }
    state.inflight.remove(id);
    let _ = save_tasks(&state.state_path, &state.tasks);
    publish_existing(&mut state, id);
    Ok(true)
}

async fn mark_failed(shared: &Shared, id: &str, err: DlError) {
    let retryable = err.is_retryable();
    let retry_after = err.retry_after().map(str::to_string);
    let message = match err {
        DlError::Net(msg) => format!("下载失败：{msg}"),
        DlError::Disk(msg) => format!("磁盘写入失败：{msg}"),
        DlError::Http { message, .. } => format!("下载失败：{message}"),
        DlError::InvalidRequest(msg) => format!("无法发送请求：{msg}"),
        DlError::Provider(msg) => msg,
        DlError::SegmentMismatch => "服务器未按分段响应或文件已变化，请重新下载".to_string(),
        DlError::ValidatorRejected => "服务器未按分段响应或文件已变化，请重新下载".to_string(),
    };
    let mut state = shared.lock().await;
    if state.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let auto_enabled = state.settings.auto_resume_network;
    let max_retries = state.settings.max_retries;
    let retry_base = state.retry_base;
    let mut failed_now = false;
    if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
        if task.status != TaskStatus::Running && task.status != TaskStatus::Queued {
            return;
        }
        task.status = TaskStatus::Failed;
        task.error = Some(message);
        task.auto_retry_at_ms = None;
        task.last_failure_retryable = false;
        if retryable {
            if auto_enabled && task.auto_retries < max_retries {
                let delay = retry_delay(task.auto_retries, retry_after.as_deref(), retry_base);
                task.auto_retries = task.auto_retries.saturating_add(1);
                task.last_failure_retryable = true;
                task.auto_retry_at_ms = Some(now_ms().saturating_add(delay.as_millis() as u64));
            } else if auto_enabled {
                // 自动重试次数已耗尽，仍允许用户稍后手动重试。
                task.last_failure_retryable = true;
            }
        }
        failed_now = true;
    }
    state.inflight.remove(id);
    let _ = save_tasks(&state.state_path, &state.tasks);
    if failed_now {
        publish_existing(&mut state, id);
    }
}
