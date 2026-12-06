//! 桌面端单元测试共享的临时文件/目录 RAII 守卫。
//!
//! 路径拼入进程 PID 与单调序号避免并行测试撞名；`Drop` 自动清理，
//! 断言失败时也不在系统临时目录残留垃圾文件。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct TempPath {
    path: PathBuf,
    is_dir: bool,
}

impl TempPath {
    pub fn file(prefix: &str, ext: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "stp_{prefix}_{}_{seq}.{ext}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        Self {
            path,
            is_dir: false,
        }
    }

    pub fn dir(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("stp_{prefix}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path, is_dir: true }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.is_dir {
            let _ = std::fs::remove_dir_all(&self.path);
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
