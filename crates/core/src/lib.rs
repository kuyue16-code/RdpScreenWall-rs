pub mod crypto;
pub mod csv;
pub mod log;
pub mod model;
pub mod store;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// 测试专用临时目录：落在仓库 `target/` 下，避免依赖系统临时目录。
#[cfg(test)]
pub(crate) fn test_temp_dir() -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).expect("创建测试临时目录");
    tempfile::Builder::new()
        .tempdir_in(base)
        .expect("创建测试临时目录")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
    }
}
