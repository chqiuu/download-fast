export { formatBytes, formatSpeed, progressText } from "./progress.ts";

import {
  barWidth,
  formatSpeed,
  orderedPieces,
  pieceFillPercent,
  pieceTitle,
  progressText,
  showPieceMap,
  type PieceView,
  type TaskStatus,
} from "./progress.ts";

interface TaskSnapshot {
  id: string;
  url: string;
  filename: string;
  status: TaskStatus;
  error: string | null;
  total_bytes: number | null;
  bytes_received: number;
  speed_bps: number;
  pieces: PieceView[];
}

const STATUS_TEXT: Record<TaskStatus, string> = {
  queued: "排队",
  running: "下载中",
  paused: "已暂停",
  completed: "已完成",
  failed: "失败",
};

function actionLabel(status: TaskStatus): "暂停" | "继续" | null {
  if (status === "running") return "暂停";
  if (status === "paused" || status === "failed") return "继续";
  return null;
}

function commandError(err: unknown): string {
  if (typeof err === "string") return err;
  if (err instanceof Error && err.message) return err.message;
  return String(err);
}

function hasTauri(): boolean {
  return typeof window !== "undefined" && window.__TAURI_INTERNALS__ != null;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

function statusLine(task: TaskSnapshot): string {
  return `${STATUS_TEXT[task.status]} · ${progressText(task.bytes_received, task.total_bytes)} · ${formatSpeed(task.speed_bps)}`;
}

function findRow(list: HTMLElement, id: string): HTMLLIElement | null {
  for (const child of list.children) {
    if (child instanceof HTMLLIElement && child.dataset.id === id) return child;
  }
  return null;
}

function syncToggle(actions: HTMLElement, status: TaskStatus): void {
  const label = actionLabel(status);
  const toggle = actions.querySelector<HTMLButtonElement>(
    "button[data-action='pause'], button[data-action='resume']",
  );
  if (!label) {
    toggle?.remove();
    return;
  }
  if (toggle?.textContent === label) return;
  toggle?.remove();
  const button = document.createElement("button");
  button.type = "button";
  button.dataset.action = status === "running" ? "pause" : "resume";
  button.textContent = label;
  const remove = actions.querySelector("button[data-action='remove']");
  if (remove) actions.insertBefore(button, remove);
  else actions.append(button);
}

function syncError(item: HTMLElement, error: string | null): void {
  const existing = item.querySelector<HTMLElement>(":scope > .task-error");
  if (!error) {
    existing?.remove();
    return;
  }
  if (existing) {
    existing.textContent = error;
    return;
  }
  const node = document.createElement("span");
  node.className = "task-error";
  node.textContent = error;
  item.append(node);
}

export function updateRow(item: HTMLLIElement, task: TaskSnapshot): void {
  const filename = item.querySelector<HTMLElement>(":scope > .filename");
  const meta = item.querySelector<HTMLElement>(":scope > .meta");
  const actions = item.querySelector<HTMLElement>(":scope > .actions");
  if (filename) filename.textContent = task.filename;
  if (meta) meta.textContent = statusLine(task);
  if (actions) syncToggle(actions, task.status);
  syncBar(item, task);
  syncPieces(item, task);
  syncError(item, task.error);
}

function syncBar(item: HTMLElement, task: TaskSnapshot): void {
  let bar = item.querySelector<HTMLElement>(":scope > .progress-bar");
  if (!bar) {
    bar = document.createElement("div");
    bar.className = "progress-bar";
    bar.setAttribute("role", "progressbar");
    bar.setAttribute("aria-label", "下载进度");
    const fill = document.createElement("span");
    fill.className = "progress-fill";
    bar.append(fill);
    const meta = item.querySelector(":scope > .meta");
    if (meta) meta.after(bar);
    else item.append(bar);
  }
  const fill = bar.querySelector<HTMLElement>(":scope > .progress-fill");
  const width = barWidth(task);
  bar.classList.toggle("indeterminate", width == null);
  if (width == null) {
    bar.removeAttribute("aria-valuenow");
    bar.removeAttribute("aria-valuemin");
    bar.removeAttribute("aria-valuemax");
    if (fill) fill.style.width = "";
  } else {
    const pct = width.slice(0, -1);
    bar.setAttribute("aria-valuemin", "0");
    bar.setAttribute("aria-valuemax", "100");
    bar.setAttribute("aria-valuenow", pct);
    if (fill) fill.style.width = width;
  }
}

function syncPieces(item: HTMLElement, task: TaskSnapshot): void {
  const existing = item.querySelector<HTMLElement>(":scope > .piece-map");
  if (!showPieceMap(task)) {
    existing?.remove();
    return;
  }
  let map = existing;
  if (!map) {
    map = document.createElement("div");
    map.className = "piece-map";
    map.setAttribute("role", "img");
    map.setAttribute("aria-label", "分段进度");
    const error = item.querySelector(":scope > .task-error");
    if (error) item.insertBefore(map, error);
    else item.append(map);
  }
  const pieces = orderedPieces(task.pieces);
  while (map.children.length > pieces.length) map.lastElementChild?.remove();
  for (let index = 0; index < pieces.length; index += 1) {
    const piece = pieces[index];
    let cell = map.children[index] as HTMLElement | undefined;
    if (!cell) {
      cell = document.createElement("span");
      cell.className = "piece";
      cell.append(document.createElement("span"));
      map.append(cell);
    }
    const fill = cell.firstElementChild;
    if (fill instanceof HTMLElement) fill.style.height = `${pieceFillPercent(piece)}%`;
    cell.title = pieceTitle(index, piece);
  }
}

export function createRow(task: TaskSnapshot): HTMLLIElement {
  const item = document.createElement("li");
  item.dataset.id = task.id;

  const filename = document.createElement("span");
  filename.className = "filename";

  const meta = document.createElement("span");
  meta.className = "meta";

  const actions = document.createElement("span");
  actions.className = "actions";
  const remove = document.createElement("button");
  remove.type = "button";
  remove.dataset.action = "remove";
  remove.textContent = "删除";
  actions.append(remove);

  item.append(filename, meta, actions);
  updateRow(item, task);
  return item;
}

function render(list: HTMLElement, tasks: TaskSnapshot[]): void {
  const ids = new Set<string>();
  for (const task of tasks) {
    ids.add(task.id);
    const row = findRow(list, task.id);
    if (row) updateRow(row, task);
    else list.append(createRow(task));
  }
  for (const child of [...list.children]) {
    if (!(child instanceof HTMLLIElement)) continue;
    const id = child.dataset.id;
    if (id == null || !ids.has(id)) child.remove();
  }
}

function boot(): void {
  const form = document.querySelector<HTMLFormElement>("#download-form");
  const input = document.querySelector<HTMLInputElement>("#url");
  const formError = document.querySelector<HTMLElement>("#form-error");
  const list = document.querySelector<HTMLElement>("#tasks");
  if (!form || !input || !formError || !list) return;

  const tasks: TaskSnapshot[] = [];
  const removed = new Set<string>();
  const progressRev = new Map<string, number>();

  const showError = (err: unknown) => {
    formError.textContent = commandError(err);
  };
  const clearError = () => {
    formError.textContent = "";
  };

  const upsert = (snapshot: TaskSnapshot) => {
    if (removed.has(snapshot.id)) return;
    const index = tasks.findIndex((task) => task.id === snapshot.id);
    if (index === -1) tasks.push(snapshot);
    else tasks[index] = snapshot;
    render(list, tasks);
  };

  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (!hasTauri()) return;
    const url = input.value.trim();
    void (async () => {
      try {
        const { invoke } = await import("@tauri-apps/api/core");
        const snapshot = await invoke<TaskSnapshot>("add_task", { url });
        upsert(snapshot);
        input.value = "";
        clearError();
      } catch (err) {
        showError(err);
      }
    })();
  });

  list.addEventListener("click", (event) => {
    const button = (event.target as HTMLElement | null)?.closest("button");
    if (!button || !hasTauri()) return;
    const id = button.closest("li")?.dataset.id;
    const action = button.dataset.action;
    if (!id || !action) return;
    void (async () => {
      try {
        const { invoke } = await import("@tauri-apps/api/core");
        if (action === "pause") {
          await invoke("pause_task", { id });
        } else if (action === "resume") {
          const seen = progressRev.get(id) ?? 0;
          await invoke("resume_task", { id });
          if ((progressRev.get(id) ?? 0) === seen) {
            const task = tasks.find((item) => item.id === id);
            if (task) {
              task.status = "queued";
              task.error = null;
              render(list, tasks);
            }
          }
        } else if (action === "remove") {
          await invoke("remove_task", { id });
          removed.add(id);
          const index = tasks.findIndex((item) => item.id === id);
          if (index !== -1) tasks.splice(index, 1);
          render(list, tasks);
        }
        clearError();
      } catch (err) {
        showError(err);
      }
    })();
  });

  if (!hasTauri()) return;

  void (async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    const { listen } = await import("@tauri-apps/api/event");
    try {
      const rows = await invoke<TaskSnapshot[]>("list_tasks");
      tasks.splice(0, tasks.length, ...rows);
      render(list, tasks);
      clearError();
    } catch (err) {
      showError(err);
    }
    await listen<TaskSnapshot>("download://progress", (event) => {
      const snapshot = event.payload;
      upsert(snapshot);
      if (!removed.has(snapshot.id)) {
        progressRev.set(snapshot.id, (progressRev.get(snapshot.id) ?? 0) + 1);
      }
    });
  })();
}

boot();
