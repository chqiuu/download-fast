fn main() {
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "add_task",
            "pause_task",
            "resume_task",
            "remove_task",
            "list_tasks",
        ]),
    ))
    .expect("failed to run tauri-build");
}
