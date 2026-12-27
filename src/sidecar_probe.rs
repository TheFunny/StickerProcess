//! sidecar（外部 ffmpeg.exe）可用性探测。
//!
//! 探测逻辑与 `ffmpeg-sidecar` 的路径解析一致（`paths::ffmpeg_path`）：
//! 1. 主程序同目录的 `ffmpeg.exe`（随包/手动放置场景）
//! 2. 系统 `PATH` 中的 `ffmpeg`
//!
//! 结果进程内缓存一次；`probe()` 只读缓存（零开销），`check_vp9`
//! 用 `-encoders` 子进程确认 libvpx-vp9（首次探测时调用一次）。

use std::io::Read;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, Instant};

static PROBE: LazyLock<RwLock<Option<SidecarProbe>>> = LazyLock::new(|| RwLock::new(None));
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PROBE_OUTPUT: u64 = 1024 * 1024;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FFMPEG_EXE: &str = if cfg!(target_os = "windows") {
    "ffmpeg.exe"
} else {
    "ffmpeg"
};

#[derive(Debug, Clone)]
pub struct SidecarProbe {
    /// 解析到的 ffmpeg 可执行文件路径（存在性已确认）
    pub exe: PathBuf,
    /// 是否有 libvpx-vp9 编码器（转码必需；极简构建可能没有）
    pub has_vp9: bool,
}

impl SidecarProbe {
    /// 进程内缓存版：首次调用自动触发探测。
    pub fn probe() -> Option<SidecarProbe> {
        if let Some(cached) = PROBE.read().ok().and_then(|g| g.clone()) {
            return (!cached.exe.as_os_str().is_empty()).then_some(cached);
        }
        Self::reprobe()
    }

    /// 强制重新探测并刷新缓存（供兼容性报告 Re-check 使用）。
    pub fn reprobe() -> Option<SidecarProbe> {
        let fresh = Self::detect();
        if let Ok(mut guard) = PROBE.write() {
            *guard = Some(fresh.clone());
        }
        (!fresh.exe.as_os_str().is_empty()).then_some(fresh)
    }

    fn detect() -> Self {
        Self::select_candidate(Self::candidates(), Self::check_vp9)
    }

    fn candidates() -> Vec<PathBuf> {
        let exe_sibling = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(FFMPEG_EXE)));
        let path_var = std::env::var_os("PATH");
        Self::candidates_from(exe_sibling, path_var.as_deref())
    }

    fn candidates_from(
        exe_sibling: Option<PathBuf>,
        path_var: Option<&std::ffi::OsStr>,
    ) -> Vec<PathBuf> {
        let mut candidates = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut push_unique = |p: PathBuf| {
            if seen.insert(p.clone()) {
                candidates.push(p);
            }
        };
        if let Some(sibling) = exe_sibling {
            push_unique(sibling);
        }
        if let Some(raw) = path_var {
            for dir in std::env::split_paths(raw) {
                // 跳过 PATH 中的空段（如空 PATH / `::` / 尾冒号），避免误探测当前目录 `./ffmpeg`。
                if !dir.as_os_str().is_empty() {
                    push_unique(dir.join(FFMPEG_EXE));
                }
            }
        }
        // macOS 从 Finder / Spotlight 启动 .app 时 PATH 不含 Homebrew，补充常见路径
        #[cfg(target_os = "macos")]
        {
            push_unique(PathBuf::from("/opt/homebrew/bin/ffmpeg"));
            push_unique(PathBuf::from("/usr/local/bin/ffmpeg"));
        }
        candidates
    }

    fn is_executable_file(path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        }
        #[cfg(not(unix))]
        {
            path.is_file()
        }
    }

    fn select_candidate(candidates: Vec<PathBuf>, check: impl Fn(&Path) -> bool) -> Self {
        let mut fallback = None;
        for path in candidates
            .into_iter()
            .filter(|path| Self::is_executable_file(path))
        {
            if fallback.is_none() {
                fallback = Some(path.clone());
            }
            if check(&path) {
                log::info!("sidecar ffmpeg detected: {}", path.display());
                return Self {
                    exe: path,
                    has_vp9: true,
                };
            }
        }
        if let Some(exe) = fallback {
            log::warn!(
                "sidecar ffmpeg detected without libvpx-vp9: {}",
                exe.display()
            );
            return Self {
                exe,
                has_vp9: false,
            };
        }
        log::info!("sidecar ffmpeg with libvpx-vp9 not found — inprocess engine only");
        Self {
            exe: PathBuf::new(),
            has_vp9: false,
        }
    }

    fn has_vp9_in_output(status: std::process::ExitStatus, stdout: &[u8], stderr: &[u8]) -> bool {
        status.success()
            && [stdout, stderr]
                .iter()
                .any(|bytes| String::from_utf8_lossy(bytes).contains("libvpx-vp9"))
    }

    fn check_vp9(exe: &Path) -> bool {
        let Some((status, stdout, stderr)) =
            run_command_bounded(exe, &["-hide_banner", "-encoders"], PROBE_TIMEOUT)
        else {
            return false;
        };
        Self::has_vp9_in_output(status, &stdout, &stderr)
    }

    /// 并发排空 stdout/stderr；每路最多读取 1 MiB，超时或超限后 kill + wait。
    #[cfg(test)]
    fn run_probe(child: Child, timeout: Duration) -> bool {
        let Some((status, stdout, stderr)) = collect_child_output(child, timeout) else {
            return false;
        };
        Self::has_vp9_in_output(status, &stdout, &stderr)
    }
}

/// 在隐藏控制台窗口（Windows）下运行只读探测子进程，带超时与每路 1 MiB 输出上限。
pub(crate) fn run_command_bounded(
    exe: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let child = cmd.spawn().ok()?;
    collect_child_output(child, timeout)
}

fn collect_child_output(
    mut child: Child,
    timeout: Duration,
) -> Option<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    fn reader<R: Read + Send + 'static>(
        pipe: R,
        overflow: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<Result<Vec<u8>, std::io::Error>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.take(MAX_PROBE_OUTPUT + 1)
                .read_to_end(&mut bytes)
                .map(|_| {
                    if bytes.len() as u64 > MAX_PROBE_OUTPUT {
                        overflow.store(true, Ordering::Relaxed);
                    }
                    bytes
                })
        })
    }
    let overflow = Arc::new(AtomicBool::new(false));
    let out_reader = child
        .stdout
        .take()
        .map(|pipe| reader(pipe, Arc::clone(&overflow)));
    let err_reader = child
        .stderr
        .take()
        .map(|pipe| reader(pipe, Arc::clone(&overflow)));
    let deadline = Instant::now() + timeout;
    let mut aborted = false;
    loop {
        if overflow.load(Ordering::Relaxed) || Instant::now() >= deadline {
            aborted = true;
            let _ = child.kill();
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                aborted = true;
                let _ = child.kill();
                break;
            }
        }
    }
    let status = child.wait().ok();
    let stdout = out_reader
        .and_then(|reader| reader.join().ok())
        .and_then(Result::ok)
        .unwrap_or_default();
    let stderr = err_reader
        .and_then(|reader| reader.join().ok())
        .and_then(Result::ok)
        .unwrap_or_default();
    if aborted || overflow.load(Ordering::Relaxed) {
        return None;
    }
    Some((status?, stdout, stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_and_probe_are_consistent_without_panic() {
        // 本机有无 ffmpeg 都不能 panic；有则校验路径存在，且 probe 缓存与 detect 一致
        let detected = SidecarProbe::detect();
        if detected.exe.as_os_str().is_empty() {
            assert!(!detected.has_vp9);
            assert!(SidecarProbe::probe().is_none());
        } else {
            assert!(detected.exe.is_file());
            let cached = SidecarProbe::probe().expect("probe must cache detected sidecar");
            assert_eq!(cached.exe, detected.exe);
            assert_eq!(cached.has_vp9, detected.has_vp9);
        }
    }

    fn make_exec(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    #[test]
    fn skips_candidate_without_vp9() {
        let first = crate::test_support::TempPath::file("no_vp9", "cmd");
        let second = crate::test_support::TempPath::file("with_vp9", "cmd");
        std::fs::write(&first, "@exit /b 0\r\n").unwrap();
        std::fs::write(&second, "@echo libvpx-vp9\r\n@exit /b 0\r\n").unwrap();
        make_exec(first.path());
        make_exec(second.path());
        let selected = SidecarProbe::select_candidate(
            vec![first.path().to_path_buf(), second.path().to_path_buf()],
            |path| std::fs::read_to_string(path).is_ok_and(|text| text.contains("libvpx-vp9")),
        );
        assert_eq!(selected.exe, second.path());
        assert!(selected.has_vp9);
    }

    #[test]
    fn keeps_first_existing_candidate_without_vp9() {
        let first = crate::test_support::TempPath::file("fallback", "cmd");
        let second = crate::test_support::TempPath::file("fallback2", "cmd");
        std::fs::write(&first, "@exit /b 0\r\n").unwrap();
        std::fs::write(&second, "@echo no encoder\r\n").unwrap();
        make_exec(first.path());
        make_exec(second.path());
        let selected = SidecarProbe::select_candidate(
            vec![first.path().to_path_buf(), second.path().to_path_buf()],
            |_| false,
        );
        assert_eq!(selected.exe, first.path());
        assert!(!selected.has_vp9);
    }

    #[test]
    #[cfg(unix)]
    fn ignores_non_executable_candidate() {
        let non_exec = crate::test_support::TempPath::file("nonexec", "sh");
        std::fs::write(&non_exec, "#!/bin/sh\necho libvpx-vp9\n").unwrap();
        let selected =
            SidecarProbe::select_candidate(vec![non_exec.path().to_path_buf()], |_| true);
        assert!(selected.exe.as_os_str().is_empty());
        assert!(!selected.has_vp9);
    }

    #[test]
    fn probe_timeout_returns_false() {
        let (prog, args) = crate::test_support::sleep_command();
        let child = Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        assert!(!SidecarProbe::run_probe(child, Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn oversized_probe_output_is_rejected() {
        #[cfg(target_os = "windows")]
        let child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "[Console]::Out.Write(('x' * 1048577))",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        #[cfg(unix)]
        let child = Command::new("sh")
            .args(["-c", "dd if=/dev/zero bs=1024 count=1025 2>/dev/null"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(!SidecarProbe::run_probe(child, Duration::from_secs(3)));
    }

    #[test]
    fn candidates_skip_empty_path_segments_and_deduplicate() {
        let sep = if cfg!(target_os = "windows") {
            ";"
        } else {
            ":"
        };
        let path_val = format!("{sep}/bin{sep}{sep}/bin{sep}");
        let list = SidecarProbe::candidates_from(
            Some(PathBuf::from("/bin").join(FFMPEG_EXE)),
            Some(std::ffi::OsStr::new(&path_val)),
        );
        assert!(
            !list.iter().any(|p| p == Path::new(FFMPEG_EXE)),
            "empty PATH segments must not produce relative ./{FFMPEG_EXE}: {list:?}"
        );
        assert_eq!(
            list.iter()
                .filter(|p| **p == PathBuf::from("/bin").join(FFMPEG_EXE))
                .count(),
            1
        );
    }
}
