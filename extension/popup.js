import { BridgeError, checkStatus, getConfig, normalizePort, saveConfig, sendDownload } from "./bridge.js";

const $ = (id) => document.getElementById(id);
const urlInput = $("url");
const filenameInput = $("filename");
const portInput = $("port");
const tokenInput = $("token");
const statusBox = $("status");
const connChip = $("conn-chip");
const connText = $("conn-text");
const sendButton = $("send");
const sendLabel = $("send-label");
const checkButton = $("check");
let busy = false;
let activeTabUrl = "";

function setConnection(online, text) {
  connChip.classList.toggle("online", online === true);
  connChip.classList.toggle("offline", online === false);
  connText.textContent = text;
}

function showStatus(kind, title, detail = "") {
  statusBox.className = `status ${kind}`;
  statusBox.replaceChildren();
  if (kind === "loading") {
    const spinner = document.createElement("span");
    spinner.className = "spinner";
    statusBox.append(spinner);
  }
  const body = document.createElement("div");
  const strong = document.createElement("strong");
  strong.textContent = title;
  body.append(strong);
  if (detail) {
    const small = document.createElement("small");
    small.textContent = detail;
    body.append(small);
  }
  statusBox.append(body);
}

function hideStatus() {
  statusBox.className = "status hidden";
  statusBox.replaceChildren();
}

function updateSummary() {
  const port = normalizePort(portInput.value);
  $("config-summary").textContent = `127.0.0.1:${port}`;
}

function readConfig() {
  const rawPort = Number(portInput.value);
  if (!Number.isInteger(rawPort) || rawPort < 1024 || rawPort > 65535) {
    throw new BridgeError("端口必须是 1024 到 65535 之间的整数。", "input");
  }
  return { port: rawPort, token: tokenInput.value.trim() };
}

function setBusy(next) {
  busy = next;
  sendButton.disabled = busy;
  checkButton.disabled = busy;
  sendLabel.textContent = busy ? "正在发送…" : "交给穿云梭下载";
}

async function persistConfig() {
  try {
    return await saveConfig({ port: normalizePort(portInput.value), token: tokenInput.value.trim() });
  } catch {
    return readConfig();
  }
}

async function refreshConnection(silent = false) {
  let config;
  try {
    config = readConfig();
  } catch (error) {
    setConnection(false, "配置有误");
    if (!silent) showStatus("error", error.message);
    return;
  }
  if (!silent) {
    checkButton.disabled = true;
    checkButton.textContent = "检查中…";
  }
  setConnection(null, "检查中");
  try {
    const info = await checkStatus(config);
    setConnection(true, "已连接");
    if (!silent) showStatus("success", `已连接 ${info.name || "穿云梭"}`, `v${info.version || "?"} · 当前队列 ${info.tasks ?? 0} 个任务`);
  } catch (error) {
    setConnection(false, "未连接");
    if (!silent) {
      const message = error instanceof BridgeError ? error.message : String(error);
      showStatus("error", "连接失败", message);
    }
  } finally {
    checkButton.disabled = busy;
    checkButton.textContent = "检查连接";
  }
}

async function pasteFromClipboard() {
  try {
    const text = await navigator.clipboard.readText();
    const match = String(text || "").trim().match(/https?:\/\/[^\s<>"']+/i);
    if (!match) {
      showStatus("error", "剪贴板里没有 HTTP(S) 链接");
      return;
    }
    urlInput.value = match[0].replace(/[),.;!?，。；！？）】」』》〕〉]+$/u, "");
    hideStatus();
    urlInput.focus();
  } catch {
    showStatus("info", "无法读取剪贴板", "请点击链接输入框后按 Ctrl/⌘ + V 粘贴。");
    urlInput.focus();
  }
}

async function submitDownload(event) {
  event.preventDefault();
  if (busy) return;
  const url = urlInput.value.trim();
  if (!/^https?:\/\//i.test(url)) {
    showStatus("error", "请输入以 http:// 或 https:// 开头的下载链接。");
    urlInput.focus();
    return;
  }
  try {
    new URL(url);
  } catch {
    showStatus("error", "链接格式无效，请检查后重试。");
    urlInput.focus();
    return;
  }
  let config;
  try {
    config = await saveConfig(readConfig());
  } catch (error) {
    showStatus("error", error instanceof Error ? error.message : "桥接配置无效。");
    return;
  }
  const payload = { url, userAgent: navigator.userAgent };
  const filename = filenameInput.value.trim();
  if (filename) payload.filename = filename;
  if (activeTabUrl && /^https?:\/\//i.test(activeTabUrl) && activeTabUrl !== url) payload.referer = activeTabUrl;
  setBusy(true);
  setConnection(null, "发送中");
  showStatus("loading", "正在交给穿云梭…", `发送到 127.0.0.1:${config.port}`);
  try {
    const result = await sendDownload(config, payload);
    const task = result.task || {};
    setConnection(true, "已连接");
    showStatus("success", "已加入下载队列", task.filename ? `${task.filename}` : "可在桌面端查看实时进度。");
    filenameInput.value = "";
  } catch (error) {
    const message = error instanceof BridgeError ? error.message : "发送失败，请确认穿云梭正在运行。";
    if (error instanceof BridgeError && error.kind === "network") setConnection(false, "未连接");
    showStatus("error", "未能添加任务", message);
  } finally {
    setBusy(false);
  }
}

async function init() {
  try {
    const config = await getConfig();
    portInput.value = String(config.port);
    tokenInput.value = config.token;
    updateSummary();
  } catch {
    portInput.value = "17860";
    updateSummary();
  }
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    activeTabUrl = tab?.url && /^https?:\/\//i.test(tab.url) ? tab.url : "";
    if (activeTabUrl && !urlInput.value) urlInput.value = activeTabUrl;
  } catch {
    activeTabUrl = "";
  }
  urlInput.focus();
  urlInput.select();
  void refreshConnection(true);
}

$("send-form").addEventListener("submit", submitDownload);
$("paste").addEventListener("click", pasteFromClipboard);
checkButton.addEventListener("click", async () => {
  try {
    await persistConfig();
  } catch (error) {
    showStatus("error", error instanceof Error ? error.message : "桥接配置无效。");
    return;
  }
  void refreshConnection(false);
});
$("toggle-token").addEventListener("click", () => {
  const showing = tokenInput.type === "text";
  tokenInput.type = showing ? "password" : "text";
  $("toggle-token").setAttribute("aria-label", showing ? "显示令牌" : "隐藏令牌");
  $("toggle-token").title = showing ? "显示令牌" : "隐藏令牌";
});
portInput.addEventListener("input", () => {
  updateSummary();
  hideStatus();
});
tokenInput.addEventListener("input", hideStatus);
urlInput.addEventListener("input", hideStatus);
for (const input of [portInput, tokenInput]) input.addEventListener("change", () => { void persistConfig().then(updateSummary); });

void init();
