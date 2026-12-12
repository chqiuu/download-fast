# dfast CLI

`dfast` 是 download-fast 的命令行入口，复用 engine 的并行分片下载能力，适合脚本和终端使用。

## 构建

```bash
cargo build --release -p engine --bin dfast
# 产物: target/release/dfast
```

安装到 PATH：

```bash
cp target/release/dfast /opt/homebrew/bin/dfast
```

## 用法

```bash
# 下载单个或多个文件到默认目录 (~/Downloads)
dfast <URL> [URL...]

# 指定下载目录
dfast --dir /path/to/dir <URL> [URL...]

# 查看任务记录
dfast --list

# 帮助
dfast --help
```

## 示例

```bash
# 从 HF 镜像下载模型
dfast --dir ~/Data/models \
  "https://hf-mirror.com/mradermacher/Qwen3-VL-8B-Instruct-Uncensored-V2-GGUF/resolve/main/Qwen3-VL-8B-Instruct-Uncensored-V2.Q4_K_M.gguf" \
  "https://hf-mirror.com/mradermacher/Qwen3-VL-8B-Instruct-Uncensored-V2-GGUF/resolve/main/Qwen3-VL-8B-Instruct-Uncensored-V2.mmproj-f16.gguf"
```

输出：

```
下载目录: /Users/dou/Data/models
已添加: Qwen3-VL-8B-Instruct-Uncensored-V2.Q4_K_M.gguf -> https://...
[3s] ...Q4_K_M.gguf 12% (18.5 MB/s) ...
✅ 完成: /Users/dou/Data/models/Qwen3-VL-8B-Instruct-Uncensored-V2.Q4_K_M.gguf (5.0 GB)
耗时 312.4s
```

## 特性

- 并行分片下载（引擎上限 32 连接 / 256 分片）
- 中断可续传（状态保存在 `<下载目录>/.dfast-state.json`）
- 无代理依赖，配合国内镜像（hf-mirror.com）使用最佳
- 退出码：0 全部成功 / 1 有失败 / 2 参数错误
