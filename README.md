# download-fast

一个高性能并行下载工具。粘贴 HTTP/HTTPS 直链即可下载，在支持分段的服务器上用多条连接并行下载大文件。支持暂停、继续、删除；关掉再打开会自动续传上次未完成的任务，手动暂停的任务保持暂停。

同时提供 **桌面 GUI** 和 **命令行 CLI（dfast）** 两种用法。

---

## ✨ 特性

- **多连接并行分片** — 最多 32 条连接、256 个分片，边下边切分空闲连接
- **断点续传** — 状态保存在下载目录的 `.dfast-state.json`，重启后自动恢复
- **大文件友好** — 单文件实测 20+ MB/s（配合国内镜像）
- **HTTP/2 + rustls** — 无 OpenSSL 依赖，跨平台
- **GUI + CLI** — 桌面窗口操作，或终端脚本调用

---

## 🖥 桌面 GUI

从 [Releases](https://github.com/chqiuu/download-fast/releases) 下载 `download-fast.app`，打开后粘贴链接即可。

- 任务列表显示进度、速度和剩余时间
- 支持暂停 / 继续 / 删除
- 默认下载目录：系统「下载」文件夹

### 从源码构建

```bash
cargo tauri build
# 产物: target/release/bundle/macos/download-fast.app
```

---

## ⌨️ 命令行 CLI（dfast）

### 构建与安装

```bash
cargo build --release -p engine --bin dfast
cp target/release/dfast /usr/local/bin/dfast   # 或 /opt/homebrew/bin
```

### 用法

```bash
dfast <URL> [URL...]              # 下载到 ~/Downloads
dfast --dir /path/to/dir <URL>    # 指定下载目录
dfast --list                      # 查看任务记录
dfast --help                      # 帮助
```

### 示例

```bash
# 下载单个文件
dfast "https://example.com/big-file.zip"

# 批量下载到指定目录
dfast --dir ~/Data/models \
  "https://hf-mirror.com/xxx/model-Q4_K_M.gguf" \
  "https://hf-mirror.com/xxx/mmproj-f16.gguf"
```

### 输出示例

```
下载目录: /Users/dou/Data/models
已添加: model-Q4_K_M.gguf -> https://hf-mirror.com/...
[3s] model-Q4_K_M.gguf 12% (18.5 MB/s)
[6s] model-Q4_K_M.gguf 25% (21.2 MB/s)
✅ 完成: /Users/dou/Data/models/model-Q4_K_M.gguf (5.0 GB)
耗时 312.4s
```

### 退出码

| 码 | 含义 |
|----|------|
| 0 | 全部成功 |
| 1 | 有任务失败 |
| 2 | 参数错误 |

---

## 🌏 国内用户建议

Hugging Face 等国外站直连较慢，推荐使用国内镜像 `hf-mirror.com`：

```bash
dfast --dir ~/Data/models \
  "https://hf-mirror.com/<org>/<repo>/resolve/main/<file>.gguf"
```

下载工具本身不内置代理，走镜像或系统级代理均可。

---

## 📁 项目结构

```
download-fast/
├── engine/          # 下载引擎（Rust 库）
│   └── src/
│       ├── engine.rs   # 任务调度、分片、任务状态
│       ├── probe.rs    # HEAD 探测、分段支持检测
│       ├── store.rs    # 任务持久化（续传）
│       └── bin/
│           └── dfast.rs  # CLI 入口
├── src-tauri/       # Tauri 桌面应用
└── ui/              # 前端界面
```

---

## 📄 License

见 [LICENSE](LICENSE)
