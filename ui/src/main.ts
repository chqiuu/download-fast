import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { formatBytes, formatSpeed, orderedPieces, pieceFillPercent, progressText, showPieceMap } from "./progress.ts";
import {
  activeRetryWait,
  completedBytes,
  countByStatus,
  etaSeconds,
  extractFirstUrl,
  filterTasks,
  formatEta,
  formatHeaderLines,
  hostOf,
  parseHeaderLines,
  parseNonNegativeInt,
  replaceTask,
  totalSpeed,
  upsertTasks,
  type AddOutcome,
  type AppSettings,
  type BridgeStatus,
  type ExternalTool,
  type Filter,
  type ProviderCapability,
  type Task,
  type UpdateInfo,
  type View,
} from "./tasks.ts";

const APP_VERSION = "1.1.2";
const REPO_URL = "https://github.com/chqiuu/download-fast";
const RELEASES_URL = `${REPO_URL}/releases`;
const STATUS_TEXT: Record<Task["status"], string> = {
  queued: "排队中",
  running: "下载中",
  paused: "已暂停",
  completed: "已完成",
  failed: "失败",
};
type ToastKind = "success" | "error" | "info";

interface ConflictState {
  url: string;
  message: string;
}

interface UiState {
  view: View;
  tasks: Task[];
  settings: AppSettings | null;
  bridge: BridgeStatus | null;
  advancedOpen: boolean;
  draftUrl: string;
  draftDirectory: string;
  draftFilename: string;
  draftSpeedKB: string;
  draftPolicy: AppSettings["conflictPolicy"];
  addBusy: boolean;
  formError: string;
  conflict: ConflictState | null;
  pending: Set<string>;
  settingsDirty: boolean;
  settingsSaving: boolean;
  bridgeSaving: boolean;
  tokenVisible: boolean;
  updateBusy: boolean;
  update: UpdateInfo | null;
  updateError: string | null;
  capabilities: ProviderCapability[];
  externalTools: ExternalTool[];
  initialized: boolean;
  fatalError: string | null;
}

const state: UiState = {
  view: "all",
  tasks: [],
  settings: null,
  bridge: null,
  advancedOpen: false,
  draftUrl: "",
  draftDirectory: "",
  draftFilename: "",
  draftSpeedKB: "",
  draftPolicy: "ask",
  addBusy: false,
  formError: "",
  conflict: null,
  pending: new Set(),
  settingsDirty: false,
  settingsSaving: false,
  bridgeSaving: false,
  tokenVisible: false,
  updateBusy: false,
  update: null,
  updateError: null,
  capabilities: [],
  externalTools: [],
  initialized: false,
  fatalError: null,
};
let lastClipboardUrl = "";

const sidebar = document.getElementById("sidebar") as HTMLElement;
const topbar = document.getElementById("topbar") as HTMLElement;
const viewEl = document.getElementById("view") as HTMLElement;
const dialog = document.getElementById("app-dialog") as HTMLDialogElement;
const toastRegion = document.getElementById("toast-region") as HTMLElement;

function icon(name: string, cls = ""): string {
  return `<svg class="icon ${cls}" aria-hidden="true"><use href="#i-${name}"></use></svg>`;
}

function escapeHtml(value: unknown): string {
  return String(value ?? "").replace(/[&<>"']/g, (ch) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[ch] as string);
}

function commandError(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error && error.message) return error.message;
  if (typeof error === "object" && error !== null && "message" in error) return String((error as { message: unknown }).message);
  return String(error);
}

function isTaskView(view: View): view is Filter {
  return view === "all" || view === "downloading" || view === "completed" || view === "failed";
}

function toast(message: string, kind: ToastKind = "info", timeout = 3600): void {
  const node = document.createElement("div");
  node.className = `toast ${kind}`;
  const iconName = kind === "success" ? "circle-check" : kind === "error" ? "alert" : "info";
  node.innerHTML = `${icon(iconName, "sm")}<span>${escapeHtml(message)}</span>`;
  toastRegion.append(node);
  window.setTimeout(() => {
    node.classList.add("leaving");
    window.setTimeout(() => node.remove(), 200);
  }, timeout);
}

const VIEW_META: Record<View, { title: string; subtitle: string }> = {
  all: { title: "所有下载", subtitle: "并行分片、断点续传，把等待交给穿云梭" },
  downloading: { title: "正在下载", subtitle: "多路连接协作传输，实时查看进度与速度" },
  completed: { title: "已完成", subtitle: "下载文件已安全落盘，可随时打开或定位" },
  failed: { title: "失败与暂停", subtitle: "查看失败原因，手动继续或让穿云梭自动重试" },
  settings: { title: "偏好设置", subtitle: "调节下载行为、并发速度、网络凭据与界面外观" },
  bridge: { title: "浏览器接管", subtitle: "让 Chrome 或 Edge 的下载请求直达穿云梭" },
  about: { title: "关于穿云梭", subtitle: "版本、更新与开源信息" },
};

function metricsCardsHtml(): string {
  const counts = countByStatus(state.tasks);
  const maxActive = state.settings?.maxActiveTasks ?? 2;
  return `
    <div class="metric-card">
      <div class="metric-icon">${icon("pulse", "lg")}</div>
      <div class="metric-copy"><span class="metric-label">当前下载速度</span><span class="metric-value">${formatSpeed(totalSpeed(state.tasks))}</span></div>
    </div>
    <div class="metric-card">
      <div class="metric-icon blue">${icon("download", "lg")}</div>
      <div class="metric-copy"><span class="metric-label">正在下载 / 并发上限</span><span class="metric-value">${counts.running} <span class="muted">/ ${maxActive}</span></span></div>
    </div>
    <div class="metric-card">
      <div class="metric-icon green">${icon("circle-check", "lg")}</div>
      <div class="metric-copy"><span class="metric-label">已完成任务</span><span class="metric-value">${counts.completed}<span class="muted"> 个</span></span></div>
    </div>
    <div class="metric-card">
      <div class="metric-icon amber">${icon("folder", "lg")}</div>
      <div class="metric-copy"><span class="metric-label">已完成文件总量</span><span class="metric-value">${formatBytes(completedBytes(state.tasks))}</span></div>
    </div>`;
}

function renderSidebar(): void {
  const counts = countByStatus(state.tasks);
  const nav = (view: View, iconName: string, label: string, count: number, style = ""): string => `
    <button type="button" class="nav-item ${state.view === view ? "active" : ""}" data-view="${view}" ${state.view === view ? 'aria-current="page"' : ""}>
      ${icon(iconName)}<span>${label}</span>${count > 0 || view === "all" ? `<span class="nav-count ${style}">${count}</span>` : ""}
    </button>`;
  const dark = document.documentElement.dataset.theme === "dark";
  sidebar.innerHTML = `
    <div class="brand">
      <div class="brand-mark">${icon("download")}</div>
      <div class="brand-copy"><span class="brand-name">穿云梭</span><span class="brand-sub">Dartline</span></div>
    </div>
    <div class="nav-group">
      <div class="nav-label">下载队列</div>
      ${nav("all", "list", "全部任务", counts.all)}
      ${nav("downloading", "pulse", "下载中", counts.running + counts.queued, counts.running > 0 ? "hot" : "")}
      ${nav("completed", "circle-check", "已完成", counts.completed)}
      ${nav("failed", "alert", "失败与暂停", counts.failed + counts.paused, counts.failed > 0 ? "alert" : "")}
    </div>
    <div class="nav-group">
      <div class="nav-label">工具与偏好</div>
      ${nav("bridge", "globe", "浏览器接管", state.bridge?.bound ? 1 : 0, "hot")}
      ${nav("settings", "settings", "设置", 0)}
    </div>
    <div class="sidebar-spacer"></div>
    <div class="sidebar-foot">
      <button type="button" class="theme-quick" data-action="quick-theme" title="切换浅色 / 深色外观">
        ${icon(dark ? "sun" : "moon", "sm")}<span>${dark ? "切换为浅色" : "切换为深色"}</span><span class="shortcut">外观</span>
      </button>
      <div class="sidebar-meta"><span>穿云梭 v${APP_VERSION}</span><span><i class="dot"></i>本地引擎</span></div>
    </div>`;
}

function renderTopbar(): void {
  const meta = VIEW_META[state.view];
  let actions = "";
  if (isTaskView(state.view)) {
    const speed = totalSpeed(state.tasks);
    actions = `<span class="live-pill ${speed > 0 ? "live" : ""}" title="实时下载总速度"><i class="live-dot"></i>${speed > 0 ? formatSpeed(speed) : "暂无传输"}</span>
      <button type="button" class="btn btn-primary btn-sm" data-action="focus-url">${icon("plus", "sm")}新建下载</button>`;
  } else if (state.view === "bridge") {
    const online = Boolean(state.bridge?.bound);
    actions = `<span class="live-pill ${online ? "live" : ""}"><i class="live-dot"></i>${online ? "桥接服务在线" : "桥接服务离线"}</span>`;
  } else if (state.view === "about") {
    actions = `<button type="button" class="btn btn-ghost btn-sm" data-action="open-github">${icon("external", "sm")}GitHub 仓库</button>`;
  } else if (state.view === "settings") {
    actions = `<button type="button" class="btn btn-ghost btn-sm" data-action="open-github">${icon("shield", "sm")}本地隐私模式</button>`;
  }
  topbar.innerHTML = `<div class="topbar-title"><h1>${meta.title}</h1><p>${meta.subtitle}</p></div><div class="topbar-actions">${actions}</div>`;
}

function composerHtml(): string {
  const settings = state.settings;
  const policy = state.draftPolicy;
  const errorHtml = state.formError ? `<div class="form-error" role="alert">${icon("alert", "sm")}<span>${escapeHtml(state.formError)}</span></div>` : "";
  const conflictHtml = state.conflict
    ? `<div class="conflict-panel" role="alert">
        <svg class="icon" aria-hidden="true"><use href="#i-alert"></use></svg>
        <div class="conflict-copy"><strong>目标位置已有同名文件</strong>${escapeHtml(state.conflict.message)}</div>
        <div class="conflict-actions">
          <button type="button" class="btn btn-soft btn-sm" data-action="conflict-rename">保留两者</button>
          <button type="button" class="btn btn-ghost btn-sm" data-action="conflict-overwrite">覆盖原文件</button>
          <button type="button" class="icon-btn" data-action="conflict-cancel" title="取消" aria-label="取消">${icon("x", "sm")}</button>
        </div>
      </div>`
    : "";
  return `
    <div class="composer-label">${icon("link", "sm")}新建下载任务<span class="tip">支持 HTTP / HTTPS · 断点续传 · 多线程分片</span></div>
    <form id="download-form" novalidate>
      <div class="url-row">
        <div class="url-field">
          ${icon("globe")}
          <input id="url-input" name="url" type="text" inputmode="url" placeholder="在此粘贴 HTTP 或 HTTPS 下载链接…" value="${escapeHtml(state.draftUrl)}" autocomplete="off" autocapitalize="off" spellcheck="false" aria-label="下载链接" />
          <button type="button" class="paste-btn" data-action="paste" title="从剪贴板读取链接">${icon("clipboard", "sm")}粘贴</button>
        </div>
        <button type="submit" class="btn btn-primary url-submit" id="add-submit" ${state.addBusy ? "disabled" : ""}>
          ${state.addBusy ? `${icon("refresh", "sm spin")}正在添加…` : `${icon("download", "sm")}开始下载`}
        </button>
      </div>
      <div class="composer-foot">
        <button type="button" class="advanced-toggle" data-action="toggle-advanced" aria-expanded="${state.advancedOpen}">
          ${icon("chevron", "sm")}单个任务的下载选项
        </button>
        <span class="composer-hint">默认保存至 ${escapeHtml(settings?.downloadDir ?? "下载目录")}</span>
      </div>
      ${state.advancedOpen ? `
      <div class="advanced-panel">
        <div class="field"><label for="draft-directory">保存目录</label><input class="input mono" id="draft-directory" type="text" value="${escapeHtml(state.draftDirectory)}" placeholder="${escapeHtml(settings?.downloadDir ?? "")}" autocomplete="off" spellcheck="false" /><small>留空则使用设置的默认下载目录</small></div>
        <div class="field"><label for="draft-filename">自定义文件名</label><input class="input" id="draft-filename" type="text" value="${escapeHtml(state.draftFilename)}" placeholder="留空则自动识别" autocomplete="off" spellcheck="false" /><small>浏览器接管时可携带建议文件名</small></div>
        <div class="field"><label for="draft-speed">本任务限速（KB/s）</label><input class="input" id="draft-speed" type="number" min="0" step="1" value="${escapeHtml(state.draftSpeedKB)}" placeholder="0 = 不限速" /><small>与全局限速同时生效，以较低者为准</small></div>
        <div class="field"><label for="draft-policy">同名文件冲突时</label><select class="select" id="draft-policy">
          <option value="ask" ${policy === "ask" ? "selected" : ""}>询问我如何处理</option>
          <option value="rename" ${policy === "rename" ? "selected" : ""}>自动重命名，保留两者</option>
          <option value="overwrite" ${policy === "overwrite" ? "selected" : ""}>完成后覆盖已有文件</option>
        </select></div>
      </div>` : ""}
      ${errorHtml}${conflictHtml}
    </form>`;
}

function taskActionsHtml(task: Task): string {
  const id = escapeHtml(task.id);
  const buttons: string[] = [];
  if (task.status === "running") {
    buttons.push(`<button type="button" class="icon-btn accent" data-action="pause" data-id="${id}" title="暂停" aria-label="暂停 ${escapeHtml(task.filename)}">${icon("pause")}</button>`);
  }
  if (task.status === "paused" || task.status === "failed") {
    buttons.push(`<button type="button" class="btn btn-soft btn-sm" data-action="resume" data-id="${id}" title="继续下载">${icon("play", "sm")}继续</button>`);
  }
  if (task.status === "completed") {
    buttons.push(`<button type="button" class="btn btn-soft btn-sm" data-action="open" data-id="${id}" title="用系统默认应用打开">${icon("external", "sm")}打开</button>`);
    buttons.push(`<button type="button" class="icon-btn accent" data-action="reveal" data-id="${id}" title="在文件夹中显示" aria-label="在文件夹中显示 ${escapeHtml(task.filename)}">${icon("folder")}</button>`);
  }
  if (task.status === "running" || task.status === "paused" || task.status === "failed") {
    buttons.push(`<button type="button" class="icon-btn" data-action="limit" data-id="${id}" title="设置任务限速" aria-label="设置 ${escapeHtml(task.filename)} 的限速">${icon("gauge")}</button>`);
  }
  buttons.push(`<button type="button" class="icon-btn danger" data-action="remove" data-id="${id}" title="${task.status === "completed" ? "移除记录或文件" : "移除任务"}" aria-label="移除 ${escapeHtml(task.filename)}">${icon("trash")}</button>`);
  return buttons.join("");
}

function taskCardHtml(task: Task): string {
  const name = escapeHtml(task.filename);
  const id = escapeHtml(task.id);
  const status = task.status;
  const badgeIcon = status === "running" ? "download" : status === "completed" ? "check" : status === "failed" ? "alert" : status === "paused" ? "pause" : "clock";
  const received = task.bytes_received;
  const isHls = task.provider === "hls";
  const hlsTotal = task.hls_segments_total;
  let width = "";
  let fillClass = "progress-fill";
  let ariaMax = "";
  if (task.total_bytes != null && task.total_bytes > 0) {
    const pct = status === "completed" ? 100 : Math.min(100, Math.max(0, Math.floor((received / task.total_bytes) * 100)));
    width = `width:${pct}%`;
    ariaMax = ` role="progressbar" aria-label="${name} 下载进度" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${pct}"`;
  } else if (isHls && hlsTotal != null && hlsTotal > 0) {
    const pct = status === "completed" ? 100 : Math.min(100, Math.max(0, Math.floor((task.hls_segments_completed / hlsTotal) * 100)));
    width = `width:${pct}%`;
    ariaMax = ` role="progressbar" aria-label="${name} HLS 分片进度" aria-valuemin="0" aria-valuemax="${hlsTotal}" aria-valuenow="${Math.min(hlsTotal, task.hls_segments_completed)}"`;
  } else if (status === "running") {
    fillClass += " indeterminate";
  }
  const metaParts: string[] = [];
  if (status === "running") {
    metaParts.push(`<span class="meta-item meta-accent">${formatSpeed(task.speed_bps)}</span>`);
    metaParts.push(`<span class="meta-item meta-strong">${progressText(received, task.total_bytes)}</span>`);
    const eta = formatEta(etaSeconds(task));
    if (eta) metaParts.push(`<span class="meta-item">${icon("clock", "sm")}${eta}</span>`);
    if (isHls) metaParts.push(`<span class="meta-item">${icon("shield", "sm")}HLS 顺序合并 · ${task.hls_segments_completed}/${hlsTotal ?? "?"} 段</span>`);
    else if (task.pieces.length > 1) metaParts.push(`<span class="meta-item">${task.pieces.length} 路线程协作</span>`);
    else metaParts.push(`<span class="meta-item">单连接传输</span>`);
  } else if (status === "queued") {
    metaParts.push(`<span class="meta-item meta-strong">${progressText(received, task.total_bytes)}</span>`);
    metaParts.push(`<span class="meta-item">${icon("clock", "sm")}等待空闲并发槽位</span>`);
  } else if (status === "paused") {
    metaParts.push(`<span class="meta-item meta-strong">${progressText(received, task.total_bytes)}</span>`);
    if (isHls) metaParts.push(`<span class="meta-item">已暂停 · ${task.hls_segments_completed}/${hlsTotal ?? "?"} 段；继续时从头重新拉取</span>`);
    else metaParts.push(`<span class="meta-item">已暂停 · 进度已保留，可随时继续</span>`);
  } else if (status === "completed") {
    metaParts.push(`<span class="meta-item meta-strong">${formatBytes(task.total_bytes ?? received)}</span>`);
    if (isHls && hlsTotal != null) metaParts.push(`<span class="meta-item">HLS · ${task.hls_segments_completed}/${hlsTotal} 段已合并</span>`);
    if (task.completed_at_ms) metaParts.push(`<span class="meta-item">${icon("circle-check", "sm")}${escapeHtml(formatDoneTime(task.completed_at_ms))} 完成</span>`);
  } else {
    metaParts.push(`<span class="meta-item meta-strong">${progressText(received, task.total_bytes)}</span>`);
    if (task.auto_retries > 0) metaParts.push(`<span class="meta-item">已自动重试 ${task.auto_retries} 次</span>`);
  }
  if (task.speed_limit_bps > 0 && (status === "running" || status === "paused" || status === "failed")) {
    metaParts.push(`<span class="meta-item">${icon("gauge", "sm")}限速 ${formatSpeed(task.speed_limit_bps)}</span>`);
  }
  const retry = activeRetryWait(task);
  const errorHtml = task.error ? `<div class="task-error">${icon("alert", "sm")}<span>${escapeHtml(task.error)}</span>${retry ? `<span class="retry-note">${escapeHtml(retry)}</span>` : ""}</div>` : task.auto_retries > 0 && status === "failed" ? `<div class="task-note">${icon("refresh", "sm")}已自动重试 ${task.auto_retries} 次${retry ? ` · ${escapeHtml(retry)}` : ""}</div>` : "";
  let piecesHtml = "";
  if (showPieceMap(task)) {
    piecesHtml = `<div class="piece-map" aria-hidden="true">${orderedPieces(task.pieces).map((piece, index) => `<span class="piece-seg" title="${escapeHtml(pieceLabel(index, piece))}"><i style="width:${pieceFillPercent(piece)}%"></i></span>`).join("")}</div>`;
  }
  return `
    <article class="task-card" data-status="${status}" data-task-id="${id}">
      <div class="task-row">
        <div class="task-badge-icon">${icon(badgeIcon, status === "running" ? "spin-none" : "")}</div>
        <div class="task-body">
          <div class="task-heading"><span class="task-name" title="${name}">${name}</span><span class="task-status ${status}">${STATUS_TEXT[status]}</span></div>
          <div class="task-source">${icon("link", "sm")}<span title="${escapeHtml(task.url)}">${escapeHtml(hostOf(task.url))}</span><span aria-hidden="true">·</span><span>${escapeHtml(task.final_path)}</span></div>
          <div class="task-progress-wrap">
            <div class="progress-track"${ariaMax}><div class="${fillClass}" style="${width}"></div></div>
            ${piecesHtml}
            <div class="task-meta">${metaParts.join("")}</div>
            ${errorHtml}
          </div>
        </div>
        <div class="task-actions">${taskActionsHtml(task)}</div>
      </div>
    </article>`;
}

function pieceLabel(index: number, piece: { start: number; end: number | null; received: number }): string {
  const span = piece.end == null ? 0 : Math.max(0, piece.end - piece.start);
  return `第 ${index + 1} 段，${formatBytes(piece.received)} / ${formatBytes(span)}`;
}

function formatDoneTime(ms: number): string {
  const date = new Date(ms);
  if (Number.isNaN(date.getTime())) return "";
  const now = new Date();
  const sameYear = date.getFullYear() === now.getFullYear();
  const two = (n: number): string => String(n).padStart(2, "0");
  const day = sameYear ? `${date.getMonth() + 1} 月 ${date.getDate()} 日` : `${date.getFullYear()} 年 ${date.getMonth() + 1} 月 ${date.getDate()} 日`;
  return `${day} ${two(date.getHours())}:${two(date.getMinutes())}`;
}

function taskRegionHtml(): string {
  const filter = state.view as Filter;
  const allCounts = countByStatus(state.tasks);
  const filtered = filterTasks(state.tasks, filter);
  const labels: Record<Filter, string> = { all: "任务队列", downloading: "传输中的任务", completed: "已完成的任务", failed: "需要关注的任务" };
  const buttons: string[] = [];
  if (filter === "all" || filter === "downloading") {
    if (allCounts.running > 0) buttons.push(`<button type="button" class="btn btn-ghost btn-sm" data-action="pause-all">${icon("pause", "sm")}全部暂停</button>`);
    if (allCounts.paused > 0) buttons.push(`<button type="button" class="btn btn-ghost btn-sm" data-action="resume-all">${icon("play", "sm")}全部继续</button>`);
  }
  if ((filter === "all" || filter === "failed") && allCounts.failed > 0) {
    buttons.push(`<button type="button" class="btn btn-soft btn-sm" data-action="retry-all">${icon("refresh", "sm")}重试失败任务</button>`);
  }
  if ((filter === "all" || filter === "completed") && allCounts.completed > 0) {
    buttons.push(`<button type="button" class="btn btn-ghost btn-sm" data-action="clear-finished">${icon("list", "sm")}清理已完成记录</button>`);
  }
  let emptyTitle = "还没有下载任务";
  let emptyText = "在上方粘贴一个 HTTP 或 HTTPS 链接，剩下的交给穿云梭。多路分片、断点续传，把等待变成背景。";
  if (filter === "downloading") {
    emptyTitle = state.tasks.length === 0 ? "下载队列是空的" : "当前没有传输中的任务";
    emptyText = state.tasks.length === 0 ? "添加一个链接，穿云梭会立即调度并行连接开始传输。" : "其他任务可能正在等待你继续、重试或已经完成，可切换到「全部任务」查看。";
  } else if (filter === "completed") {
    emptyTitle = "还没有已完成的任务";
    emptyText = "下载完成后文件会出现在这里，你可以一键用默认应用打开，或在文件夹中定位。";
  } else if (filter === "failed") {
    emptyTitle = "没有失败或暂停的任务";
    emptyText = "网络抖动时任务会自动退避重试，你也可以随时手动暂停或继续。";
  }
  const emptyAction = filter === "all" ? `<button type="button" class="btn btn-soft btn-sm" data-action="paste-focus">${icon("clipboard", "sm")}从剪贴板粘贴链接</button>` : filter === "downloading" ? `<button type="button" class="btn btn-soft btn-sm" data-action="focus-url">${icon("plus", "sm")}新建下载</button>` : "";
  const list = filtered.length
    ? `<div class="task-list">${filtered.map(taskCardHtml).join("")}</div>`
    : `<div class="empty-state"><div class="empty-art">${icon(filter === "completed" ? "circle-check" : filter === "failed" ? "shield" : "download")}</div><h3>${emptyTitle}</h3><p>${emptyText}</p>${emptyAction}</div>`;
  return `
    <div class="list-toolbar"><h2>${labels[filter]}<span class="count-chip">${filtered.length}</span></h2><div class="toolbar-actions">${buttons.join("")}</div></div>
    ${list}`;
}

function renderTaskView(): void {
  viewEl.innerHTML = `<div class="view-inner">
    <section class="metrics-grid" id="metrics-grid">${metricsCardsHtml()}</section>
    <section class="composer-card" aria-label="新建下载">${composerHtml()}</section>
    <section id="task-region" aria-live="off">${taskRegionHtml()}</section>
  </div>`;
}

function updateLiveTaskView(): void {
  renderSidebar();
  renderTopbar();
  if (!isTaskView(state.view)) return;
  const metrics = document.getElementById("metrics-grid");
  if (metrics) metrics.innerHTML = metricsCardsHtml();
  const region = document.getElementById("task-region");
  if (region) region.innerHTML = taskRegionHtml();
}

function settingsItem(title: string, desc: string, control: string, stack = false): string {
  return `<div class="setting-item ${stack ? "stack" : ""}"><div class="setting-copy"><span class="setting-title">${title}</span><span class="setting-desc">${desc}</span></div><div class="setting-control ${stack ? "" : ""}">${control}</div></div>`;
}

function switchControl(id: string, checked: boolean, label: string): string {
  return `<div class="setting-control switch-control"><label class="switch"><input id="${id}" type="checkbox" ${checked ? "checked" : ""} aria-label="${label}" /><span class="track"></span></label></div>`;
}

function renderSettingsView(): void {
  const s = state.settings;
  if (!s) return;
  const speedKB = s.globalSpeedLimitBps === 0 ? 0 : Math.round(s.globalSpeedLimitBps / 1024);
  viewEl.innerHTML = `<div class="view-inner"><div class="settings-layout">
    <div class="settings-intro">${icon("shield")}<span>偏好保存在这台电脑的应用数据目录中。Cookie 仅会发送给对应的下载目标；代理凭据不会显示在任务列表里。</span></div>
    <form id="settings-form" novalidate>
      <section class="settings-section">
        <h2 class="settings-section-title">${icon("folder", "sm")}常规与外观</h2>
        <div class="settings-card">
          ${settingsItem("默认下载目录", "新任务默认保存到这里；单个任务也可以在添加时单独指定目录。", `<div class="input-wrap"><input class="input mono" id="set-download-dir" type="text" value="${escapeHtml(s.downloadDir)}" spellcheck="false" autocomplete="off" aria-label="默认下载目录" /><button type="button" class="btn btn-ghost btn-sm" data-action="choose-dir">${icon("folder", "sm")}选择…</button></div>`)}
          ${settingsItem("界面主题", "跟随系统，或始终使用浅色 / 深色外观。", `<select class="select" id="set-theme" aria-label="界面主题"><option value="system" ${s.theme === "system" ? "selected" : ""}>跟随系统</option><option value="light" ${s.theme === "light" ? "selected" : ""}>浅色</option><option value="dark" ${s.theme === "dark" ? "selected" : ""}>深色</option></select>`)}
          ${settingsItem("开机自动启动", "登录系统后自动启动穿云梭，让浏览器接管随时可用。", switchControl("set-autostart", s.autostart, "开机自动启动"))}
          ${settingsItem("关闭主窗口时最小化到托盘", "关闭窗口后继续在后台下载。可从系统托盘菜单重新显示主窗口或彻底退出。", switchControl("set-close-to-tray", s.closeToTray, "关闭时最小化到托盘"))}
          ${settingsItem("监视剪贴板链接（可选）", "开启后会读取系统剪贴板；检测到 HTTP(S) 链接时只会填入新建下载输入框，不会自动开始下载。", switchControl("set-watch-clipboard", s.watchClipboard, "监视剪贴板链接"))}
        </div>
      </section>
      <section class="settings-section">
        <h2 class="settings-section-title">${icon("download", "sm")}下载行为</h2>
        <div class="settings-card">
          ${settingsItem("同名文件处理方式", "目标位置已经存在同名文件时的默认策略。询问模式会在添加任务时等待你的选择。", `<select class="select" id="set-conflict-policy" aria-label="同名文件处理方式"><option value="ask" ${s.conflictPolicy === "ask" ? "selected" : ""}>询问我如何处理</option><option value="rename" ${s.conflictPolicy === "rename" ? "selected" : ""}>自动重命名，保留两者</option><option value="overwrite" ${s.conflictPolicy === "overwrite" ? "selected" : ""}>完成后覆盖已有文件</option></select>`)}
          ${settingsItem("同时下载的任务数", "超过上限的新任务会进入队列，有空闲并发槽位时自动开始。范围 1–16。", `<input class="input" id="set-max-active" type="number" min="1" max="16" step="1" value="${s.maxActiveTasks}" aria-label="同时下载的任务数" />`)}
          ${settingsItem("单个任务的最大连接数", "服务器支持区间请求时，单个文件可用的并行连接上限。范围 1–32。", `<input class="input" id="set-max-connections" type="number" min="1" max="32" step="1" value="${s.maxConnections}" aria-label="单任务最大连接数" />`)}
          ${settingsItem("全局下载限速", "限制所有传输任务的总速度。0 表示不限速；单位 KB/s。", `<input class="input" id="set-global-speed" type="number" min="0" step="1" value="${speedKB}" aria-label="全局下载限速 KB每秒" />`)}
          ${settingsItem("失败时最大重试次数", "遇到可恢复的网络或服务器错误时的自动重试上限。范围 0–20。", `<input class="input" id="set-max-retries" type="number" min="0" max="20" step="1" value="${s.maxRetries}" aria-label="最大重试次数" />`)}
          ${settingsItem("网络恢复后自动继续", "检测到可重试的网络故障时自动退避重试，并在网络恢复后继续未完成的任务。", switchControl("set-auto-resume", s.autoResumeNetwork, "网络恢复后自动继续"))}
          ${settingsItem("历史记录保留数量", "本地最多保留的历史任务条数，超出后清理最早的已完成记录。范围 0–1000。", `<input class="input" id="set-history-limit" type="number" min="0" max="1000" step="1" value="${s.historyLimit}" aria-label="历史记录保留数量" />`)}
        </div>
      </section>
      <section class="settings-section">
        <h2 class="settings-section-title">${icon("globe", "sm")}网络与请求</h2>
        <div class="settings-card">
          ${settingsItem("代理地址", "留空则遵循系统网络设置。支持 <span class=\"inline-code\">http://</span>、<span class=\"inline-code\">https://</span>、<span class=\"inline-code\">socks5://</span>、<span class=\"inline-code\">socks5h://</span>；可包含用户名和密码，仅保存在本地。", `<input class="input mono" id="set-proxy-url" type="text" value="${escapeHtml(s.proxyUrl)}" placeholder="例如 http://127.0.0.1:7890" spellcheck="false" autocomplete="off" aria-label="代理地址" />`, true)}
          ${settingsItem("自定义 User-Agent", "留空使用内置标识。部分站点会按浏览器 User-Agent 返回不同的下载内容。", `<input class="input mono" id="set-user-agent" type="text" value="${escapeHtml(s.userAgent)}" placeholder="留空使用穿云梭默认 UA" spellcheck="false" autocomplete="off" aria-label="自定义 User-Agent" />`, true)}
          ${settingsItem("Cookie", "用于需要登录态的文件；仅随下载请求发送到对应 URL 的主机。敏感信息，请勿在共享电脑上填写。", `<textarea class="textarea" id="set-cookie" placeholder="name=value; another=value" spellcheck="false" autocomplete="off" aria-label="Cookie">${escapeHtml(s.cookie)}</textarea>`, true)}
          ${settingsItem("全局自定义请求头", "每行一个 <span class=\"inline-code\">Name: value</span>，以 # 开头的行会被忽略。Range、Host、Content-Length 等由下载引擎管理的请求头不能手动覆盖。", `<textarea class="textarea" id="set-request-headers" placeholder="Accept-Language: zh-CN&#10;X-Custom-Token: value" spellcheck="false" autocomplete="off" aria-label="全局自定义请求头">${escapeHtml(formatHeaderLines(s.requestHeaders))}</textarea>`, true)}
        </div>
      </section>
      <section class="settings-section">
        <h2 class="settings-section-title">${icon("sparkles", "sm")}提醒与更新</h2>
        <div class="settings-card">
          ${settingsItem("下载完成时发送系统通知", "任务完成时通过系统通知中心提醒你；同一任务只提醒一次。", switchControl("set-notify", s.notifyOnComplete, "下载完成时发送通知"))}
          ${settingsItem("启动时检查新版本", "启动后在后台通过 GitHub Releases 检查新版本。只检查、不自动下载或安装。", switchControl("set-check-updates", s.checkUpdatesOnStart, "启动时检查更新"))}
        </div>
      </section>
      <div class="save-bar" id="save-bar">
        <span class="save-state saved" id="save-state">${icon("circle-check", "sm")}所有更改已保存</span>
        <button type="button" class="btn btn-ghost" data-action="reset-settings" ${state.settingsSaving ? "disabled" : ""}>撤销更改</button>
        <button type="submit" class="btn btn-primary" id="save-settings" ${state.settingsSaving ? "disabled" : ""}>${state.settingsSaving ? `${icon("refresh", "sm spin")}正在保存…` : `${icon("check", "sm")}保存设置`}</button>
      </div>
    </form>
  </div></div>`;
}

function renderBridgeView(): void {
  const s = state.settings;
  if (!s) return;
  const bridge = state.bridge;
  const enabled = bridge?.enabled ?? s.bridgeEnabled;
  const port = bridge?.port || s.bridgePort;
  const token = bridge?.token || s.bridgeToken;
  const online = Boolean(enabled && bridge?.bound);
  const hasError = Boolean(enabled && bridge?.lastError);
  const statusText = !enabled ? "服务已关闭" : online ? "在线，等待扩展请求" : hasError ? "启动失败" : "正在启动…";
  const endpoint = `http://127.0.0.1:${port}/v1/download`;
  viewEl.innerHTML = `<div class="view-inner"><div class="bridge-layout">
    <section class="bridge-hero">
      <div class="bridge-hero-top">
        <div>
          <div class="bridge-kicker">LOCAL LOOPBACK BRIDGE</div>
          <h2>把浏览器的下载，交给穿云梭</h2>
          <p>桥接服务只监听本机回环地址，并使用访问令牌认证。在浏览器扩展中填入下面的地址和令牌，即可把下载请求送入桌面端队列。</p>
        </div>
        <span class="bridge-pill ${online ? "online" : hasError ? "error" : ""}"><i class="dot"></i>${statusText}</span>
      </div>
      <div class="bridge-endpoint">${icon("link", "sm")}<span>${escapeHtml(enabled ? endpoint : "桥接服务已停用")}</span></div>
    </section>
    ${hasError ? `<div class="form-error" style="margin-bottom:13px">${icon("alert", "sm")}<span>桥接服务启动失败：${escapeHtml(bridge?.lastError ?? "未知错误")}。端口可能已被其他程序占用，请更换端口后重试。</span></div>` : ""}
    <div class="bridge-grid">
      <section class="panel-card">
        <h3>${icon("settings", "sm")}本机桥接</h3>
        <form id="bridge-form" novalidate>
          <div class="bridge-config-row"><span class="name">启用本机桥接服务</span><span class="setting-control switch-control"><label class="switch"><input type="checkbox" id="bridge-enabled" ${enabled ? "checked" : ""} aria-label="启用本机桥接服务" /><span class="track"></span></label></span></div>
          <div class="bridge-config-row"><span class="name">监听端口</span><span><input class="input" id="bridge-port" type="number" min="1024" max="65535" step="1" value="${port}" aria-label="桥接端口" style="width:112px;text-align:right;padding:6px 8px" /></span></div>
          <div class="bridge-config-row"><span class="name">访问令牌（X-Dartline-Token）</span></div>
          <div class="token-line">
            <input class="input token-input" id="bridge-token-display" type="${state.tokenVisible ? "text" : "password"}" readonly value="${escapeHtml(token)}" aria-label="浏览器扩展访问令牌" />
            <button type="button" class="icon-btn accent" data-action="toggle-token" title="${state.tokenVisible ? "隐藏令牌" : "显示令牌"}" aria-label="${state.tokenVisible ? "隐藏令牌" : "显示令牌"}">${icon("eye", "sm")}</button>
            <button type="button" class="icon-btn accent" data-action="copy-token" title="复制令牌" aria-label="复制令牌">${icon("copy", "sm")}</button>
          </div>
          <div class="bridge-actions">
            <button type="submit" class="btn btn-primary btn-sm" id="save-bridge" ${state.bridgeSaving ? "disabled" : ""}>${state.bridgeSaving ? `${icon("refresh", "sm spin")}正在应用…` : `${icon("check", "sm")}保存桥接设置`}</button>
            <button type="button" class="btn btn-ghost btn-sm" data-action="rotate-token">${icon("refresh", "sm")}更换令牌</button>
            <button type="button" class="btn btn-ghost btn-sm" data-action="copy-endpoint">${icon("copy", "sm")}复制接口地址</button>
          </div>
        </form>
      </section>
      <section class="panel-card">
        <h3>${icon("plug", "sm")}连接浏览器扩展</h3>
        <div class="steps">
          <div class="step"><span>点击下方「打开扩展文件夹」，扩展源码随应用一起提供。</span></div>
          <div class="step"><span>打开 Chrome 或 Edge 的扩展管理页（<span class="inline-code">chrome://extensions</span>），开启「开发者模式」，选择「加载已解压的扩展程序」并指向该文件夹。</span></div>
          <div class="step"><span>打开 <strong>穿云梭 › 浏览器接管</strong>，确认本页显示「在线」，再在扩展弹窗里填入相同的端口与访问令牌。</span></div>
          <div class="step"><span>在网页上右键链接或图片，选择「使用穿云梭下载」，或在扩展弹窗中直接发送当前页面的下载任务。</span></div>
        </div>
        <div class="bridge-actions">
          <button type="button" class="btn btn-soft btn-sm" data-action="open-extension">${icon("folder", "sm")}打开扩展文件夹</button>
          <button type="button" class="btn btn-ghost btn-sm" data-action="open-github">${icon("external", "sm")}查看使用说明</button>
        </div>
      </section>
    </div>
    <div class="bridge-grid">
      <section class="panel-card">
        <h3>${icon("shield", "sm")}安全边界</h3>
        <p>服务仅绑定 <span class="inline-code">127.0.0.1</span>，不会对局域网或公网暴露。所有下载接口都要求访问令牌；令牌只保存在本机，可随时一键更换，更换后旧令牌立即失效。请不要把令牌粘贴到不受信任的网页或分享给他人。</p>
      </section>
      <section class="panel-card">
        <h3>${icon("info", "sm")}接口约定</h3>
        <p>扩展向 <span class="inline-code">POST /v1/download</span> 发送 JSON，字段包括 <span class="inline-code">url</span>、可选的 <span class="inline-code">filename</span>、<span class="inline-code">referer</span>、<span class="inline-code">cookies</span> 和 <span class="inline-code">headers</span>。也可通过 <span class="inline-code">GET /v1/status</span> 检查连通性。</p>
      </section>
    </div>
  </div></div>`;
}

function updatePanelHtml(): string {
  let cls = "";
  let iconHtml = icon("refresh");
  let title = "保持穿云梭常新";
  let desc = "从 GitHub Releases 检查有没有新版本。只进行检查，不会在后台自动下载或安装。";
  let action = "";
  if (state.updateBusy) {
    cls = "available";
    iconHtml = icon("refresh", "spin");
    title = "正在检查更新…";
    desc = "正在连接 GitHub Releases，必要时会使用你在设置中填写的显式代理。";
  } else if (state.updateError) {
    cls = "error";
    iconHtml = icon("alert");
    title = "检查更新失败";
    desc = state.updateError;
  } else if (state.update) {
    const info = state.update;
    if (info.hasUpdate) {
      cls = "available";
      iconHtml = icon("download");
      title = `发现新版本 v${info.latestVersion}`;
      const route = info.checkedWithProxy ? "通过已配置代理检查" : "直接连接检查";
      const notes = info.notes ? `\n${info.notes.slice(0, 150)}${info.notes.length > 150 ? "…" : ""}` : "";
      desc = `当前版本 v${info.currentVersion} · ${route}${notes}`;
      action = `<button type="button" class="btn btn-primary btn-sm" data-action="open-update">${icon("external", "sm")}前往发布页</button>`;
    } else {
      cls = "available";
      iconHtml = icon("circle-check");
      title = `已是最新版本 v${info.currentVersion}`;
      desc = `GitHub 最新发布版本为 v${info.latestVersion} · ${info.checkedWithProxy ? "通过已配置代理检查" : "直接连接检查"}。`;
      action = `<button type="button" class="btn btn-ghost btn-sm" data-action="open-latest">${icon("external", "sm")}查看发布说明</button>`;
    }
  }
  return `<div class="update-panel" id="update-panel">
    <div class="update-icon ${cls}">${iconHtml}</div>
    <div class="update-copy"><strong>${escapeHtml(title)}</strong><span>${escapeHtml(desc)}</span></div>
    ${action}
    <button type="button" class="btn btn-ghost btn-sm" data-action="check-updates" ${state.updateBusy ? "disabled" : ""}>${state.updateBusy ? "检查中…" : "检查更新"}</button>
  </div>`;
}

function renderAboutView(): void {
  viewEl.innerHTML = `<div class="view-inner"><div class="about-layout">
    <section class="about-hero">
      <div class="brand-mark">${icon("download")}</div>
      <div class="about-copy">
        <h2>穿云梭 <span>DARTLINE</span></h2>
        <p>多路分片并行，穿云织成整匹。一个把速度、可靠与克制放在一起的本地下载工具。</p>
      </div>
      <div class="about-version"><span class="ver">v${APP_VERSION}</span><span class="made">Rust · Tauri · 本地优先</span></div>
    </section>
    <div id="update-region">${updatePanelHtml()}</div>
    ${capabilitiesHtml()}
    <div class="feature-grid">
      <article class="feature-card"><div class="feature-icon">${icon("sparkles", "sm")}</div><h3>并行分片</h3><p>支持区间请求的大文件按块切片，由最多 32 路连接协作传输；空闲连接还会接力剩余较多的尾段。</p></article>
      <article class="feature-card"><div class="feature-icon">${icon("shield", "sm")}</div><h3>可靠续传</h3><p>对 ETag 与 Last-Modified 校验器做实际请求验证，并持久化每个分片的进度；兼容不支持区间请求的服务器。</p></article>
      <article class="feature-card"><div class="feature-icon">${icon("clock", "sm")}</div><h3>可控恢复</h3><p>暂停、继续、排队、任务优先级与全局 / 单任务限速；对可恢复故障按退避节奏自动重试。</p></article>
      <article class="feature-card"><div class="feature-icon">${icon("globe", "sm")}</div><h3>浏览器接管</h3><p>本地回环桥接服务配合随附的浏览器扩展，让 Chrome、Edge 中的下载请求直接进入穿云梭队列。</p></article>
      <article class="feature-card"><div class="feature-icon">${icon("folder", "sm")}</div><h3>冲突与整理</h3><p>保存目录、自定义文件名与同名冲突策略；完成后可一键打开文件、定位文件夹，或将文件移到系统回收站。</p></article>
      <article class="feature-card"><div class="feature-icon">${icon("zap", "sm")}</div><h3>原生轻量</h3><p>Rust 下载内核与 Tauri 桌面外壳，界面无框架运行时依赖，安装体积小、内存占用低。</p></article>
    </div>
    <div class="link-card">
      ${icon("external")}
      <div class="link-copy"><strong>开源仓库 · chqiuu / download-fast</strong><span>${REPO_URL}</span></div>
      <button type="button" class="btn btn-ghost btn-sm" data-action="open-github">在 GitHub 查看</button>
      <button type="button" class="btn btn-ghost btn-sm" data-action="open-releases">发布版本</button>
    </div>
  </div></div>`;
}

function capabilitiesHtml(): string {
  if (state.capabilities.length === 0 && state.externalTools.length === 0) return "";
  const providers = state.capabilities.map((provider) => `<article class="capability-row">
      <div class="capability-title"><strong>${escapeHtml(provider.protocol)}</strong><span class="capability-badge native">${provider.native ? "原生" : "外部依赖"}</span><span class="capability-badge">${provider.multi_connection ? "多连接" : "单连接顺序"}</span></div>
      <p>${escapeHtml(provider.boundary)}</p>
    </article>`).join("");
  const tools = state.externalTools.map((tool) => `<article class="capability-row">
      <div class="capability-title"><strong>${escapeHtml(tool.name)}</strong><span class="capability-badge ${tool.available ? "available" : ""}">${tool.available ? "已检测到" : "未检测到"}</span></div>
      <p>${escapeHtml(tool.purpose)}<br>${escapeHtml(tool.boundary)}${tool.available && tool.path ? `<br><span class="capability-path">${escapeHtml(tool.path)}</span>` : ""}</p>
    </article>`).join("");
  return `<section class="capability-panel" aria-label="协议支持与外部工具">
    <div class="capability-head"><strong>扩展能力与边界</strong><span>原生协议可直接使用；外部工具只做本机探测，不自动安装、fork 或执行。</span></div>
    <div class="capability-grid">${providers}${tools}</div>
  </section>`;
}

function renderActiveView(): void {
  if (state.fatalError) {
    viewEl.innerHTML = `<div class="view-inner"><div class="empty-state"><div class="empty-art">${icon("alert")}</div><h3>穿云梭启动遇到问题</h3><p>${escapeHtml(state.fatalError)}</p></div></div>`;
    return;
  }
  if (!state.settings) {
    viewEl.innerHTML = `<div class="view-inner"><div class="empty-state"><div class="empty-art">${icon("refresh", "spin")}</div><h3>正在准备穿云梭…</h3><p>读取本地任务与偏好设置</p></div></div>`;
    return;
  }
  if (state.view === "settings") renderSettingsView();
  else if (state.view === "bridge") renderBridgeView();
  else if (state.view === "about") renderAboutView();
  else renderTaskView();
}

function paintAll(resetScroll = false): void {
  renderSidebar();
  renderTopbar();
  renderActiveView();
  if (resetScroll) viewEl.scrollTop = 0;
}

function paintKeepScroll(): void {
  const top = viewEl.scrollTop;
  renderSidebar();
  renderTopbar();
  renderActiveView();
  viewEl.scrollTop = top;
}

function showView(view: View): void {
  if (state.view === "settings" && state.settingsDirty && view !== "settings") {
    state.settingsDirty = false;
  }
  state.view = view;
  state.formError = "";
  if (view !== "all" && !isTaskView(view)) state.conflict = null;
  viewEl.scrollTop = 0;
  renderSidebar();
  renderTopbar();
  renderActiveView();
}

async function refreshTasks(): Promise<void> {
  try {
    state.tasks = await invoke<Task[]>("list_tasks");
    renderSidebar();
    renderTopbar();
    if (isTaskView(state.view)) {
      const metrics = document.getElementById("metrics-grid");
      if (metrics) metrics.innerHTML = metricsCardsHtml();
      const region = document.getElementById("task-region");
      if (region) region.innerHTML = taskRegionHtml();
    }
  } catch (error) {
    toast(`刷新任务失败：${commandError(error)}`, "error");
  }
}

function focusUrl(): void {
  if (!isTaskView(state.view)) showView("all");
  requestAnimationFrame(() => {
    const input = document.getElementById("url-input") as HTMLInputElement | null;
    viewEl.scrollTop = 0;
    input?.focus();
    input?.select();
  });
}

async function pasteIntoUrl(autoSubmit = false): Promise<void> {
  try {
    const raw = await invoke<string>("read_clipboard_text");
    const url = extractFirstUrl(raw);
    if (!url) {
      toast("剪贴板里没有可识别的 HTTP(S) 链接", "error");
      return;
    }
    state.draftUrl = url;
    state.conflict = null;
    state.formError = "";
    state.addBusy = false;
    state.pending.delete("add");
    renderActiveView();
    lastClipboardUrl = url;
    focusUrl();
    if (autoSubmit) await submitDownload();
  } catch (error) {
    toast(`读取剪贴板失败：${commandError(error)}`, "error");
  }
}

async function submitDownload(policyOverride?: AppSettings["conflictPolicy"]): Promise<void> {
  if (state.addBusy || !state.settings) return;
  const url = state.draftUrl.trim();
  if (!url) {
    state.formError = "请先粘贴一个 HTTP 或 HTTPS 下载链接";
    renderTaskView();
    focusUrl();
    return;
  }
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    state.formError = "链接格式无效，请确认它是完整的 http:// 或 https:// 地址";
    renderTaskView();
    return;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    state.formError = "穿云梭只支持 HTTP 与 HTTPS 下载链接";
    renderTaskView();
    return;
  }
  let speedKB = 0;
  try {
    speedKB = state.draftSpeedKB.trim() ? parseNonNegativeInt(state.draftSpeedKB, "任务限速") : 0;
    if (speedKB > Math.floor(Number.MAX_SAFE_INTEGER / 1024)) throw new Error("任务限速数值过大");
  } catch (error) {
    state.formError = commandError(error);
    renderTaskView();
    return;
  }
  state.addBusy = true;
  state.formError = "";
  state.conflict = null;
  renderTaskView();
  const policy = policyOverride ?? state.draftPolicy;
  try {
    const outcome = await invoke<AddOutcome>("add_task_detailed", {
      url,
      directory: state.draftDirectory.trim() || null,
      conflictPolicy: policy,
      filename: state.draftFilename.trim() || null,
      speedLimitBps: speedKB * 1024,
      requestHeaders: {},
    });
    state.addBusy = false;
    if (outcome.status === "conflict") {
      state.conflict = { url, message: outcome.message ?? "已有同名文件，请选择保留两者或覆盖它。" };
      renderTaskView();
      return;
    }
    if (outcome.task) state.tasks = replaceTask(state.tasks, outcome.task);
    const name = outcome.task?.filename ?? "新任务";
    state.draftUrl = "";
    state.draftFilename = "";
    state.draftSpeedKB = "";
    state.conflict = null;
    paintAll();
    toast(`已添加任务：${name}`, "success");
    focusUrl();
    await refreshTasks();
  } catch (error) {
    state.addBusy = false;
    state.formError = commandError(error);
    renderTaskView();
  }
}

function openDialog(html: string): void {
  dialog.innerHTML = html;
  if (!dialog.open) dialog.showModal();
}

function openRemoveDialog(task: Task): void {
  dialog.dataset.taskId = task.id;
  const completed = task.status === "completed";
  openDialog(`<div class="dialog-inner">
    <div class="dialog-head"><div class="dialog-icon danger">${icon("trash")}</div><div><div class="dialog-title">${completed ? "移除已完成任务" : "移除下载任务"}</div><div class="dialog-sub">${escapeHtml(task.filename)}</div></div></div>
    <p class="dialog-copy">${completed ? "请选择如何处理已经下载到本机的文件：" : "请选择要如何处理这个未完成的下载："}</p>
    <div class="dialog-actions">
      <button type="button" class="btn btn-choice" data-dialog-action="detach">${completed ? "仅移除记录，保留文件" : "仅移除任务，保留临时文件"}<small>${completed ? "下载好的文件留在原位置，不受影响。" : "已下载的 .part 分片会留在磁盘上，可能需要手动清理。"}</small></button>
      <button type="button" class="btn btn-choice danger" data-dialog-action="delete">${completed ? "移到系统回收站" : "同时删除临时下载文件"}<small>${completed ? "文件会被移到系统回收站，可从回收站恢复。" : "取消下载并删除穿云梭创建的 .part 临时文件。"}</small></button>
      <button type="button" class="btn btn-ghost" data-dialog-action="cancel">取消</button>
    </div>
  </div>`);
}

function openSpeedDialog(task: Task): void {
  dialog.dataset.taskId = task.id;
  const kb = task.speed_limit_bps > 0 ? Math.round(task.speed_limit_bps / 1024) : 0;
  openDialog(`<div class="dialog-inner">
    <div class="dialog-head"><div class="dialog-icon info">${icon("gauge")}</div><div><div class="dialog-title">设置任务限速</div><div class="dialog-sub">${escapeHtml(task.filename)}</div></div></div>
    <p class="dialog-copy">为这个任务单独设置速度上限。输入 0 表示取消本任务限速，仅遵循全局限制；任务限速与全局限速同时生效，取较低值。</p>
    <div class="dialog-field"><label class="field-label" for="dialog-speed">限速（KB/s）</label><input class="input" id="dialog-speed" type="number" min="0" step="1" value="${kb}" style="margin-top:5px" /></div>
    <div class="form-error" id="dialog-speed-error" style="display:none"></div>
    <div class="dialog-foot"><button type="button" class="btn btn-ghost" data-dialog-action="cancel">取消</button><button type="button" class="btn btn-primary" data-dialog-action="speed-save">${icon("check", "sm")}应用限速</button></div>
  </div>`);
  window.setTimeout(() => {
    const input = document.getElementById("dialog-speed") as HTMLInputElement | null;
    input?.focus();
    input?.select();
  }, 30);
}

function openConfirmDialog(kind: "clear-finished" | "rotate-token"): void {
  dialog.dataset.confirmKind = kind;
  if (kind === "clear-finished") {
    openDialog(`<div class="dialog-inner">
      <div class="dialog-head"><div class="dialog-icon">${icon("list")}</div><div><div class="dialog-title">清理已完成记录</div></div></div>
      <p class="dialog-copy">将从任务列表中移除所有已完成的任务记录。已下载到磁盘的文件会完整保留，不会删除或移动。进行中、已暂停和失败的任务不受影响。</p>
      <div class="dialog-foot"><button type="button" class="btn btn-ghost" data-dialog-action="cancel">取消</button><button type="button" class="btn btn-primary" data-dialog-action="clear-confirm">${icon("check", "sm")}清理记录</button></div>
    </div>`);
  } else {
    openDialog(`<div class="dialog-inner">
      <div class="dialog-head"><div class="dialog-icon danger">${icon("refresh")}</div><div><div class="dialog-title">更换访问令牌？</div></div></div>
      <p class="dialog-copy">生成新的随机令牌后，旧的令牌会立即失效。已经配置旧令牌的浏览器扩展需要更新令牌后才能继续发送下载任务。正在进行的下载不受影响。</p>
      <div class="dialog-foot"><button type="button" class="btn btn-ghost" data-dialog-action="cancel">取消</button><button type="button" class="btn btn-primary" data-dialog-action="rotate-confirm">${icon("refresh", "sm")}生成并应用新令牌</button></div>
    </div>`);
  }
}

function setDialogBusy(busy: boolean): void {
  dialog.querySelectorAll<HTMLButtonElement>("button").forEach((button) => {
    button.disabled = busy;
  });
}

async function copyText(text: string, label: string): Promise<void> {
  try {
    await navigator.clipboard.writeText(text);
    toast(`${label}已复制到剪贴板`, "success");
  } catch {
    try {
      const area = document.createElement("textarea");
      area.value = text;
      area.style.position = "fixed";
      area.style.opacity = "0";
      document.body.append(area);
      area.select();
      const ok = document.execCommand("copy");
      area.remove();
      if (!ok) throw new Error("copy rejected");
      toast(`${label}已复制到剪贴板`, "success");
    } catch {
      toast("无法写入系统剪贴板，请手动选择并复制", "error");
    }
  }
}

async function chooseDownloadDir(): Promise<void> {
  try {
    const selected = await invoke<string | null>("choose_download_dir");
    if (!selected) return;
    const input = document.getElementById("set-download-dir") as HTMLInputElement | null;
    if (input) {
      input.value = selected;
      markSettingsDirty();
    }
  } catch (error) {
    toast(`无法打开目录选择器：${commandError(error)}`, "error");
  }
}

async function openExtensionFolder(): Promise<void> {
  try {
    await invoke("open_extension_folder");
  } catch (error) {
    toast(commandError(error), "error", 5500);
  }
}

async function updateRuntimeSettings(candidate: AppSettings, successMessage: string, busyKey: "settings" | "bridge"): Promise<AppSettings | null> {
  if (busyKey === "settings") state.settingsSaving = true;
  else state.bridgeSaving = true;
  renderActiveView();
  try {
    const applied = await invoke<AppSettings>("update_settings", { settings: candidate });
    state.settings = applied;
    state.draftPolicy = applied.conflictPolicy;
    applyTheme(applied.theme);
    if (busyKey === "settings") {
      state.settingsSaving = false;
      state.settingsDirty = false;
    } else {
      state.bridgeSaving = false;
      state.bridge = await invoke<BridgeStatus>("bridge_status");
    }
    paintAll();
    toast(successMessage, "success");
    return applied;
  } catch (error) {
    if (busyKey === "settings") state.settingsSaving = false;
    else state.bridgeSaving = false;
    renderActiveView();
    toast(commandError(error), "error", 5500);
    return null;
  }
}

async function saveSettingsFromForm(): Promise<void> {
  const current = state.settings;
  if (!current || state.settingsSaving) return;
  const value = (id: string): string => (document.getElementById(id) as HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement | null)?.value ?? "";
  const checked = (id: string): boolean => Boolean((document.getElementById(id) as HTMLInputElement | null)?.checked);
  try {
    const candidate: AppSettings = {
      ...current,
      downloadDir: value("set-download-dir").trim(),
      conflictPolicy: value("set-conflict-policy") as AppSettings["conflictPolicy"],
      maxActiveTasks: parseNonNegativeInt(value("set-max-active"), "同时下载的任务数"),
      maxConnections: parseNonNegativeInt(value("set-max-connections"), "单任务最大连接数"),
      globalSpeedLimitBps: parseNonNegativeInt(value("set-global-speed"), "全局下载限速") * 1024,
      maxRetries: parseNonNegativeInt(value("set-max-retries"), "最大重试次数"),
      autoResumeNetwork: checked("set-auto-resume"),
      proxyUrl: value("set-proxy-url").trim(),
      userAgent: value("set-user-agent").trim(),
      cookie: value("set-cookie").trim(),
      requestHeaders: parseHeaderLines(value("set-request-headers")),
      notifyOnComplete: checked("set-notify"),
      theme: value("set-theme") as AppSettings["theme"],
      historyLimit: parseNonNegativeInt(value("set-history-limit"), "历史记录保留数量"),
      closeToTray: checked("set-close-to-tray"),
      checkUpdatesOnStart: checked("set-check-updates"),
      watchClipboard: checked("set-watch-clipboard"),
      autostart: checked("set-autostart"),
    };
    if (!Number.isSafeInteger(candidate.globalSpeedLimitBps)) throw new Error("全局下载限速数值过大");
    if (!candidate.downloadDir) throw new Error("下载目录不能为空");
    await updateRuntimeSettings(candidate, "设置已保存并立即生效", "settings");
  } catch (error) {
    toast(commandError(error), "error", 5000);
  }
}

async function saveBridgeSettings(): Promise<void> {
  const current = state.settings;
  if (!current || state.bridgeSaving) return;
  try {
    const enabled = Boolean((document.getElementById("bridge-enabled") as HTMLInputElement | null)?.checked);
    const port = parseNonNegativeInt((document.getElementById("bridge-port") as HTMLInputElement | null)?.value ?? "", "桥接端口");
    if (port < 1024 || port > 65535) throw new Error("桥接端口必须在 1024 到 65535 之间");
    const applied = await updateRuntimeSettings({ ...current, bridgeEnabled: enabled, bridgePort: port }, enabled ? "桥接设置已保存，本机服务已重新启动" : "桥接服务已关闭", "bridge");
    if (applied) state.bridge = await invoke<BridgeStatus>("bridge_status");
    if (state.view === "bridge") renderSidebar();
  } catch (error) {
    toast(commandError(error), "error", 5000);
  }
}

function applyTheme(theme: AppSettings["theme"]): void {
  const resolved = theme === "system"
    ? (window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light")
    : theme;
  document.documentElement.dataset.theme = resolved;
  document.documentElement.style.colorScheme = resolved;
}

async function quickToggleTheme(): Promise<void> {
  const current = state.settings;
  if (!current) return;
  const next: AppSettings["theme"] = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  try {
    const applied = await invoke<AppSettings>("update_settings", { settings: { ...current, theme: next } });
    state.settings = applied;
    applyTheme(applied.theme);
    renderSidebar();
    if (state.view === "settings") {
      const select = document.getElementById("set-theme") as HTMLSelectElement | null;
      if (select) select.value = applied.theme;
      state.settingsDirty = false;
      updateSaveState();
    }
  } catch (error) {
    toast(`切换外观失败：${commandError(error)}`, "error");
  }
}

function updateSaveState(): void {
  const el = document.getElementById("save-state");
  if (!el) return;
  if (state.settingsSaving) {
    el.className = "save-state";
    el.innerHTML = `${icon("refresh", "sm spin")}正在应用更改…`;
  } else if (state.settingsDirty) {
    el.className = "save-state dirty";
    el.innerHTML = `${icon("info", "sm")}有尚未保存的更改`;
  } else {
    el.className = "save-state saved";
    el.innerHTML = `${icon("circle-check", "sm")}所有更改已保存`;
  }
}

function markSettingsDirty(): void {
  if (!state.settingsDirty) {
    state.settingsDirty = true;
    updateSaveState();
  }
}

async function checkUpdates(silent = false): Promise<void> {
  if (state.updateBusy) return;
  state.updateBusy = true;
  state.updateError = null;
  if (state.view === "about") {
    const region = document.getElementById("update-region");
    if (region) region.innerHTML = updatePanelHtml();
  }
  try {
    const info = await invoke<UpdateInfo>("check_for_updates", { force: true });
    state.update = info;
    state.updateError = null;
    state.updateBusy = false;
    if (state.view === "about") {
      const region = document.getElementById("update-region");
      if (region) region.innerHTML = updatePanelHtml();
    }
    if (!silent) {
      toast(info.hasUpdate ? `发现新版本 v${info.latestVersion}` : `已是最新版本 v${info.currentVersion}`, info.hasUpdate ? "info" : "success");
    }
  } catch (error) {
    state.updateBusy = false;
    state.update = null;
    state.updateError = commandError(error);
    if (state.view === "about") {
      const region = document.getElementById("update-region");
      if (region) region.innerHTML = updatePanelHtml();
    }
    if (!silent) toast(`检查更新失败：${state.updateError}`, "error", 5000);
  }
}

async function runTaskAction(action: string, id: string): Promise<void> {
  const key = `${action}:${id}`;
  if (state.pending.has(key)) return;
  state.pending.add(key);
  try {
    if (action === "pause") await invoke("pause_task", { id });
    else if (action === "resume") await invoke("resume_task", { id });
    else if (action === "open") await invoke("open_task", { id });
    else if (action === "reveal") await invoke("reveal_task", { id });
    await refreshTasks();
  } catch (error) {
    toast(commandError(error), "error", 5000);
    await refreshTasks();
  } finally {
    state.pending.delete(key);
  }
}

async function runBatchAction(action: string): Promise<void> {
  if (state.pending.has(action)) return;
  state.pending.add(action);
  try {
    if (action === "pause-all") {
      const count = await invoke<number>("pause_all_tasks");
      toast(count > 0 ? `已暂停 ${count} 个任务` : "没有可以暂停的任务", "info");
    } else if (action === "resume-all") {
      const count = await invoke<number>("resume_all_tasks");
      toast(count > 0 ? `已继续 ${count} 个任务` : "没有等待继续的任务", "info");
    } else if (action === "retry-all") {
      const count = await invoke<number>("retry_failed_tasks");
      toast(count > 0 ? `已重新排队 ${count} 个失败任务` : "没有可以重试的失败任务", "info");
    }
    await refreshTasks();
  } catch (error) {
    toast(commandError(error), "error");
  } finally {
    state.pending.delete(action);
  }
}

async function handleDialogClick(button: HTMLButtonElement): Promise<void> {
  const action = button.dataset.dialogAction ?? "";
  if (action === "cancel") {
    dialog.close();
    return;
  }
  if (action === "speed-save") {
    const taskId = dialog.dataset.taskId;
    if (!taskId) return;
    const errorEl = document.getElementById("dialog-speed-error");
    try {
      const raw = (document.getElementById("dialog-speed") as HTMLInputElement | null)?.value ?? "";
      const kb = parseNonNegativeInt(raw, "限速");
      if (kb > Math.floor(Number.MAX_SAFE_INTEGER / 1024)) throw new Error("限速数值过大");
      setDialogBusy(true);
      await invoke("set_task_speed_limit", { id: taskId, bps: kb * 1024 });
      dialog.close();
      toast(kb === 0 ? "已取消该任务限速" : `任务限速已设为 ${kb} KB/s`, "success");
      await refreshTasks();
    } catch (error) {
      setDialogBusy(false);
      if (errorEl) {
        errorEl.style.display = "flex";
        errorEl.textContent = commandError(error);
      }
    }
    return;
  }
  if (action === "detach" || action === "delete") {
    const taskId = dialog.dataset.taskId;
    if (!taskId) return;
    setDialogBusy(true);
    try {
      await invoke("remove_task_with_mode", { id: taskId, mode: action });
      dialog.close();
      toast(action === "detach" ? "任务已从列表移除" : "任务已移除，相应文件已清理", "success");
      await refreshTasks();
    } catch (error) {
      setDialogBusy(false);
      toast(commandError(error), "error", 6000);
    }
    return;
  }
  if (action === "clear-confirm") {
    setDialogBusy(true);
    try {
      const count = await invoke<number>("clear_finished", { mode: "detach" });
      dialog.close();
      toast(`已清理 ${count} 条已完成记录，文件仍保留在磁盘`, "success");
      await refreshTasks();
    } catch (error) {
      setDialogBusy(false);
      toast(commandError(error), "error");
    }
    return;
  }
  if (action === "rotate-confirm") {
    setDialogBusy(true);
    try {
      const applied = await invoke<AppSettings>("rotate_bridge_token");
      state.settings = applied;
      state.tokenVisible = false;
      state.bridge = await invoke<BridgeStatus>("bridge_status");
      dialog.close();
      paintKeepScroll();
      toast("访问令牌已更换，请同步更新浏览器扩展中的令牌", "success", 5500);
    } catch (error) {
      setDialogBusy(false);
      toast(commandError(error), "error");
    }
  }
}

sidebar.addEventListener("click", (event) => {
  const target = event.target as Element;
  const quick = target.closest<HTMLElement>("[data-action='quick-theme']");
  if (quick) {
    void quickToggleTheme();
    return;
  }
  const button = target.closest<HTMLElement>("[data-view]");
  if (button?.dataset.view) showView(button.dataset.view as View);
});

topbar.addEventListener("click", (event) => {
  const button = (event.target as Element).closest<HTMLElement>("[data-action]");
  if (!button) return;
  const action = button.dataset.action;
  if (action === "focus-url") focusUrl();
  else if (action === "open-github") void invoke("open_external_url", { url: REPO_URL }).catch((error) => toast(commandError(error), "error"));
});

viewEl.addEventListener("submit", (event) => {
  event.preventDefault();
  const form = event.target as HTMLFormElement;
  if (form.id === "download-form") void submitDownload();
  else if (form.id === "settings-form") void saveSettingsFromForm();
  else if (form.id === "bridge-form") void saveBridgeSettings();
});

viewEl.addEventListener("input", (event) => {
  const target = event.target as HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
  if (target.id === "url-input") {
    state.draftUrl = target.value;
    state.formError = "";
    state.conflict = null;
    viewEl.querySelector(".form-error")?.remove();
    viewEl.querySelector(".conflict-panel")?.remove();
  } else if (target.id === "draft-directory") state.draftDirectory = target.value;
  else if (target.id === "draft-filename") state.draftFilename = target.value;
  else if (target.id === "draft-speed") state.draftSpeedKB = target.value;
  else if (target.id === "draft-policy") state.draftPolicy = target.value as AppSettings["conflictPolicy"];
  else if (target.closest("#settings-form")) markSettingsDirty();
});

viewEl.addEventListener("change", (event) => {
  const target = event.target as HTMLInputElement | HTMLSelectElement;
  if (target.id === "draft-policy") state.draftPolicy = target.value as AppSettings["conflictPolicy"];
  else if (target.closest("#settings-form")) markSettingsDirty();
});

viewEl.addEventListener("click", (event) => {
  const button = (event.target as Element).closest<HTMLButtonElement>("button[data-action]");
  if (!button || button.disabled) return;
  const action = button.dataset.action ?? "";
  const id = button.dataset.id ?? "";
  if (["pause", "resume", "open", "reveal"].includes(action)) {
    void runTaskAction(action, id);
  } else if (action === "remove") {
    const task = state.tasks.find((item) => item.id === id);
    if (task) openRemoveDialog(task);
  } else if (action === "limit") {
    const task = state.tasks.find((item) => item.id === id);
    if (task) openSpeedDialog(task);
  } else if (action === "pause-all" || action === "resume-all" || action === "retry-all") {
    void runBatchAction(action);
  } else if (action === "clear-finished") {
    openConfirmDialog("clear-finished");
  } else if (action === "toggle-advanced") {
    state.advancedOpen = !state.advancedOpen;
    renderTaskView();
  } else if (action === "paste") {
    void pasteIntoUrl(false);
  } else if (action === "paste-focus") {
    void pasteIntoUrl(false).then(focusUrl);
  } else if (action === "conflict-rename") {
    void submitDownload("rename");
  } else if (action === "conflict-overwrite") {
    void submitDownload("overwrite");
  } else if (action === "conflict-cancel") {
    state.conflict = null;
    renderTaskView();
  } else if (action === "choose-dir") {
    void chooseDownloadDir();
  } else if (action === "reset-settings") {
    state.settingsDirty = false;
    renderActiveView();
  } else if (action === "quick-theme") {
    void quickToggleTheme();
  } else if (action === "toggle-token") {
    state.tokenVisible = !state.tokenVisible;
    renderActiveView();
  } else if (action === "copy-token") {
    void copyText(state.bridge?.token || state.settings?.bridgeToken || "", "访问令牌");
  } else if (action === "copy-endpoint") {
    const port = state.bridge?.port || state.settings?.bridgePort || 17860;
    void copyText(`http://127.0.0.1:${port}/v1/download`, "接口地址");
  } else if (action === "rotate-token") {
    openConfirmDialog("rotate-token");
  } else if (action === "open-extension") {
    void openExtensionFolder();
  } else if (action === "open-github") {
    void invoke("open_external_url", { url: REPO_URL }).catch((error) => toast(commandError(error), "error"));
  } else if (action === "open-releases") {
    void invoke("open_external_url", { url: RELEASES_URL }).catch((error) => toast(commandError(error), "error"));
  } else if (action === "open-update" || action === "open-latest") {
    const info = state.update;
    if (info) void invoke("open_external_url", { url: info.htmlUrl }).catch((error) => toast(commandError(error), "error"));
  } else if (action === "check-updates") {
    void checkUpdates(false);
  }
});

dialog.addEventListener("click", (event) => {
  const button = (event.target as Element).closest<HTMLButtonElement>("button");
  if (button && button.dataset.dialogAction) void handleDialogClick(button);
});

dialog.addEventListener("close", () => {
  delete dialog.dataset.taskId;
});

document.addEventListener("keydown", (event) => {
  const modifier = event.metaKey || event.ctrlKey;
  if (modifier && event.key.toLowerCase() === "n") {
    event.preventDefault();
    focusUrl();
  }
});

window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
  if (state.settings?.theme === "system") {
    applyTheme("system");
    renderSidebar();
  }
});

async function init(): Promise<void> {
  try {
    const settings = await invoke<AppSettings>("get_settings");
    state.settings = settings;
    state.draftPolicy = settings.conflictPolicy;
    applyTheme(settings.theme);
    renderSidebar();
    renderTopbar();
    renderActiveView();
    await listen<Task>("download://progress", (event) => {
      state.tasks = replaceTask(state.tasks, event.payload);
      updateLiveTaskView();
    });
    await listen<BridgeStatus>("bridge://status", (event) => {
      state.bridge = event.payload;
      renderSidebar();
      renderTopbar();
      if (state.view === "bridge" && !state.bridgeSaving) {
        const active = document.activeElement?.id;
        if (active !== "bridge-port") renderActiveView();
      }
    });
    state.tasks = await invoke<Task[]>("list_tasks");
    state.bridge = await invoke<BridgeStatus>("bridge_status");
    state.capabilities = await invoke<ProviderCapability[]>("list_provider_capabilities");
    state.externalTools = await invoke<ExternalTool[]>("list_external_tools");
    state.initialized = true;
    paintAll();
    window.setInterval(() => {
      if (state.settings?.watchClipboard) void pollClipboard();
      if (isTaskView(state.view) && state.tasks.some((task) => task.auto_retry_at_ms != null)) updateLiveTaskView();
    }, 1400);
    if (settings.checkUpdatesOnStart) void checkUpdates(true);
  } catch (error) {
    state.fatalError = commandError(error);
    state.initialized = true;
    paintAll();
  }
}

async function pollClipboard(): Promise<void> {
  if (!document.hasFocus() || !state.settings?.watchClipboard) return;
  try {
    const raw = await invoke<string>("read_clipboard_text");
    const url = extractFirstUrl(raw);
    if (!url || url === lastClipboardUrl) return;
    lastClipboardUrl = url;
    if (state.draftUrl.trim() || state.addBusy) return;
    state.draftUrl = url;
    state.formError = "";
    state.conflict = null;
    if (!isTaskView(state.view)) showView("all");
    else renderTaskView();
    toast("已从剪贴板捕获链接，确认后即可开始下载", "info", 4200);
    focusUrl();
  } catch {
    // Clipboard access can be temporarily unavailable while another app owns it.
  }
}

void init();
