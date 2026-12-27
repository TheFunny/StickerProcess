//! 平台专属动作：文件管理器、原生文件/目录选择器、preview:// 白名单与 Web 下载。

use super::state::{TaskEntry, UiState};
use crate::components::toast::ToastKind;
#[cfg(target_arch = "wasm32")]
use crate::transcoder::Status;
use dioxus::prelude::*;
use std::borrow::Cow;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

/// 同步桌面端 `preview://` 协议的路径白名单（仅允许队列内任务的输入与输出路径）。
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn sync_preview_allowlist(list: &[TaskEntry]) {
    let paths = list.iter().flat_map(|e| {
        std::iter::once(PathBuf::from(&e.mirror.input_path)).chain(e.mirror.output_path.clone())
    });
    crate::preview::sync_allowed(paths);
}

/// 系统文件管理器展示名（工具栏打开目录提示用）。
#[cfg(not(target_arch = "wasm32"))]
pub fn file_manager_name(locale: &str) -> Cow<'static, str> {
    if cfg!(target_os = "macos") {
        crate::i18n::tr!(locale, "platform.finder")
    } else if cfg!(target_os = "windows") {
        crate::i18n::tr!(locale, "platform.explorer")
    } else {
        crate::i18n::tr!(locale, "platform.file_manager")
    }
}

/// 产物操作按钮文案：桌面按系统显示 "Reveal in …"，Web 显示下载文案。
pub fn output_action_label(locale: &str, web_label: Cow<'static, str>) -> Cow<'static, str> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = locale;
        web_label
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = web_label;
        let manager = file_manager_name(locale);
        crate::i18n::tr!(locale, "platform.reveal_in", manager = manager)
    }
}

/// 将本地路径解析为绝对路径，避免相对路径以 `-` 开头或形如 URL 被文件管理器误解析。
#[cfg(not(target_arch = "wasm32"))]
fn resolve_local_path(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let abs = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) if path.is_absolute() => path.to_path_buf(),
        Err(_) => std::env::current_dir()?.join(path),
    };
    #[cfg(target_os = "windows")]
    let abs = strip_windows_verbatim(abs);
    Ok(abs)
}

/// 剥离 `std::fs::canonicalize` 在 Windows 上附加的 `\\?\` 扩展前缀（`explorer.exe` 不识别）。
#[cfg(any(test, target_os = "windows"))]
#[cfg(not(target_arch = "wasm32"))]
fn strip_windows_verbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(stripped)
    } else {
        path
    }
}

/// 构造 Windows `explorer.exe` 的 `/select,"<path>"` 原始参数：
/// 必须把引号紧贴路径（`/select,"..."`），既防含逗号文件名（如 `a,calc,.webm`）被
/// `explorer` 拆分注入，又防 Rust 默认给整段加引号（`"/select,..."`）破坏含空格路径。
#[cfg(any(test, target_os = "windows"))]
#[cfg(not(target_arch = "wasm32"))]
fn format_windows_select_arg(path: &std::path::Path) -> std::io::Result<std::ffi::OsString> {
    let raw = path.to_string_lossy();
    if raw.contains('"') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains illegal quote character",
        ));
    }
    let mut arg = std::ffi::OsString::from("/select,\"");
    arg.push(path.as_os_str());
    arg.push("\"");
    Ok(arg)
}

/// Linux `xdg-open` 定位目录：过滤掉 `Path::parent()` 对单段路径返回的空路径 `""`。
#[cfg(any(test, all(not(target_os = "windows"), not(target_os = "macos"))))]
#[cfg(not(target_arch = "wasm32"))]
fn reveal_parent_dir(path: &std::path::Path) -> &std::path::Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(path)
}

/// Unix 下后台回收文件管理器子进程退出态，防止泄漏 `<defunct>` 僵尸进程。
#[cfg(not(target_arch = "wasm32"))]
fn reap_child(child: std::process::Child) {
    #[cfg(unix)]
    {
        let mut child = child;
        let _ = std::thread::Builder::new()
            .name("reap-opener".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// 在系统文件管理器中打开目录。
#[cfg(not(target_arch = "wasm32"))]
pub fn open_folder(dir: &str) -> std::io::Result<()> {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty directory path",
        ));
    }
    let abs = resolve_local_path(std::path::Path::new(trimmed))?;
    #[cfg(target_os = "windows")]
    let child = std::process::Command::new("explorer").arg(&abs).spawn()?;
    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("open")
        .arg("--")
        .arg(&abs)
        .spawn()?;
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let child = std::process::Command::new("xdg-open").arg(&abs).spawn()?;
    reap_child(child);
    Ok(())
}

/// 在系统文件管理器中定位并选中指定文件。
#[cfg(not(target_arch = "wasm32"))]
pub fn reveal_file(path: &std::path::Path) -> std::io::Result<()> {
    let abs = resolve_local_path(path)?;
    #[cfg(target_os = "windows")]
    let child = {
        use std::os::windows::process::CommandExt;
        let arg = format_windows_select_arg(&abs)?;
        std::process::Command::new("explorer")
            .raw_arg(arg)
            .spawn()?
    };
    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("open")
        .arg("-R")
        .arg("--")
        .arg(&abs)
        .spawn()?;
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let child = std::process::Command::new("xdg-open")
        .arg(reveal_parent_dir(&abs))
        .spawn()?;
    reap_child(child);
    Ok(())
}

impl UiState {
    /// 一键下载全部 Done 任务的产物（web：纯 Rust Store-mode 打包成单个 `.zip`）。
    #[cfg(target_arch = "wasm32")]
    pub fn download_all(&mut self) {
        let mut builder = crate::zip::ZipBuilder::new();
        let mut missing = 0usize;
        let mut bundle_err = None;
        {
            let tasks = self.tasks.read();
            for entry in tasks.iter().filter(|e| e.mirror.status == Status::Done) {
                let name = entry
                    .mirror
                    .output_file_name
                    .as_deref()
                    .unwrap_or("sticker.webm");
                let added = entry
                    .transcoder
                    .lock()
                    .ok()
                    .and_then(|t| t.output_bytes.as_deref().map(|b| builder.add_file(name, b)));
                match added {
                    Some(Ok(())) => {}
                    Some(Err(e)) => {
                        bundle_err = Some(e);
                        break;
                    }
                    None => missing += 1,
                }
            }
        }
        let loc = self.locale();
        if let Some(e) = bundle_err {
            self.push_toast(
                ToastKind::Error,
                crate::i18n::tr!(loc, "platform.zip_bundle_failed", error = e),
            );
            return;
        }
        if builder.is_empty() {
            self.push_toast(
                ToastKind::Error,
                crate::i18n::tr!(loc, "platform.zip_no_files"),
            );
            return;
        }
        let zip_bytes = match builder.finish() {
            Ok(bytes) => bytes,
            Err(e) => {
                self.push_toast(
                    ToastKind::Error,
                    crate::i18n::tr!(loc, "platform.zip_finalize_failed", error = e),
                );
                return;
            }
        };
        let d = js_sys::Date::new(&js_sys::Date::now().into());
        let zip_name = format!(
            "stickers-{:04}{:02}{:02}-{:02}{:02}{:02}.zip",
            d.get_full_year(),
            d.get_month() + 1,
            d.get_date(),
            d.get_hours(),
            d.get_minutes(),
            d.get_seconds()
        );
        if crate::transcoder::web::sticker_download(&zip_bytes, &zip_name).is_err() {
            self.push_toast(
                ToastKind::Error,
                crate::i18n::tr!(loc, "platform.zip_download_failed"),
            );
        } else if missing > 0 {
            let msg = if missing == 1 {
                crate::i18n::tr!(loc, "platform.zip_skipped_one")
            } else {
                crate::i18n::tr!(loc, "platform.zip_skipped_other", count = missing)
            };
            self.push_toast(ToastKind::Warn, msg);
        }
    }

    /// Ctrl+O / Cmd+O：原生多选框，入队口仍是 `add_files`。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pick_input_files(&mut self) {
        let mut ctx = *self;
        let filter_name = crate::i18n::tr!(self.locale(), "platform.supported_media").into_owned();
        spawn(async move {
            let exts: Vec<&str> = crate::media::exts().collect();
            let picked = rfd::AsyncFileDialog::new()
                .add_filter(&filter_name, &exts)
                .pick_files()
                .await;
            if let Some(files) = picked {
                let paths: Vec<PathBuf> =
                    files.into_iter().map(|f| f.path().to_path_buf()).collect();
                ctx.add_files(paths);
            }
        });
    }

    /// 打开输出目录（桌面），失败弹错误 toast。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_output_dir(&mut self) {
        let dir = self.settings.peek().output_dir.clone();
        if let Err(e) = open_folder(&dir) {
            log::error!("failed to open output dir '{dir}': {e}");
            let loc = self.locale();
            self.push_toast(
                ToastKind::Error,
                crate::i18n::tr!(loc, "platform.open_folder_failed", error = e),
            );
        }
    }

    /// 在系统文件管理器中定位输出文件（桌面），失败时弹错误 toast。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn reveal_output_file(&mut self, path: &std::path::Path) {
        if let Err(e) = reveal_file(path) {
            log::error!("failed to reveal output file '{}': {e}", path.display());
            let loc = self.locale();
            self.push_toast(
                ToastKind::Error,
                crate::i18n::tr!(loc, "platform.reveal_file_failed", error = e),
            );
        }
    }

    /// 统一的产物动作入口：桌面定位文件，Web 零拷贝触发浏览器下载。
    pub fn open_or_download_output(&mut self, entry: &TaskEntry) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = entry.mirror.output_path.as_deref() {
            self.reveal_output_file(path);
        }
        #[cfg(target_arch = "wasm32")]
        {
            let name = entry
                .mirror
                .output_file_name
                .as_deref()
                .unwrap_or("sticker.webm");
            let downloaded = entry
                .transcoder
                .lock()
                .ok()
                .and_then(|t| {
                    t.output_bytes
                        .as_deref()
                        .map(|bytes| crate::transcoder::web::sticker_download(bytes, name).is_ok())
                })
                .unwrap_or(false);
            if !downloaded {
                let loc = self.locale();
                self.push_toast(
                    ToastKind::Error,
                    crate::i18n::tr!(loc, "platform.download_failed"),
                );
            }
        }
    }

    /// 探测当前输出目录可写性并缓存结果（仅当目录已存在时写入临时文件验证）。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn check_output_dir_writable(&mut self) {
        let s = self.settings.peek().clone();
        if s.output_dir_state() == crate::config::OutputDirState::Ok {
            let ok = s.output_dir_writable();
            self.dir_write_ok.set(Some((s.output_dir, ok)));
        } else {
            self.dir_write_ok.set(None);
        }
    }

    /// 选择输出目录对话框（HTML 无目录选择器，沿用 rfd）。
    /// 用 `spawn_forever`：从设置面板里的 `OutputDirField` 触发时，macOS/Linux 非模态对话框
    /// 打开期间若关闭设置面板，组件作用域 `spawn` 会被连带取消、静默丢弃用户所选路径。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pick_output_dir(&mut self) {
        let mut ctx = *self;
        dioxus::core::spawn_forever(async move {
            if let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await {
                let path = folder.path().to_string_lossy().into_owned();
                ctx.update_settings(move |s| s.output_dir = path);
                ctx.check_output_dir_writable();
            }
        });
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn windows_select_arg_quotes_commas_and_rejects_quotes() {
        let arg = format_windows_select_arg(Path::new(r"C:\out\a,calc,.webm")).unwrap();
        assert_eq!(
            arg,
            std::ffi::OsStr::new(r#"/select,"C:\out\a,calc,.webm""#)
        );
        assert!(format_windows_select_arg(Path::new(r#"C:\out\bad"name.webm"#)).is_err());
    }

    #[test]
    fn strip_windows_verbatim_handles_drive_and_unc() {
        assert_eq!(
            strip_windows_verbatim(PathBuf::from(r"\\?\C:\Users\demo\a.webm")),
            PathBuf::from(r"C:\Users\demo\a.webm")
        );
        assert_eq!(
            strip_windows_verbatim(PathBuf::from(r"\\?\UNC\server\share\a.webm")),
            PathBuf::from(r"\\server\share\a.webm")
        );
        assert_eq!(
            strip_windows_verbatim(PathBuf::from(r"C:\plain\a.webm")),
            PathBuf::from(r"C:\plain\a.webm")
        );
    }

    #[test]
    fn reveal_parent_dir_avoids_empty_parent() {
        assert_eq!(
            reveal_parent_dir(Path::new("sticker.webm")),
            Path::new("sticker.webm")
        );
        assert_eq!(
            reveal_parent_dir(Path::new("/tmp/sticker.webm")),
            Path::new("/tmp")
        );
    }

    #[test]
    fn resolve_local_path_turns_relative_dash_path_absolute() {
        let resolved = resolve_local_path(Path::new("-leading-dash")).unwrap();
        assert!(resolved.is_absolute());
        assert!(!resolved.to_string_lossy().starts_with('-'));
    }
}
