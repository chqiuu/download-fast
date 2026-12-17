// Windows 下以 GUI 子系统编译，避免启动时弹出控制台窗口。
// 保留 debug 构建的控制台，便于查看日志。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    download_fast_lib::run();
}
