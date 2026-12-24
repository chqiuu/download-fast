# 穿云梭 Dartline

**穿云梭**（英文名 **Dartline**，仓库代号 `download-fast`）是一个高性能并行下载工具，提供**桌面 GUI** 和**命令行 CLI（dfast）**两种用法。

名字取自「梭子穿云」：文件被切成许多分片，几十条连接像飞镖一样急射穿行，各自补上自己那一段，最后织成完整的一匹布。中文名取「梭」的穿行织合之意，英文名取「Dart」的破空疾速之意，说的是同一件事。

粘贴 HTTP/HTTPS 直链即可开始下载。在支持 `Range` 分段的服务器上，引擎会把文件切成多个分片，用多条连接并行下载；不支持分段的服务器自动退化为单连接下载。

---

## ✨ 核心能力

### 智能分片
- 下载前先探测：文件大小、是否支持分段、服务器返回的文件名
- **分段能力以实际 `GET Range` 的 206 响应为准**，不轻信 `HEAD` 的声明
- 支持分段时按 4 MiB 起切分片，最多 256 个分片
- 连接数上限 32，在途分段剩余超过 1 MiB 就允许空闲连接切走一半，任务尾声也能并行
- 服务器不支持分段 → 自动退回单连接，不会白跑一趟

### 续传校验
- 自动挑一个真正可用的 `If-Range` 校验器（ETag / Last-Modified），挑不到就不发
- 有些带缓存代理的服务器对 `HEAD` 与 `GET` 返回不同 `ETag`，此时不会误判成「文件已变化」
- 服务器中途开始拒绝校验器时会自动降级重试，不用重新下载

### 断点续传
- 任务状态实时写入下载目录的 `.dfast-state.json`
- 意外退出/关机后重开，**正在下载的任务自动继续**
- **手动暂停的任务保持暂停**，不会被自动拉起

### 并发调度
- 默认同时最多 2 个任务在跑，可在设置中调整为 1–16 个，其余排队
- 任务完成后空出的名额自动交给下一个排队任务
- 删除正在跑的任务，同样会让出名额
- 支持全局限速、单任务限速、暂停/继续全部任务与一键重试失败任务
- 临时网络错误按指数退避自动重试；手动暂停不会触发自动重试

### 网络与请求定制
- 支持显式 HTTP / HTTPS / SOCKS5 代理，支持空的 User-Agent（沿用引擎默认值）
- 支持设置全局 Cookie、User-Agent 与自定义请求头；任务可携带自己的 Cookie、Referer、User-Agent 等请求头
- 引擎保留 Range、Host、Content-Length 等关键请求头，避免用户自定义值破坏分段或续传

### 可靠性
- 速度按最近一秒的增量计算，不会因为卡顿显示假速度
- 分段响应异常时拒绝该任务，避免写出损坏文件
- 单连接被限速时主动换连接重试，不会死磕一条慢连接拖住整个任务
- 迟到的暂停/继续回复不会覆盖已经到达的终态
- 任务记录损坏时保留备份，不会静默丢任务
- 只接受 HTTP / HTTPS 链接，其他协议直接拒绝
- 文件名自动清理非法字符，重名自动避让

### v2：任务闭环、控制与扩展

- **任务闭环**：每任务保存目录与文件名；完成后展示真实落盘路径，可打开文件或定位文件夹，文件缺失时明确提示；支持失败重试、全部暂停/继续、失败任务批量重排、上移/下移、清理已完成记录，以及“仅移除记录 / 移入回收站”分开的移除语义。
- **可控且可靠**：同名 `询问 / 保留两者 / 覆盖`；设置面板调整并发任务数（1–16）与每任务连接数（1–32）；全局令牌桶与单任务限速；429 `Retry-After`、瞬时网络/服务端错误指数退避与可取消的自动重试。设置原子保存在本机，旧任务无需重建。
- **批量与网络**：一次粘贴多行链接、剪贴板监听（默认关闭）与拖放；设置可配 HTTP/HTTPS/SOCKS5 代理、全局/任务 Cookie、Referer、User-Agent 与自定义头；完成后可发系统通知。
- **桌面与浏览器接管**：MV3 Chrome/Edge 扩展经仅回环的本机令牌桥把链接、当前页、图片、音视频交给穿云梭；主窗口可关到托盘继续下载，可选开机启动；关于页检查 GitHub Release，只打开已验证的仓库发布页，不做静默自动更新。
- **原生扩展能力**：内置 **HLS（m3u8）最佳努力下载**，最高带宽变体、`EXT-X-MAP`、未加密或 AES-128 整段加密（显式 IV / 媒体序列号 IV）、顺序拉取合并；暂停 HLS 后继续会从头重拉，不宣称分片断点续传。DASH、直播、SAMPLE-AES、DRM、FTP/SFTP、磁力/BT 与站点解析不在内置范围。
- **外部工具只读探测**：关于页的“扩展能力与边界”列出原生协议以及本机是否检测到 `ffmpeg`、`yt-dlp`、`aria2c`。这些工具不会被自动安装、fork 或执行；检测到也不代表未内置协议已可用。

> 安全提示：HLS 清单内的密钥、初始化段与分片都被视为下载目标的子请求，配置的 Cookie/自定义请求头会发送给清单引用的 URL（包括跨源 CDN）。不要对不可信播放列表配置敏感凭据。浏览器扩展可在真实 Chrome/Edge 中手动加载；Firefox、Windows/Linux 的托盘/通知/回收站行为未在本轮 macOS 实机上验证。详细设计与验收见 [v2 产品设计](docs/architecture/v2-product-design.md) 与 [开发计划及台账](docs/plans/v2-implementation-plan.md)。

---

## 🖥 桌面 GUI

从 [Releases](https://github.com/chqiuu/download-fast/releases) 下载对应平台的安装包：

| 平台 | 文件 | 说明 |
|------|------|------|
| Windows | `Dartline_<版本>_x64-setup.exe` | NSIS 安装包，双击安装，推荐 |
| Windows | `Dartline_<版本>_x64_en-US.msi` | MSI 安装包，适合批量部署 |
| macOS | `穿云梭.app` | 应用包 |

Windows 安装包使用英文文件名和英文安装界面，默认安装到英文目录 `C:\Program Files\Dartline`（MSI），避免中文安装路径导致路径识别问题。应用内界面保留中文。

Windows 版需要 Windows 10 1803 及以上，并依赖系统自带的 WebView2 运行时（Win11 与多数已更新的 Win10 已内置）。安装包未做代码签名，首次运行若被 SmartScreen 拦截，点「更多信息」→「仍要运行」即可。

- 粘贴或拖入链接 → 进入任务列表；支持一次添加多个链接、选择保存目录、备注、计划开始时间和完成后打开文件
- 总览仪表盘：实时总速度、运行/排队/暂停/失败/完成数量、累计完成大小
- 任务进度条 + 分片地图，可以看到每块分片的状态；显示实时速度、剩余大小与 ETA
- 支持按状态筛选、搜索、排序，以及暂停 / 继续 / 重试 / 删除（可选同时删除已下载文件）
- 可配置同时下载数、单任务连接数、全局与单任务限速、代理、User-Agent、Cookie、自定义请求头、重名策略、主题与历史记录数量
- 剪贴板监听（默认关闭，主动开启后才读取剪贴板中的链接）
- 系统托盘与完成通知；关闭主窗口时可驻留托盘
- 检查 GitHub Release 更新，发现新版本后打开下载页面
- 「浏览器接管」页：本机桥接服务开关、端口、访问令牌管理，并可打开随应用分发的浏览器扩展目录
- 默认下载到系统「下载」文件夹

### 浏览器接管（Chrome / Edge）

桌面端「浏览器接管」页默认开启本机桥接，仅监听 `127.0.0.1:17860`，所有 `/v1/*` 请求必须携带页面显示的访问令牌。

1. 在 Chrome 或 Edge 打开 `chrome://extensions` / `edge://extensions`，开启「开发者模式」并选择「加载已解压的扩展程序」。
2. 选择桌面端「浏览器接管」页「打开扩展目录」对应的 `extension/` 文件夹（安装包内同样附带该目录）。
3. 在扩展弹窗的「桥接连接设置」中填入桌面端显示的端口与令牌，点击「检查连接」。
4. 之后可粘贴链接、选择当前页面、点击扩展按钮发送，或在网页链接 / 图片 / 音视频上右键选择「使用穿云梭下载」。

安全边界：桥接只绑定回环地址；令牌保存在浏览器本地扩展存储中，不写入网页；扩展只获得 `contextMenus`、`storage`、`activeTab`、`clipboardRead` 与本地回环 `host_permissions`，不向网页注入脚本。Firefox 尚未作为受支持目标验证。

### 从源码构建

```bash
npm install --prefix ui && npx --prefix ui tauri build
# 产物: target/release/bundle/（Windows: msi 与 nsis；macOS: macos/穿云梭.app）
```

#### 构建时遇到 `LNK1104: 无法打开文件 ...zerofrom_derive-*.dll`

这是杀毒软件（实测为 360 杀毒）误拦了 Rust 过程宏在构建目录 `deps/` 下生成的同名 dll。特征是：

- 该文件并不存在，但任何进程都无法在该路径创建它
- 换个文件名（哪怕只改一个字符）立刻就能创建
- 在新建的空目录里用同样的文件名也能创建

也就是说，杀毒软件是按「目录 + 精确文件名」拦截的，一旦某个构建目录被它标记，清理残留文件也没用，必须换目录或加白名单。

推荐处理方式，按优先级：

```bash
# 1. 把整个项目目录加入杀毒软件的白名单（一劳永逸，推荐）
# 2. 换一个全新的构建目录（注意：被标记过的旧目录无效）
set CARGO_TARGET_DIR=D:\MyWorks\df-build
npx --prefix ui tauri build
# 3. 临时退出杀毒软件后构建
```

这不是代码问题，清理 `target/` 或原地重试都无效。

如果换目录后遇到 `error[E0463]: can't find crate for ...`（例如 `dom_query`），那是杀毒软件在编译途中锁住了刚产出的 rlib。确认该 rlib 已经存在于 `deps/` 下后，**直接再跑一次构建**即可，已编译的依赖会被复用。

### 图标

`ui/app-icon.png` 是 1024×1024 的图标母版。改图标时把新图存成 `doc/icon-original.png`，再执行：

```bash
python tools/make-icon.py                    # 去白边、居中、切圆角，输出 ui/app-icon.png
npx --prefix ui tauri icon ui/app-icon.png   # 生成 icons/ 下各平台尺寸与 ico/icns
```

`tools/make-icon.py` 依赖 `pillow` 和 `numpy`。

---

## ⌨️ 命令行 CLI（dfast）

同一个引擎的命令行入口，适合脚本、批处理、远程环境。

### 构建与安装

```bash
cargo build --release -p engine --bin dfast
cp target/release/dfast /usr/local/bin/dfast   # 或 /opt/homebrew/bin
```

### 用法

```bash
dfast <URL> [URL...]              # 下载到 ~/Downloads
dfast --dir /path/to/dir <URL>    # 指定下载目录
dfast --list                      # 查看状态文件内容
dfast --help                      # 帮助
```

支持一次传多个 URL，按顺序加入队列并行调度。

### 示例

```bash
# 单个文件
dfast "https://example.com/big-file.zip"

# 多个文件 + 指定目录
dfast --dir ~/Downloads \
  "https://example.com/a.iso" \
  "https://example.com/b.iso"

# 放到脚本里判断结果
if dfast "https://example.com/file.bin"; then
  echo "下载成功"
else
  echo "失败，退出码 $?"
fi
```

### 输出

```
下载目录: /Users/dou/Downloads
已添加: big-file.zip -> https://example.com/big-file.zip
[1s] big-file.zip 3% (29.4 MB/s)
[3s] big-file.zip 13% (18.5 MB/s)
[6s] big-file.zip 25% (21.2 MB/s)
✅ 完成: /Users/dou/Downloads/big-file.zip (5.0 GB)
耗时 312.4s
```

进度输出到 stderr，最终结果输出到 stdout，方便脚本分流处理。

### 退出码

| 码 | 含义 |
|----|------|
| 0 | 全部成功 |
| 1 | 有任务失败 |
| 2 | 参数错误 |

---

## 📌 使用建议

- **前提是服务器支持分段**（`Accept-Ranges: bytes`）。多数对象存储、CDN、镜像站都支持；部分动态接口不支持，会退化单连接。
- 走**就近的镜像或 CDN** 通常更快，工具本身不绑定任何特定站点。
- 大文件建议直接用 CLI 在后台跑，比 GUI 更适合长时间任务。
- 不想被同时下载的任务占满带宽，可以让排在后面的任务排队（引擎默认最多 2 个并发）。

---

## 📁 项目结构

```
download-fast/          # 仓库名与英文代号保持不变
├── engine/              # 下载引擎（Rust 库，可独立复用）
│   └── src/
│       ├── engine.rs    # 任务调度、分片分配、并发控制
│       ├── settings.rs  # 用户设置、请求头合并、代理校验
│       ├── ratelimit.rs # 令牌桶限速、Retry-After 与指数退避
│       ├── probe.rs     # HEAD/GET 探测、分段支持判定、带代理客户端
│       ├── provider.rs  # 原生协议能力表、URL 路由、外部工具只读探测
│       ├── hls.rs       # HLS 清单、AES-128 分片顺序下载与合并
│       ├── store.rs     # 任务持久化与续传恢复
│       ├── model.rs     # 任务/分片数据结构
│       ├── filename.rs  # 文件名清理与重名避让
│       ├── urlcheck.rs  # URL 协议校验
│       └── bin/
│           └── dfast.rs # CLI 入口
├── src-tauri/           # Tauri 桌面应用（窗口、托盘、IPC、本机桥接）
│   └── src/
│       ├── lib.rs       # 桌面宿主、设置/任务命令、剪贴板与更新检查
│       └── bridge.rs    # 回环 HTTP/JSON 桥接服务与令牌鉴权
├── extension/           # Chrome / Edge Manifest V3 浏览器扩展
└── ui/                  # 前端界面（TypeScript + Vite，无运行时框架依赖）
    └── src/tasks.ts     # 筛选、排序、统计、ETA、链接与请求头解析等纯函数及测试
```

### 测试

```bash
cargo test --manifest-path engine/Cargo.toml   # 引擎单元与本地 HTTP 集成测试
cargo test --manifest-path src-tauri/Cargo.toml bridge::tests  # 宿主桥协议、鉴权、头转发与真实下载
node --test ui/src/*.test.ts                   # 前端纯函数测试（Node 22+ 类型擦除）
node tools/check-acl.mjs                       # 检查 Tauri 命令、AppManifest 与窗口 ACL 权限一致
cd ui && npm run build                         # 构建前端静态资源（Vite）
for file in extension/*.js; do node --check "$file"; done
```

最终实测命令与结果、以及桌面环境下受限验收项，记录在 [开发计划及验证台账](docs/plans/v2-implementation-plan.md)；设计约束见 [v2 产品设计](docs/architecture/v2-product-design.md)。

---

## 🏷 关于名字

产品中文名是**穿云梭**，英文名是 **Dartline**。

中文名取自「梭子穿云」：文件被切成许多分片，几十条连接像梭子一样来回穿行，各自补上自己那一段，最后织成完整的一匹布。英文名取自 `dart`（飞镖、疾射）与 `line`（连接线）：多条连接像飞镖一样射出去，各自取回一段。两个名字说的是同一件事，一个偏「织合」，一个偏「疾速」。

以下标识**有意保持英文或原名**，改动会带来实际问题：

| 标识 | 值 | 为什么不动 |
|------|-----|-----------|
| 仓库名 / 内部代号 | `download-fast` | 已有的 Releases 链接、克隆地址、文档引用都指向它 |
| 主程序二进制 | `download-fast.exe` | 由 `mainBinaryName` 固定。Cargo 包名不能含非 ASCII 字符，且改名会让升级安装找不到旧文件 |
| CLI 命令 | `dfast` | 已装到用户 PATH 里的命令，改名会让现有脚本全部失效 |
| 数据目录 | `<应用数据>/download-fast/` | 改名会让老用户的 `tasks.json` 变成孤儿文件，续传任务全部丢失 |
| 应用标识 | `com.download-fast.app` | 系统据此识别「这是同一个应用」，改名等于换一个应用 |

只有**面向用户显示的名字**改成了中文：窗口标题、界面标题、安装包文件名、开始菜单与桌面快捷方式。

---

## 📄 License

见 [LICENSE](LICENSE)
