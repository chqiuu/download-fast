export type View = "all" | "downloading" | "completed" | "failed" | "settings" | "bridge" | "about";
export type Filter = "all" | "downloading" | "completed" | "failed";

export interface Task {
  id: string;
  url: string;
  filename: string;
  status: "queued" | "running" | "paused" | "completed" | "failed";
  error: string | null;
  total_bytes: number | null;
  bytes_received: number;
  speed_bps: number;
  pieces: { start: number; end: number | null; received: number }[];
  final_path: string;
  completed_at_ms: number | null;
  speed_limit_bps: number;
  auto_retry_at_ms: number | null;
  auto_retries: number;
  provider: string;
  hls_segments_total: number | null;
  hls_segments_completed: number;
}

export interface AppSettings {
  downloadDir: string;
  conflictPolicy: "ask" | "rename" | "overwrite";
  maxActiveTasks: number;
  maxConnections: number;
  globalSpeedLimitBps: number;
  maxRetries: number;
  autoResumeNetwork: boolean;
  proxyUrl: string;
  userAgent: string;
  cookie: string;
  requestHeaders: Record<string, string>;
  notifyOnComplete: boolean;
  theme: "system" | "light" | "dark";
  historyLimit: number;
  closeToTray: boolean;
  checkUpdatesOnStart: boolean;
  bridgeEnabled: boolean;
  bridgePort: number;
  bridgeToken: string;
  watchClipboard: boolean;
  autostart: boolean;
}

export interface BridgeStatus {
  enabled: boolean;
  bound: boolean;
  port: number;
  token: string;
  lastError: string | null;
}

export interface UpdateInfo {
  currentVersion: string;
  latestVersion: string;
  hasUpdate: boolean;
  htmlUrl: string;
  notes: string;
  publishedAt: string;
  checkedWithProxy: boolean;
}

export interface ProviderCapability {
  id: string;
  protocol: string;
  native: boolean;
  multi_connection: boolean;
  resumable: boolean;
  external_dependency: string | null;
  boundary: string;
}

export interface ExternalTool {
  name: string;
  available: boolean;
  path: string | null;
  purpose: string;
  boundary: string;
}

export interface AddOutcome {
  status: "added" | "conflict";
  task?: Task;
  message?: string;
}

const STATUS_ORDER: Record<Task["status"], number> = {
  running: 0,
  queued: 1,
  paused: 2,
  failed: 3,
  completed: 4,
};

export function filterTasks(tasks: Task[], filter: Filter): Task[] {
  if (filter === "downloading") {
    return tasks.filter((task) => task.status === "running" || task.status === "queued");
  }
  if (filter === "completed") {
    return tasks
      .filter((task) => task.status === "completed")
      .sort((a, b) => (b.completed_at_ms ?? 0) - (a.completed_at_ms ?? 0));
  }
  if (filter === "failed") return tasks.filter((task) => task.status === "failed" || task.status === "paused");
  return [...tasks].sort((a, b) => {
    const order = STATUS_ORDER[a.status] - STATUS_ORDER[b.status];
    if (order !== 0) return order;
    if (a.status === "completed" && b.status === "completed") {
      return (b.completed_at_ms ?? 0) - (a.completed_at_ms ?? 0);
    }
    return a.id.localeCompare(b.id);
  });
}

export function countByStatus(tasks: Task[]): Record<"all" | Task["status"], number> {
  const counts = { all: tasks.length, running: 0, queued: 0, paused: 0, completed: 0, failed: 0 };
  for (const task of tasks) counts[task.status] += 1;
  return counts;
}

export function totalSpeed(tasks: Task[]): number {
  return tasks.reduce((sum, task) => sum + (task.status === "running" ? task.speed_bps : 0), 0);
}

export function completedBytes(tasks: Task[]): number {
  return tasks
    .filter((task) => task.status === "completed")
    .reduce((sum, task) => sum + (task.total_bytes ?? task.bytes_received), 0);
}

export function replaceTask(tasks: Task[], snapshot: Task): Task[] {
  const index = tasks.findIndex((task) => task.id === snapshot.id);
  if (index < 0) return [...tasks, snapshot];
  const copy = [...tasks];
  copy[index] = snapshot;
  return copy;
}

export function upsertTasks(tasks: Task[], incoming: Task[]): Task[] {
  let next = tasks;
  for (const task of incoming) next = replaceTask(next, task);
  return next;
}

export function remainingBytes(task: Task): number | null {
  if (task.total_bytes == null) return null;
  return Math.max(0, task.total_bytes - task.bytes_received);
}

export function etaSeconds(task: Task): number | null {
  if (task.status !== "running" || task.speed_bps <= 0) return null;
  const remaining = remainingBytes(task);
  if (remaining == null) return null;
  return Math.ceil(remaining / task.speed_bps);
}

export function formatEta(seconds: number | null): string {
  if (seconds == null) return "";
  if (seconds <= 0) return "即将完成";
  if (seconds < 60) return `约 ${seconds} 秒`;
  if (seconds < 3600) return `约 ${Math.ceil(seconds / 60)} 分钟`;
  if (seconds < 86400) {
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.round((seconds % 3600) / 60);
    return `约 ${hours} 小时 ${minutes} 分`;
  }
  return `约 ${(seconds / 86400).toFixed(1)} 天`;
}

export function activeRetryWait(task: Task, nowMs = Date.now()): string | null {
  if (task.status !== "failed" || task.auto_retry_at_ms == null) return null;
  const wait = Math.max(0, Math.ceil((task.auto_retry_at_ms - nowMs) / 1000));
  return wait <= 1 ? "正在自动重试…" : `${wait} 秒后自动重试`;
}

export function extractFirstUrl(text: string): string | null {
  const cleaned = text.trim().replace(/^["'<]+|["'>]+$/g, "");
  const match = cleaned.match(/https?:\/\/[^\s<>"']+/i);
  if (!match) return null;
  return match[0].replace(/[),.;!?，。；！？）】」』》〕〉]+$/u, "");
}

export function hostOf(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return "直接链接";
  }
}

export function parseHeaderLines(text: string): Record<string, string> {
  const headers: Record<string, string> = {};
  const errors: string[] = [];
  for (const [index, raw] of text.split(/\r?\n/).entries()) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const colon = line.indexOf(":");
    if (colon <= 0) {
      errors.push(`自定义请求头第 ${index + 1} 行需要 Name: value 格式`);
      continue;
    }
    const name = line.slice(0, colon).trim();
    const value = line.slice(colon + 1).trim();
    if (!/^[A-Za-z0-9!#$%&'*+.^_`|~-]+$/.test(name)) {
      errors.push(`自定义请求头名称无效：${name}`);
      continue;
    }
    headers[name] = value;
  }
  if (errors.length) throw new Error(errors[0]);
  return headers;
}

export function formatHeaderLines(headers: Record<string, string>): string {
  return Object.entries(headers)
    .map(([name, value]) => `${name}: ${value}`)
    .join("\n");
}

export function parseNonNegativeInt(raw: string, label: string): number {
  if (!/^\d+$/.test(raw.trim())) throw new Error(`${label}需要是不小于 0 的整数`);
  const value = Number(raw);
  if (!Number.isSafeInteger(value)) throw new Error(`${label}数值过大`);
  return value;
}

export function conflictPolicyAfter(outcome: string, current: AppSettings["conflictPolicy"]): AppSettings["conflictPolicy"] {
  if (outcome === "rename" || outcome === "overwrite" || outcome === "ask") return outcome;
  return current;
}
