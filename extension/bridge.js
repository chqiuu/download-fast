export const DEFAULT_CONFIG = Object.freeze({ port: 17860, token: "" });

export class BridgeError extends Error {
  constructor(message, kind = "bridge", status = 0) {
    super(message);
    this.name = "BridgeError";
    this.kind = kind;
    this.status = status;
  }
}

export function normalizePort(value) {
  const port = Number(value);
  return Number.isInteger(port) && port >= 1024 && port <= 65535 ? port : DEFAULT_CONFIG.port;
}

export async function getConfig() {
  const stored = await chrome.storage.local.get("dartlineConfig");
  const config = stored.dartlineConfig || {};
  return { port: normalizePort(config.port), token: typeof config.token === "string" ? config.token : "" };
}

export async function saveConfig(config) {
  const normalized = { port: normalizePort(config.port), token: String(config.token || "").trim() };
  await chrome.storage.local.set({ dartlineConfig: normalized });
  return normalized;
}

export function bridgeBase(port) {
  return `http://127.0.0.1:${normalizePort(port)}`;
}

function friendlyMessage(status, data) {
  if (status === 401 || status === 403) return "访问令牌无效或缺失，请在扩展中填入「浏览器接管」页面显示的访问令牌。";
  if (status === 409) return "目标位置已有同名文件，穿云梭未能自动重命名，请在桌面端检查后重试。";
  if (status === 400) return data.error || "下载请求无效，请确认链接是 HTTP 或 HTTPS 地址。";
  if (status === 404) return "桥接接口不存在，请确认端口指向正在运行的穿云梭桌面端。";
  if (status >= 500) return data.error || `穿云梭暂时无法添加任务（HTTP ${status}）。`;
  return data.error || `请求失败（HTTP ${status}）。`;
}

export async function bridgeRequest(config, path, init = {}) {
  const headers = new Headers(init.headers || {});
  headers.set("X-Dartline-Token", config.token);
  if (init.body) headers.set("Content-Type", "application/json");
  let response;
  try {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 12000);
    try {
      response = await fetch(`${bridgeBase(config.port)}${path}`, { ...init, headers, signal: controller.signal });
    } finally {
      clearTimeout(timer);
    }
  } catch (error) {
    const timedOut = error && error.name === "AbortError";
    throw new BridgeError(
      timedOut ? "连接穿云梭超时，请确认桌面端仍在运行且端口正确。" : "无法连接穿云梭。请确认桌面端已打开、桥接服务已启用，并检查端口设置。",
      "network",
    );
  }
  let data = {};
  try {
    data = await response.json();
  } catch {
    data = {};
  }
  if (!response.ok) throw new BridgeError(friendlyMessage(response.status, data), "http", response.status);
  return data;
}

export async function checkStatus(config) {
  return bridgeRequest(config, "/v1/status", { method: "GET" });
}

export async function sendDownload(config, payload) {
  return bridgeRequest(config, "/v1/download", { method: "POST", body: JSON.stringify(payload) });
}
