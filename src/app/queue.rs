//! 任务队列管理：入队去重、后台探测、删除与撤销回插、运行启动。

#[cfg(not(target_arch = "wasm32"))]
use super::platform::sync_preview_allowlist;
use super::state::{TaskEntry, TaskId, UiState, UndoSlot};
use crate::components::toast::ToastKind;
use crate::i18n::tr;
use crate::media::MediaFile;
use crate::transcoder::{Status, Transcoder};
use dioxus::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// 撤销恢复前过滤掉已重复入队或超出 Web 队列内存上限的条目。
fn filter_undo_restorable(
    existing: &[TaskEntry],
    removed: Vec<(usize, TaskEntry)>,
    max_web_bytes: Option<u64>,
) -> Vec<(usize, TaskEntry)> {
    let mut used_bytes = max_web_bytes.map(|_| queue_memory_bytes(existing));
    let mut kept: Vec<(usize, TaskEntry)> = Vec::with_capacity(removed.len());
    for (idx, entry) in removed {
        let is_dup = existing.iter().chain(kept.iter().map(|(_, e)| e)).any(|e| {
            if max_web_bytes.is_some() {
                e.mirror.input_path == entry.mirror.input_path
                    && e.mirror.input_size == entry.mirror.input_size
            } else {
                e.mirror.input_path == entry.mirror.input_path
            }
        });
        if is_dup {
            continue;
        }
        if let (Some(limit), Some(acc)) = (max_web_bytes, used_bytes.as_mut()) {
            let entry_bytes = entry
                .mirror
                .input_size
                .saturating_add(entry.mirror.output_size.unwrap_or(0));
            if acc.saturating_add(entry_bytes) > limit {
                continue;
            }
            *acc = acc.saturating_add(entry_bytes);
        }
        kept.push((idx, entry));
    }
    kept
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

/// clear_done 的收集件：按**原下标**拆出 Done 任务、其余保序。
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

/// 把撤销槽里的条目按原下标升序回插。下标越界时贴到末尾以还原原序。
fn reinsert_removed(list: &mut Vec<TaskEntry>, removed: Vec<(usize, TaskEntry)>) {
    for (index, entry) in removed {
        let at = index.min(list.len());
        list.insert(at, entry);
    }
}

/// 从待撤销条目中挑出仍处于 `Probing` 状态的任务（回插后必须重新派发探测）。
fn probing_entries(removed: &[(usize, TaskEntry)]) -> Vec<TaskEntry> {
    removed
        .iter()
        .filter(|(_, entry)| entry.mirror.status == Status::Probing)
        .map(|(_, entry)| entry.clone())
        .collect()
}

/// 桌面后台探测并发上限：按 CPU 核心数夹在 2..=8。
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

/// 文件夹递归展开的深度与单次文件数上限（防误拖根目录或符号链接环拖垮队列）。
#[cfg(not(target_arch = "wasm32"))]
const MAX_DIR_DEPTH: usize = 8;
#[cfg(not(target_arch = "wasm32"))]
const MAX_EXPANDED_FILES: usize = 2_000;

/// 展开输入路径中的文件夹：
/// - 显式拖入的文件原样保留（不支持的扩展名仍交给调用方报 skipped）；
/// - 文件夹按 DFS 递归收集受支持媒体文件（跳过隐藏项与符号链接，按文件名排序），
///   避免目录里的 `.DS_Store` / `README.txt` 刷屏告警。
///
/// 返回 `(展开后的路径, 是否触及文件数上限)`。
#[cfg(not(target_arch = "wasm32"))]
fn expand_input_paths(paths: Vec<PathBuf>) -> (Vec<PathBuf>, bool) {
    expand_input_paths_with_limit(paths, MAX_EXPANDED_FILES)
}

#[cfg(not(target_arch = "wasm32"))]
fn expand_input_paths_with_limit(paths: Vec<PathBuf>, max_files: usize) -> (Vec<PathBuf>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    for path in paths {
        if out.len() >= max_files {
            truncated = true;
            break;
        }
        if !path.is_dir() {
            out.push(path);
            continue;
        }
        let mut stack = vec![(path, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if out.len() >= max_files {
                truncated = true;
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut children: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    // 跳过隐藏文件/目录与符号链接（防目录环）
                    let hidden = e.file_name().to_str().is_some_and(|n| n.starts_with('.'));
                    let is_symlink = e.file_type().map(|t| t.is_symlink()).unwrap_or(true);
                    !hidden && !is_symlink
                })
                .map(|e| e.path())
                .collect();
            children.sort();
            let mut subdirs = Vec::new();
            for child in children {
                if out.len() >= max_files {
                    truncated = true;
                    break;
                }
                if child.is_dir() {
                    if depth < MAX_DIR_DEPTH {
                        subdirs.push((child, depth + 1));
                    }
                } else if child
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(crate::media::is_supported)
                {
                    out.push(child);
                }
            }
            // 逆序入栈，保证按字典序深度优先遍历
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }
    (out, truncated)
}

impl UiState {
    /// 添加文件（含拖入文件夹递归展开），仅保留受支持的扩展名。每个新任务在后台线程探测时长/编码。
    /// 桌面专属（web 走 `add_file_bytes`：浏览器只给字节，没有路径）。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn add_files(&mut self, files: Vec<PathBuf>) {
        let (files, truncated) = expand_input_paths(files);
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
                        let entry = TaskEntry::new(MediaFile::new(&path));
                        let id = entry.id;
                        list.push(entry);
                        added.push(id);
                    }
                    _ => {
                        log::warn!("Skipped unsupported file: {}", path.display());
                        skipped.push(path.display().to_string());
                    }
                }
            }
            sync_preview_allowlist(list);
        });
        if truncated {
            let loc = self.locale();
            self.push_toast(
                ToastKind::Warn,
                tr!(loc, "queue.folder_scan_limit", limit = MAX_EXPANDED_FILES),
            );
        }
        self.report_skipped(skipped);
        self.report_duplicates(duplicates);
        for id in added {
            self.spawn_probe(id);
        }
    }

    /// 当前队列已占用的字节数（用于读文件前预检，避免超出上限后才白读入 WASM 内存）。
    #[cfg(target_arch = "wasm32")]
    pub fn web_queue_bytes(&self) -> u64 {
        queue_memory_bytes(&self.tasks.peek())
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
            let loc = self.locale();
            self.push_toast(
                ToastKind::Warn,
                tr!(loc, "drop_zone.web_file_too_large", name = name),
            );
            return;
        }
        let queued = queue_memory_bytes(&self.tasks.read());
        if queued.saturating_add(data.len() as u64) > crate::media::MAX_WEB_QUEUE_BYTES as u64 {
            let loc = self.locale();
            self.push_toast(
                ToastKind::Warn,
                tr!(loc, "queue.web_queue_too_large", name = name),
            );
            return;
        }
        let id = self.tasks.with_mut(|list| {
            let entry = TaskEntry::new(MediaFile::from_bytes(data, name));
            let id = entry.id;
            list.push(entry);
            id
        });
        self.spawn_probe(id);
    }

    /// 被静默丢弃的文件必须让用户看见；多个时只报数量 + 首例，避免刷屏。
    fn report_skipped(&mut self, skipped: Vec<String>) {
        let loc = self.locale();
        match skipped.as_slice() {
            [] => {}
            [one] => {
                self.push_toast(
                    ToastKind::Warn,
                    tr!(loc, "queue.skipped_unsupported_one", name = one),
                );
            }
            many => {
                self.push_toast(
                    ToastKind::Warn,
                    tr!(
                        loc,
                        "queue.skipped_unsupported_other",
                        count = many.len(),
                        first = many[0]
                    ),
                );
            }
        }
    }

    fn report_duplicates(&mut self, duplicates: Vec<String>) {
        let loc = self.locale();
        match duplicates.as_slice() {
            [] => {}
            [one] => {
                let name = std::path::Path::new(one)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(one);
                self.push_toast(
                    ToastKind::Info,
                    tr!(loc, "queue.skipped_duplicate_one", name = name),
                );
            }
            many => {
                self.push_toast(
                    ToastKind::Info,
                    tr!(loc, "queue.skipped_duplicate_other", count = many.len()),
                );
            }
        }
    }

    /// 后台探测指定 `TaskId` 的任务，完成后回写状态与时长。
    fn spawn_probe(&mut self, id: TaskId) {
        let Some(entry) = self.tasks.peek().iter().find(|e| e.id == id).cloned() else {
            return;
        };
        let task_arc = Arc::clone(&entry.transcoder);
        let mut ctx = *self;
        dioxus::core::spawn_forever(async move {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let Ok(permit) = probe_semaphore().acquire().await else {
                    return;
                };
                // 等待并发名额期间任务可能已被删除或离开 Probing，提前让出名额。
                let still_probing = ctx
                    .tasks
                    .peek()
                    .iter()
                    .find(|e| e.id == id)
                    .is_some_and(|e| {
                        Arc::ptr_eq(&e.transcoder, &task_arc) && e.mirror.status == Status::Probing
                    });
                if !still_probing {
                    return;
                }
                // 探测在克隆上做、不持 transcoder 锁：挂起的 IO 不会把锁永久占住。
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
                let result = match awaited {
                    Ok(inner) => inner,
                    Err(e) => Err(format!("join error: {e}")),
                };
                Self::write_back_probe(&mut ctx, id, &task_arc, result);
            }
            #[cfg(target_arch = "wasm32")]
            {
                // web：同样在 MediaFile 克隆上回填时长/APNG，绝不绕过 still_probing 守卫原地改写
                // Transcoder（防止超时/撤销重探产生的迟到探测破坏已进入 Pending/Processing 的任务）。
                let cloned_file = task_arc
                    .lock()
                    .map(|t| t.media_file.clone())
                    .map_err(|_| "transcoder lock poisoned".to_string());
                let mut file = match cloned_file {
                    Ok(f) => f,
                    Err(e) => {
                        Self::write_back_probe(&mut ctx, id, &task_arc, Err(e), None);
                        return;
                    }
                };
                let name = file.display_name();
                let data = file.bytes_arc().unwrap_or_else(|| Arc::from([]));
                let probe = crate::transcoder::web::native_probe(&name, &data).await;
                file.set_duration(probe.duration);
                // 扩展名 png 实为动画 PNG → 纠正为 APNG（走 ffmpeg-wasm 引擎）
                if probe.apng {
                    file.set_type(crate::media::MediaType::Video(
                        crate::media::VideoType::Apng,
                    ));
                }
                let result = file.probe().map(|()| file);
                Self::write_back_probe(&mut ctx, id, &task_arc, result, probe.thumb);
            }
        });
    }

    /// 探测结果回写（状态翻转 + 缩略图 + 错误镜像），按 `TaskId` + `Arc::ptr_eq` + `Probing` 守卫定位。
    fn write_back_probe(
        ctx: &mut UiState,
        id: TaskId,
        task_arc: &Arc<Mutex<Transcoder>>,
        probed: Result<crate::media::MediaFile, String>,
        #[cfg(target_arch = "wasm32")] thumb_url: Option<String>,
    ) {
        // 仅回写仍处于 Probing 且实例一致的任务
        let still_probing = ctx
            .tasks
            .peek()
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|e| {
                Arc::ptr_eq(&e.transcoder, task_arc) && e.mirror.status == Status::Probing
            });
        if !still_probing {
            return;
        }
        let error = probed.as_ref().err().cloned();
        let status = if error.is_some() {
            Status::Alert
        } else {
            Status::Pending
        };
        ctx.with_task(id, move |t| {
            if let Ok(file) = probed {
                t.media_file = file;
            }
            t.status = status;
        });
        #[cfg(target_arch = "wasm32")]
        let has_thumb = thumb_url.is_some();
        #[cfg(not(target_arch = "wasm32"))]
        let has_thumb = false;
        if has_thumb || error.is_some() {
            ctx.touch_entry(id, |e| {
                #[cfg(target_arch = "wasm32")]
                if let Some(url) = thumb_url {
                    e.thumb_url = Some(url);
                }
                if let Some(err) = error {
                    e.error = Some(err);
                }
            });
        }
    }

    /// 重试/重跑单个任务：立即按单任务模式启动转码（保留用户系数）。
    pub fn retry_task(&mut self, id: TaskId) {
        self.start_run_single(id);
    }

    /// 立即仅重跑指定 `TaskId` 的任务（先校验输出目录，校验失败时不擦除原有错误态）。
    pub fn start_run_single(&mut self, id: TaskId) {
        if self.running.cloned() {
            return;
        }
        let eligible = self
            .tasks
            .read()
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|e| !matches!(e.mirror.status, Status::Probing | Status::Processing));
        if !eligible || !self.prepare_run_output_dir() {
            return;
        }
        self.with_task(id, |t| t.status = Status::Pending);
        self.touch_entry(id, |e| {
            e.error = None;
            e.elapsed_ms = None;
        });
        self.spawn_run_unchecked(crate::runner::RunScope::Single(id));
    }

    /// 更新任务系数；已完成任务会自动退回 Pending。
    /// 运行期间直接忽略：后台 worker 正持有 `entry.transcoder` 锁，延迟抵达的
    /// `onblur` 若同步加锁会冻结整个 UI 线程直至当前转码结束。
    pub fn set_task_factor(&mut self, id: TaskId, factor: f64) {
        if *self.running.peek() {
            return;
        }
        self.with_task(id, |t| apply_factor_update(t, factor));
    }

    /// 移除单个任务（非运行期间）。删除一律留撤销槽——误点 ✕ 与按 Delete 同一个口。
    pub fn remove_task(&mut self, id: TaskId) {
        if *self.running.peek() {
            return;
        }
        let removed = self.tasks.with_mut(|list| {
            let pos = list.iter().position(|e| e.id == id)?;
            let entry = list.remove(pos);
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
            Some((pos, entry))
        });
        let Some((index, entry)) = removed else {
            return;
        };
        if *self.show_preview.peek() == Some(id) {
            self.show_preview.set(None);
        }
        let name = entry.mirror.input_path.clone();
        let loc = self.locale();
        let toast_id = self.push_toast_inner(
            ToastKind::Info,
            tr!(loc, "queue.removed_one", name = name),
            true,
        );
        self.undo.set(Some(UndoSlot {
            toast_id,
            removed: vec![(index, entry)],
        }));
    }

    /// 批量重试全部失败（Failed）或超限（Over limit）任务（先做探测态与输出目录校验，
    /// 校验未通过时不提前擦除失败状态与错误详情）。
    pub fn retry_failed(&mut self) {
        if self.running.cloned() {
            return;
        }
        let (targets, has_busy) = {
            let list = self.tasks.read();
            let targets: Vec<TaskId> = list
                .iter()
                .filter(|e| matches!(e.mirror.status, Status::Alert | Status::SizeExcess))
                .map(|e| e.id)
                .collect();
            let has_busy = list
                .iter()
                .any(|task| matches!(task.mirror.status, Status::Probing | Status::Processing));
            (targets, has_busy)
        };
        if targets.is_empty() {
            return;
        }
        if has_busy {
            let loc = self.locale();
            self.push_toast(ToastKind::Info, tr!(loc, "queue.waiting_for_probe"));
            return;
        }
        if !self.prepare_run_output_dir() {
            return;
        }
        for id in targets {
            self.with_task(id, |t| t.status = Status::Pending);
            self.touch_entry(id, |e| {
                e.error = None;
                e.elapsed_ms = None;
            });
        }
        self.spawn_run_unchecked(crate::runner::RunScope::All);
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
        let loc = self.locale();
        let msg = if removed.len() == 1 {
            tr!(loc, "queue.removed_tasks_one")
        } else {
            tr!(loc, "queue.removed_tasks_other", count = removed.len())
        };
        let id = self.push_toast_inner(ToastKind::Info, msg, true);
        self.undo.set(Some(UndoSlot {
            toast_id: id,
            removed,
        }));
    }

    /// 移除全部已完成（Done）任务（非运行期间）。一次删一批，同样可撤销。
    pub fn clear_done(&mut self) {
        if *self.running.peek() {
            return;
        }
        let mut removed = Vec::new();
        self.tasks.with_mut(|list| {
            let (kept, rem) = split_done(std::mem::take(list));
            *list = kept;
            removed = rem;
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
        });
        if removed.is_empty() {
            return;
        }
        let preview_id = *self.show_preview.peek();
        if let Some(preview_id) = preview_id
            && removed.iter().any(|(_, entry)| entry.id == preview_id)
        {
            self.show_preview.set(None);
        }
        let loc = self.locale();
        let msg = if removed.len() == 1 {
            tr!(loc, "queue.removed_done_one")
        } else {
            tr!(loc, "queue.removed_done_other", count = removed.len())
        };
        let id = self.push_toast_inner(ToastKind::Info, msg, true);
        self.undo.set(Some(UndoSlot {
            toast_id: id,
            removed,
        }));
    }

    /// 撤销最近一次删除。核对通知 id 防旧通知误触发，恢复前做去重与 Web 队列内存上限校验。
    pub fn undo_remove(&mut self, toast_id: u64) {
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
        #[cfg(target_arch = "wasm32")]
        let max_web_bytes = Some(crate::media::MAX_WEB_QUEUE_BYTES as u64);
        #[cfg(not(target_arch = "wasm32"))]
        let max_web_bytes = None;
        let restorable = filter_undo_restorable(&self.tasks.peek(), slot.removed, max_web_bytes);
        let to_reprobe = probing_entries(&restorable);
        self.tasks.with_mut(|list| {
            reinsert_removed(list, restorable);
            #[cfg(not(target_arch = "wasm32"))]
            sync_preview_allowlist(list);
        });
        for entry in to_reprobe {
            self.spawn_probe(entry.id);
        }
        self.toasts
            .with_mut(|list| list.retain(|t| t.id != toast_id));
    }

    /// Ctrl+Enter：运行中 → 取消；否则开跑（与工具栏 Run/Cancel 同一状态机）。
    pub fn start_run_or_cancel(&mut self) {
        if self.running.cloned() {
            self.request_cancel();
        } else {
            self.start_run();
        }
    }

    /// 点击 Run：建输出目录后启动异步转码循环。
    /// 已完成（Done）的任务不重跑——要重转点行内 Re-run 或调整系数。
    pub fn start_run(&mut self) {
        if self.running.cloned() {
            return;
        }
        let (empty, has_runnable, has_busy) = {
            let list = self.tasks.read();
            (
                list.is_empty(),
                list.iter().any(|task| task.mirror.status != Status::Done),
                list.iter()
                    .any(|task| matches!(task.mirror.status, Status::Probing | Status::Processing)),
            )
        };
        if empty {
            return;
        }
        if !has_runnable {
            let loc = self.locale();
            self.push_toast(ToastKind::Info, tr!(loc, "queue.nothing_to_run"));
            return;
        }
        if has_busy {
            let loc = self.locale();
            self.push_toast(ToastKind::Info, tr!(loc, "queue.waiting_for_probe"));
            return;
        }
        self.launch_run(crate::runner::RunScope::All);
    }

    /// 校验并按需创建输出目录（桌面端）；校验失败弹错误 toast 并返回 `false`。
    fn prepare_run_output_dir(&mut self) -> bool {
        // wasm：无输出目录概念，直接放行
        #[cfg(not(target_arch = "wasm32"))]
        {
            let settings = self.settings.peek().clone();
            let loc = settings.language.resolve();
            if settings.output_dir.trim().is_empty() {
                self.push_toast(ToastKind::Error, tr!(loc, "queue.output_dir_not_set"));
                return false;
            }
            let output_dir = PathBuf::from(settings.output_dir.trim());
            if !output_dir.exists()
                && let Err(e) = std::fs::create_dir(&output_dir)
            {
                log::error!("Failed to create output directory: {:?}", e);
                self.push_toast(
                    ToastKind::Error,
                    tr!(loc, "queue.output_dir_create_failed", error = e),
                );
                return false;
            }
            if !settings.output_dir_writable() {
                self.push_toast(
                    ToastKind::Error,
                    tr!(
                        loc,
                        "queue.output_dir_not_writable",
                        dir = settings.output_dir
                    ),
                );
                return false;
            }
        }
        true
    }

    fn launch_run(&mut self, scope: crate::runner::RunScope) {
        if !self.prepare_run_output_dir() {
            return;
        }
        self.spawn_run_unchecked(scope);
    }

    fn spawn_run_unchecked(&mut self, scope: crate::runner::RunScope) {
        self.overall_progress.set(match scope {
            crate::runner::RunScope::All => Some(0.0),
            crate::runner::RunScope::Single(_) => None,
        });
        let cancel_flag = self.reset_cancel();
        self.running.set(true);

        let progress_tx = crate::runner::spawn_progress_pump(self.tasks, self.progress);
        // 用 spawn_forever：行内 Re-run 从 TaskRowView 触发，不能绑在行组件作用域上，
        // 否则行卸载会取消整批运行并把 running 永久卡死在 true。
        dioxus::core::spawn_forever(crate::runner::run_tasks(
            *self,
            progress_tx,
            scope,
            cancel_flag,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Status, TaskEntry, Transcoder, apply_factor_update, filter_undo_restorable,
        has_duplicate_bytes, probing_entries, queue_memory_bytes, reinsert_removed, split_done,
        take_all_for_undo,
    };
    use crate::media::MediaFile;
    use std::path::Path;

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
    fn task_id_follows_entry_after_reindex() {
        let target = TaskEntry::new(MediaFile::new(Path::new("target.mp4")));
        let mut list = vec![
            TaskEntry::new(MediaFile::new(Path::new("a.mp4"))),
            target.clone(),
        ];

        list.remove(0);
        list.insert(0, TaskEntry::new(MediaFile::new(Path::new("new.mp4"))));

        assert_eq!(list.iter().position(|e| e.id == target.id), Some(1));
    }

    #[test]
    fn undo_reinsert_restores_original_order() {
        let mut list = entries(&["a.mp4", "b.mp4", "c.mp4", "d.mp4", "e.mp4"]);
        list[1].mirror.status = Status::Done;
        list[3].mirror.status = Status::Done;
        let (mut kept, removed) = split_done(list);
        assert_eq!(names(&kept), ["a.mp4", "c.mp4", "e.mp4"]);
        assert_eq!(removed.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [1, 3]);
        reinsert_removed(&mut kept, removed);
        assert_eq!(names(&kept), ["a.mp4", "b.mp4", "c.mp4", "d.mp4", "e.mp4"]);
    }

    #[test]
    fn undo_reinsert_clamps_stale_index() {
        let mut list = entries(&["a.mp4"]);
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

        let reprobe = probing_entries(&removed);
        assert_eq!(reprobe.len(), 1);
        assert_eq!(reprobe[0].mirror.input_path, "probing.mp4");

        let mut list = entries(&["keep.mp4"]);
        reinsert_removed(&mut list, removed);
        assert_eq!(
            list.iter().position(|e| e.id == reprobe[0].id),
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
        assert_eq!(queue_memory_bytes(&[a, b, c]), 450);

        let mut huge = TaskEntry::new(MediaFile::from_bytes(vec![], "huge.mp4".into()));
        huge.mirror.input_size = u64::MAX - 10;
        huge.mirror.output_size = Some(100);
        assert_eq!(queue_memory_bytes(&[huge]), u64::MAX);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn probe_semaphore_matches_clamped_concurrency_limit() {
        let limit = super::probe_concurrency_limit();
        assert!((2..=8).contains(&limit));
        assert_eq!(super::probe_semaphore().available_permits(), limit);
    }

    #[test]
    fn apply_factor_update_marks_done_pending_and_keeps_others() {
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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn expand_input_paths_recurses_folders_and_skips_hidden_and_unrelated() {
        let root = crate::test_support::TempPath::dir("drop_folder");
        let sub = root.path().join("nested");
        let hidden_dir = root.path().join(".hidden");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&hidden_dir).unwrap();

        let top_png = root.path().join("a.png");
        let nested_mp4 = sub.join("b.mp4");
        let ignored_txt = sub.join("readme.txt");
        let hidden_png = hidden_dir.join("secret.png");
        let direct_txt = crate::test_support::TempPath::file("direct", "txt");

        std::fs::write(&top_png, b"png").unwrap();
        std::fs::write(&nested_mp4, b"mp4").unwrap();
        std::fs::write(&ignored_txt, b"txt").unwrap();
        std::fs::write(&hidden_png, b"png").unwrap();
        std::fs::write(&direct_txt, b"txt").unwrap();

        let (expanded, truncated) = super::expand_input_paths(vec![
            root.path().to_path_buf(),
            direct_txt.path().to_path_buf(),
        ]);
        assert!(!truncated);
        assert_eq!(
            expanded,
            vec![top_png, nested_mp4, direct_txt.path().to_path_buf()]
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn expand_input_paths_enforces_depth_limit_and_file_cap() {
        let root = crate::test_support::TempPath::dir("drop_limits");
        let mut dir = root.path().to_path_buf();
        let mut inside_limit = None;
        let mut beyond_limit = None;
        for level in 1..=super::MAX_DIR_DEPTH + 1 {
            dir = dir.join(format!("d{level}"));
            std::fs::create_dir_all(&dir).unwrap();
            let f = dir.join(format!("f{level}.png"));
            std::fs::write(&f, b"png").unwrap();
            if level == super::MAX_DIR_DEPTH {
                inside_limit = Some(f);
            } else if level == super::MAX_DIR_DEPTH + 1 {
                beyond_limit = Some(f);
            }
        }

        let (expanded, truncated) = super::expand_input_paths(vec![root.path().to_path_buf()]);
        assert!(!truncated);
        assert!(expanded.contains(inside_limit.as_ref().unwrap()));
        assert!(!expanded.contains(beyond_limit.as_ref().unwrap()));

        let (capped, hit_cap) =
            super::expand_input_paths_with_limit(vec![root.path().to_path_buf()], 2);
        assert!(hit_cap);
        assert_eq!(capped.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn expand_input_paths_skips_symlinks_and_directory_cycles() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::TempPath::dir("drop_symlink");
        let real = root.path().join("real.png");
        std::fs::write(&real, b"png").unwrap();
        symlink(&real, root.path().join("link.png")).unwrap();
        symlink(root.path(), root.path().join("loop_dir")).unwrap();

        let (expanded, truncated) = super::expand_input_paths(vec![root.path().to_path_buf()]);
        assert!(!truncated);
        assert_eq!(expanded, vec![real]);
    }

    #[test]
    fn undo_filter_skips_duplicates_and_enforces_web_memory_cap() {
        let existing = vec![TaskEntry::new(MediaFile::from_bytes(
            vec![0; 60],
            "a.png".into(),
        ))];
        let dup = TaskEntry::new(MediaFile::from_bytes(vec![0; 60], "a.png".into()));
        let fits = TaskEntry::new(MediaFile::from_bytes(vec![0; 30], "b.png".into()));
        let too_big = TaskEntry::new(MediaFile::from_bytes(vec![0; 20], "c.png".into()));

        let kept = filter_undo_restorable(
            &existing,
            vec![(0, dup), (1, fits), (2, too_big)],
            Some(100),
        );
        let names: Vec<_> = kept
            .iter()
            .map(|(_, e)| e.mirror.input_path.as_str())
            .collect();
        assert_eq!(names, vec!["b.png"]);
    }
}
