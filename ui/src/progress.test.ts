import assert from "node:assert/strict";
import test from "node:test";
import {
  barWidth,
  orderedPieces,
  pieceFillPercent,
  pieceTitle,
  showPieceMap,
  type PieceView,
  type TaskView,
} from "./progress.ts";

function task(partial: Partial<TaskView>): TaskView {
  return {
    status: "running",
    total_bytes: 8 * 1024 * 1024,
    bytes_received: 0,
    pieces: [
      { start: 0, end: 4 * 1024 * 1024, received: 0 },
      { start: 4 * 1024 * 1024, end: 8 * 1024 * 1024, received: 0 },
    ],
    ...partial,
  };
}

test("多段下载、暂停和失败显示方格", () => {
  assert.equal(showPieceMap(task({})), true);
  assert.equal(showPieceMap(task({ status: "paused" })), true);
  assert.equal(showPieceMap(task({ status: "failed" })), true);
  assert.equal(showPieceMap(task({ status: "completed" })), false);
  assert.equal(showPieceMap(task({ status: "queued" })), false);
  assert.equal(showPieceMap(task({ total_bytes: null })), false);
  assert.equal(
    showPieceMap(task({ pieces: [{ start: 0, end: 100, received: 0 }] })),
    false,
  );
  assert.equal(
    showPieceMap(
      task({
        pieces: [
          { start: 0, end: 100, received: 0 },
          { start: 100, end: null, received: 0 },
        ],
      }),
    ),
    false,
  );
});

test("方格按文件偏移排列，填充和标题对应该段", () => {
  const tail: PieceView = { start: 50, end: 100, received: 10 };
  const head: PieceView = { start: 0, end: 50, received: 50 };
  const ordered = orderedPieces([tail, head]);
  assert.deepEqual(ordered, [head, tail]);
  assert.equal(pieceFillPercent(head), 100);
  assert.equal(pieceFillPercent({ start: 0, end: 100, received: 25 }), 25);
  assert.equal(pieceFillPercent({ start: 0, end: 100, received: 140 }), 100);
  assert.equal(pieceTitle(1, tail), "第 2 段，10 B / 50 B");
});

test("进度条按总字节计算，未知长度不定", () => {
  assert.equal(barWidth(task({ bytes_received: 3 * 1024 * 1024 })), "37%");
  assert.equal(barWidth(task({ status: "completed" })), "100%");
  assert.equal(barWidth(task({ total_bytes: null })), null);
});
