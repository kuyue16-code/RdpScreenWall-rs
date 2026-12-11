use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::crypto;
use crate::log;
use crate::model::AppData;

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Verify,
}

/// 界面会把这条信息直接显示在状态栏里，因此必须是中文句子，不能是 `Debug` 结构体。
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(err) => write!(f, "写入配置文件失败：{err}"),
            StoreError::Verify => write!(f, "写入后的配置文件校验未通过，已保留原有配置"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    source: String,
    explicit: bool,
}

pub fn with_directory(path: &Path) -> Store {
    Store {
        dir: path.to_path_buf(),
        source: "指定目录".into(),
        explicit: true,
    }
}

/// 临时文件守卫：`save()` 无论从哪条路径退出（IO 失败、回读失败、校验不符、
/// 最终改名失败），都保证 `data.json.<uuid>.tmp` 不会残留在数据目录里，
/// 与 C# 版 `Storage.Save` 的 `finally { File.Delete(temp) }` 行为一致。
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    /// 临时文件已成功转正，不再需要清理。
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn candidates() -> Vec<(PathBuf, String)> {
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    vec![
        (
            PathBuf::from(appdata).join("RdpScreenWall"),
            "AppData".into(),
        ),
        (exe_dir.join("RdpScreenWallData"), "程序目录".into()),
        (
            PathBuf::from(local).join("RdpScreenWall"),
            "LocalAppData".into(),
        ),
        (
            std::env::temp_dir().join("RdpScreenWall"),
            "临时目录".into(),
        ),
    ]
}

fn can_write(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write-test-{}.tmp", uuid::Uuid::new_v4().simple()));
    let ok = match fs::File::create(&probe) {
        Ok(mut file) => {
            use std::io::Write as _;
            file.write_all(&[1]).is_ok() && file.flush().is_ok()
        }
        Err(_) => false,
    };
    let _ = fs::remove_file(&probe);
    ok
}

fn newest_existing(candidates: &[(PathBuf, String)]) -> Option<(PathBuf, String)> {
    let mut best: Option<(PathBuf, String, SystemTime)> = None;
    for (dir, source) in candidates {
        let main = dir.join("data.json");
        let backup = dir.join("data.json.bak");
        let file = if main.exists() {
            main
        } else if backup.exists() {
            backup
        } else {
            continue;
        };
        let stamp = fs::metadata(&file)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().map(|b| stamp > b.2).unwrap_or(true) {
            best = Some((dir.clone(), source.clone(), stamp));
        }
    }
    best.map(|(dir, source, _)| (dir, source))
}

fn copy_data(from: &Path, to: &Path) {
    let _ = fs::create_dir_all(to);
    for name in ["data.json", "data.json.bak"] {
        let src = from.join(name);
        if src.exists() {
            let _ = fs::copy(&src, to.join(name));
        }
    }
}

pub fn resolve() -> Store {
    let candidates = candidates();
    let existing = newest_existing(&candidates);
    if let Some((dir, source)) = &existing {
        if can_write(dir) {
            return Store {
                dir: dir.clone(),
                source: source.clone(),
                explicit: false,
            };
        }
    }
    let fallback = candidates.iter().find(|(dir, _)| can_write(dir)).cloned();
    match fallback {
        Some((dir, source)) => {
            if let Some((old, _)) = &existing {
                copy_data(old, &dir);
                log::write(
                    &dir,
                    &format!(
                        "配置目录不可写，已从 {} 迁移到 {}",
                        old.display(),
                        dir.display()
                    ),
                );
            }
            Store {
                dir,
                source,
                explicit: false,
            }
        }
        None => Store {
            dir: std::env::temp_dir().join("RdpScreenWall"),
            source: "临时目录".into(),
            explicit: false,
        },
    }
}

impl Store {
    pub fn data_file(&self) -> PathBuf {
        self.dir.join("data.json")
    }

    pub fn backup_file(&self) -> PathBuf {
        self.dir.join("data.json.bak")
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn load(&self) -> AppData {
        for file in [self.data_file(), self.backup_file()] {
            if !file.exists() {
                continue;
            }
            let text = match fs::read_to_string(&file) {
                Ok(text) => text,
                Err(err) => {
                    log::write(
                        &self.dir,
                        &format!("读取数据文件失败：{}: {}", file.display(), err),
                    );
                    continue;
                }
            };
            match serde_json::from_str::<AppData>(&text) {
                Ok(mut data) => {
                    normalize(&mut data, &self.dir);
                    if file == self.backup_file() {
                        let _ = fs::copy(&file, self.data_file());
                        log::write(&self.dir, "主配置文件不可用，已从备份恢复。");
                    }
                    return data;
                }
                Err(err) => {
                    log::write(
                        &self.dir,
                        &format!("读取数据文件失败：{}: {}", file.display(), err),
                    );
                    let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
                    let name = file
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let _ = fs::copy(
                        &file,
                        file.with_file_name(format!("{name}.corrupt-{stamp}.json")),
                    );
                }
            }
        }
        AppData::default()
    }

    pub fn save(&self, data: &AppData) -> Result<(), StoreError> {
        fs::create_dir_all(&self.dir).map_err(StoreError::Io)?;
        let mut data = data.clone();
        data.settings.normalize();
        for profile in &mut data.profiles {
            profile.normalize();
            if profile.password_unavailable && profile.password.is_empty() {
                continue; // 解密失败的主机保留原密文，避免把密码丢掉。
            }
            match crypto::protect(&profile.password) {
                Ok(cipher) => profile.encrypted_password = cipher,
                // 空密码是「无密码」的正常情况：清空密文，与现有 C# 行为一致。
                Err(crypto::CryptoError::Empty) => profile.encrypted_password = String::new(),
                Err(err) => log::write(&self.dir, &format!("加密密码失败：{err:?}")),
            }
        }

        let text = serde_json::to_string_pretty(&data)
            .map_err(|err| StoreError::Io(std::io::Error::other(err)))?;
        let temp = self
            .dir
            .join(format!("data.json.{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut temp_guard = TempFileGuard::new(temp.clone());
        fs::write(&temp, text.as_bytes()).map_err(StoreError::Io)?;

        let written = fs::read_to_string(&temp).map_err(StoreError::Io)?;
        let parsed: AppData = serde_json::from_str(&written).map_err(|_| StoreError::Verify)?;
        if parsed.profiles.len() != data.profiles.len() {
            return Err(StoreError::Verify);
        }

        let main = self.data_file();
        if main.exists() {
            let _ = fs::rename(&main, self.backup_file());
        }
        fs::rename(&temp, &main).map_err(StoreError::Io)?;
        temp_guard.disarm();
        let _ = fs::copy(&main, self.backup_file());
        if !self.explicit {
            self.mirror(&main);
        }
        Ok(())
    }

    fn mirror(&self, source_file: &Path) {
        let stamp = fs::metadata(source_file)
            .and_then(|meta| meta.modified())
            .ok();
        for (dir, name) in candidates() {
            if dir == self.dir || name == "临时目录" || !can_write(&dir) {
                continue;
            }
            let target = dir.join("data.json");
            if fs::copy(source_file, &target).is_err() {
                log::write(&self.dir, &format!("镜像配置到 {} 失败", dir.display()));
                continue;
            }
            let backup = dir.join("data.json.bak");
            let _ = fs::copy(source_file, &backup);
            if let Some(stamp) = stamp {
                for path in [target, backup] {
                    if let Ok(file) = fs::File::options().write(true).open(&path) {
                        let _ = file.set_modified(stamp);
                    }
                }
            }
        }
    }
}

fn normalize(data: &mut AppData, dir: &Path) {
    let _ = dir;
    data.settings.normalize();
    for profile in &mut data.profiles {
        profile.normalize();
        if profile.encrypted_password.is_empty() {
            profile.password = String::new();
            continue;
        }
        match crypto::unprotect(&profile.encrypted_password) {
            Ok(plain) => profile.password = plain,
            Err(_) => {
                profile.password = String::new();
                profile.password_unavailable = true;
            }
        }
    }
    data.profiles
        .retain(|profile| !profile.host.trim().is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AppData, DisplayMode, RdpProfile};

    fn sample() -> AppData {
        let mut data = AppData::default();
        data.profiles.push(RdpProfile {
            id: "p1".into(),
            name: "测试主机".into(),
            host: "10.1.2.3".into(),
            port: 3390,
            username: "tester".into(),
            password: "P@ss,中文!".into(),
            display_mode: DisplayMode::Scroll,
            ..RdpProfile::default()
        });
        data.settings.columns = 6;
        data.settings.aspect_ratio = "4:3".into();
        data
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        store.save(&sample()).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.profiles.len(), 1);
        assert_eq!(loaded.profiles[0].name, "测试主机");
        assert_eq!(loaded.profiles[0].password, "P@ss,中文!");
        assert_eq!(loaded.settings.columns, 6);
        assert_eq!(loaded.settings.aspect_ratio, "4:3");
    }

    #[test]
    fn password_is_not_stored_in_plain_text() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        store.save(&sample()).unwrap();
        let raw = std::fs::read_to_string(store.data_file()).unwrap();
        assert!(!raw.contains("P@ss"));
        assert!(raw.contains("EncryptedPassword"));
    }

    #[test]
    fn backup_is_written_and_used_when_main_is_corrupt() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        store.save(&sample()).unwrap();
        assert!(store.backup_file().exists());
        std::fs::write(store.data_file(), "{ not json").unwrap();
        let loaded = store.load();
        assert_eq!(loaded.profiles.len(), 1);
        assert!(store.data_file().exists());
        assert!(
            std::fs::read_to_string(store.data_file())
                .unwrap()
                .contains("测试主机")
        );
    }

    #[test]
    fn corrupt_file_is_preserved_for_diagnosis() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        std::fs::write(store.data_file(), "{ not json").unwrap();
        let _ = store.load();
        let has_corrupt = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
        assert!(has_corrupt);
    }

    #[test]
    fn undecryptable_password_is_kept_and_flagged() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        let mut data = sample();
        data.profiles[0].password = String::new();
        data.profiles[0].encrypted_password = "AAAA".into();
        data.profiles[0].password_unavailable = true;
        store.save(&data).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.profiles[0].encrypted_password, "AAAA");
        assert!(loaded.profiles[0].password_unavailable);
        assert!(loaded.profiles[0].password.is_empty());
    }

    #[test]
    fn empty_password_clears_stored_ciphertext() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        let mut data = sample();
        data.profiles[0].password = String::new();
        data.profiles[0].encrypted_password = "AAAA".into();
        store.save(&data).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.profiles[0].encrypted_password, "");
        assert!(!loaded.profiles[0].password_unavailable);
        assert!(loaded.profiles[0].password.is_empty());
    }

    /// 校验失败会显示在状态栏上，必须是中文句子而不是 `Debug` 结构体。
    #[test]
    fn store_error_renders_as_chinese_sentence() {
        let verify = StoreError::Verify.to_string();
        assert!(verify.contains("校验未通过"), "实际文案：{verify}");
        assert!(!verify.contains('{'), "不应泄露 Debug 结构：{verify}");

        let io = StoreError::Io(std::io::Error::other("磁盘已满")).to_string();
        assert!(io.starts_with("写入配置文件失败："), "实际文案：{io}");
        assert!(io.contains("磁盘已满"), "应保留底层原因：{io}");
    }

    #[test]
    fn profiles_without_host_are_dropped_on_load() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        std::fs::write(
            store.data_file(),
            r#"{"Profiles":[{"Id":"a","Host":""},{"Id":"b","Host":"1.2.3.4"}],"Settings":{}}"#,
        )
        .unwrap();
        let loaded = store.load();
        assert_eq!(loaded.profiles.len(), 1);
        assert_eq!(loaded.profiles[0].id, "b");
    }

    /// 写临时文件之后的任何失败都不能把 `data.json.<uuid>.tmp` 留在数据目录里
    /// （含 DPAPI 密文），对齐 C# 版 `Storage.Save` 的 `finally` 清理。
    #[test]
    fn failed_save_leaves_no_temp_file_behind() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        // 让「临时文件转正」这一步必然失败：把主文件与备份文件位置都占成非空目录，
        // 「旧主文件转备份」挪不动它，随后「临时文件转正」也会被拒绝。
        std::fs::create_dir(store.data_file()).unwrap();
        std::fs::write(store.data_file().join("占位"), "x").unwrap();
        std::fs::create_dir(store.backup_file()).unwrap();
        std::fs::write(store.backup_file().join("占位"), "x").unwrap();

        let result = store.save(&sample());
        assert!(
            result.is_err(),
            "主文件位置被目录占用时 save() 必须返回 Err"
        );

        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "save() 失败后仍残留临时文件：{leftovers:?}"
        );
    }

    /// 成功路径同样不能留下临时文件。
    #[test]
    fn successful_save_leaves_no_temp_file_behind() {
        let dir = crate::test_temp_dir();
        let store = with_directory(dir.path());
        store.save(&sample()).unwrap();

        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "save() 成功后仍残留临时文件：{leftovers:?}"
        );
    }
}
