# 穿云梭 Dartline v2 功能设计

> 状态：四批核心功能已实施，源码验收记录见开发计划（2026-12-23）。本文定义「做什么、为什么这样做、如何验收」；
> 任务拆解与进度见 `docs/plans/v2-implementation-plan.md`。

## 1. 目标与边界

穿云梭的定位是**本地优先、单机运行的桌面下载管理器**。v1.1 已经具备可靠的多连接 HTTP(S)
下载、断点续传、暂停/继续、任务持久化和自动恢复。v2 的四批需求把「能下完」扩展为
「好用、可控、能接管日常工作流」：

1. **任务闭环**：完成后能找到文件，任务可暂停/继续/重试/排序，历史记录与磁盘文件解耦。
2. **下载控制**：每个任务可选择保存目录与重名策略，并发、连接数、限速、重试可配置并持久化。
3. **输入与网络**：批量导入、应用内代理/认证头/Cookie、完成通知。
4. **生态与扩展**：浏览器接管、后台托盘、更新检查，以及面向流媒体/其他协议的可扩展边界。

硬原则：

- **不误删用户数据**：删除下载文件必须与「移出列表」分开，且删除动作必须显式确认。
- **不破坏旧任务**：新增持久化字段全部有 serde 默认值；v1.1 的 `tasks.json` 可直接加载续传。
- **控制面走引擎**：状态、限速、重试、调度都由 Rust 引擎负责，UI 不自行猜测最终状态。
- **默认安全**：浏览器桥只监听 `127.0.0.1`，必须携带随机令牌；应用内 Cookie/请求头只保存在本机。
- **本地优先**：设置、历史、代理令牌不离开本机；更新检查是唯一主动访问 GitHub 的功能。

### 1.1 交付层级

| 层级 | 含义 | v2.0 验收 |
| --- | --- | --- |
| A | 四批核心体验：任务闭环、设置与限速、批量/认证/通知、扩展/托盘/更新 | 必须完成并有自动化或可复现验证 |
| B | 结构化扩展边界：流媒体、其他协议、站点解析 | v2.0 提供扩展接口、能力探测与可运行的首个扩展；不把未内置的协议伪装为已支持 |
| C | 长期特性：DASH 完整时间轴、BitTorrent、站点专用解析、插件市场等 | 由后续独立里程碑交付；不得影响 A 的稳定性 |

## 2. 总体架构

```
┌──────────── ui (Tauri WebView / vanilla TS) ─────────────┐
│ 任务列表/筛选  新建任务  设置面板  确认弹窗  更新/扩展状态  │
└───────────────▲───────────────────────┬───────────────────┘
                │ download://progress    │ invoke commands
                │                        ▼
┌──────────── src-tauri (host adapter) ─────────────────────┐
│ AppSettings 持久化 · 托盘/窗口生命周期 · 通知/对话框插件   │
│ 浏览器桥 (127.0.0.1 + token) · 更新检查 · 文件系统打开操作  │
└───────────────▲───────────────────────────────────────────┘
                │ Result<TaskSnapshot, String> / AddOutcome
┌──────────── engine (协议无关调度内核) ─────────────────────┐
│ 调度器 · 重传策略 · 令牌桶限速 · 任务模型 · JSON 持久化      │
│ HTTP Range 下载 (v2.0) │ Provider 扩展接口 (B)             │
└───────────────────────────────────────────────────────────┘
```

分层理由：把设置持久化和 OS 集成放在 Tauri 适配层，避免污染可独立测试的 `engine`；但限速、
并发、重试、冲突策略属于调度语义，必须下沉到引擎，CLI 与 GUI 才能共享同一套行为。

## 3. 数据模型

### 3.1 Task 向后兼容扩展

| 字段 | 默认 | 用途 |
| --- | --- | --- |
| `completed_at_ms: Option<u64>` | `None` | 完成时间，用于历史展示 |
| `speed_limit_bps: u64` | `0` | 单任务限速，0 表示只受全局限制 |
| `request_headers: BTreeMap<String,String>` | 空 | 任务级请求头（浏览器桥带来的 Cookie/Referer） |
| `auto_retries: u32` | `0` | 已进行的任务级自动重试次数 |
| `last_failure_retryable: bool` | `false` | 最近一次失败是否属于网络类，可自动恢复 |

`TaskSnapshot` 是对 UI 的只读投影，新增：

- `final_path: String`：真实最终绝对路径（由创建时的保存目录决定）。
- `completed_at_ms`、`speed_limit_bps`、`auto_retry_at_ms`（若在等待自动重试）。

`final_path` 在创建时即固定；之后修改默认下载目录只影响新任务。分片接收字节采用 u64，
JS 安全整数上限约 9 PB，足够个人下载场景；序列化为数字即可。

### 3.2 AppSettings

`<app-data>/download-fast/settings.json`，原子写入（`.tmp` + rename），损坏时回退默认值并保留
`.bak`。字段与校验范围：

| 分组 | 字段 | 默认 | 范围/说明 |
| --- | --- | --- | --- |
| 保存 | `download_dir` | 系统下载目录 | 必须能创建/写入；不存在时创建 |
| 保存 | `conflict_policy` | `ask` | `ask` 询问 / `rename` 自动编号 / `overwrite` 覆盖 |
| 调度 | `max_active_tasks` | 2 | 1..16，降低不杀已在运行任务 |
| 调度 | `max_connections` | 32 | 1..32，仅影响新启动的 worker |
| 限速 | `global_speed_limit_bps` | 0 | 0 不限；UI 用 KB/s 或 MB/s 输入 |
| 重试 | `max_retries` | 5 | 0..20，单片/单次请求的退避重试次数 |
| 重试 | `auto_resume_network` | true | 网络类任务级失败后按退避自动重试 |
| 网络 | `proxy_url` | 空 | http/https/socks5/socks5h；空为直连 |
| 网络 | `user_agent` | 空 | 空用内置 UA；非空校验为合法 HeaderValue |
| 网络 | `cookie` | 空 | 原始 Cookie 值；换行等非法字符拒绝 |
| 网络 | `request_headers` | 空 | 自定义 Header 列表；禁止 Range/If-Range/Host/Content-Length |
| 通知 | `notify_on_complete` | true | 任务成功时通知 |
| 外观 | `theme` | `system` | system/light/dark；仅 CSS 变量切换 |
| 历史 | `history_limit` | 200 | 0..1000；只修剪最老的已完成/失败任务，不删文件 |
| 托盘 | `close_to_tray` | true | 关闭窗口时隐藏继续下载 |
| 更新 | `check_updates_on_start` | false | 启动后后台检查更新，只提示不自动安装 |
| 桥接 | `bridge_enabled` | true | 本地回环浏览器接管 |
| 桥接 | `bridge_port` | 17860 | 1024..65535；修改后重启生效 |
| 桥接 | `bridge_token` | 自动生成 | 32 字节随机 hex；只在本地显示，可重新生成 |

设置写入后立即生效的范围：保存目录、冲突策略、并发上限（只影响后续调度）、连接数（仅新启动
任务）、限速、重试、请求头/Cookie/UA、代理（重建客户端，后续请求生效）、通知/主题/托盘。
端口/令牌修改后由宿主重启浏览器桥。

## 4. 批一：任务闭环与安全历史

### 4.1 完成态操作

- `reveal_task(id)`：仅 `completed`；macOS 用 `open -R <path>`，Windows 用
  `explorer /select,<path>`，Linux 用 `xdg-open <父目录>`。路径不存在时返回
  `文件已不存在（可能被移动或删除）：<path>`，不静默失败。
- `open_task(id)`：仅 `completed`；macOS `open`，Windows `cmd /C start ""`，Linux `xdg-open`。
  不存在同样返回明确提示。
- UI 在状态行展示真实保存路径（可横向省略，title 为完整路径）；完成态标题旁常驻
  「打开文件」「所在文件夹」按钮。失败/暂停态不显示打开按钮。
- 隐藏文件/冲突改名后，实际文件名以 `final_path` 为准，不用 URL 猜。

### 4.2 任务控制

| 操作 | 行为 |
| --- | --- |
| 单任务暂停/继续/重试 | 保留原有；`failed` 按钮文案改为「重试」 |
| 全部暂停 | 暂停所有 running/queued，等待在途 worker 落盘，再提升槽位无意义 |
| 全部继续 | 将所有 paused 重新入队/启动；不改 failed/completed，失败用「重试失败」 |
| 重试失败 | 对 failed 逐个复用 resume 流程，单个失败不阻塞其他任务 |
| 上移/下移 | 交换相邻排队/暂停任务的队列次序；派发顺序按任务数组而非创建时间 |
| 重试/自动重试 | 见 5.3 |

命令：`pause_all_tasks`、`resume_all_tasks`、`retry_failed_tasks`、`move_task(id, delta)`。
全部操作返回受影响数量，前端随后以引擎广播/列表为准。

### 4.3 移除与删除语义

`remove_task(id, mode)`：

- `detach`（移出列表）：中断任务（若有），删除任务记录；**保留**最终文件；未完成任务的
  `.part` 也保留在磁盘（孤儿临时文件不自动清理，避免误删可恢复数据）。
- `delete`（删除下载文件）：中断并等待落盘后，completed 的最终文件移入系统回收站
  （`trash` crate）；未完成/失败任务删除它自己的 `.part`。磁盘错误则任务保留并报错。
- 默认旧 `remove_task(id)` 等价 `detach`，但不再静默删除 `.part`，避免列表操作误清数据。
- `clear_finished(mode)`：只清理 completed，默认 `detach`；`delete` 时逐个移入回收站。

UI 主按钮改为「移除」，点击出现两个明确选项：「仅移出列表（保留文件）」和
「删除下载文件…」。删除项为危险色，需在确认弹窗再次点击确认才调用 `delete`。

### 4.4 历史筛选与呈现

列表顶部标签：全部 / 下载中（running/queued）/ 已暂停 / 已完成 / 失败；带数量。支持按文件名
搜索（不区分大小写）。已完成项显示完成时间；进度字节用 GB/TB 单位。空列表按筛选给出不同引导。
筛选只影响 DOM 显示，不丢运行中任务的进度更新；`history_limit` 在任务完成/失败时修剪。

## 5. 批二：保存、并发、限速与可靠性

### 5.1 目录与冲突

新建任务可选本次保存目录（目录选择插件 + 可编辑路径），为空用默认目录。引擎按目录创建
`.part`，失败返回可读磁盘错误。

引擎新增 `add_task_with_options(url, TaskAddOptions)`，返回：

```rust
enum AddOutcome { Added(TaskSnapshot), Conflict { filename: String } }
```

- 先探测得到服务器文件名；在目标目录计算候选路径。已存在为 `final` 或 `.part` 即冲突。
- `rename`：沿用 `allocate_paths`，`name (1).ext` 递增，不覆盖任何文件。
- `overwrite`：复用 clean 文件名。若另一任务正占用相同 final/part，则退化为报错
  「同名文件正被另一个任务使用」，绝不并发写同一路径。提交用同目录 rename 原子替换。
- `ask`：有冲突直接返回 `Conflict`，不创建 .part；UI 展示文件名，提供覆盖/保留两份/取消，
  选择后以明确策略重新提交。无冲突直接 Added。
- 旧 `add_task` 保持默认目录 + `rename`，CLI 与既有测试不变。
- 对最终目标已有普通文件的 `overwrite`，UI 文案明确提示「完成后替换同名文件」。

### 5.2 并发与限速

- 调度器读取 `max_active_tasks` 替代常量；每个新 worker 数 = `min(connection_count(pieces), max_connections)`。
- `RateGate`：基于 `tokio::sync::Mutex<{next: Instant, rate}>` 的预约式令牌桶。`consume(bytes, cancel)`
  在锁内预约 `slot = max(now, next) + bytes/rate`，更新 next 后释放锁再 sleep；取消立即返回。
  直接按字节估算耗时并用 `Instant` 排队，避免浮点累计误差和突发窗口。
- 全局 `Arc<RateGate>` 与每任务 `Arc<RateGate>` 并行 `join!`，有效速率是两者较小值；
  动态改限额时重置对应预约游标。0 表示直接放行。限速在收到网络 chunk 后、写入/计数前生效，
  形成背压；任务暂停/取消可中断等待。
- 每任务限速持久化，通过 `set_task_speed_limit(id, bps)` 可对进行中任务调整。UI 新建任务
  高级项可填单任务限速；设置面板提供全局限速与默认并发。

### 5.3 可靠重试

- 请求级 `DlError::Http { status, retry_after, message }` 区分可重试状态：
  408/425/429/500/502/503/504（其余 5xx 亦重试）；其他 4xx 立即失败。
- 请求级网络错误、可重试 HTTP 状态、无进展停滞，共用一个重试计数；上限 `max_retries`。
  延迟 = `min(base * 2^attempt, 30s)`；服务器给合法 Retry-After（秒或 HTTP-date）时取
  `max(退避, retry_after)`，上限 5 分钟。退避等待可被暂停/取消，不占住命令循环。
- ValidatorRejected 的降级、进度推进后的计数清零、Disk/SegmentMismatch 立即失败保持原语义。
  限速导致的低速不应触发慢连接切换：慢连接检测在启用限速时禁用（或只按未限速前吞吐），
  防止主动限速被误杀。
- 任务级：worker 超过重试上限仍为网络类错误时，若 `auto_resume_network` 且
  `auto_retries < max_retries`，任务进入 `failed` 但记录 `auto_retry_at` 定时器；
  引擎 tick 到点后自动重新入队。等待期间 UI 显示「网络异常，稍后自动重试」。
  用户手动暂停/重试或任务成功时清零自动重试计数；应用重启后失败的自动重试任务可直接重试一次
  （持久化的计数器仍保留上限）。

## 6. 批三：输入、网络与通知

### 6.1 批量、剪贴板和拖放

- 输入改为多行 textarea；`parseDownloadInput(text)` 提取 http/https URL：每行可多个链接，
  支持粘贴带说明文字的内容，剔除尾随 `，。；、）》】` 等标点，去重且保持顺序。
  非 URL 行计入忽略项并提示；纯无效输入给出可读错误。
- 提交时串行调用 add；个别失败不阻止其余，结束后汇总「成功 N，忽略 M，失败 K」及每条错误。
  冲突按 5.1 逐个询问。处理期间禁用提交并显示进度。
- 剪贴板：设置提供「监视剪贴板」开关（默认关）。窗口聚焦/获得焦点时，若剪贴板包含至少一个
  合法链接且与上次处理内容不同，自动填入输入框并显示轻提示，不自动开始下载。
- 拖放：WebView 内拖入文本/链接时用 `text/uri-list` 或 `text/plain` 导入输入框；拖入本地
  `.txt` 文件时由 Tauri 拖放事件读取（限制 1 MiB、UTF-8 有损）并提取链接。目录或二进制文件
  忽略并提示。

### 6.2 应用内代理与请求头

- 设置代理 URL 后重建普通/新连接两个 reqwest Client；支持 http/https/socks5/socks5h
  （启用 reqwest `socks` feature）。空则直连。非法 URL 返回可读错误且不覆盖旧设置。
- 全局 `user_agent`、`cookie`、`request_headers` 应用于探测的 HEAD、Range GET、验证请求及
  下载请求。任务级 `request_headers`（浏览器桥）优先于全局同名头。
- 禁止用户覆盖 `Range`、`If-Range`、`Host`、`Content-Length`、`Connection` 等引擎控制头；
  头名按 HTTP token 校验，值禁止 CR/LF。敏感值不写日志、错误消息不回显。
- 探测签名增加显式 `ProbeOptions`/headers；保留旧的 `probe(client,url)` 供测试/内部默认使用。

### 6.3 系统通知

- 监听引擎广播：仅当任务从非 completed 转为 completed 且开启通知时，通过 Tauri 通知插件
  发送「下载完成」+ 文件名；首次使用请求权限。移除任务不通知，应用重启恢复的历史 completed
  不通知。同一 ID 用 prevStatus 映射去重。用户拒绝权限时在设置里显示不可用，不阻塞下载。

## 7. 批四：生态、托盘、更新与扩展能力

### 7.1 浏览器接管扩展（Chrome/Edge MV3）

- 仓库 `extension/` 提供可直接「加载已解压」的扩展：manifest、service worker（`background.js`）、共享桥接模块（`bridge.js`）与包含连接设置/最近结果的 popup。连接设置放在 popup，不另设选项页。
- 能力：右键链接/视频/音频/图片「使用穿云梭下载」；可选「接管浏览器下载」（默认关）；
  popup 显示连接状态与最近一次发送结果。
- 发送 POST `http://127.0.0.1:<port>/v1/download`，头 `X-Dartline-Token`，JSON：
  `{url, filename?, referer?, cookies?, userAgent?, headers?}`。只接受 http/https；扩展只对 http/https 启用接管，
  blob/data 等交还浏览器。
- 后台桥：Tauri setup 启动回环 HTTP 服务，读取本机设置端口/令牌；仅绑定 127.0.0.1；
  请求体上限 64 KiB、超时、令牌常量时间比较；目标目录/冲突策略用应用默认设置；把
  Referer/Cookie/UA 作为任务级请求头。返回 Added/Conflict/错误 JSON。禁用或端口变化重启生效。
- 设置面板展示端口、令牌（掩码可显示/复制/轮换）与启用状态。令牌只在本机，扩展设置存
  `chrome.storage.local`。

### 7.2 后台托盘、生命周期与自动启动

- 启用 Tauri `tray-icon`：托盘菜单「显示主窗口」「全部暂停」「退出穿云梭」；左键点击托盘
  显示并聚焦窗口。关闭窗口且 `close_to_tray=true` 时拦截关闭并隐藏，下载继续；设为 false
  时正常退出并优雅落盘。托盘退出先调用引擎 shutdown、允许退出标记、再 app.exit(0)。
- macOS Dock 重新打开时显示主窗口。隐藏到托盘不发送完成通知以外的 UI 事件；广播仍由前端监听。
- 自动启动使用 `tauri-plugin-autostart`（可选，默认关），设置切换调用 enable/disable，
  仅影响当前用户登录项。

### 7.3 更新检查

- 后端 `check_for_updates(force)` 经应用代理访问 GitHub
  `releases/latest`（穿云梭仓库），User-Agent 带当前版本；比较语义化版本（major.minor.patch）。
- 返回 `UpdateInfo { current_version, latest_version, has_update, html_url, notes, published_at, checked_with_proxy }`；关于页「检查更新」按钮及可选启动
  后台检查。发现新版本弹出结果并仅允许打开 GitHub Release 页面，需要用户手动下载安装包。
- **不在 v2.0 自动下载并替换二进制**：Tauri updater 需要发布流水线生成签名、公钥与
  `latest.json` endpoint，当前仓库没有签名密钥；伪造或不安全的自更新比不做更糟。设计预留
  `Updater` 适配点，待发布签名配置后接入。检查失败不弹错误轰炸，只在设置中显示原因。

### 7.4 流媒体与其他协议：扩展架构与边界

v2.0 不把 HTTP Range 内核改造成万能协议栈，而是引入能力描述与 provider 协议，保证新协议可插入：

- 引擎实际扩展点为 `DownloadProvider`（`capabilities()` 与 `probe()`）以及 `UrlRoute`。探测阶段先校验 URL、路由协议并读取清单，再把任务交给调度器。`HttpRangeProvider` 路由到现有并行 Range/续传内核；`HlsProvider` 路由到同属引擎的原生顺序写入器，共享设置、限速、取消、暂停与持久化。没有虚构一个每个 provider 各带独立运行时的执行框架。
- v2.0 首个结构化扩展是**原生 HLS（m3u8）最佳努力实现**：读取主列表并选择最高带宽变体；支持静态 VOD 的未加密分片及 `METHOD=AES-128` 整段加密，显式 `IV` 与无 `IV` 时使用媒体序列号推导；支持 `EXT-X-MAP` 初始化段、相对/绝对 URI、PKCS#7 去填充。分片顺序拉取、解密并追加到 `.part`，完成后提交为最终文件；主列表/媒体清单引用的密钥、初始化段和媒体段均使用任务的 Cookie、Referer、UA 与自定义头。
- HLS 明确拒绝 SAMPLE-AES、DRM/未知或缺失 KEYFORMAT、密钥方法未知、缺失 ENDLIST 的直播/事件清单、BYTERANGE、分片不连续或未知关键标签，并在创建任务前返回可操作错误。它不输出损坏或不完整的最终文件。
- HLS 当前不等于字节级断点续传：暂停、重启或取消后清理不完整输出，继续时重新拉取分片；不承诺多连接、DASH 时间轴、直播录制或外部转码。`ffmpeg`、`yt-dlp`、`aria2c` 探测只报告本机可执行文件状态与用途，不自动安装、fork 或调用；DASH、FTP/SFTP、magnet/BitTorrent、站点专用解析未内置，About 页显示原生协议与外部工具边界，不把探测等同于已支持下载。
- 完整 DASH/BitTorrent/SFTP 站点解析属于独立大里程碑（C 级）；它们在计划中有明确验收项和依赖，不在本版本用不安全或玩具实现冒充完成。
- 完整 DASH/BitTorrent/SFTP 站点解析属于独立大里程碑（C 级）；它们在计划中有明确验收项和
  依赖，不在本版本用不安全或玩具实现冒充完成。

## 8. 安全、隐私与失败处理

- 所有新命令都在 Tauri capability allowlist；最小权限。
- 浏览器桥：仅 loopback，令牌比较固定长度；无令牌/错令牌 401，非 POST 405，超大 413；
  不返回 Cookie 或本地路径以外的敏感设置。错误消息不反射请求头原文。
- 自定义请求头/Cookie 会随任务持久化在本机 `tasks.json`，设置中的 Cookie 存在 `settings.json`；
  文档明确告知。UI 密码型输入遮挡 Cookie/令牌。
- HLS 清单、密钥、初始化段与媒体分片都视为用户选定下载目标的一部分，配置的 Cookie/自定义头会发送给清单中引用的全部 URL（含跨源 CDN）；不要对不可信播放列表配置敏感凭据。日志与错误不打印 Cookie 值。
- 覆盖策略只在成功后替换；失败保留原文件与 `.part`。覆盖写入仍受同目录 rename 约束。
- 回收站失败时不从任务列表删除记录，避免「以为删了其实没有」；UI 报错可重试。
- 限速或重试参数非法时设置命令整体拒绝，不部分写入。

## 9. 验收矩阵（摘要）

| ID | 场景 | 验证方式 |
| --- | --- | --- |
| B1-1 | 完成态返回真实路径；打开文件/文件夹；缺失文件明确报错 | Rust 单元/集成；手工桌面冒烟 |
| B1-2 | 全部暂停/继续、重试失败、调整队列顺序 | 引擎集成测试 + UI 冒烟 |
| B1-3 | detach 保留文件与 .part；delete 移回收站或删 .part；失败保留记录 | 引擎集成测试（独立临时目录） |
| B1-4 | 历史筛选、搜索、GB/TB、完成时间 | TS 单元测试 + UI 冒烟 |
| B2-1 | 设置原子持久化/损坏回退；旧 tasks.json 兼容 | Rust 单元 + 序列化测试 |
| B2-2 | 每任务目录；rename/ask/overwrite；活动任务占用保护 | 引擎集成测试 + UI 冒烟 |
| B2-3 | 并发任务/连接数可调；全局限速与单任务限速生效，可暂停取消 | 引擎集成计时测试 |
| B2-4 | 429 Retry-After/5xx/连接错误退避重试；网络失败自动重试可取消 | 集成测试（毫秒级参数） |
| B3-1 | 多行/夹杂文字/标点/去重解析；部分失败汇总 | TS 单元测试 + 手工冒烟 |
| B3-2 | 代理与自定义头/Cookie 经测试服务验证；非法设置被拒绝 | 引擎集成 + Rust 单元 |
| B3-3 | 剪贴板/拖放填充输入；默认关闭监视 | Rust/TS 单元 + 手工冒烟 |
| B3-4 | 完成通知只发一次、不重复历史、权限拒绝不阻塞 | UI/桌面冒烟 + 边界测试 |
| B4-1 | 扩展 manifest/JS 可加载；桥鉴权、限长、URL 校验；请求进入引擎 | JS 语法校验 + 桥集成测试 + 手工加载 |
| B4-2 | 托盘显示/隐藏/退出；关闭到托盘继续下载；自动启动开关 | 桌面冒烟 + 构建验证 |
| B4-3 | 版本比较/更新信息解析；失败降级提示；只打开已知发布页 | Rust 单元/集成 + UI 冒烟 |
| B4-4 | Provider 能力注册与 HLS 最佳努力支持/明确拒绝不支持格式 | 引擎单测 + 本地 HTTP HLS 集成测试；About 页只读状态；文档明示格式与凭据边界 |
| Q-1 | 原有 32 项引擎测试全部通过；新增测试通过；UI 构建、Rust workspace 构建 | `cargo test --workspace`、`npm test`、`npm run build`、`cargo check` |
| Q-2 | 可分发安装包重打、签名/公证与跨平台实机验收 | 发布流程按目标平台执行；本轮完成源码/构建/本地调试运行，不把旧发行包视为最终改动产物 |
