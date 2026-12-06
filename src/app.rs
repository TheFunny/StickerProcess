//! 根组件与全局信号状态。
//!
//! 任务仍以 `Arc<Mutex<Transcoder>>` 共享给后台 worker（共享模式不变），
//! 另存少量"显示镜像"字段，让 UI 渲染时**不加锁**（worker 转码期间会长期持有锁）。
//! Phase B：`Settings` 成为全部可配置项的唯一事实源，变更即时同步写盘。

use crate::components::{
    drop_zone::DropZone, progress_bar::ProgressBar, settings_panel::SettingsPanel,
    task_list::TaskList, toast::Toast, toast::ToastKind, toolbar::Toolbar,
};
use crate::config::{self, Settings};
use crate::media::MediaFile;
use crate::transcoder::{Status, Transcoder};
use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static TOAST_ID: AtomicU64 = AtomicU64::new(1);
static TASK_ID: AtomicU64 = AtomicU64::new(1);

/// Toast 淡出时长（ms）。**与 `app.css` 里 `.toast` 的 transition 时长必须是同一个数**
/// ——两处各持一份，跨文件共享不了：比 CSS 长则通知已全透明却继续占着 DOM（实测差
/// 50ms 时约 67ms 空窗），比 CSS 短则淡出被硬切断。
const TOAST_FADE_MS: u64 = 350;
const MAX_VISIBLE_TOASTS: usize = 4;

/// Cap the toast stack to `max` entries, evicting the oldest non-undo toast first.
fn trim_toasts(list: &mut Vec<Toast>, max: usize) {
    while list.len() > max {
        let drop_idx = list.iter().position(|t| !t.undo).unwrap_or(0);
        list.remove(drop_idx);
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
}

/// 队列中的一个任务：稳定行 id + 共享 Transcoder（逻辑层）+ 显示镜像（渲染层）。
#[derive(Clone, Debug)]
pub struct TaskEntry {
    pub id: u64,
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
            id: TASK_ID.fetch_add(1, Ordering::Relaxed),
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

/// clear_all 的收集件：排空队列并保留原下标以支持撤销恢复。
fn take_all_for_undo(list: &mut Vec<TaskEntry>) -> Vec<(usize, TaskEntry)> {
    list.drain(..).enumerate().collect()
}

/// 网页端按文件名 + 字节长度去重。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn has_duplicate_bytes(tasks: &[TaskEntry], name: &str, len: usize) -> bool {
    tasks
        .iter()
        .any(|e| e.mirror.input_path == name && e.mirror.input_size == len as u64)
}

/// clear_done 的收集件：按**原下标**拆出 Done 任务、其余保序。抽成函数是因为
/// 撤销回插依赖"原下标"记账——测试必须驱动同一份实现，复刻循环在 clear_done
/// 改坏下标记账时照样绿。
fn split_done(list: Vec<TaskEntry>) -> (Vec<TaskEntry>, Vec<(usize, TaskEntry)>) {
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for (pos, entry) in list.into_iter().enumerate() {
        if entry.mirror.status == Status::Done {
            removed.push((pos, entry));
        } else {
            kept.push(entry);
        }
    }
    (kept, removed)
}

/// 把撤销槽里的条目按原下标升序回插。删除期间队列可能又变短（撤销前删了别的
/// 任务），下标越界时贴到末尾——原位回插才能还原原序。
fn reinsert_removed(list: &mut Vec<TaskEntry>, removed: Vec<(usize, TaskEntry)>) {
    for (index, entry) in removed {
        let at = index.min(list.len());
        list.insert(at, entry);
    }
}

/// 从待撤销条目中挑出仍处于 `Probing` 状态的任务（删除期间原探测若完成已被丢弃，
/// 回插后必须重新派发探测，否则任务永驻 Probing、Run 永久不可用）。
fn probing_entries(removed: &[(usize, TaskEntry)]) -> Vec<TaskEntry> {
    removed
        .iter()
        .filter(|(_, entry)| entry.mirror.status == Status::Probing)
        .map(|(_, entry)| entry.clone())
        .collect()
}

/// 同步桌面端 `preview://` 协议的路径白名单（仅允许队列内任务的输入与输出路径）。
#[cfg(not(target_arch = "wasm32"))]
fn sync_preview_allowlist(list: &[TaskEntry]) {
    let paths = list.iter().flat_map(|e| {
        std::iter::once(PathBuf::from(&e.mirror.input_path))
            .chain(e.mirror.output_path.clone())
    });
    crate::preview::sync_allowed(paths);
}

/// 桌面后台探测并发上限：按 CPU 核心数夹在 2..=8，避免批量拖入上百个文件时
/// 同时打开过多 ffmpeg/IO 解码句柄或打满 tokio blocking pool。
#[cfg(not(target_arch = "wasm32"))]
fn probe_concurrency_limit() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
}

#[cfg(not(target_arch = "wasm32"))]
fn probe_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| tokio::sync::Semaphore::new(probe_concurrency_limit()))
}

/// 更新任务大小系数；若任务原本已完成，切回 Pending 以便按新系数重跑。
fn apply_factor_update(t: &mut Transcoder, factor: f64) {
    if let Some(f) = t.size_factor.as_mut() {
        *f = factor;
    }
    if t.status == Status::Done {
        t.status = Status::Pending;
    }
}

/// 统计队列当前常驻内存的总字节数（输入 + 已生成输出）。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn queue_memory_bytes(tasks: &[TaskEntry]) -> u64 {
    tasks.iter().fold(0u64, |acc, e| {
        acc.saturating_add(e.mirror.input_size)
            .saturating_add(e.mirror.output_size.unwrap_or(0))
    })
}

/// 当前正在运行的任务上下文（供进度条显示文件名与重试轮次）。
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveTask {
    pub name: String,
    pub retry: u8,
    pub max_retry: u8,
}

/// 系统文件管理器展示名（工具栏打开目录提示用）。
#[cfg(not(target_arch = "wasm32"))]
pub fn file_manager_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Finder"
    } else if cfg!(target_os = "windows") {
        "Explorer"
    } else {
        "File Manager"
    }
}

/// 产物操作按钮文案：桌面按系统显示 "Reveal in …"，Web 显示下载文案。
pub fn output_action_label(web_label: &'static str) -> &'static str {
    #[cfg(target_arch = "wasm32")]
    {
        web_label
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = web_label;
        match file_manager_name() {
            "Finder" => "Reveal in Finder",
            "Explorer" => "Reveal in Explorer",
            _ => "Reveal in File Manager",
        }
    }
}

/// 人类可读的字节大小（≥1 MiB 进位到 MB，统一两位小数）。
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} KB", bytes as f64 / 1024.0)
    }
}

/// 异步安排浏览器焦点回到指定 DOM 元素（关闭弹窗/菜单或上下键导航行时使用）。
pub fn focus_element(id: &str) {
    let _ = document::eval(&format!(
        "requestAnimationFrame(() => document.getElementById('{id}')?.focus())"
    ));
}

/// 全部界面状态（signals）。`Signal<T>` 为 Copy，可按值传递。
#[derive(Clone, Copy)]
pub struct UiState {
    pub tasks: Signal<Vec<TaskEntry>>,
    /// 全部可配置项（唯一事实源，变更即时同步落盘）。
    pub settings: Signal<Settings>,
    /// 设置面板开关。
    pub show_settings: Signal<bool>,
    /// 当前打开预览的任务下标。
    pub show_preview: Signal<Option<usize>>,
    /// 兼容性报告弹窗开关。
    pub show_compat: Signal<bool>,
    /// 工具栏溢出菜单开关（纳入全局 Esc 与快捷键门禁）。
    pub menu_open: Signal<bool>,
    pub running: Signal<bool>,
    pub overall_progress: Signal<f32>,
    /// [桌面] 有未落盘的设置修改（关窗兜底 flush 据此决定是否补写）。
    /// wasm 即时写 localStorage，无去抖窗口，不需要此状态。
    #[cfg(not(target_arch = "wasm32"))]
    pub save_pending: Signal<bool>,
    /// [桌面] 设置修改代数：每次修改递增，旧去抖任务见代数不匹配即退场——
    /// 只有最新一次修改的任务真正写盘，等价于原同步写的单写者保序。
    #[cfg(not(target_arch = "wasm32"))]
    pub save_epoch: Signal<u64>,
    /// [桌面] 输出目录可写性探测缓存 `(dir, writable)`，由工具栏与设置面板共用。
    #[cfg(not(target_arch = "wasm32"))]
    pub dir_write_ok: Signal<Option<(String, bool)>>,
    /// 行内转码进度 (任务下标, 0..=1)，仅 Processing 期间有值。
    /// 刻意不放进 TaskMirror：镜像随 tasks 信号整表订阅，10Hz 进度写入会把
    /// TaskList/Summary/Toolbar/Preview 全部标脏重跑（它们的数字在 10Hz 尺度
    /// 上从不变化）。独立信号 = 只有读它的任务行被唤醒。
    /// 顺序执行（同时至多一个任务在跑），单槽足够，增删队列无需同步。
    pub progress: Signal<Option<(usize, f32)>>,
    /// 当前正在执行的任务上下文（文件名与重试轮次）。
    pub active_task: Signal<Option<ActiveTask>>,
    /// 当前阶段说明（例如首次加载 ffmpeg.wasm 核心）。
    pub active_stage: Signal<Option<&'static str>>,
    /// 取消标记：runner 在每次尝试前检查；运行中的任务经 cancel_flag 中断 ffmpeg。
    pub cancel: Signal<bool>,
    pub toasts: Signal<Vec<Toast>>,
    /// 最近一次删除的撤销槽（`undo_remove` 消费）。
    pub undo: Signal<Option<UndoSlot>>,
}

impl UiState {
    /// 锁定第 index 个任务执行 `f`，随后刷新显示镜像并通知订阅者。
    pub fn with_task<R>(
        &mut self,
        index: usize,
        f: impl FnOnce(&mut Transcoder) -> R,
    ) -> Option<R> {
        self.tasks.with_mut(|list| {
            let entry = list.get_mut(index)?;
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

    /// UI 专属镜像字段（progress/elapsed/error）的唯一修改入口。
    /// 派生自 Transcoder 的镜像（status/factor/output_size）请走 `with_task`。
    /// 这两个方法是任务镜像的全部写入口，勿直接 `tasks.with_mut` 改镜像字段。
    pub fn touch_entry(&mut self, index: usize, f: impl FnOnce(&mut TaskMirror)) {
        self.tasks.with_mut(|list| {
            if let Some(entry) = list.get_mut(index) {
                f(&mut entry.mirror);
            }
        });
    }
    /// 修改设置；桌面 300ms 单飞去抖落盘，wasm 即时写 localStorage。
    ///
    /// 桌面原先逐键同步写：每键 = Settings 克隆 + toml 序列化 + create_dir_all +
    /// fs::write + rename，Windows+Defender 下 rename 可达数十 ms，直接落在
    /// 渲染帧上（路径输入框逐键触发）。去抖不牺牲原同步写的保序性质：写盘只
    /// 发生在去抖任务里，代数保证单写者，且单执行器上快照与写盘之间无 await
    /// ——不会交错出撕裂/旧值覆盖新值。去抖窗口内的尾写由 App 的 CloseRequested
    /// 兜底（wry handler 先于 dioxus 关窗处理执行）。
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
                // 期间又有修改 → 新任务（更高代数）负责写盘，本任务退场
                if ctx.save_epoch.cloned() == epoch {
                    ctx.flush_settings();
                }
            });
        }

        // wasm：localStorage 同步写 ~1KB，无窗口生命周期钩子语义，保持即时写
        #[cfg(target_arch = "wasm32")]
        self.flush_settings();
    }

    /// 落盘当前设置快照。成功清 dirty（保留失败态：关窗兜底会再试一次）。
    pub fn flush_settings(&mut self) {
        let snapshot = self.settings.cloned();
        let saved = config::save(&snapshot);
        #[cfg(not(target_arch = "wasm32"))]
        if saved.is_ok() {
            self.save_pending.set(false);
        }
        if let Err(e) = saved {
            log::error!("Failed to save settings: {e}");
            // wasm 无日志后端、release 桌面无控制台——只写 log 时设置静默丢失。
            // 逐键触发下按文案去重：持续失败（磁盘满/存储禁用）不刷屏，
            // 通知退场后下次保存尝试仍会重新提示。
            let text = format!("Failed to save settings: {e}");
            if !self.toasts.cloned().iter().any(|t| t.text == text) {
                self.push_toast(ToastKind::Error, text);
            }
        }
    }

    /// 推送一条通知。普通通知停留 3.6 秒后渐出移除；错误通知不自动消失，等用户点 ✕
    /// ——失败是这工具的常态，3.6 秒根本看不完原因。返回通知 id。
    pub fn push_toast(&mut self, kind: ToastKind, text: impl Into<String>) -> u64 {
        self.push_toast_inner(kind, text, false)
    }

    /// `undo = true` 的通知带"Undo"按钮，停留更久（3.6s 对"我点错了"太短）。
    fn push_toast_inner(&mut self, kind: ToastKind, text: impl Into<String>, undo: bool) -> u64 {
        let toast = Toast {
            id: TOAST_ID.fetch_add(1, Ordering::Relaxed),
            kind,
            text: text.into(),
            leaving: false,
            undo,
        };
        let id = toast.id;
        self.toasts.with_mut(|list| {
            list.push(toast);
            if undo {
                // 撤销槽只有一个：新删除顶掉旧的，旧通知上的 Undo 就成了假按钮
                list.iter_mut().for_each(|t| t.undo = t.id == id);
            }
            trim_toasts(list, MAX_VISIBLE_TOASTS);
        });
        let hold = match (undo, kind) {
            (true, _) => Some(6000),
            (false, ToastKind::Error) => None,
            (false, _) => Some(3600),
        };
        if let Some(hold) = hold {
            self.fade_out_toast(id, hold);
        }
        id
    }

    /// 用户点 ✕：立即渐出并移除。
    pub fn dismiss_toast(&self, id: u64) {
        self.fade_out_toast(id, 0);
    }

    /// Dismiss all currently visible toasts together.
    pub fn dismiss_all_toasts(&self) {
        let mut toasts = self.toasts;
        let ids: Vec<u64> = toasts.with_mut(|list| {
            list.iter_mut()
                .map(|t| {
                    t.leaving = true;
                    t.id
                })
                .collect()
        });
        if ids.is_empty() {
            return;
        }
        spawn_forever(async move {
            crate::timers::sleep(std::time::Duration::from_millis(TOAST_FADE_MS)).await;
            toasts.with_mut(|list| list.retain(|t| !ids.contains(&t.id)));
        });
    }

    /// 等 `hold_ms` 后渐出，再等淡出时长移除（自动到期与手动关闭共用）。
    fn fade_out_toast(&self, id: u64, hold_ms: u64) {
        let mut toasts = self.toasts;
        // spawn_forever 而非 spawn：后者绑定"当前 scope"（= 点 ✕ 的 TaskRow），
        // 行随删除卸载会连带取消计时任务 → toast 永不移除（实测 toast 3 armed 后
        // 102s 无 leaving）。计时器是全局一次性工作，挂 ROOT 存活到应用退出。
        spawn_forever(async move {
            crate::timers::sleep(std::time::Duration::from_millis(hold_ms)).await;
            toasts.with_mut(|list| {
                if let Some(t) = list.iter_mut().find(|t| t.id == id) {
                    t.leaving = true;
                }
            });
            crate::timers::sleep(std::time::Duration::from_millis(TOAST_FADE_MS)).await;
            toasts.with_mut(|list| list.retain(|t| t.id != id));
        });
    }

    /// 添加文件，仅保留受支持的扩展名。每个新任务在后台线程探测时长/编码。
    /// 桌面专属（web 走 `add_file_bytes`：浏览器只给字节，没有路径）。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn add_files(&mut self, files: Vec<PathBuf>) {
        let mut added = Vec::new();
        let mut skipped = Vec::new();
        let mut duplicates = Vec::new();
        self.tasks.with_mut(|list| {
            let mut seen: std::collections::HashSet<String> =
                list.iter().map(|e| e.mirror.input_path.clone()).collect();
            for path in files {
                let ext = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|s| s.to_ascii_lowercase());
                match ext.as_deref() {
                    Some(ext) if crate::media::is_supported(ext) => {
                        let key = path.to_string_lossy().into_owned();
                        if !seen.insert(key.clone()) {
                            duplicates.push(key);
                            continue;
                        }
                        list.push(TaskEntry::new(MediaFile::new(&path)));
                        added.push(list.len() - 1);
                    }
                    _ => {
                        log::warn!("Skipped unsupported file: {}", path.display());
                        skipped.push(path.display().to_string());
                    }
                }
            }
            sync_preview_allowlist(list);
        });
        self.report_skipped(skipped);
        self.report_duplicates(duplicates);
        for index in added {
            self.spawn_probe(index);
        }
    }

    /// 网页端：前端文件字节直接入队（扩展名、重复项、单项大小、队列总量四项检查）。
    #[cfg(target_arch = "wasm32")]
    pub fn add_file_bytes(&mut self, name: String, data: Vec<u8>) {
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        if !ext.as_deref().is_some_and(crate::media::is_supported) {
            log::warn!("Skipped unsupported file: {name}");
            self.report_skipped(vec![name]);
            return;
        }
        if has_duplicate_bytes(&self.tasks.read(), &name, data.len()) {
            self.report_duplicates(vec![name]);
            return;
        }
        if data.len() > crate::media::MAX_WEB_INPUT_BYTES {
            self.push_toast(
                ToastKind::Warn,
                format!("{name} exceeds the 64 MiB browser input limit"),
            );
            return;
        }
        let queued = queue_memory_bytes(&self.tasks.read());
        if queued.saturating_add(data.len() as u64) > crate::media::MAX_WEB_QUEUE_BYTES as u64 {
            self.push_toast(
                ToastKind::Warn,
                format!("{name} exceeds the 128 MiB browser queue limit"),
            );
            return;
        }
        let index = self.tasks.with_mut(|list| {
            list.push(TaskEntry::new(MediaFile::from_bytes(data, name)));
            list.len() - 1
        });
        self.spawn_probe(index);
    }

    /// 被静默丢弃的文件必须让用户看见（拖入 10 个只进 8 个时，日志没人看）。
    /// 多个时只报数量 + 首例，避免刷屏。
    fn report_skipped(&mut self, skipped: Vec<String>) {
        match skipped.as_slice() {
            [] => {}
            [one] => {
                self.push_toast(ToastKind::Warn, format!("Skipped unsupported file: {one}"));
            }
            many => {
                self.push_toast(
                    ToastKind::Warn,
                    format!(
                        "Skipped {} unsupported files (e.g. {})",
                        many.len(),
                        many[0]
                    ),
                );
            }
        }
    }

    fn report_duplicates(&mut self, duplicates: Vec<String>) {
        match duplicates.as_slice() {
            [] => {}
            [one] => {
                let name = std::path::Path::new(one)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(one);
                self.push_toast(ToastKind::Info, format!("Skipped duplicate file: {name}"));
            }
            many => {
                self.push_toast(
                    ToastKind::Info,
                    format!("Skipped {} duplicate files", many.len()),
                );
            }
        }
    }

    /// 后台探测第 index 个任务（check_input），完成后回写状态与时长。
    fn spawn_probe(&mut self, index: usize) {
        let Some(entry) = self.tasks.cloned().get(index).cloned() else {
            return;
        };
        let task_arc = Arc::clone(&entry.transcoder);
        let mut ctx = *self;
        spawn(async move {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let Ok(permit) = probe_semaphore().acquire().await else {
                    return;
                };
                // 等待并发名额期间任务可能已被删除或离开 Probing，提前让出名额。
                let still_probing = {
                    let list = ctx.tasks.read();
                    Self::entry_index(&list, &entry)
                        .and_then(|i| list.get(i))
                        .is_some_and(|e| e.mirror.status == Status::Probing)
                };
                if !still_probing {
                    return;
                }
                // 探测在克隆上做、不持 transcoder 锁：挂起的 IO 不会把锁永久占住，
                // 超时后的 Alert 回写与 Re-run/删除仍可安全在主线程 lock。
                let file = task_arc
                    .lock()
                    .map(|t| t.media_file.clone())
                    .map_err(|e| e.to_string());
                let awaited = crate::runner::run_blocking(
                    move || -> Result<crate::media::MediaFile, String> {
                        let mut file = file?;
                        file.probe()?;
                        Ok(file)
                    },
                )
                .await;
                drop(permit);
                // 扁平化 JoinError 包装（与 runner 同一模式）
                let result = match awaited {
                    Ok(inner) => inner,
                    Err(e) => Err(format!("join error: {e}")),
                };
                Self::write_back_probe(&mut ctx, &entry, result.map(Some));
            }
            #[cfg(target_arch = "wasm32")]
            {
                // web：probe() 恒 Ok；时长/APNG 由 JS 原生元数据回填
                let (name, data) = {
                    let Ok(t) = task_arc.lock() else {
                        // 锁中毒直接 return 会让任务永驻 Probing：
                        // run_all 的等待循环空转、start_run 永久拒绝开跑。
                        // 回写 Alert 落地（与第二处锁分支/桌面 join 失败一致）。
                        Self::write_back_probe(
                            &mut ctx,
                            &entry,
                            Err("transcoder lock poisoned".to_string()),
                        );
                        return;
                    };
                    match (t.media_file.display_name(), t.media_file.bytes_arc()) {
                        (name, Some(bytes)) => (name, bytes),
                        (name, None) => (name, Arc::from([])),
                    }
                };
                let probe = crate::transcoder::web::native_probe(&name, &data).await;
                let result = (|| {
                    let Ok(mut t) = task_arc.lock() else {
                        return Err("transcoder lock poisoned".to_string());
                    };
                    t.media_file.set_duration(probe.duration);
                    // 扩展名 png 实为动画 PNG → 纠正为 APNG（走 ffmpeg-wasm 引擎）
                    if probe.apng {
                        t.media_file.set_type(crate::media::MediaType::Video(
                            crate::media::VideoType::Apng,
                        ));
                    }
                    t.probe()
                })();
                Self::write_back_probe(&mut ctx, &entry, result.map(|()| None));
            }
        });
    }

    /// 按共享 Transcoder 找当前下标；数字下标会被删除/插入/Undo 改变。
    fn entry_index(tasks: &[TaskEntry], entry: &TaskEntry) -> Option<usize> {
        tasks
            .iter()
            .position(|e| Arc::ptr_eq(&e.transcoder, &entry.transcoder))
    }
    /// 探测结果回写（状态翻转 + 错误镜像），含 Arc::ptr_eq 任务校验。
    fn write_back_probe(
        ctx: &mut UiState,
        entry: &TaskEntry,
        probed: Result<Option<crate::media::MediaFile>, String>,
    ) {
        // 数字下标只代表启动探测时的快照。空闲期删除、插入或 Undo 会移动
        // 队列；按共享 Transcoder 重新定位，找不到才把这次回写视为无效。
        let tasks = ctx.tasks.read();
        let Some(index) = Self::entry_index(&tasks, entry) else {
            return;
        };
        drop(tasks);
        // 仅回写仍处于 Probing 的任务：
        // - Run 已接管（Processing）时不撞 worker 锁也不抹掉运行状态；
        // - 并发探测或探测超时后（Pending/Done/Alert）不重复覆盖已有状态。
        if !matches!(
            ctx.tasks.read().get(index),
            Some(e) if e.mirror.status == Status::Probing
        ) {
            return;
        }
        let error = probed.as_ref().err().cloned();
        let status = if error.is_some() {
            Status::Alert
        } else {
            Status::Pending
        };
        ctx.with_task(index, move |t| {
            // 桌面：探测在克隆上完成，结果整体换回（wasm 原地写过，为 None）
            if let Ok(Some(file)) = probed {
                t.media_file = file;
            }
            t.status = status;
        });
        if let Some(err) = error {
            ctx.touch_entry(index, |e| e.error = Some(err));
        }
    }

    /// 一键下载全部 Done 任务的产物（web：纯 Rust Store-mode 打包成单个 `.zip`
    /// 同步触发一次浏览器下载——保留点击手势、避免多文件拦截，且无需逐份克隆输出字节）。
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
        if let Some(e) = bundle_err {
            self.push_toast(ToastKind::Error, format!("Failed to bundle ZIP archive: {e}"));
            return;
        }
        if builder.is_empty() {
            self.push_toast(
                ToastKind::Error,
                "No finished files available to download",
            );
            return;
        }
        let zip_bytes = match builder.finish() {
            Ok(bytes) => bytes,
            Err(e) => {
                self.push_toast(ToastKind::Error, format!("Failed to finalize ZIP archive: {e}"));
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
            self.push_toast(ToastKind::Error, "Failed to download ZIP archive");
        } else if missing > 0 {
            self.push_toast(
                ToastKind::Warn,
                format!("Skipped {missing} file(s) with missing output"),
            );
        }
    }
    /// 重试/重跑单个任务：立即按单任务模式启动转码（保留用户系数）。
    pub fn retry_task(&mut self, index: usize) {
        self.start_run_single(index);
    }

    /// 立即仅重跑第 `index` 个任务。
    pub fn start_run_single(&mut self, index: usize) {
        if self.running.cloned() {
            return;
        }
        let eligible = self
            .tasks
            .read()
            .get(index)
            .is_some_and(|e| !matches!(e.mirror.status, Status::Probing | Status::Processing));
        if !eligible {
            return;
        }
        self.with_task(index, |t| t.status = Status::Pending);
        self.touch_entry(index, |e| e.error = None);
        self.launch_run(crate::runner::RunScope::Single(index));
    }

    /// 更新任务系数；已完成任务会自动退回 Pending。
    pub fn set_task_factor(&mut self, index: usize, factor: f64) {
        self.with_task(index, |t| apply_factor_update(t, factor));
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
        let row_id = (*self.show_preview.peek())
            .and_then(|i| self.tasks.peek().get(i).map(|e| e.id));
        self.show_preview.set(None);
        if let Some(id) = row_id {
            focus_element(&format!("task-row-{id}"));
        }
    }

    /// 移除单个任务（任意状态）。删除一律留撤销槽——误点 ✕ 与按 Delete 同一个口。
    pub fn remove_task(&mut self, index: usize) {
        let removed = self.tasks.with_mut(|list| {
            if index >= list.len() {
                return None;
            }
            let entry = list.remove(index);
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
            Some((index, entry))
        });
        let Some((index, entry)) = removed else {
            return;
        };
        if self.show_preview.peek().is_some() {
            self.show_preview.set(None);
        }
        let name = entry.mirror.input_path.clone();
        let id = self.push_toast_inner(ToastKind::Info, format!("Removed {name}"), true);
        self.undo.set(Some(UndoSlot {
            toast_id: id,
            removed: vec![(index, entry)],
        }));
    }

    /// 批量重试全部失败（Failed）或超限（Over limit）任务。
    pub fn retry_failed(&mut self) {
        if self.running.cloned() {
            return;
        }
        let targets: Vec<usize> = self
            .tasks
            .read()
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.mirror.status, Status::Alert | Status::SizeExcess))
            .map(|(i, _)| i)
            .collect();
        if targets.is_empty() {
            return;
        }
        for idx in targets {
            self.with_task(idx, |t| t.status = Status::Pending);
            self.touch_entry(idx, |e| e.error = None);
        }
        self.start_run();
    }

    /// 清空全部任务（可撤销）。
    pub fn clear_all(&mut self) {
        if self.running.cloned() {
            return;
        }
        let mut removed = Vec::new();
        self.tasks.with_mut(|list| {
            removed = take_all_for_undo(list);
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
        });
        if removed.is_empty() {
            return;
        }
        self.show_preview.set(None);
        let id = self.push_toast_inner(
            ToastKind::Info,
            format!("Removed {} task(s)", removed.len()),
            true,
        );
        self.undo.set(Some(UndoSlot {
            toast_id: id,
            removed,
        }));
    }

    /// 移除全部已完成（Done）任务。一次删一批，同样可撤销。
    pub fn clear_done(&mut self) {
        let mut removed = Vec::new();
        self.tasks.with_mut(|list| {
            // retain 会压缩下标，撤销要按原位回插——收集走 split_done（原下标记账）
            let (kept, rem) = split_done(std::mem::take(list));
            *list = kept;
            removed = rem;
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
        });
        if removed.is_empty() {
            return;
        }
        if self.show_preview.peek().is_some() {
            self.show_preview.set(None);
        }
        let id = self.push_toast_inner(
            ToastKind::Info,
            format!("Removed {} finished task(s)", removed.len()),
            true,
        );
        self.undo.set(Some(UndoSlot {
            toast_id: id,
            removed,
        }));
    }

    /// 撤销最近一次删除。按钮只挂在对应通知上，故必须核对通知 id：
    /// 3.6 秒内删了两次时，旧通知上的撤销不能把新删的任务放回去。
    pub fn undo_remove(&mut self, toast_id: u64) {
        // 运行中回插会移动队列下标，而 runner 持有的是开跑时的 index——
        // 状态/进度/大小会写到别的行，被移位的 Processing 行还会永驻僵尸态
        // （start_run 的 Processing 门从此拒绝开跑）。保留槽位，跑完仍可撤销。
        if self.running.cloned() {
            return;
        }
        let Some(slot) = self.undo.cloned() else {
            return;
        };
        if slot.toast_id != toast_id {
            return;
        }
        self.undo.set(None);
        let to_reprobe = probing_entries(&slot.removed);
        // removed 按原下标升序，逐个回插即还原原序
        self.tasks.with_mut(|list| {
            reinsert_removed(list, slot.removed);
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
        });
        for entry in to_reprobe {
            let index = {
                let list = self.tasks.read();
                Self::entry_index(&list, &entry)
            };
            if let Some(index) = index {
                self.spawn_probe(index);
            }
        }
        // 撤销后这条通知立刻退场（它的定时器随后找不到 id，自然空转）
        self.toasts
            .with_mut(|list| list.retain(|t| t.id != toast_id));
    }

    /// Ctrl+Enter：运行中 → 取消；否则开跑（与工具栏 Run/Cancel 同一状态机）。
    pub fn start_run_or_cancel(&mut self) {
        if self.running.cloned() {
            self.cancel.set(true);
        } else {
            self.start_run();
        }
    }

    /// Ctrl+O / Cmd+O：原生多选框，入队口仍是 `add_files`（与 Add File 按钮同一条路）。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pick_input_files(&mut self) {
        let mut ctx = *self;
        spawn(async move {
            let exts: Vec<&str> = crate::media::exts().collect();
            let picked = rfd::AsyncFileDialog::new()
                .add_filter("Supported media", &exts)
                .pick_files()
                .await;
            if let Some(files) = picked {
                let paths: Vec<PathBuf> =
                    files.into_iter().map(|f| f.path().to_path_buf()).collect();
                ctx.add_files(paths);
            }
        });
    }

    /// 点击 Run：建输出目录后启动异步转码循环。
    /// 已完成（Done）的任务不重跑——要重转点行内 Re-run 或调整系数。
    pub fn start_run(&mut self) {
        if self.running.cloned() || self.tasks.cloned().is_empty() {
            return;
        }
        if !self
            .tasks
            .cloned()
            .iter()
            .any(|task| task.mirror.status != Status::Done)
        {
            self.push_toast(
                ToastKind::Info,
                "Nothing to run — every task is done (use Re-run to redo one)",
            );
            return;
        }
        if self
            .tasks
            .cloned()
            .iter()
            .any(|task| matches!(task.mirror.status, Status::Probing | Status::Processing))
        {
            self.push_toast(ToastKind::Info, "Waiting for probing to finish");
            return;
        }
        self.launch_run(crate::runner::RunScope::All);
    }

    fn launch_run(&mut self, scope: crate::runner::RunScope) {
        // wasm：无输出目录概念，跳过创建与校验
        #[cfg(not(target_arch = "wasm32"))]
        {
            let settings = self.settings.peek().clone();
            if settings.output_dir.trim().is_empty() {
                self.push_toast(ToastKind::Error, "Output folder is not set");
                return;
            }
            let output_dir = PathBuf::from(settings.output_dir.trim());
            if !output_dir.exists()
                && let Err(e) = std::fs::create_dir(&output_dir)
            {
                log::error!("Failed to create output directory: {:?}", e);
                self.push_toast(
                    ToastKind::Error,
                    format!("Failed to create output directory: {e}"),
                );
                return;
            }
            // 只读目录 / ACL 拒绝都能通过"存在"校验，但每个任务都会在写盘时失败。
            // 开跑前写一次就能立刻说清楚，不必让用户等一轮全红。
            if !settings.output_dir_writable() {
                self.push_toast(
                    ToastKind::Error,
                    format!("Output folder is not writable: {}", settings.output_dir),
                );
                return;
            }
        }
        self.overall_progress.set(0.0);
        self.cancel.set(false);
        self.running.set(true);

        // 实时进度通道：worker 发送 → 接收端按 ~10Hz 节流合并后写显示镜像
        let (progress_tx, mut progress_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::runner::ProgressUpdate>();
        let tasks = self.tasks;
        let mut progress = self.progress;
        spawn(async move {
            use std::collections::HashMap;

            const FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

            let mut pending: HashMap<usize, f32> = HashMap::new();
            let mut flush = |pending: &mut HashMap<usize, f32>| {
                if pending.is_empty() {
                    return;
                }
                let latest: Vec<_> = pending.drain().collect();
                for (index, pct) in latest {
                    // 仅 Processing 期间写进度：worker 退出后残留的 100% 更新
                    // 不得复活 runner 已清掉的进度条（否则 Done 行显示进度
                    // 而非文件大小）。写独立信号、不碰 tasks——见 UiState::progress。
                    let processing = tasks
                        .peek()
                        .get(index)
                        .is_some_and(|e| matches!(e.mirror.status, Status::Processing));
                    if processing {
                        progress.set(Some((index, pct)));
                    }
                }
            };

            #[cfg(not(target_arch = "wasm32"))]
            {
                use tokio::time::MissedTickBehavior;
                let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    let closed = tokio::select! {
                        _ = ticker.tick() => false,
                        msg = progress_rx.recv() => match msg {
                            Some(update) => {
                                pending.insert(update.index, update.pct.clamp(0.0, 1.0));
                                continue;
                            }
                            None => true,
                        }
                    };
                    flush(&mut pending);
                    if closed {
                        break;
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            {
                // wasm：tokio time/select 不可用——轮询收件箱 + setTimeout 步进
                loop {
                    crate::timers::sleep(FLUSH_INTERVAL).await;
                    while let Ok(update) = progress_rx.try_recv() {
                        pending.insert(update.index, update.pct.clamp(0.0, 1.0));
                    }
                    let closed = progress_rx.is_closed();
                    flush(&mut pending);
                    if closed {
                        break;
                    }
                }
            }
        });

        spawn(crate::runner::run_tasks(*self, progress_tx, scope));
    }

    /// 打开输出目录（桌面）。失败弹 toast 而不是只写日志——web 端没有日志后端，
    /// 而桌面端用户也不看终端。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_output_dir(&mut self) {
        let dir = self.settings.peek().output_dir.clone();
        if let Err(e) = open_folder(&dir) {
            log::error!("failed to open output dir '{dir}': {e}");
            self.push_toast(
                ToastKind::Error,
                format!("Failed to open output folder: {e}"),
            );
        }
    }

    /// 在系统文件管理器中定位输出文件（桌面），失败时弹错误 toast。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn reveal_output_file(&mut self, path: &std::path::Path) {
        if let Err(e) = reveal_file(path) {
            log::error!("failed to reveal output file '{}': {e}", path.display());
            self.push_toast(
                ToastKind::Error,
                format!("Failed to reveal output file: {e}"),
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
                self.push_toast(ToastKind::Error, "Download failed");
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
    /// 桌面专属：web 无文件系统，工具栏/设置面板在 wasm 下根本不渲染该行。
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

/// 窗口级原生监听桥（只装一次）：弹窗焦点陷阱 + 全局快捷键。
///
/// 陷阱用原生 Tab 循环手写，而不是把背景设 `inert`：背景内容散在 .app 的多个
/// 兄弟节点上，得为它加一层 `display: contents` 包装，而 inert 用在这里还要求
/// 元素 omit 属性（假值也照样生效），dioxus 的自定义属性没有这个语义。
///
/// 快捷键挂在 window 上而不是 DOM 上：点掉按钮/关掉弹窗后焦点落到 body，事件
/// 就不再经过 .app；原生监听顺带能**同步** preventDefault（dioxus 事件管线的
/// prevent_default 是异步的，拦不住浏览器默认动作）。web 端不接管 Ctrl+O：
/// 浏览器自身的"打开文件"拦不住，两条路径同时弹框更糟，而浏览器那个行为本身
/// 可接受。末尾永不 resolve —— eval 通道在 JS 代码返回后会被关闭，留着挂起的
/// Promise 才能一直 `dioxus.send` 回来。
///
/// （弹窗内滚轮不做转发：滚动容器是弹窗自身，见 app.css 的 `.modal-settings`。）
fn native_bridge_js() -> String {
    #[cfg(target_arch = "wasm32")]
    let open_branch = "";
    #[cfg(not(target_arch = "wasm32"))]
    let open_branch =
        "else if (e.key === 'o' || e.key === 'O') { e.preventDefault(); dioxus.send('open'); }";
    format!(
        r#"
if (!window.__stp_keys) {{
    window.__stp_keys = true;
    window.addEventListener('keydown', (e) => {{
        if (e.key === 'Escape') {{
            if (document.activeElement && document.activeElement.matches('input.num')) {{
                return;
            }}
            dioxus.send('escape');
            return;
        }}
        // 弹窗打开时 Tab 在弹窗内循环（初始焦点在 backdrop 上，第一次 Tab 进正文）
        if (e.key === 'Tab') {{
            const modal = document.querySelector('.modal');
            if (modal) {{
                const stops = [...modal.querySelectorAll('button, input, select, textarea, a[href], [tabindex]')]
                    .filter((el) => el.tabIndex >= 0 && !el.disabled && el.offsetParent !== null);
                if (!stops.length) {{ e.preventDefault(); return; }}
                const first = stops[0], last = stops[stops.length - 1], active = document.activeElement;
                const inside = modal.contains(active);
                if (e.shiftKey) {{
                    if (!inside || active === first) {{ e.preventDefault(); last.focus(); }}
                }} else if (!inside || active === last) {{
                    e.preventDefault(); first.focus();
                }}
            }}
        }}
        const isMac = navigator.platform.toUpperCase().includes('MAC');
        const mod = isMac ? (e.metaKey && !e.ctrlKey) : (e.ctrlKey && !e.metaKey);
        if (!mod || e.altKey || e.repeat) return;
        if (e.key === 'Enter') {{
            e.preventDefault();
            if (document.activeElement && document.activeElement.matches('input.num')) {{
                document.activeElement.blur();
                setTimeout(() => dioxus.send('run'), 20);
            }} else {{
                dioxus.send('run');
            }}
        }}
        {open_branch}
    }}, true);
    dioxus.send('ready');
}}
await new Promise(() => {{}});
"#
    )
}

#[cfg(test)]
mod tests {
    use super::{Status, TaskEntry, UiState, reinsert_removed, split_done};
    use crate::media::MediaFile;
    use std::path::Path;

    /// 路径即身份（mirror.input_path 就是 display_name）。
    fn entries(names: &[&str]) -> Vec<TaskEntry> {
        names
            .iter()
            .map(|n| TaskEntry::new(MediaFile::new(Path::new(n))))
            .collect()
    }

    fn names(list: &[TaskEntry]) -> Vec<String> {
        list.iter().map(|e| e.mirror.input_path.clone()).collect()
    }

    #[test]
    fn probe_writeback_follows_task_after_reindex() {
        let target = TaskEntry::new(MediaFile::new(Path::new("target.mp4")));
        let mut list = vec![
            TaskEntry::new(MediaFile::new(Path::new("a.mp4"))),
            target.clone(),
        ];

        // 探测启动后删除目标前面的任务；旧下标 1 已失效，但身份仍在。
        list.remove(0);
        list.insert(0, TaskEntry::new(MediaFile::new(Path::new("new.mp4"))));

        assert_eq!(UiState::entry_index(&list, &target), Some(1));
    }

    #[test]
    fn undo_reinsert_restores_original_order() {
        // 收集走 clear_done 的同一份实现（split_done），回插走 reinsert_removed：
        // 下标记账两端都是真件——clear_done 改坏收集/下标，此测试必须红
        let mut list = entries(&["a.mp4", "b.mp4", "c.mp4", "d.mp4", "e.mp4"]);
        list[1].mirror.status = Status::Done;
        list[3].mirror.status = Status::Done;
        let (mut kept, removed) = split_done(list);
        assert_eq!(names(&kept), ["a.mp4", "c.mp4", "e.mp4"]);
        // 撤销槽记的是**原**下标
        assert_eq!(removed.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 3]);
        reinsert_removed(&mut kept, removed);
        assert_eq!(names(&kept), ["a.mp4", "b.mp4", "c.mp4", "d.mp4", "e.mp4"]);
    }

    #[test]
    fn undo_reinsert_clamps_stale_index() {
        let mut list = entries(&["a.mp4"]);
        // 槽里的下标来自更长的队列（撤销前又删过任务）——贴到末尾，不 panic
        reinsert_removed(
            &mut list,
            vec![(7, TaskEntry::new(MediaFile::new(Path::new("x.mp4"))))],
        );
        assert_eq!(names(&list), ["a.mp4", "x.mp4"]);
    }

    #[test]
    fn undo_collects_only_probing_entries_for_reprobe() {
        let mut removed = vec![
            (0, TaskEntry::new(MediaFile::new(Path::new("probing.mp4")))),
            (1, TaskEntry::new(MediaFile::new(Path::new("done.mp4")))),
            (2, TaskEntry::new(MediaFile::new(Path::new("pending.mp4")))),
        ];
        removed[1].1.mirror.status = Status::Done;
        removed[2].1.mirror.status = Status::Pending;

        let reprobe = super::probing_entries(&removed);
        assert_eq!(reprobe.len(), 1);
        assert_eq!(reprobe[0].mirror.input_path, "probing.mp4");

        let mut list = entries(&["keep.mp4"]);
        reinsert_removed(&mut list, removed);
        assert_eq!(
            UiState::entry_index(&list, &reprobe[0]),
            Some(0),
            "reprobe entry must resolve to its reinserted index"
        );
    }

    #[test]
    fn queue_memory_bytes_counts_inputs_and_outputs() {
        let mut a = TaskEntry::new(MediaFile::from_bytes(vec![1; 100], "a.png".into()));
        a.mirror.output_size = Some(40);
        let mut b = TaskEntry::new(MediaFile::from_bytes(vec![2; 200], "b.mp4".into()));
        b.mirror.output_size = Some(60);
        let c = TaskEntry::new(MediaFile::from_bytes(vec![3; 50], "c.gif".into()));
        assert_eq!(super::queue_memory_bytes(&[a, b, c]), 450);

        let mut huge = TaskEntry::new(MediaFile::from_bytes(vec![], "huge.mp4".into()));
        huge.mirror.input_size = u64::MAX - 10;
        huge.mirror.output_size = Some(100);
        assert_eq!(super::queue_memory_bytes(&[huge]), u64::MAX);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn probe_concurrency_limit_is_clamped() {
        let limit = super::probe_concurrency_limit();
        assert!((2..=8).contains(&limit));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn probe_semaphore_bounds_concurrency() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sem = Arc::new(tokio::sync::Semaphore::new(2));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let sem = Arc::clone(&sem);
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let completed = Arc::clone(&completed);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.unwrap();
                let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                completed.fetch_add(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= 2);
        assert_eq!(completed.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn trim_toasts_caps_stack_and_preserves_undo() {
        use super::{Toast, ToastKind, trim_toasts};

        let make = |id: u64, undo: bool| Toast {
            id,
            kind: ToastKind::Info,
            text: format!("t{id}"),
            leaving: false,
            undo,
        };
        let mut list = vec![
            make(1, true),
            make(2, false),
            make(3, false),
            make(4, false),
            make(5, false),
        ];
        trim_toasts(&mut list, 4);
        let ids: Vec<u64> = list.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 3, 4, 5]);
    }

    #[test]
    fn apply_factor_update_marks_done_pending_and_keeps_others() {
        use super::{Status, Transcoder, apply_factor_update};

        let mut done = Transcoder::new(MediaFile::new(Path::new("a.mp4")));
        done.status = Status::Done;
        done.size_factor = Some(1.0);
        apply_factor_update(&mut done, 0.8);
        assert_eq!(done.size_factor, Some(0.8));
        assert_eq!(done.status, Status::Pending);

        let mut over = Transcoder::new(MediaFile::new(Path::new("b.mp4")));
        over.status = Status::SizeExcess;
        over.size_factor = Some(0.7);
        apply_factor_update(&mut over, 0.5);
        assert_eq!(over.size_factor, Some(0.5));
        assert_eq!(over.status, Status::SizeExcess);
    }

    #[test]
    fn clear_all_undo_reinsert_restores_all() {
        use super::{has_duplicate_bytes, take_all_for_undo};

        let mut list = entries(&["a.mp4", "b.mp4", "c.mp4"]);
        let removed = take_all_for_undo(&mut list);
        assert!(list.is_empty());
        reinsert_removed(&mut list, removed);
        assert_eq!(names(&list), ["a.mp4", "b.mp4", "c.mp4"]);

        let bytes_list = vec![TaskEntry::new(MediaFile::from_bytes(
            vec![1, 2, 3],
            "x.png".into(),
        ))];
        assert!(has_duplicate_bytes(&bytes_list, "x.png", 3));
        assert!(!has_duplicate_bytes(&bytes_list, "x.png", 4));
        assert!(!has_duplicate_bytes(&bytes_list, "y.png", 3));
    }

    #[test]
    fn format_bytes_formats_kb_and_mb() {
        use super::format_bytes;

        assert_eq!(format_bytes(0), "0.00 KB");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes(1536 * 1024), "1.50 MB");
    }
}

#[component]
pub fn App() -> Element {
    let ctx = UiState {
        tasks: use_signal(Vec::new),
        settings: use_signal(config::load),
        show_settings: use_signal(|| false),
        show_preview: use_signal(|| None),
        show_compat: use_signal(|| false),
        menu_open: use_signal(|| false),
        running: use_signal(|| false),
        overall_progress: use_signal(|| 0.0f32),
        progress: use_signal(|| None),
        active_task: use_signal(|| None),
        active_stage: use_signal(|| None),
        #[cfg(not(target_arch = "wasm32"))]
        save_pending: use_signal(|| false),
        #[cfg(not(target_arch = "wasm32"))]
        save_epoch: use_signal(|| 0u64),
        #[cfg(not(target_arch = "wasm32"))]
        dir_write_ok: use_signal(|| None),
        cancel: use_signal(|| false),
        toasts: use_signal(Vec::new),
        undo: use_signal(|| None),
    };

    // 主题属性挂到 <html>，CSS 变量按 [data-theme="dark"] 覆盖；随设置持久化。
    // "system" 档：读取 prefers-color-scheme 并监听系统切换实时回写。
    // 派生信号：settings 其它字段改动（如目录逐键写入）不重跑本 effect，
    // 只有 theme 变化才重新注入。
    let theme = use_memo(move || ctx.settings.read().theme);
    use_effect(move || {
        match theme() {
            config::Theme::System => {
                document::eval(
                    "(() => {
                        const mq = window.matchMedia('(prefers-color-scheme: dark)');
                        const apply = () => document.documentElement.setAttribute('data-theme', mq.matches ? 'dark' : 'light');
                        window.__stp_theme_handler && mq.removeEventListener('change', window.__stp_theme_handler);
                        window.__stp_theme_handler = apply;
                        mq.addEventListener('change', apply);
                        apply();
                    })()",
                );
            }
            mode => {
                let attr = match mode {
                    config::Theme::Dark => "dark",
                    config::Theme::Light | config::Theme::System => "light",
                };
                document::eval(&format!(
                    "window.__stp_theme_handler && (() => {{
                        window.matchMedia('(prefers-color-scheme: dark)')
                            .removeEventListener('change', window.__stp_theme_handler);
                        window.__stp_theme_handler = null;
                    }})();
                    document.documentElement.setAttribute('data-theme', '{attr}')"
                ));
            }
        }
    });

    use_context_provider(move || ctx);

    // 设置去抖的关窗兜底：300ms 窗口内改完就关会丢尾写。wry handler 在
    // app.tick() 里执行，先于 dioxus 的 CloseRequested 处理——这里是最后时机。
    // 只读 save_pending，无待写时连磁盘都不碰。
    #[cfg(not(target_arch = "wasm32"))]
    let _save_on_close = dioxus::desktop::use_wry_event_handler(move |event, _| {
        use dioxus::desktop::WindowEvent;
        use dioxus::desktop::tao::event::Event;
        if matches!(
            event,
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } | Event::LoopDestroyed
        ) && ctx.save_pending.cloned()
        {
            let mut writer = ctx;
            writer.flush_settings();
        }
    });

    // 全局快捷键走 window 级原生监听 + eval 通道回传，而不是挂在 DOM 上：
    // 点掉一个按钮/关掉弹窗后焦点会落到 body，事件就不再经过 .app，挂根的
    // 方案会静默失效；原生监听还顺带能**同步** preventDefault（dioxus 事件
    // 管线的 prevent_default 是异步的，拦不住浏览器默认动作）。
    use_effect(move || {
        let mut ctx = ctx;
        let mut keys = document::eval(&native_bridge_js());
        spawn(async move {
            loop {
                let msg = match keys.recv::<String>().await {
                    Ok(msg) => msg,
                    Err(e) => {
                        log::error!("key bridge closed: {e}");
                        break;
                    }
                };
                if msg == "escape" {
                    if ctx.menu_open.cloned() {
                        ctx.menu_open.set(false);
                        focus_element("more-btn");
                    } else if ctx.show_settings.cloned() {
                        ctx.close_settings();
                    } else if ctx.show_preview.cloned().is_some() {
                        ctx.close_preview();
                    } else if ctx.show_compat.cloned() {
                        ctx.close_compat();
                    }
                    continue;
                }
                // 弹窗或菜单打开时不代理快捷键（此刻 Run 按钮或菜单正接管焦点）
                if ctx.menu_open.cloned()
                    || ctx.show_settings.cloned()
                    || ctx.show_preview.cloned().is_some()
                    || ctx.show_compat.cloned()
                {
                    continue;
                }
                match msg.as_str() {
                    "run" => ctx.start_run_or_cancel(),
                    // 装没装上只能靠这一行确认：桥断了快捷键就是静默失效
                    "ready" => log::info!("key bridge installed"),
                    #[cfg(not(target_arch = "wasm32"))]
                    "open" => ctx.pick_input_files(),
                    _ => {}
                }
            }
        });
    });

    // 网页端 PWA：注册 Service Worker 离线缓存壳与 29.5 MB ffmpeg-core-st.wasm
    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        document::eval(
            "if ('serviceWorker' in navigator && (location.protocol === 'https:' || location.hostname === 'localhost' || location.hostname === '127.0.0.1')) {
                navigator.serviceWorker.register('./sw.js', { scope: './' }).catch(() => {});
            }",
        );
    });

    #[cfg(target_arch = "wasm32")]
    let pwa_head = rsx! {
        document::Link { rel: "manifest", href: "manifest.webmanifest" }
        document::Meta { name: "theme-color", content: "#3b82f6" }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let pwa_head = rsx! {};

    rsx! {
        // 浏览器标签页 + 分享卡片（OG）：资源路径全部相对页面 base（同 glue
        // 注入套路；favicon.png/og-image.png 随 assets 手动 cp 到 web 根）。
        document::Title { "Sticker Process" }
        document::Meta { name: "description", content: "Convert images and videos into Telegram stickers — right in your browser, nothing uploaded." }
        document::Meta { property: "og:title", content: "Sticker Process" }
        document::Meta { property: "og:description", content: "Image/video → Telegram sticker converter running fully client-side (WASM)." }
        document::Meta { property: "og:type", content: "website" }
        document::Meta { property: "og:image", content: "og-image.png" }
        document::Link { rel: "icon", r#type: "image/png", href: "favicon.png" }
        {pwa_head}
        style { {include_str!("app.css")} }
        DropZone {
            Toolbar {}
            TaskList {}
            crate::components::summary::SummaryBar {}
            ProgressBar {}
            SettingsPanel {}
            crate::components::compat::CompatModal {}
            crate::components::preview::PreviewModal {}
            crate::components::toast::ToastContainer {}
        }
    }
}
