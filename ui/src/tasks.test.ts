import assert from "node:assert/strict";
import test from "node:test";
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
  type Task,
} from "./tasks.ts";

function task(id: string, partial: Partial<Task> = {}): Task {
  return {
    id,
    url: `https://example.com/${id}.zip`,
    filename: `${id}.zip`,
    status: "running",
    error: null,
    total_bytes: 10_000,
    bytes_received: 4_000,
    speed_bps: 1_000,
    pieces: [{ start: 0, end: 10_000, received: 4_000 }],
    final_path: `/Downloads/${id}.zip`,
    completed_at_ms: null,
    speed_limit_bps: 0,
    auto_retry_at_ms: null,
    auto_retries: 0,
    provider: "http-range",
    hls_segments_total: null,
    hls_segments_completed: 0,
    ...partial,
  };
}

test("筛选视图：下载中含排队，失败视图含暂停，完成按时间倒序", () => {
  const list = [
    task("a", { status: "completed", completed_at_ms: 100 }),
    task("b", { status: "queued" }),
    task("c", { status: "failed" }),
    task("d", { status: "paused" }),
    task("e", { status: "completed", completed_at_ms: 200 }),
    task("f", { status: "running" }),
  ];
  assert.deepEqual(filterTasks(list, "downloading").map((x) => x.id).sort(), ["b", "f"]);
  assert.deepEqual(filterTasks(list, "failed").map((x) => x.id).sort(), ["c", "d"]);
  assert.deepEqual(filterTasks(list, "completed").map((x) => x.id), ["e", "a"]);
  const all = filterTasks(list, "all");
  assert.deepEqual(all.slice(0, 4).map((x) => x.status), ["running", "queued", "paused", "failed"]);
  assert.equal(list[0].id, "a", "不应修改原数组");
  assert.deepEqual(countByStatus(list), { all: 6, running: 1, queued: 1, paused: 1, completed: 2, failed: 1 });
});

test("统计只累计运行中的速度和已完成文件大小", () => {
  const list = [
    task("a", { speed_bps: 1200 }),
    task("b", { status: "paused", speed_bps: 9999 }),
    task("c", { status: "completed", total_bytes: null, bytes_received: 5000 }),
    task("d", { status: "completed", total_bytes: 8000, bytes_received: 8000 }),
  ];
  assert.equal(totalSpeed(list), 1200);
  assert.equal(completedBytes(list), 13000);
});

test("ETA 只在运行中有速度时计算，并按时长分级", () => {
  assert.equal(etaSeconds(task("a")), 6);
  assert.equal(etaSeconds(task("a", { status: "paused" })), null);
  assert.equal(etaSeconds(task("a", { speed_bps: 0 })), null);
  assert.equal(etaSeconds(task("a", { total_bytes: null })), null);
  assert.equal(etaSeconds(task("a", { bytes_received: 20_000 })), 0);
  assert.equal(formatEta(0), "即将完成");
  assert.equal(formatEta(42), "约 42 秒");
  assert.equal(formatEta(61), "约 2 分钟");
  assert.equal(formatEta(3660), "约 1 小时 1 分");
  assert.equal(formatEta(172800), "约 2.0 天");
  assert.equal(formatEta(null), "");
});

test("自动重试倒计时只在失败且有计划时间时显示", () => {
  const failed = task("a", { status: "failed", auto_retry_at_ms: 16_000 });
  assert.equal(activeRetryWait(failed, 10_000), "6 秒后自动重试");
  assert.equal(activeRetryWait(failed, 16_000), "正在自动重试…");
  assert.equal(activeRetryWait(task("a", { status: "failed" }), 10_000), null);
  assert.equal(activeRetryWait(task("a", { status: "running", auto_retry_at_ms: 16_000 }), 10_000), null);
});

test("实时快照按 id 替换或追加，不覆盖其他任务", () => {
  const original = [task("a"), task("b")];
  const next = replaceTask(original, task("a", { bytes_received: 9_000 }));
  assert.equal(next[0].bytes_received, 9000);
  assert.equal(next[1], original[1]);
  assert.equal(original[0].bytes_received, 4000);
  assert.equal(replaceTask(original, task("c")).length, 3);
  const merged = upsertTasks(original, [task("b", { status: "paused" }), task("c", { status: "queued" })]);
  assert.deepEqual(merged.map((x) => x.status), ["running", "paused", "queued"]);
});

test("从剪贴板文本提取首个 HTTP(S) 链接，剥离尾标点", () => {
  assert.equal(extractFirstUrl("  https://example.com/a.zip?x=1&y=2  "), "https://example.com/a.zip?x=1&y=2");
  assert.equal(extractFirstUrl("下载地址：https://example.com/file.iso）。"), "https://example.com/file.iso");
  assert.equal(extractFirstUrl("(see http://example.com/path), next"), "http://example.com/path");
  assert.equal(extractFirstUrl("<https://example.com/download?q=a,b>"), "https://example.com/download?q=a,b");
  assert.equal(extractFirstUrl("ftp://example.com/file"), null);
  assert.equal(extractFirstUrl("没有链接"), null);
  assert.equal(hostOf("https://cdn.example.com:8443/a.zip"), "cdn.example.com:8443");
  assert.equal(hostOf("invalid"), "直接链接");
});

test("请求头逐行解析、忽略空行和注释、格式化往返一致", () => {
  assert.deepEqual(
    parseHeaderLines("# 注释\n\nAccept-Language: zh-CN\nX-Custom: a:b:c\n"),
    { "Accept-Language": "zh-CN", "X-Custom": "a:b:c" },
  );
  assert.deepEqual(parseHeaderLines(""), {});
  assert.throws(() => parseHeaderLines("没有冒号"), /第 1 行/);
  assert.throws(() => parseHeaderLines("Bad Header: value"), /名称无效/);
  const text = formatHeaderLines({ Referer: "https://example.com/", Cookie: "a=b" });
  assert.equal(text, "Referer: https://example.com/\nCookie: a=b");
  assert.deepEqual(parseHeaderLines(text), { Referer: "https://example.com/", Cookie: "a=b" });
});

test("非负整数校验拒绝负数、小数、空值和溢出", () => {
  assert.equal(parseNonNegativeInt("0", "端口"), 0);
  assert.equal(parseNonNegativeInt("17860", "端口"), 17860);
  assert.throws(() => parseNonNegativeInt("-1", "端口"), /端口/);
  assert.throws(() => parseNonNegativeInt("1.5", "端口"), /端口/);
  assert.throws(() => parseNonNegativeInt("", "端口"), /端口/);
  assert.throws(() => parseNonNegativeInt("abc", "端口"), /端口/);
  assert.throws(() => parseNonNegativeInt("999999999999999999999999", "端口"), /过大/);
});
