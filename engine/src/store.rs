use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::model::Task;

pub fn load_tasks(path: &Path) -> Result<Vec<Task>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(tasks) => Ok(tasks),
        Err(_) => {
            let mut backup = path.to_path_buf();
            backup.set_extension("json.bak");
            fs::rename(path, backup).map_err(|err| err.to_string())?;
            Ok(Vec::new())
        }
    }
}

pub fn save_tasks(path: &Path, tasks: &[Task]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        }
    }
    let tmp = path.with_file_name("tasks.json.tmp");
    let json = serde_json::to_vec(tasks).map_err(|err| err.to_string())?;
    fs::write(&tmp, json).map_err(|err| err.to_string())?;
    fs::rename(&tmp, path).map_err(|err| err.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Piece, Task, TaskStatus, Validator};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch() -> std::path::PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("download-fast-store-{n}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample() -> Task {
        Task {
            id: "id-1".into(),
            url: "https://example.com/a.bin".into(),
            filename: "a.bin".into(),
            part_path: "/tmp/a.bin.part".into(),
            final_path: "/tmp/a.bin".into(),
            status: TaskStatus::Running,
            error: None,
            total_bytes: Some(10),
            validator: Validator::Etag("\"abc\"".into()),
            created_at_ms: 1,
            pieces: vec![Piece {
                start: 0,
                end: Some(10),
                received: 4,
            }],
            accept_ranges: Some(true),
            completed_at_ms: None,
            speed_limit_bps: 0,
            request_headers: Default::default(),
            auto_retries: 0,
            last_failure_retryable: false,
            auto_retry_at_ms: None,
            provider: "http-range".into(),
            hls_segments_total: None,
            hls_segments_completed: 0,
        }
    }

    #[test]
    fn round_trip_and_corrupt_backup() {
        let dir = scratch();
        let path = dir.join("tasks.json");
        save_tasks(&path, &[sample()]).unwrap();
        let loaded = load_tasks(&path).unwrap();
        assert_eq!(loaded[0].bytes_received(), 4);
        assert_eq!(loaded[0].status, TaskStatus::Running);
        fs::write(&path, b"{").unwrap();
        let loaded = load_tasks(&path).unwrap();
        assert!(loaded.is_empty());
        assert!(dir.join("tasks.json.bak").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
