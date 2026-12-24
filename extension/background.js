import { getConfig, sendDownload } from "./bridge.js";

const MENUS = [
  { id: "dartline-link", title: "使用穿云梭下载此链接", contexts: ["link"] },
  { id: "dartline-image", title: "使用穿云梭下载此图片", contexts: ["image"] },
  { id: "dartline-media", title: "使用穿云梭下载此媒体", contexts: ["video", "audio"] },
  { id: "dartline-selection", title: "使用穿云梭下载选中的链接", contexts: ["selection"] },
];

async function installMenus() {
  await chrome.contextMenus.removeAll();
  for (const menu of MENUS) chrome.contextMenus.create(menu);
}

chrome.runtime.onInstalled.addListener(() => { void installMenus(); });
chrome.runtime.onStartup.addListener(() => { void installMenus(); });

function extractUrl(text) {
  if (typeof text !== "string") return null;
  const match = text.match(/https?:\/\/[^\s<>"']+/i);
  return match ? match[0].replace(/[),.;!?，。；！？）】」』》〕〉]+$/u, "") : null;
}

function showBadge(ok) {
  void chrome.action.setBadgeBackgroundColor({ color: ok ? "#0f9f93" : "#dc2626" });
  void chrome.action.setBadgeText({ text: ok ? "✓" : "!" });
  setTimeout(() => { void chrome.action.setBadgeText({ text: "" }); }, 3500);
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  let url = null;
  if (info.menuItemId === "dartline-link") url = info.linkUrl || null;
  else if (info.menuItemId === "dartline-image") url = info.srcUrl || null;
  else if (info.menuItemId === "dartline-media") url = info.srcUrl || null;
  else if (info.menuItemId === "dartline-selection") url = extractUrl(info.selectionText || "");
  if (!url || !/^https?:\/\//i.test(url)) {
    showBadge(false);
    return;
  }
  try {
    const config = await getConfig();
    const payload = { url };
    const referer = info.pageUrl || tab?.url;
    if (referer && /^https?:\/\//i.test(referer)) payload.referer = referer;
    payload.userAgent = navigator.userAgent;
    await sendDownload(config, payload);
    showBadge(true);
  } catch {
    showBadge(false);
  }
});
