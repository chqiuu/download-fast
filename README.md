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
- 同时最多 2 个任务在跑，其余排队
- 任务完成后空出的名额自动交给下一个排队任务
- 删除正在跑的任务，同样会让出名额

### 可靠性
- 速度按最近一秒的增量计算，不会因为卡顿显示假速度
- 分段响应异常时拒绝该任务，避免写出损坏文件
- 单连接被限速时主动换连接重试，不会死磕一条慢连接拖住整个任务
- 迟到的暂停/继续回复不会覆盖已经到达的终态
- 任务记录损坏时保留备份，不会静默丢任务
- 只接受 HTTP / HTTPS 链接，其他协议直接拒绝
- 文件名自动清理非法字符，重名自动避让

---

## 🖥 桌面 GUI

从 [Releases](https://github.com/chqiuu/download-fast/releases) 下载对应平台的安装包：

| 平台 | 文件 | 说明 |
|------|------|------|
| Windows | `穿云梭_<版本>_x64-setup.exe` | NSIS 安装包，双击安装，推荐 |
| Windows | `穿云梭_<版本>_x64_zh-CN.msi` | MSI 安装包，适合批量部署 |
| macOS | `穿云梭.app` | 应用包 |

Windows 版需要 Windows 10 1803 及以上，并依赖系统自带的 WebView2 运行时（Win11 与多数已更新的 Win10 已内置）。安装包未做代码签名，首次运行若被 SmartScreen 拦截，点「更多信息」→「仍要运行」即可。

- 粘贴链接 → 进入任务列表
- 进度条 + 分片地图，可以看到每块分片的状态
- 暂停 / 继续 / 删除
- 默认下载到系统「下载」文件夹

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
│       ├── probe.rs     # HEAD 探测、分段支持判定
│       ├── store.rs     # 任务持久化与续传恢复
│       ├── model.rs     # 任务/分片数据结构
│       ├── filename.rs  # 文件名清理与重名避让
│       ├── urlcheck.rs  # URL 协议校验
│       └── bin/
│           └── dfast.rs # CLI 入口
├── src-tauri/           # Tauri 桌面应用（窗口、IPC）
└── ui/                  # 前端界面（TypeScript + Vite）
```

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
