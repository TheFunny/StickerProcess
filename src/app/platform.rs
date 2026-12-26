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

/// 在系统文件管理器中打开目录。
#[cfg(not(target_arch = "wasm32"))]
pub fn open_folder(dir: &str) -> std::io::Result<std::process::Child> {
    #[cfg(target_os = "windows")]
    return std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(target_os = "macos")]
    return std::process::Command::new("open").arg(dir).spawn();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    return std::process::Command::new("xdg-open").arg(dir).spawn();
}

/// 在系统文件管理器中定位并选中指定文件。
#[cfg(not(target_arch = "wasm32"))]
pub fn reveal_file(path: &std::path::Path) -> std::io::Result<std::process::Child> {
    #[cfg(target_os = "windows")]
    return std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn();
    #[cfg(target_os = "macos")]
    return std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    return std::process::Command::new("xdg-open")
        .arg(path.parent().unwrap_or(path))
        .spawn();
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
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pick_output_dir(&mut self) {
        let mut ctx = *self;
        spawn(async move {
            if let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await {
                let path = folder.path().to_string_lossy().into_owned();
                ctx.update_settings(move |s| s.output_dir = path);
                ctx.check_output_dir_writable();
            }
        });
    }
}
