# 穿云梭 Dartline v2 开发计划与验收台账

> 配套设计：[v2 产品设计](../architecture/v2-product-design.md)。状态：`[x]` 已实现并有源码或自动测试证据；`[~]` 已实现，但依赖外部环境或只完成受限验证；`[ ]` 不在本轮源码交付范围。
> 最后更新：2026-12-23。验证命令与结果见第 7 节；计划中的目标能力与最终交付边界不一致处，以第 0、6、7 节为准。

## 0. 交付结论与实施策略

四批需求均已形成“引擎 → 宿主 → UI”的可运行纵切面，并补上首个原生流媒体扩展 HLS。实现顺序为：先扩展引擎模型/设置，再接入桌面命令与界面，最后验证真实下载路径。安全删除、旧任务兼容、默认不限速和原 HTTP Range 调度保留。

本版本的实际范围：

- **A 级核心体验（已交付）**：完成态打开文件/定位目录、真实路径与缺失提示、暂停/继续/重试/全部控制/队列排序/历史清理与安全移除；每任务目录和重名策略、设置持久化、任务/连接并发、全局/任务限速、退避与自动重试；批量链接、剪贴板/拖放、应用内代理与请求头/Cookie、完成通知；MV3 浏览器扩展与本机桥、托盘、自动启动、GitHub 更新检查。
- **B 级结构化扩展（部分交付）**：有可复用的 `DownloadProvider` 探测注册表、`UrlRoute`、外部工具只读探测，以及真正进入引擎的 **原生顺序 HLS 下载（最佳努力）**。不加密分片、AES-128 整段加密（含显式 IV、隐式媒体序列号 IV、EXT-X-MAP 初始化段）受支持。DASH、SAMPLE-AES、DRM、实时播放列表、FTP/SFTP、磁力/BT、站点专用解析没有伪装成已实现。
- **C 级与发布边界**：未实现完整 DASH 时间轴、外部工具自动安装/调度、插件市场；最终改动后没有重新签名或公证分发安装包，本轮以源码、构建产物和本地运行验证为准。

| 阶段 | 范围 | 结果 |
| --- | --- | --- |
| P0 基线与设计 | 基线、设计/计划、依赖边界 | `[x]` 文档与计划落盘，保留原回归用例 |
| P1 引擎模型与设置 | Task 扩展、AppSettings、持久化与原子写 | `[x]` 已实现；旧 JSON 默认字段与设置校验有单测 |
| P2 批 1 任务闭环 | 全部暂停/继续、重试失败、安全删除、完成路径/时间 | `[x]` 引擎与桌面运行验证；回收站实际移入受系统环境限制 |
| P3 批 2 可控下载 | 目录/冲突、并发、令牌桶、Retry-After/自动重试 | `[x]` 已实现；使用本地夹具验证重试、限速与调度 |
| P4 批 3 网络与输入 | 请求头/Cookie/代理、批量/剪贴板/拖放 | `[x]` 代理/头/解析已有测试；剪贴板与 OS 拖放仅桌面手工边界验证 |
| P5 宿主命令与 UI | 设置面板、任务操作、弹窗、主题、通知 | `[x]` TS 单测、类型检查、Vite 构建和调试桌面冒烟 |
| P6 批 4 生态 | 托盘/生命周期、自动启动、更新检查、浏览器桥/扩展 | `[~]` 代码完成；桥有协议/真实下载集成测试；托盘/自动启动/更新联网/真实浏览器加载依赖宿主环境 |
| P7 扩展能力 | Provider 边界、原生 HLS、外部工具状态 | `[x]` 本地 HTTP 集成测试；About 页展示原生与只探测边界 |
| P8 源码验收与交付 | 全量回归、README、台账、最终工作树 | `[x]` 见第 7 节；签名/公证/新安装包重打不在本轮 |

## 1. 引擎任务（已完成）

- [x] `engine/src/settings.rs`：AppSettings 默认值/校验/损坏回退/原子替换；代理、UA、Cookie、头、通知、代理端口与令牌契约。宿主负责随机令牌。
- [x] `engine/src/model.rs`：Task/AppSettings 兼容字段、TaskAddOptions、ConflictPolicy、RemoveMode、AddOutcome、TaskSnapshot；旧任务缺少 v2 字段可加载。
- [x] `engine/src/ratelimit.rs`：RateGate 的预留、取消安全等待、动态速率；Retry-After HTTP-date 解析与退避计算单测。0 表示不限速。
- [x] `engine/src/probe.rs`：HTTP/HTTPS/SOCKS5 显式代理客户端；全局及任务级 UA/Cookie/自定义头贯穿探测与下载；禁止用自定义头覆盖 Range/Host/Content-Length 等控制头。
- [x] `engine/src/engine.rs`：
  - [x] 设置热更新重建客户端并即时生效；persisted settings 与每任务保存目录、重名策略；覆盖成功后才替换，失败保留原件与 `.part`。
  - [x] ask/rename/overwrite；活动任务占用保护；pause_all、resume_all、retry_failed、move_task、set_task_speed_limit、clear_finished、detach/delete 语义。
  - [x] 动态并发/连接上限，稳定队列顺序；暂停让位与完成提升排队任务。
  - [x] 可取消的令牌桶等待与退避重试；429 Retry-After、5xx/网络故障、重试上限与自动重试调度。
  - [x] 完成态最终路径、完成时间、历史截断保留磁盘；移除/清空与删除分离。
- [x] `engine/src/provider.rs`：`DownloadProvider`、`UrlRoute`、`registered_providers()`、`discover_external_tools()`。HTTP Range 为原生多连接、支持校验续传；HLS 为原生单连接顺序、非字节断点续传；外部工具只探测。
- [x] `engine/src/hls.rs`：主/媒体清单解析、最高带宽变体选择、相对/绝对 URL 与 AES-128 密钥获取、显式及隐式 IV、EXT-X-MAP 初始化段、PKCS#7 解密、分片序号/EOF 校验、经过限速/取消/错误映射的顺序落盘合并。
- [x] `engine/tests/hls.rs`：本地真实 HTTP 服务验证 master + MAP + AES-128 + Cookie/自定义头，以及不支持加密/直播在创建任务前拒绝、暂停后重开从头开始且不重复旧分片。
- [x] `engine/src/lib.rs` 导出新增 API；`dfast` CLI 保持可编译。

## 2. 宿主任务（src-tauri）

- [x] Cargo 依赖：Tauri 托盘、dialog、notification、autostart、系统 opener/回收站能力、reqwest/SOCKS、rand、httpdate 等与现有 Tauri 2 对齐。
- [x] 设置命令 get_settings/update_settings/rotate_bridge_token；启动以隔离的内部数据标识加载 settings，缺省下载目录初始化，敏感字段不写日志。
- [x] 任务与窗口命令：add_task/add_task_detailed、pause/resume、remove_task_with_mode、clear_finished、move_task、set_task_speed_limit、pause_all/resume_all/retry_failed_tasks、list_tasks、reveal_task、open_task。
- [x] 文件打开/真实路径/缺失提示；delete 才走回收站，终态记录 detach 保留文件；活动任务回收站失败时保留记录可重试。
- [x] 启动恢复、托盘显示/隐藏、关闭拦截、退出前协调引擎 shutdown、Reopen；自动启动插件与设置同步。原生托盘/自动启动行为受桌面前台与系统策略影响，未做跨平台自动 E2E。
- [x] 完成通知事件由 UI 权限流接入；拒绝权限/插件不可用降级为软件内提示，不阻塞下载。
- [x] `src-tauri/src/bridge.rs`：仅 127.0.0.1；有界 HTTP、常量时间令牌、CORS/OPTIONS、JSON 响应、端口重启、错误不反射 Cookie/头原文；请求进入真实引擎。
- [x] 更新检查 `check_for_updates`：走已配置代理请求 GitHub latest release、20s 超时、语义版本比较、校验仓库发布 URL；只打开已知 GitHub 地址，不做静默自动安装。
- [x] 能力状态命令 `list_provider_capabilities` / `list_external_tools`，向 UI 暴露真实协议边界与工具探测，不执行外部程序。

## 3. UI 任务（vanilla TS + Vite）

- [x] `progress.ts` / `tasks.ts`：GB/TB、速度、ETA、完成时间、多链接提取去重、请求头解析校验、筛选排序聚合、状态按钮、断点提示保持原有用例。
- [x] 布局：侧栏筛选/搜索/排序、顶部实时速度与新建入口、任务列表/分片图、批量导入、设置面板、桥接页、确认/限速弹窗、toast、更新与扩展能力区。
- [x] 任务行：状态与真实最终路径/缺失提示、完成态打开/定位、暂停/继续/重试、上移下移、限速、移除或删除确认；全部暂停/继续/重试失败/清理已完成。
- [x] 设置：目录选择、冲突策略、并发/连接、限速、重试、代理、UA/Cookie/自定义头、通知/自动启动/主题等保存、错误不丢输入、令牌复制/遮挡/轮换。
- [x] 冲突询问与保留两者/覆盖/取消；批量添加汇总、部分失败可见、活动任务删除二次确认、空状态与筛选统计。
- [x] 剪贴板监视默认关闭、聚焦读取、上次值去重；DOM 拖放文本/链接；Tauri 原生文件拖放接入。实际系统剪贴板/拖放属于桌面手工验证范围。
- [x] 完成通知权限请求、状态从非完成到完成的去重、浏览器预览降级不崩。
- [x] 关于页：GitHub 更新检查与已知发布页打开；协议/外部工具面板显示原生 HLS 与 ffmpeg/yt-dlp/aria2c 只探测边界。
- [x] `main.ts` HLS 任务进度改用已完成分片数，暂停态明示继续会重新拉取，不误报支持字节续传或多连接。

## 4. 浏览器扩展（extension/）

- [x] `manifest.json`、`background.js`、`bridge.js`、`popup.html/popup.js/popup.css`、icons：Chrome/Edge MV3；桥接设置与状态集中在 popup。
- [x] 上下文菜单/弹窗/链接与媒体接管；仅向回环桥发送带令牌请求；令牌与端口保存在扩展自己的 storage；不向网页注入脚本，不读取无关浏览历史。
- [~] Chrome/Edge 真实“加载已解压扩展”及商店分发依赖用户桌面浏览器；本轮自动化只做 manifest 与脚本语法校验。Firefox 不支持承诺。

## 5. 测试计划与执行状态

| 用例/命令 | 验收目的 | 状态 |
| --- | --- | --- |
| `cargo test --manifest-path engine/Cargo.toml` | 原 HTTP Range/续传/分片/队列回归 + 新增设置/模型/限速/重试/probe/HLS | `[x]` 见第 7 节实跑结果 |
| `cargo test --manifest-path src-tauri/Cargo.toml` | 宿主编译 + 桥鉴权/错误码/请求头透传/真实下载 | `[x]` 3 项 bridge 集成通过 |
| `node --test ui/src/*.test.ts` | 前端纯函数与新增 HLS/更新/边界解析 | `[x]` 见第 7 节 |
| `cd ui && npm run build` | TypeScript/Vite 生产资源 | `[x]` 见第 7 节 |
| `node --check extension/*.js` + manifest/JSON 解析 | 扩展可加载的静态下限 | `[x]` 见第 7 节 |
| 调试桌面运行 | 启动、导航、任务导入/完成、关于页能力面板、桥状态 | `[x]` macOS 本地隔离环境冒烟；环境/结果见第 7 节 |
| 系统托盘/自启/回收站/通知权限/真实浏览器 | 依赖 OS 会话、文件系统与用户授权 | `[~]` 代码与编译已验证，部分交互只做过受限验证；不宣称跨平台 E2E |
| 签名、公证、重新打包发布 | 分发供应链 | `[ ]` 不是本轮源码验收阻塞项；旧安装包不等于含最终改动的产物 |

## 6. 依赖与残余风险

| 项目 | 实际缓解/边界 |
| --- | --- |
| 新增 crate/原生依赖需联网 | 已解析进 `Cargo.lock`；本轮无新系统级安装；代理能力用 reqwest socks feature |
| 限速影响原吞吐或停滞检测 | 默认 0 绕过等待路径；限速/退避有确定性单测与短时限本地夹具；不宣称公网性能基准 |
| 重试等待导致慢测/循环 | 注入毫秒级退避、次数上限、可取消、暂停清计时；手动暂停不触发自动重试 |
| 动态分片与文件落盘竞态 | 空闲连接切割 Range 尾部时，分片边界、进度与文件位置在同一个状态锁临界区提交；防止旧连接越过新边界覆盖尾部。高负载下曾复现，修复后整套 Range 用例连续 6 轮通过 |
| 旧任务兼容 | serde 默认字段 + 旧 JSON/续传回归；内部数据目录名不改 |
| 托盘/通知/自启/回收站系统差异 | 仅 macOS 为本机验证平台；失败回报 UI 或不阻塞下载；Windows/Linux 需对应平台实机验收 |
| 真实浏览器加载 | MV3 清单与 JS 语法可自动验证；浏览器权限、右键菜单与站点兼容性需要手动加载及目标浏览器版本验证 |
| HLS 安全与完整性 | 仅支持静态 VOD 的未加密或 AES-128 整段格式，主列表选择最高带宽；拒绝 SAMPLE-AES/DRM、无 ENDLIST、未知 KEYFORMAT、缺失 MAP/KEY/IV 等；Cookie/自定义头应用于播放列表及其引用的全部子资源，使用不可信播放列表时不应配置敏感凭据 |
| HLS 断点续传 | 顺序最终拼接落盘，不是原生分片持久化；暂停/重启/取消后重新拉取分片并清理不完整输出，进度不是已保留字节数 |
| 外部协议 | DASH/FTP/SFTP/BT/站点解析不在已支持列表；ffmpeg/yt-dlp/aria2c 只读探测并显示状态，不自动下载安装、不 fork、不承诺转封装 |
| 更新检查 | 依赖 GitHub 可达性或用户代理；检查失败只提示；无静默更新或签名安装器 |
| 发布产物 | 源码与 debug 冒烟通过不等于已签名/公证的跨平台发行包；发布前须在目标平台重打并验证 |

## 7. 验证记录（2026-12-23，本机 macOS）

以下结果来自最终源码（含动态分片并发修复）的实际运行；临时服务器、隔离配置目录和验证二进制在验收后清理。

- **Rust 格式与全工作区回归**：`cargo fmt --all -- --check` 通过；`cargo test --workspace` 通过，共 51 个测试：宿主 3、引擎库 22、Range 集成 18、HLS 集成 3、probe 集成 5（doc-test 0）。最初整套运行时 `ranged_eight_mib_matches_hash` 在高负载下间歇失败；根因是空闲连接动态切分在途 Range 时旧连接仍按旧边界落盘，造成原片越过新尾边界并与新片重叠。修复后 18 项 Range 集成测试连续 6 轮全部通过（108 次），再跑完整工作区通过。
- **前端**：`node --test ui/src/*.test.ts` 11/11 通过；对 `ui/src/main.ts` 运行 `tsc --noEmit --skipLibCheck` 类型检查通过；`cd ui && npm run build` 通过，生产资源约 JS 59.83 kB、CSS 34.43 kB。
- **扩展**：全部 `extension/*.js` 通过 `node --check`；`manifest.json` 可解析为 MV3，后台 worker、图标与 popup 引用文件存在。真实 Chrome/Edge 加载、浏览器右键菜单与商店发布仍需桌面浏览器人工验收，不等同于已上架。
- **最终调试二进制与真实 IPC/桥接冒烟**：用修复后的源码重新 `cargo build --manifest-path src-tauri/Cargo.toml`，在隔离 `HOME` 和下载目录启动 `target/debug/download-fast`。无令牌 `GET /v1/status` 返回 401 且不泄露令牌；带令牌返回 200、版本 1.1.0。经本地回环桥 `POST /v1/download` 导入下载任务，`/v1/status` 任务数从 0 变 1；本地夹具收到的 HEAD/GET 均带有指定 Cookie、User-Agent、Referer 与自定义头，落盘 8192 字节、SHA-256 与预期一致，任务持久化为 `completed` 且无错误。该验证覆盖真实运行中二进制、桥协议、引擎与落盘，不是仅编译或模拟返回值。
- **未冒烟的系统交互**：本环境 Computer Use 未获得桌面辅助功能/屏幕录制授权，不能以截图或点击声称完成了托盘菜单、通知中心、系统文件打开、回收站、自启、真实浏览器接管等 OS/浏览器交互的手工 E2E；这些路径通过可执行代码、编译、单元/集成测试和静态边界说明交付，需在目标设备做发布前人工验收。
- **产物边界**：以上验证是开发构建与本地夹具，不生成或宣称已签名、公证、跨平台发行包。
