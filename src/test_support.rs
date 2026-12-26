//! 单元测试共享夹具：临时文件/目录 RAII 守卫与合成媒体构造器。
//!
//! `TempPath` 路径拼入进程 PID 与单调序号避免并行测试撞名；`Drop` 自动清理，
//! 断言失败时也不在系统临时目录残留垃圾文件。

#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(not(target_arch = "wasm32"))]
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(not(target_arch = "wasm32"))]
pub struct TempPath {
    path: PathBuf,
    is_dir: bool,
}

#[cfg(not(target_arch = "wasm32"))]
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

#[cfg(not(target_arch = "wasm32"))]
impl AsRef<Path> for TempPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for TempPath {
    fn drop(&mut self) {
        if self.is_dir {
            let _ = std::fs::remove_dir_all(&self.path);
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 生成合成 4:2:0 YUV4MPEG2 字节流（`frames == 0` 时仅含流头，用于空帧回归）。
#[cfg(not(target_arch = "wasm32"))]
pub fn make_y4m(width: u32, height: u32, fps: u32, frames: usize) -> Vec<u8> {
    let header = format!("YUV4MPEG2 W{width} H{height} F{fps}:1 Ip A1:1 C420\n");
    let frame_len = (width as usize) * (height as usize) * 3 / 2;
    let mut y4m = Vec::with_capacity(header.len() + frames * (6 + frame_len));
    y4m.extend_from_slice(header.as_bytes());
    let frame_bytes = vec![0x80u8; frame_len];
    for _ in 0..frames {
        y4m.extend_from_slice(b"FRAME\n");
        y4m.extend_from_slice(&frame_bytes);
    }
    y4m
}

/// 跨平台阻塞 30 秒的测试子进程命令（用于超时与进程回收回归）。
#[cfg(not(target_arch = "wasm32"))]
pub fn sleep_command() -> (&'static str, &'static [&'static str]) {
    #[cfg(target_os = "windows")]
    {
        (
            "powershell.exe",
            &["-NoProfile", "-Command", "Start-Sleep -Seconds 30"],
        )
    }
    #[cfg(unix)]
    {
        ("sh", &["-c", "sleep 30"])
    }
}

/// 将 RGBA8 像素缓冲区编码为 PNG 字节流。
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
    }
    out
}
