export interface PieceView {
  start: number;
  end: number | null;
  received: number;
}

export type TaskStatus = "queued" | "running" | "paused" | "completed" | "failed";

export interface TaskView {
  status: TaskStatus;
  total_bytes: number | null;
  bytes_received: number;
  pieces: PieceView[];
}

export function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) return "0 B";
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MB`;
  if (n < 1024 * 1024 * 1024 * 1024) return `${(n / 1024 / 1024 / 1024).toFixed(2)} GB`;
  return `${(n / 1024 / 1024 / 1024 / 1024).toFixed(2)} TB`;
}

export function formatSpeed(bps: number): string {
  return `${formatBytes(bps)}/s`;
}

export function progressText(received: number, total: number | null): string {
  if (total == null) return formatBytes(received);
  const pct = total === 0 ? 0 : Math.floor((received / total) * 100);
  return `${pct}% · ${formatBytes(received)} / ${formatBytes(total)}`;
}

export function showPieceMap(task: TaskView): boolean {
  if (task.status !== "running" && task.status !== "paused" && task.status !== "failed") {
    return false;
  }
  if (task.total_bytes == null || task.pieces.length < 2) return false;
  return task.pieces.every((piece) => piece.end != null && piece.end >= piece.start);
}

export function orderedPieces(pieces: PieceView[]): PieceView[] {
  return [...pieces].sort((a, b) => a.start - b.start);
}

export function pieceFillPercent(piece: PieceView): number {
  if (piece.end == null || piece.end <= piece.start) return 0;
  const span = piece.end - piece.start;
  const ratio = Math.min(1, Math.max(0, piece.received / span));
  return Math.floor(ratio * 100);
}

export function pieceTitle(index: number, piece: PieceView): string {
  const span = piece.end == null ? 0 : Math.max(0, piece.end - piece.start);
  return `第 ${index + 1} 段，${formatBytes(piece.received)} / ${formatBytes(span)}`;
}

export function barWidth(task: TaskView): string | null {
  if (task.total_bytes == null) return null;
  if (task.status === "completed") return "100%";
  if (task.total_bytes === 0) return "0%";
  const pct = Math.min(100, Math.max(0, Math.floor((task.bytes_received / task.total_bytes) * 100)));
  return `${pct}%`;
}
