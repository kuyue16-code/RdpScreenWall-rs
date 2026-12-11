use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: u64 = 2 * 1024 * 1024;

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("app.log")
}

pub fn write(dir: &Path, message: &str) {
    let _guard = match LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let path = log_path(dir);
    let _ = fs::create_dir_all(dir);
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_BYTES {
            let _ = fs::copy(&path, path.with_extension("log.old"));
            let _ = fs::write(&path, b"");
        }
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{}  {}", stamp, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn writes_timestamped_line() {
        let dir = crate::test_temp_dir();
        write(dir.path(), "第一行");
        write(dir.path(), "第二行");
        let text = fs::read_to_string(log_path(dir.path())).unwrap();
        assert!(text.contains("第一行"));
        assert!(text.contains("第二行"));
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn rotates_when_file_exceeds_limit() {
        let dir = crate::test_temp_dir();
        let path = log_path(dir.path());
        fs::write(&path, "x".repeat(2 * 1024 * 1024 + 1)).unwrap();
        write(dir.path(), "滚动后");
        assert!(dir.path().join("app.log.old").exists());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("滚动后"));
        assert!(text.len() < 1024);
    }

    #[test]
    fn unwritable_directory_is_ignored() {
        let dir = crate::test_temp_dir();
        let blocked = dir.path().join("file-not-dir");
        fs::write(&blocked, "x").unwrap();
        write(&blocked, "不应崩溃");
    }
}
