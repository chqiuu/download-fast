# download-fast

一个高性能并行下载工具，提供**桌面 GUI** 和**命令行 CLI（dfast）**两种用法。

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
| Windows | `download-fast_<版本>_x64-setup.exe` | NSIS 安装包，双击安装，推荐 |
| Windows | `download-fast_<版本>_x64_en-US.msi` | MSI 安装包，适合批量部署 |
| macOS | `download-fast.app` | 应用包 |

Windows 版需要 Windows 10 1803 及以上，并依赖系统自带的 WebView2 运行时（Win11 与多数已更新的 Win10 已内置）。安装包未做代码签名，首次运行若被 SmartScreen 拦截，点「更多信息」→「仍要运行」即可。

- 粘贴链接 → 进入任务列表
- 进度条 + 分片地图，可以看到每块分片的状态
- 暂停 / 继续 / 删除
- 默认下载到系统「下载」文件夹

### 从源码构建

```bash
npm install --prefix ui && npx --prefix ui tauri build
# 产物: target/release/bundle/（Windows: msi 与 nsis；macOS: macos/download-fast.app）
```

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
download-fast/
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

## 📄 License

见 [LICENSE](LICENSE)
