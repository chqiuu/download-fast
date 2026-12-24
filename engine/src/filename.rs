use std::path::{Path, PathBuf};

pub fn sanitize_filename(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= 200 {
            break;
        }
    }
    let trimmed = out.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn allocate_paths(dir: &Path, filename: &str) -> (PathBuf, PathBuf) {
    let clean = sanitize_filename(filename);
    let mut index = 0usize;
    loop {
        let candidate = numbered(&clean, index);
        let final_path = dir.join(&candidate);
        let part_path = dir.join(format!("{candidate}.part"));
        if !final_path.exists() && !part_path.exists() {
            return (final_path, part_path);
        }
        index += 1;
    }
}

fn numbered(filename: &str, index: usize) -> String {
    if index == 0 {
        return filename.to_string();
    }
    match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.contains(['/', '\\']) => {
            format!("{stem} ({index}).{ext}")
        }
        _ => format!("{filename} ({index})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch() -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("download-fast-name-{n}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn strips_path_and_controls_and_falls_back() {
        assert_eq!(sanitize_filename("a/b\\c:d*?.bin"), "abcd.bin");
        assert_eq!(sanitize_filename("  \u{0001}  "), "download");
        assert_eq!(sanitize_filename(""), "download");
        let long = "字".repeat(250);
        assert!(sanitize_filename(&long).chars().count() <= 200);
    }

    #[test]
    fn avoids_existing_file_and_part() {
        let dir = scratch();
        fs::write(dir.join("a.bin"), b"x").unwrap();
        let (final_path, part_path) = allocate_paths(&dir, "a.bin");
        assert_eq!(final_path, dir.join("a (1).bin"));
        assert_eq!(part_path, dir.join("a (1).bin.part"));
        fs::write(&part_path, b"y").unwrap();
        let (final_path, _) = allocate_paths(&dir, "a.bin");
        assert_eq!(final_path, dir.join("a (2).bin"));
        let _ = fs::remove_dir_all(&dir);
    }
}
