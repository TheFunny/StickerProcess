//! 全局信号状态、任务显示镜像与基础读写入口。

#[cfg(not(target_arch = "wasm32"))]
use super::platform::sync_preview_allowlist;
use crate::components::toast::{Toast, ToastKind};
use crate::config::{self, Settings};
use crate::media::MediaFile;
use crate::transcoder::{Status, Transcoder};
#[cfg(not(target_arch = "wasm32"))]
use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static TASK_ID: AtomicU64 = AtomicU64::new(1);

/// 队列任务的稳定唯一标识（单调递增，不受删行、重排或撤销回插影响）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskId(u64);

impl TaskId {
    fn next() -> Self {
        Self(TASK_ID.fetch_add(1, Ordering::Relaxed))
    }

    #[cfg(test)]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 显示镜像：任务行/预览渲染所需的全部字段（不含共享的 Transcoder）。
///
/// 刻意派生 `PartialEq`——手写 eq 漏一个字段会让 dioxus memo **静默**跳过重渲染
/// （历史 bug：系数不显示、状态/错误徽标不刷新）。派生之后不可能再漏。
#[derive(Clone, Debug, PartialEq)]
pub struct TaskMirror {
    /// 输入文件路径（创建时快照，避免渲染期加锁）。
    pub input_path: String,
    /// 预览展示输入大小的对比基准。
    pub input_size: u64,
    pub is_video: bool,
    /// 媒体时长（秒，探测完成后同步）。
    pub duration: Option<f64>,
    // ---- 以下由修改 Transcoder 的一方负责同步 ----
    pub status: Status,
    pub output_size: Option<u64>,
    /// 输出文件名（不含路径，随 output_path 同步），任务行直接展示。
    pub output_file_name: Option<String>,
    pub factor: Option<f64>,
    /// 输出文件路径镜像（set_output_dir 时同步），供预览免锁读取。
    pub output_path: Option<PathBuf>,
    /// 最近一次成功转码的耗时。
    pub elapsed_ms: Option<u64>,
    /// 最近一次失败的错误详情（悬停工具提示展示）。
    pub error: Option<String>,
    /// 网页端轻量缩略图 data URL（64×64 PNG，探测阶段回填；桌面端直接走 `preview://` 协议）。
    #[cfg(target_arch = "wasm32")]
    pub thumb_url: Option<String>,
}

/// 队列中的一个任务：稳定行 id + 共享 Transcoder（逻辑层）+ 显示镜像（渲染层）。
#[derive(Clone, Debug)]
pub struct TaskEntry {
    pub id: TaskId,
    pub transcoder: Arc<Mutex<Transcoder>>,
    pub mirror: TaskMirror,
}

/// 组件 Props 派生需要 PartialEq；只比 id 与显示镜像（两边都锁 Transcoder 比较会死锁）。
impl PartialEq for TaskEntry {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.mirror == other.mirror
    }
}

impl TaskEntry {
    pub fn new(media: MediaFile) -> Self {
        let input_path = media.display_name();
        let is_video = matches!(media.r#type(), Some(crate::media::MediaType::Video(_)));
        let input_size = media.input_len().unwrap_or(0);
        log::info!("Added task: {input_path}");
        Self {
            id: TaskId::next(),
            transcoder: Arc::new(Mutex::new(Transcoder::new(media))),
            mirror: TaskMirror {
                input_path,
                input_size,
                is_video,
                duration: None,
                status: Status::Probing,
                output_size: None,
                output_file_name: None,
                output_path: None,
                factor: None,
                elapsed_ms: None,
                error: None,
                #[cfg(target_arch = "wasm32")]
                thumb_url: None,
            },
        }
    }

    /// 输出大小相对上限的倍率（>1.0 即超限），无输出时返回 None。
    pub fn size_excess_ratio(&self, video_limit: u64, image_limit: u64) -> Option<f64> {
        crate::transcoder::excess_for(
            self.mirror.is_video,
            self.mirror.output_size,
            video_limit,
            image_limit,
        )
    }
}

/// 最近一次删除的撤销槽（回插所需的一切都在条目里，含已转码产物）。
#[derive(Clone)]
pub struct UndoSlot {
    /// 与之绑定的通知 id：通知被更晚的删除顶掉后，旧按钮不能再生效。
    pub toast_id: u64,
    /// (原下标, 任务)，按原下标升序。
    pub removed: Vec<(usize, TaskEntry)>,
}

/// 当前阶段说明（例如首次加载 ffmpeg.wasm 核心）；用枚举存储以便切换语言时即时刷新。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveStage {
    #[cfg_attr(all(not(target_arch = "wasm32"), not(test)), allow(dead_code))]
    LoadingFfmpeg,
}

impl ActiveStage {
    pub fn label(self, locale: &str) -> std::borrow::Cow<'static, str> {
        match self {
            Self::LoadingFfmpeg => crate::i18n::tr!(locale, "progress.loading_ffmpeg"),
        }
    }
}

/// 当前正在运行的任务上下文（供进度条显示文件名与重试轮次；桌面并行时可同时有多个）。
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveTask {
    pub id: TaskId,
    pub name: String,
    pub retry: u8,
    pub max_retry: u8,
}

/// 人类可读的字节大小（≥1 MiB 进位到 MB，统一两位小数）。
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} KB", bytes as f64 / 1024.0)
    }
}

/// 将任意字符串安全编码为双引号包裹的 JS 字符串字面量（零外部依赖）。
fn js_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if c.is_control() || matches!(c, '<' | '>' | '\u{2028}' | '\u{2029}') => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 异步安排浏览器焦点回到指定 DOM 元素（关闭弹窗/菜单或上下键导航行时使用）。
pub fn focus_element(id: &str) {
    let literal = js_string_literal(id);
    let _ = document::eval(&format!(
        "requestAnimationFrame(() => document.getElementById({literal})?.focus())"
    ));
}

/// 全部界面状态（signals）。`Signal<T>` 为 Copy，可按值传递。
#[derive(Clone, Copy)]
pub struct UiState {
    pub tasks: Signal<Vec<TaskEntry>>,
    /// 全部可配置项（唯一事实源；桌面 300ms 去抖落盘，wasm 即时写 localStorage）。
    pub settings: Signal<Settings>,
    /// 设置面板开关。
    pub show_settings: Signal<bool>,
    /// 当前打开预览的任务 id。
    pub show_preview: Signal<Option<TaskId>>,
    /// 兼容性报告弹窗开关。
    pub show_compat: Signal<bool>,
    /// 工具栏溢出菜单开关（纳入全局 Esc 与快捷键门禁）。
    pub menu_open: Signal<bool>,
    pub running: Signal<bool>,
    /// 整批运行时的总进度（`0.0..=1.0`）；单任务重跑时为 `None`，隐藏冗余总进度条。
    pub overall_progress: Signal<Option<f32>>,
    /// [桌面] 有未落盘的设置修改（关窗兜底 flush 据此决定是否补写）。
    #[cfg(not(target_arch = "wasm32"))]
    pub save_pending: Signal<bool>,
    /// [桌面] 设置修改代数：每次修改递增，旧去抖任务见代数不匹配即退场。
    #[cfg(not(target_arch = "wasm32"))]
    pub save_epoch: Signal<u64>,
    /// [桌面] 输出目录可写性探测缓存 `(dir, writable)`，由工具栏与设置面板共用。
    #[cfg(not(target_arch = "wasm32"))]
    pub dir_write_ok: Signal<Option<(String, bool)>>,
    /// 行内转码进度 `task_id -> 0..=1`，仅 Processing 期间有值。
    /// 刻意不放进 TaskMirror：镜像随 tasks 信号整表订阅，10Hz 进度写入会把
    /// TaskList/Summary/Toolbar/Preview 全部标脏重跑。按稳定 task_id 索引，
    /// 支持桌面多任务并行。
    pub progress: Signal<HashMap<TaskId, f32>>,
    /// 当前正在执行的任务列表（单并发时长度 ≤1，桌面并行时反映全部在途任务）。
    pub active_task: Signal<Vec<ActiveTask>>,
    /// 当前阶段说明（例如首次加载 ffmpeg.wasm 核心）。
    pub active_stage: Signal<Option<ActiveStage>>,
    /// 取消标记：UI 按钮状态（显示 "Cancelling…"）；实际中断走共享 `cancel_flag`。
    pub cancel: Signal<bool>,
    /// 当前运行批次共享的原子取消旗标：由 `request_cancel` 立即置位，零轮询送达所有在途引擎。
    pub cancel_flag: Signal<Arc<AtomicBool>>,
    pub toasts: Signal<Vec<Toast>>,
    /// 最近一次删除的撤销槽（`undo_remove` 消费）。
    pub undo: Signal<Option<UndoSlot>>,
}

impl UiState {
    /// 读取当前生效的 locale 代码（无订阅副作用，适合事件处理器与后台任务调用）。
    pub fn locale(&self) -> &'static str {
        self.settings.peek().language.resolve()
    }

    /// 按稳定 `TaskId` 锁定任务执行 `f`，随后刷新显示镜像并通知订阅者。
    pub fn with_task<R>(&mut self, id: TaskId, f: impl FnOnce(&mut Transcoder) -> R) -> Option<R> {
        self.tasks.with_mut(|list| {
            let entry = list.iter_mut().find(|e| e.id == id)?;
            let mut task = entry.transcoder.lock().ok()?;
            let out = f(&mut task);
            let mirror = &mut entry.mirror;
            mirror.status = task.status.clone();
            mirror.is_video = matches!(
                task.media_file.r#type(),
                Some(crate::media::MediaType::Video(_))
            );
            mirror.duration = task.media_file.duration();
            mirror.factor = task.size_factor;
            mirror.output_size = task.output_size;
            let next_output = task.get_output().cloned();
            let output_changed = mirror.output_path != next_output;
            mirror.output_path = next_output;
            mirror.output_file_name = task
                .get_output()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            drop(task);
            if output_changed {
                #[cfg(not(target_arch = "wasm32"))]
                sync_preview_allowlist(list);
            }
            Some(out)
        })
    }

    /// UI 专属镜像字段（elapsed/error/thumb_url）的唯一修改入口（按稳定 `TaskId`）。
    /// 派生自 Transcoder 的镜像（status/factor/output_size）请走 `with_task`。
    pub fn touch_entry(&mut self, id: TaskId, f: impl FnOnce(&mut TaskMirror)) {
        self.tasks.with_mut(|list| {
            if let Some(entry) = list.iter_mut().find(|e| e.id == id) {
                f(&mut entry.mirror);
            }
        });
    }

    /// 登记或更新一个在途活动任务（供底部进度条汇总）。
    pub fn upsert_active_task(&mut self, active: ActiveTask) {
        self.active_task.with_mut(|list| {
            if let Some(slot) = list.iter_mut().find(|a| a.id == active.id) {
                *slot = active;
            } else {
                list.push(active);
            }
        });
    }

    /// 移除已结束的活动任务，并同步清掉其行内进度条目。
    pub fn clear_active_task(&mut self, id: TaskId) {
        self.active_task
            .with_mut(|list| list.retain(|a| a.id != id));
        self.progress.with_mut(|map| {
            map.remove(&id);
        });
    }

    /// 修改设置；桌面 300ms 单飞去抖落盘，wasm 即时写 localStorage。
    pub fn update_settings(&mut self, f: impl FnOnce(&mut Settings)) {
        self.settings.with_mut(f);

        #[cfg(not(target_arch = "wasm32"))]
        {
            self.save_pending.set(true);
            let epoch = self.save_epoch.cloned() + 1;
            self.save_epoch.set(epoch);
            let mut ctx = *self;
            // spawn_forever：去抖任务从设置面板/行内控件的作用域触发，组件在
            // 300ms 窗口内卸载（关面板）会取消 spawn 的任务 → 保存静默丢失
            spawn_forever(async move {
                crate::timers::sleep(std::time::Duration::from_millis(300)).await;
                if ctx.save_epoch.cloned() == epoch {
                    ctx.flush_settings();
                }
            });
        }

        // wasm：localStorage 同步写 ~1KB，无窗口生命周期钩子语义，保持即时写
        #[cfg(target_arch = "wasm32")]
        self.flush_settings();
    }

    /// 关窗/退出阶段静默落盘：推进 `save_epoch` 令在途去抖退场，失败只记日志不再弹 toast。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn flush_settings_on_close(&mut self) {
        let next = self.save_epoch.cloned().wrapping_add(1);
        self.save_epoch.set(next);
        self.flush_settings_inner(false);
    }

    /// 落盘当前设置快照。成功清 dirty（保留失败态：关窗兜底会再试一次）。
    pub fn flush_settings(&mut self) {
        self.flush_settings_inner(true);
    }

    fn flush_settings_inner(&mut self, notify_on_err: bool) {
        let snapshot = self.settings.cloned();
        let saved = config::save(&snapshot);
        #[cfg(not(target_arch = "wasm32"))]
        if saved.is_ok() {
            self.save_pending.set(false);
        }
        if let Err(e) = saved {
            log::error!("Failed to save settings: {e}");
            if notify_on_err {
                let loc = self.locale();
                let text = crate::i18n::tr!(loc, "settings.save_failed", error = e).into_owned();
                if !self.toasts.cloned().iter().any(|t| t.text == text) {
                    self.push_toast(ToastKind::Error, text);
                }
            }
        }
    }

    /// 为新一轮运行重置取消态并返回本次批次共享的原子取消旗标。
    pub fn reset_cancel(&mut self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel.set(false);
        self.cancel_flag.set(Arc::clone(&flag));
        flag
    }

    /// 立即请求取消当前运行批次：同步置位 UI 状态与原子旗标（wasm 主动通知 JS 引擎）。
    pub fn request_cancel(&mut self) {
        self.cancel.set(true);
        self.cancel_flag.peek().store(true, Ordering::Release);
        #[cfg(target_arch = "wasm32")]
        crate::transcoder::web::cancel_active();
    }

    pub fn close_settings(&mut self) {
        self.show_settings.set(false);
        focus_element("settings-btn");
    }

    pub fn close_compat(&mut self) {
        self.show_compat.set(false);
        focus_element("more-btn");
    }

    pub fn close_preview(&mut self) {
        let row_id = *self.show_preview.peek();
        self.show_preview.set(None);
        if let Some(id) = row_id {
            focus_element(&format!("task-row-{id}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{format_bytes, js_string_literal};

    #[test]
    fn format_bytes_formats_kb_and_mb() {
        assert_eq!(format_bytes(0), "0.00 KB");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes(1536 * 1024), "1.50 MB");
    }

    #[test]
    fn js_string_literal_escapes_quotes_backslashes_and_controls() {
        assert_eq!(js_string_literal("task-row-1"), "\"task-row-1\"");
        assert_eq!(
            js_string_literal("a'b\"c\\d\n</script>"),
            "\"a'b\\\"c\\\\d\\n\\u003c/script\\u003e\""
        );
    }
}
