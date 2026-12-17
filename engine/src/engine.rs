use std::collections::{HashMap, HashSet, VecDeque};
use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::header::{CONNECTION, CONTENT_RANGE, IF_RANGE, RANGE};
use reqwest::StatusCode;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::filename::allocate_paths;
pub use crate::model::TaskSnapshot;
use crate::model::{
    connection_count, plan_pieces, split_largest_remainder, Task, TaskStatus, Validator,
    MAX_ACTIVE_TASKS,
};
use crate::probe::{fresh_http_client, http_client, probe};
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

#[derive(Clone)]
pub struct Engine {
    tx: mpsc::Sender<Cmd>,
    progress: broadcast::Sender<TaskSnapshot>,
}

enum Cmd {
    Add {
        url: String,
        reply: oneshot::Sender<Result<TaskSnapshot, String>>,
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
    SegmentMismatch,
    /// 校验器被服务器拒绝（`If-Range` 不匹配退回 200）。
    /// 先把校验器降级重试，别急着判成文件已变化。
    ValidatorRejected,
}

impl Engine {
    pub fn open(config: EngineConfig) -> Result<Engine, String> {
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
                    let state = match State::load(config, cmd_tx.clone(), progress.clone()) {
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
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Add {
                url: url.to_string(),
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
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Cmd::Remove {
                id: id.to_string(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| "引擎已关闭".to_string())?;
        reply_rx.await.map_err(|_| "引擎已关闭".to_string())?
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
        cmd_tx: mpsc::Sender<Cmd>,
        progress: broadcast::Sender<TaskSnapshot>,
    ) -> Result<Self, String> {
        let tasks = load_tasks(&config.state_path)?;
        Ok(Self {
            tasks,
            accept_ranges: HashMap::new(),
            started: HashSet::new(),
            download_dir: config.download_dir,
            state_path: config.state_path,
            stall_timeout: config.stall_timeout,
            client: http_client(),
            fresh_client: fresh_http_client(),
            cancel: CancellationToken::new(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            inflight: HashMap::new(),
            cmd_tx,
            last_saved: Instant::now(),
            samples: HashMap::new(),
            progress,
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
                    Cmd::Add { url, reply } => {
                        let result = handle_add(&shared, url).await;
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
                    Cmd::Remove { id, reply } => {
                        let result = handle_remove(&shared, id).await;
                        let _ = reply.send(result);
                    }
                    Cmd::Promote => promote(shared.clone()).await,
                }
            }
            _ = tick.tick() => publish_running(&shared).await,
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
    let speed_bps = state
        .samples
        .get(id)
        .map(speed_from_samples)
        .unwrap_or(0);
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
    let (Some(&(start, start_bytes)), Some(&(end, end_bytes))) =
        (samples.front(), samples.back())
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

async fn handle_add(shared: &Shared, url: String) -> Result<TaskSnapshot, String> {
    validate_url(&url)?;
    let client = shared.lock().await.client.clone();
    let found = probe(&client, &url).await?;

    let id = {
        let mut state = shared.lock().await;
        let (final_path, part_path) = allocate_paths(&state.download_dir, &found.filename);
        std::fs::File::create(&part_path).map_err(|err| format!("磁盘写入失败：{err}"))?;
        let filename = final_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".to_string());
        let id = Uuid::new_v4().to_string();
        let task = Task {
            id: id.clone(),
            url,
            filename,
            part_path: part_path.to_string_lossy().into_owned(),
            final_path: final_path.to_string_lossy().into_owned(),
            status: TaskStatus::Queued,
            error: None,
            total_bytes: found.total_bytes,
            validator: found.validator,
            created_at_ms: now_ms(),
            pieces: plan_pieces(found.total_bytes, found.accept_ranges),
            accept_ranges: Some(found.accept_ranges),
        };
        state.accept_ranges.insert(id.clone(), found.accept_ranges);
        state.tasks.push(task);
        if let Err(err) = save_tasks(&state.state_path, &state.tasks) {
            state.tasks.pop();
            state.accept_ranges.remove(&id);
            let _ = std::fs::remove_file(&part_path);
            return Err(err);
        }
        id
    };

    promote(shared.clone()).await;
    let state = shared.lock().await;
    let speed_bps = state
        .samples
        .get(&id)
        .map(speed_from_samples)
        .unwrap_or(0);
    state
        .tasks
        .iter()
        .find(|task| task.id == id)
        .map(|task| snapshot_of(task, speed_bps))
        .ok_or_else(|| "任务创建失败".to_string())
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
            task.status = TaskStatus::Paused;
            task.error = None;
            if let Err(err) = save_tasks(&state.state_path, &state.tasks) {
                if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
                    task.status = previous;
                    task.error = previous_error;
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
    let url = {
        let state = shared.lock().await;
        let Some(task) = state.tasks.iter().find(|task| task.id == id) else {
            return Err("任务不存在".to_string());
        };
        if task.status != TaskStatus::Paused && task.status != TaskStatus::Failed {
            return Err("当前状态不能继续".to_string());
        }
        if task.accept_ranges.is_none() {
            Some(task.url.clone())
        } else {
            None
        }
    };
    let probed = if let Some(url) = url {
        let client = shared.lock().await.client.clone();
        Some(probe(&client, &url).await?)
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

async fn handle_remove(shared: &Shared, id: String) -> Result<(), String> {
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

    let mut state = shared.lock().await;
    let Some(index) = state.tasks.iter().position(|task| task.id == id) else {
        return Err("任务不存在".to_string());
    };
    if state.tasks[index].status != TaskStatus::Completed {
        match std::fs::remove_file(&state.tasks[index].part_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("磁盘写入失败：{err}")),
        }
    }
    state.tasks.remove(index);
    state.accept_ranges.remove(&id);
    state.started.remove(&id);
    state.inflight.remove(&id);
    state.samples.remove(&id);
    save_tasks(&state.state_path, &state.tasks)?;
    drop(state);
    promote(shared.clone()).await;
    Ok(())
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
            .map(|task| (task.id.clone(), task.url.clone()))
            .collect::<Vec<_>>()
    };

    let client = shared.lock().await.client.clone();
    let mut probed = Vec::with_capacity(pending.len());
    for (id, url) in pending {
        if shared.lock().await.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        probed.push((id, probe(&client, &url).await));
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
        let mut slots = MAX_ACTIVE_TASKS.saturating_sub(running);
        let mut queued: Vec<(String, u64)> = state
            .tasks
            .iter()
            .filter(|task| {
                task.status == TaskStatus::Queued && state.accept_ranges.contains_key(&task.id)
            })
            .map(|task| (task.id.clone(), task.created_at_ms))
            .collect();
        queued.sort_by_key(|(_, created)| *created);
        let mut starts = Vec::new();
        for (id, _) in queued {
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
        state
            .tasks
            .iter()
            .find(|task| task.id == id)
            .map(|task| connection_count(&task.pieces))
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
        let mut net_failures = 0;
        let mut stalls_without_progress = 0;
        loop {
            if cancel.is_cancelled() {
                return Ok(WorkerExit::Cancelled);
            }
            let before = piece_received(&shared, &id, assignment.index).await;
            match transfer(
                &shared,
                &id,
                assignment.index,
                accept_ranges,
                &cancel,
                &file,
                fresh,
            )
            .await
            {
                Ok(Transfer::Done) => break,
                Ok(Transfer::Cancelled) => return Ok(WorkerExit::Cancelled),
                Ok(Transfer::Stalled) => {
                    fresh = true;
                    let after = piece_received(&shared, &id, assignment.index).await;
                    if after > before {
                        // 这条连接虽然慢，但确实推进了。换条连接接着要剩下的部分，
                        // 不累计失败次数——否则大文件尾部的慢速区间会把整个任务判死。
                        stalls_without_progress = 0;
                        net_failures = 0;
                    } else {
                        stalls_without_progress += 1;
                        if stalls_without_progress >= 3 {
                            cancel.cancel();
                            return Err(DlError::Net("等待数据超时".to_string()));
                        }
                    }
                }
                Err(err @ DlError::Disk(_)) => {
                    cancel.cancel();
                    return Err(err);
                }
                Err(DlError::SegmentMismatch) => {
                    cancel.cancel();
                    return Err(DlError::SegmentMismatch);
                }
                Err(DlError::ValidatorRejected) => {
                    // 服务器不接受这个 If-Range 校验器。降级成不发 If-Range 再试，
                    // 不去动已下载的数据。
                    if !downgrade_validator(&shared, &id).await {
                        cancel.cancel();
                        return Err(DlError::SegmentMismatch);
                    }
                    fresh = true;
                }
                Err(DlError::Net(msg)) => {
                    if cancel.is_cancelled() {
                        return Ok(WorkerExit::Cancelled);
                    }
                    fresh = true;
                    net_failures += 1;
                    if net_failures >= 3 {
                        cancel.cancel();
                        return Err(DlError::Net(msg));
                    }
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
    let stall_timeout = shared.lock().await.stall_timeout;
    let mut request = client.get(&info.url);
    if fresh {
        request = request.header(CONNECTION, "close");
    }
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
                Ok(Err(err)) => return Err(DlError::Net(err.to_string())),
                Err(_) => return Err(DlError::Net("等待数据超时".to_string())),
            }
        }
    };

    let status = response.status();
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
            received = flush_pending(shared, id, index, file, info.start, received, &mut pending)
                .await?;
        }
        // 连接还活着但明显慢于本次传输自身的平均速度：窗口到期就主动断开换连接。
        // 只在「比自己的平均水平还慢一大截」时才换，避免源站整体慢时越换越糟。
        // 需要已经跑过至少两个窗口才有可信基准，否则慢连接会被自己的慢速当成正常。
        if window_start.elapsed() >= SLOW_CONNECTION_WINDOW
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
    let pos = piece_start + received;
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
    let received = received + pending.len() as u64;
    pending.clear();
    set_received(shared, id, index, received).await;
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
    })
}

async fn set_received(shared: &Shared, id: &str, index: usize, received: u64) {
    let mut state = shared.lock().await;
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
    }
    state.inflight.remove(id);
    let _ = save_tasks(&state.state_path, &state.tasks);
    publish_existing(&mut state, id);
    Ok(true)
}

async fn mark_failed(shared: &Shared, id: &str, err: DlError) {
    let message = match err {
        DlError::Net(msg) => format!("下载失败：{msg}"),
        DlError::Disk(msg) => format!("磁盘写入失败：{msg}"),
        DlError::SegmentMismatch => "服务器未按分段响应或文件已变化，请重新下载".to_string(),
        DlError::ValidatorRejected => "服务器未按分段响应或文件已变化，请重新下载".to_string(),
    };
    let mut state = shared.lock().await;
    if state.shutting_down.load(Ordering::SeqCst) {
        return;
    }
    let mut failed_now = false;
    if let Some(task) = state.tasks.iter_mut().find(|task| task.id == id) {
        if task.status != TaskStatus::Running && task.status != TaskStatus::Queued {
            return;
        }
        task.status = TaskStatus::Failed;
        task.error = Some(message);
        failed_now = true;
    }
    state.inflight.remove(id);
    let _ = save_tasks(&state.state_path, &state.tasks);
    if failed_now {
        publish_existing(&mut state, id);
    }
}
