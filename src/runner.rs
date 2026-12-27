//! 异步转码循环。
//!
//! 结构（Phase E3/E1）：
//! - [`run_tasks`]：外层队列调度循环（基于 [`BatchScheduler`]），分派 [`run_single_task`]
//! - [`run_single_task`]：单个任务的尝试循环（尺寸重试），返回 [`TaskOutcome`]
//! - 取消：由 `UiState::request_cancel` 同步置位当前批次共享的 `Arc<AtomicBool>`
//!   （wasm 同步调用 `web::cancel_active`），引擎侧零轮询感知并中止
//! - 实时进度：`Transcoder::run_with_progress` 经 mpsc 回传（接收端在
//!   `spawn_progress_pump` 中按 ~10Hz 节流合并）
//! - 错误为 `TranscodeError` 枚举；日志覆盖重试/系数调整/取消/完成

use crate::app::{TaskEntry, TaskId, UiState};
use crate::components::toast::ToastKind;
use crate::media::MediaType;
#[cfg(not(target_arch = "wasm32"))]
use crate::transcoder::Engine;
use crate::transcoder::{
    Status, TranscodeError, TranscodeOptions, Transcoder, excess_for, shrunk_factor,
};
use dioxus::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 单个任务的实时进度更新（进度接收循环消费）。
pub struct ProgressUpdate {
    pub task_id: TaskId,
    pub pct: f32,
}

/// 启动实时进度接收循环（~10Hz 节流合并后写独立 `progress` 信号），返回发送端。
pub(crate) fn spawn_progress_pump(
    tasks: Signal<Vec<TaskEntry>>,
    mut progress: Signal<HashMap<TaskId, f32>>,
) -> tokio::sync::mpsc::UnboundedSender<ProgressUpdate> {
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<ProgressUpdate>();
    dioxus::core::spawn_forever(async move {
        const FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

        let mut pending: HashMap<TaskId, f32> = HashMap::new();
        let mut flush = |pending: &mut HashMap<TaskId, f32>| {
            if pending.is_empty() {
                return;
            }
            let latest: Vec<_> = pending.drain().collect();
            let list = tasks.peek();
            let mut updates = Vec::new();
            for (task_id, pct) in latest {
                // 仅 Processing 期间写进度：worker 退出后残留的 100% 更新
                // 不得复活 runner 已清掉的进度条（否则 Done 行显示进度
                // 而非文件大小）。写独立信号、不碰 tasks——见 UiState::progress。
                let processing = list
                    .iter()
                    .find(|e| e.id == task_id)
                    .is_some_and(|e| matches!(e.mirror.status, Status::Processing));
                if processing {
                    updates.push((task_id, pct));
                }
            }
            drop(list);
            if !updates.is_empty() {
                progress.with_mut(|map| {
                    for (task_id, pct) in updates {
                        map.insert(task_id, pct);
                    }
                });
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
                            if update.pct.is_finite() {
                                pending.insert(update.task_id, update.pct.clamp(0.0, 1.0));
                            }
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
                    if update.pct.is_finite() {
                        pending.insert(update.task_id, update.pct.clamp(0.0, 1.0));
                    }
                }
                let closed = progress_rx.is_closed();
                flush(&mut pending);
                if closed {
                    break;
                }
            }
        }
    });
    progress_tx
}

/// 平台无关的阻塞执行桥：桌面走 tokio spawn_blocking 线程池。
/// wasm 侧没有独立线程（直接同步执行即可），故本函数只在桌面存在——
/// 网页端的探测/转码路径各自同步调用，不经过这里。
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn run_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())
}

/// 引擎解析：设置值 + 可用性兜底，返回实际执行的引擎。
/// 可用性兜底：
/// - web 引擎（网页端无桌面运行环境）→ 回落 inprocess
/// - sidecar 且 ffmpeg/libvpx-vp9 不可用 → 回落 inprocess
///
/// 桌面专属：web 端忽略 `Settings.engine`（矩阵即策略，`Engine::for_web` 决定）。
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve_engine(setting: crate::transcoder::Engine) -> Engine {
    match setting {
        Engine::Webcodecs | Engine::FfmpegWasm => {
            log::warn!(
                "engine={} 是网页端引擎，桌面回落 inprocess",
                setting.as_str()
            );
            Engine::Inprocess
        }
        Engine::Sidecar if !sidecar_vp9_available() => {
            log::warn!("engine=sidecar 但 ffmpeg/libvpx-vp9 不可用，回落 inprocess");
            Engine::Inprocess
        }
        other => other,
    }
}

/// sidecar 可用性：查启动时的探测缓存（仅桌面有子进程）。
#[cfg(not(target_arch = "wasm32"))]
fn sidecar_vp9_available() -> bool {
    crate::sidecar_probe::SidecarProbe::probe().is_some_and(|p| p.has_vp9)
}

/// 一次 attempt 后的去向：超限、预算未耗尽且系数仍可继续下调 → Retry，否则 Advance。
/// 纯函数（表驱动测试）；状态/系数的写回留在 run_single_task 的闭包里。
fn decide(excess: Option<f64>, can_shrink: bool, retry: u8, max_retry: u8) -> Decision {
    match excess {
        Some(e) if e > 1.0 && retry < max_retry && can_shrink => Decision::Retry,
        _ => Decision::Advance,
    }
}

#[derive(Debug, PartialEq)]
enum Decision {
    /// 未达重试上限，缩小系数后重跑当前任务。
    Retry,
    /// 进入下一个任务（含 Done / Alert / 重试耗尽）。
    Advance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunScope {
    All,
    Single(TaskId),
}

enum TaskOutcome {
    Done,
    OverLimit,
    Failed(String),
    Cancelled,
}

#[derive(Default)]
struct BatchSummary {
    done: usize,
    over: usize,
    failed: usize,
    cancelled: bool,
    single_error: Option<(String, String)>,
}

impl BatchSummary {
    fn record(&mut self, name: &str, outcome: TaskOutcome) {
        match outcome {
            TaskOutcome::Done => self.done += 1,
            TaskOutcome::OverLimit => self.over += 1,
            TaskOutcome::Failed(err) => {
                self.failed += 1;
                if self.single_error.is_none() {
                    self.single_error = Some((name.to_string(), err));
                }
            }
            TaskOutcome::Cancelled => self.cancelled = true,
        }
    }
}

fn format_batch_summary(summary: &BatchSummary, locale: &str) -> Option<(ToastKind, String)> {
    let mut parts = Vec::new();
    if summary.done > 0 {
        parts.push(crate::i18n::tr!(locale, "runner.part_done", count = summary.done).into_owned());
    }
    if summary.over > 0 {
        parts.push(
            crate::i18n::tr!(locale, "runner.part_over_limit", count = summary.over).into_owned(),
        );
    }
    if summary.failed > 0 {
        parts.push(
            crate::i18n::tr!(locale, "runner.part_failed", count = summary.failed).into_owned(),
        );
    }
    let sep = crate::i18n::tr!(locale, "runner.part_sep");
    if summary.cancelled {
        let msg = if parts.is_empty() {
            crate::i18n::tr!(locale, "runner.cancelled").into_owned()
        } else {
            let joined = parts.join(sep.as_ref());
            crate::i18n::tr!(locale, "runner.cancelled_parts", parts = joined).into_owned()
        };
        return Some((ToastKind::Info, msg));
    }
    if parts.is_empty() {
        return None;
    }
    if summary.done == 0
        && summary.over == 0
        && summary.failed == 1
        && let Some((name, err)) = summary.single_error.as_ref()
    {
        return Some((ToastKind::Error, format!("{name}: {err}")));
    }
    let kind = if summary.failed > 0 {
        ToastKind::Error
    } else if summary.over > 0 {
        ToastKind::Warn
    } else {
        ToastKind::Success
    };
    let joined = parts.join(sep.as_ref());
    Some((
        kind,
        crate::i18n::tr!(locale, "runner.finished", parts = joined).into_owned(),
    ))
}

fn display_file_name(input_path: &str) -> &str {
    Path::new(input_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(input_path)
}

/// 每次显式 Run 分配一个新输出；run_single_task 内的尺寸重试继续复用它。
fn set_output_for_run(
    task: &Arc<Mutex<Transcoder>>,
    output_dir: &str,
    keep_input_name: bool,
) -> Result<(), String> {
    let mut t = task.lock().map_err(|e| e.to_string())?;
    t.set_output_dir(output_dir.trim(), keep_input_name)
        .map_err(|e| e.to_string())?;
    t.output_size = None;
    t.output_bytes = None;
    Ok(())
}

/// 探测等待上限：超过即判挂起，置 Alert 跳过。固定 60s 是 ponytail 上限，
/// 长动图的包求和探测远低于此；需要时再按文件类型区分。
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const PROBE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// 桌面端按并发度分摊每任务解码线程数，避免 N 个并行任务各自拉满 CPU 核心造成过度竞争。
#[cfg(not(target_arch = "wasm32"))]
fn threads_per_job(concurrency: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    (cores / concurrency.max(1)).max(1)
}

struct QueueScan {
    next_ready: Option<TaskEntry>,
    probing: Vec<(TaskId, String)>,
    newly_skipped: bool,
}

/// 批处理队列调度状态（桌面并行与 Web 串行共用）：
/// - 按稳定 `TaskId` 追踪已分派/跳过任务，支持运行中动态追加；
/// - 用真实 `Stopwatch` 记录每个 Probing 任务的开始时刻，避免并发完成打断 select 造成超时漂移。
#[derive(Default)]
struct BatchScheduler {
    dispatched: HashSet<TaskId>,
    skipped_done: HashSet<TaskId>,
    probe_started: HashMap<TaskId, crate::timers::Stopwatch>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    in_flight: usize,
    finished: usize,
}

impl BatchScheduler {
    fn scan_queue(&mut self, snapshot: &[TaskEntry]) -> QueueScan {
        let mut next_ready = None;
        let mut probing = Vec::new();
        let mut newly_skipped = false;
        for entry in snapshot {
            if self.dispatched.contains(&entry.id) {
                continue;
            }
            if entry.mirror.status == Status::Done {
                self.probe_started.remove(&entry.id);
                if self.skipped_done.insert(entry.id) {
                    newly_skipped = true;
                }
                continue;
            }
            if entry.mirror.status == Status::Probing {
                self.probe_started
                    .entry(entry.id)
                    .or_insert_with(crate::timers::Stopwatch::start);
                probing.push((
                    entry.id,
                    display_file_name(&entry.mirror.input_path).to_string(),
                ));
                continue;
            }
            self.probe_started.remove(&entry.id);
            next_ready = Some(entry.clone());
            break;
        }
        QueueScan {
            next_ready,
            probing,
            newly_skipped,
        }
    }

    fn mark_dispatched(&mut self, id: TaskId) {
        self.dispatched.insert(id);
        self.probe_started.remove(&id);
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn mark_in_flight(&mut self) {
        self.in_flight += 1;
    }

    fn mark_finished(&mut self) {
        self.finished += 1;
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn record_worker_done(&mut self, outcome: &TaskOutcome) {
        self.in_flight = self.in_flight.saturating_sub(1);
        if !matches!(outcome, TaskOutcome::Cancelled) {
            self.finished += 1;
        }
    }

    fn take_timed_out_probes(
        &mut self,
        probing: &[(TaskId, String)],
        timeout_ms: u64,
    ) -> Vec<(TaskId, String)> {
        let mut expired = Vec::new();
        for (id, name) in probing {
            if self
                .probe_started
                .get(id)
                .is_some_and(|sw| sw.elapsed_ms() >= timeout_ms)
            {
                self.probe_started.remove(id);
                self.dispatched.insert(*id);
                self.finished += 1;
                expired.push((*id, name.clone()));
            }
        }
        expired
    }

    fn completed_count(&self) -> usize {
        self.skipped_done.len() + self.finished
    }
}

struct BatchRun {
    ctx: UiState,
    progress_tx: tokio::sync::mpsc::UnboundedSender<ProgressUpdate>,
    cancel_flag: Arc<AtomicBool>,
    webcodecs_ok: bool,
    summary: BatchSummary,
    /// 输出目录失败每轮只弹一次 toast；其余行靠各自的 Alert + 错误详情呈现
    output_toasted: bool,
}

impl BatchRun {
    fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Acquire)
    }

    fn update_overall(&mut self, completed: usize) {
        let total = self.ctx.tasks.peek().len().max(1);
        self.ctx
            .overall_progress
            .set(Some((completed as f32 / total as f32).clamp(0.0, 1.0)));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn handle_completion(
        &mut self,
        scheduler: &mut BatchScheduler,
        name: String,
        outcome: TaskOutcome,
    ) {
        scheduler.record_worker_done(&outcome);
        if matches!(outcome, TaskOutcome::Cancelled) {
            self.summary.cancelled = true;
        }
        self.summary.record(&name, outcome);
        self.update_overall(scheduler.completed_count());
    }

    fn fail_timed_out_probes(
        &mut self,
        scheduler: &mut BatchScheduler,
        probing: &[(TaskId, String)],
    ) -> bool {
        let expired = scheduler.take_timed_out_probes(probing, PROBE_TIMEOUT.as_millis() as u64);
        if expired.is_empty() {
            return false;
        }
        let loc = self.ctx.locale();
        let err = crate::i18n::tr!(loc, "runner.probe_timeout", secs = PROBE_TIMEOUT.as_secs())
            .into_owned();
        for (id, name) in expired {
            self.ctx.touch_entry(id, |e| e.error = Some(err.clone()));
            self.ctx.with_task(id, |t| t.status = Status::Alert);
            self.summary.record(&name, TaskOutcome::Failed(err.clone()));
        }
        self.update_overall(scheduler.completed_count());
        true
    }

    /// 为单任务分配输出路径（失败时标记 Alert 并记录一次 toast）。
    fn prepare_entry_output(&mut self, entry: &TaskEntry, name: &str) -> bool {
        let settings = self.ctx.settings.peek().clone();
        if let Err(msg) = set_output_for_run(
            &entry.transcoder,
            &settings.output_dir,
            settings.keep_input_name,
        ) {
            self.ctx
                .touch_entry(entry.id, |e| e.error = Some(msg.clone()));
            self.ctx.with_task(entry.id, |t| t.status = Status::Alert);
            if !self.output_toasted {
                self.output_toasted = true;
                self.ctx.push_toast(ToastKind::Error, msg.clone());
            }
            self.summary.record(name, TaskOutcome::Failed(msg));
            return false;
        }
        true
    }

    /// 串行执行单个任务（用于 Single 模式与 Web 端）；返回是否因取消中断。
    async fn run_entry(
        &mut self,
        entry: &TaskEntry,
        advance_overall_on_error: bool,
        processed_after: usize,
    ) -> bool {
        let name = display_file_name(&entry.mirror.input_path).to_string();
        if !self.prepare_entry_output(entry, &name) {
            if advance_overall_on_error {
                self.update_overall(processed_after);
            }
            return false;
        }

        let outcome = run_single_task(
            &mut self.ctx,
            entry,
            self.progress_tx.clone(),
            Arc::clone(&self.cancel_flag),
            self.webcodecs_ok,
            1,
        )
        .await;
        let cancelled = matches!(outcome, TaskOutcome::Cancelled);
        self.summary.record(&name, outcome);
        if advance_overall_on_error {
            self.update_overall(processed_after);
        }
        cancelled
    }
}

pub async fn run_tasks(
    ctx: UiState,
    progress_tx: tokio::sync::mpsc::UnboundedSender<ProgressUpdate>,
    scope: RunScope,
    cancel_flag: Arc<AtomicBool>,
) {
    // WebCodecs VP9 caps：每次 Run 探一次（glue 已由探测阶段加载，毫秒级）；
    // 桌面恒 true（wasm 分发不执行，值无消费方）
    #[cfg(target_arch = "wasm32")]
    let webcodecs_ok = crate::transcoder::web::webcodecs_supported().await;
    #[cfg(not(target_arch = "wasm32"))]
    let webcodecs_ok = true;

    let mut run = BatchRun {
        ctx,
        progress_tx,
        cancel_flag,
        webcodecs_ok,
        summary: BatchSummary::default(),
        output_toasted: false,
    };

    match scope {
        #[cfg(target_arch = "wasm32")]
        RunScope::All => {
            let mut scheduler = BatchScheduler::default();
            // 动态扫描队列：允许运行中拖入新文件，按稳定 TaskId 去重调度
            loop {
                if run.is_cancelled() {
                    run.summary.cancelled = true;
                    break;
                }
                let snapshot = run.ctx.tasks.peek().clone();
                let scan = scheduler.scan_queue(&snapshot);
                if scan.newly_skipped {
                    run.update_overall(scheduler.completed_count());
                }
                if let Some(entry) = scan.next_ready {
                    scheduler.mark_dispatched(entry.id);
                    let cancelled = run
                        .run_entry(&entry, true, scheduler.completed_count() + 1)
                        .await;
                    if cancelled {
                        log::info!("queue cancelled at '{}'", entry.mirror.input_path);
                        break;
                    }
                    scheduler.mark_finished();
                    continue;
                }
                if !scan.probing.is_empty() {
                    if run.fail_timed_out_probes(&mut scheduler, &scan.probing) {
                        continue;
                    }
                    crate::timers::sleep(PROBE_POLL).await;
                    continue;
                }
                break;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        RunScope::All => {
            let concurrency = usize::from(run.ctx.settings.peek().concurrency.clamp(
                crate::config::MIN_CONCURRENCY,
                crate::config::MAX_CONCURRENCY,
            ));
            let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
            let (done_tx, mut done_rx) =
                tokio::sync::mpsc::unbounded_channel::<(String, TaskOutcome)>();
            let mut scheduler = BatchScheduler::default();

            loop {
                while let Ok((name, outcome)) = done_rx.try_recv() {
                    run.handle_completion(&mut scheduler, name, outcome);
                }

                if run.is_cancelled() {
                    run.summary.cancelled = true;
                    break;
                }

                // 每次扫描最新队列：允许运行中拖入新文件并自动纳入并行调度。
                let snapshot: Vec<TaskEntry> = run.ctx.tasks.peek().clone();
                let scan = scheduler.scan_queue(&snapshot);
                if scan.newly_skipped {
                    run.update_overall(scheduler.completed_count());
                }

                if let Some(entry) = scan.next_ready {
                    if let Ok(permit) = Arc::clone(&sem).try_acquire_owned() {
                        let name = display_file_name(&entry.mirror.input_path).to_string();
                        scheduler.mark_dispatched(entry.id);
                        if !run.prepare_entry_output(&entry, &name) {
                            drop(permit);
                            scheduler.mark_finished();
                            run.update_overall(scheduler.completed_count());
                            continue;
                        }
                        scheduler.mark_in_flight();
                        let mut worker_ctx = run.ctx;
                        let worker_progress = run.progress_tx.clone();
                        let worker_done = done_tx.clone();
                        let worker_cancel = Arc::clone(&run.cancel_flag);
                        let worker_webcodecs = run.webcodecs_ok;
                        spawn(async move {
                            let outcome = run_single_task(
                                &mut worker_ctx,
                                &entry,
                                worker_progress,
                                worker_cancel,
                                worker_webcodecs,
                                concurrency,
                            )
                            .await;
                            drop(permit);
                            let _ = worker_done.send((name, outcome));
                        });
                        continue;
                    }
                    // 并发槽已满：等待任意在途任务结束（取消时在途 worker 会立即回报唤醒）
                    if let Some((name, outcome)) = done_rx.recv().await {
                        run.handle_completion(&mut scheduler, name, outcome);
                    }
                    continue;
                }

                if !scan.probing.is_empty() {
                    if run.fail_timed_out_probes(&mut scheduler, &scan.probing) {
                        continue;
                    }
                    let completed = tokio::select! {
                        msg = done_rx.recv(), if scheduler.in_flight > 0 => msg,
                        _ = crate::timers::sleep(PROBE_POLL) => None,
                    };
                    if let Some((name, outcome)) = completed {
                        run.handle_completion(&mut scheduler, name, outcome);
                    }
                    continue;
                }

                if scheduler.in_flight == 0 {
                    break;
                }

                // 还有在途任务：边等完成边以 50ms 节拍感知运行中新拖入的任务
                let completed = tokio::select! {
                    msg = done_rx.recv() => msg,
                    _ = crate::timers::sleep(PROBE_POLL) => None,
                };
                if let Some((name, outcome)) = completed {
                    run.handle_completion(&mut scheduler, name, outcome);
                }
            }

            // 取消退出前等全部在途 worker 清理半成品并回报完毕，再释放 running 锁
            while scheduler.in_flight > 0 {
                if let Some((name, outcome)) = done_rx.recv().await {
                    run.handle_completion(&mut scheduler, name, outcome);
                } else {
                    break;
                }
            }
        }
        RunScope::Single(target) => {
            let entry = run
                .ctx
                .tasks
                .peek()
                .iter()
                .find(|e| e.id == target)
                .cloned();
            if let Some(entry) = entry {
                let _ = run.run_entry(&entry, false, 1).await;
            }
        }
    }

    let loc = run.ctx.locale();
    if !run.output_toasted
        && let Some((kind, msg)) = format_batch_summary(&run.summary, loc)
    {
        run.ctx.push_toast(kind, msg);
    }
    run.ctx.active_task.set(Vec::new());
    run.ctx.progress.set(HashMap::new());
    run.ctx.active_stage.set(None);
    run.ctx.cancel.set(false);
    run.ctx.running.set(false);
}

/// 执行单次转码尝试（不跨 `.await` 持有锁）。
async fn exec_attempt(
    ctx: &UiState,
    task_arc: &Arc<Mutex<Transcoder>>,
    task_id: TaskId,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<ProgressUpdate>,
    cancel_flag: &Arc<std::sync::atomic::AtomicBool>,
    settings: &crate::config::Settings,
    webcodecs_ok: bool,
) -> Result<(), TranscodeError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (ctx, cancel_flag, webcodecs_ok);
        let task_arc = Arc::clone(task_arc);
        let tx = progress_tx.clone();
        // 引擎解析：设置值 + 可用性兜底（详见 resolve_engine）。
        let engine = resolve_engine(settings.engine);
        let awaited = run_blocking(move || {
            let mut t = task_arc
                .lock()
                .map_err(|e| TranscodeError::Join(e.to_string()))?;
            // 发送侧节流到 50ms：接收端 100ms 才 flush，中间更新全被
            // HashMap 覆盖丢弃——inprocess 每帧 send（30-100 次/秒）只是
            // 白白唤醒 tokio select。UI 有效频率本就是 flush 的 10Hz，不变。
            let mut last_sent: Option<std::time::Instant> = None;
            t.run_with_progress(engine, move |pct| {
                let now = std::time::Instant::now();
                if let Some(prev) = last_sent
                    && now.duration_since(prev) < std::time::Duration::from_millis(50)
                {
                    return;
                }
                last_sent = Some(now);
                // 发送失败仅意味着接收端已关闭，忽略即可
                let _ = tx.send(ProgressUpdate { task_id, pct });
            })
        })
        .await;
        // 扁平化 run_blocking 的 JoinError 包装：内层就是转码结果
        match awaited {
            Ok(inner) => inner,
            Err(e) => Err(TranscodeError::Join(e)),
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = settings;
        // wasm：两段式（锁内 prepare → await JS 引擎 → 锁内 finish），
        // 锁均不跨 await。重试时 prepare_web_job 以收缩后的因子重算 bitrate。
        let job = {
            let mut t = task_arc
                .lock()
                .map_err(|e| TranscodeError::Join(e.to_string()))?;
            t.prepare_web_job(webcodecs_ok)?
        };
        let engine = job.engine;
        let tx = progress_tx.clone();
        let on_progress = move |pct| {
            let _ = tx.send(ProgressUpdate { task_id, pct });
        };
        // 穷尽匹配：Engine 类型一路保留，未知引擎串已不可能出现
        let out = match engine {
            crate::transcoder::Engine::Webcodecs => {
                let fallback_job = (job.kind == "video").then(|| job.clone());
                let tx_fb = progress_tx.clone();
                match crate::transcoder::web::exec_webcodecs(
                    job,
                    Arc::clone(cancel_flag),
                    on_progress,
                )
                .await
                {
                    Ok(bytes) => bytes,
                    Err(TranscodeError::UnsupportedEngine(_)) if fallback_job.is_some() => {
                        let mut stage_sig = ctx.active_stage;
                        crate::transcoder::web::exec_ffmpeg_wasm(
                            fallback_job.unwrap(),
                            Arc::clone(cancel_flag),
                            move |pct| {
                                let _ = tx_fb.send(ProgressUpdate { task_id, pct });
                            },
                            move |stage| stage_sig.set(stage),
                        )
                        .await?
                    }
                    Err(e) => return Err(e),
                }
            }
            crate::transcoder::Engine::FfmpegWasm => {
                let mut stage_sig = ctx.active_stage;
                crate::transcoder::web::exec_ffmpeg_wasm(
                    job,
                    Arc::clone(cancel_flag),
                    on_progress,
                    move |stage| stage_sig.set(stage),
                )
                .await?
            }
            crate::transcoder::Engine::Sidecar | crate::transcoder::Engine::Inprocess => {
                return Err(TranscodeError::UnsupportedEngine(engine.as_str()));
            }
        };
        let mut t = task_arc
            .lock()
            .map_err(|e| TranscodeError::Join(e.to_string()))?;
        t.finish_web_job(out)
    }
}

/// 运行单个任务（含尺寸重试循环）；取消由批次共享的 `cancel_flag` 零轮询送达。
async fn run_single_task(
    ctx: &mut UiState,
    entry: &TaskEntry,
    progress_tx: tokio::sync::mpsc::UnboundedSender<ProgressUpdate>,
    cancel_flag: Arc<AtomicBool>,
    webcodecs_ok: bool,
    concurrency: usize,
) -> TaskOutcome {
    let task_id = entry.id;
    let task_arc = Arc::clone(&entry.transcoder);
    let input_path = &entry.mirror.input_path;
    let name = display_file_name(input_path);

    let mut retry: u8 = 0;
    let mut cancelled = false;
    let mut outcome = TaskOutcome::Done;

    'attempt: loop {
        if cancel_flag.load(Ordering::Acquire) {
            cancelled = true;
            break 'attempt;
        }
        // 每 attempt 重读设置：入口快照会让运行中改的上限/重试数失效，
        // UI 按实时值判超限颜色而 runner 按旧值判 Done —— 显示互相矛盾
        let settings = ctx.settings.peek().clone();
        let max_retry = settings.max_retry;
        ctx.upsert_active_task(crate::app::ActiveTask {
            id: task_id,
            name: name.to_string(),
            retry,
            max_retry,
        });
        let (video_limit, image_limit) = (settings.video_max_size(), settings.image_max_size());
        let retry_shrink = settings.retry_shrink_factor;
        #[cfg(not(target_arch = "wasm32"))]
        let max_threads = threads_per_job(concurrency);
        #[cfg(target_arch = "wasm32")]
        let max_threads = {
            let _ = concurrency;
            0
        };

        ctx.with_task(task_id, |t| {
            t.cancel_flag = Arc::clone(&cancel_flag);
            t.options = TranscodeOptions::from_settings(
                &settings,
                t.media_file.r#type().as_ref(),
                max_threads,
            );
            t.status = Status::Processing;
        });
        ctx.progress.with_mut(|map| {
            map.remove(&task_id);
        });
        ctx.active_stage.set(None);
        ctx.touch_entry(task_id, |e| {
            e.error = None;
            e.elapsed_ms = None;
        });
        if cancel_flag.load(Ordering::Acquire) {
            cancelled = true;
            break 'attempt;
        }

        let stopwatch = crate::timers::Stopwatch::start();
        let result = exec_attempt(
            ctx,
            &task_arc,
            task_id,
            &progress_tx,
            &cancel_flag,
            &settings,
            webcodecs_ok,
        )
        .await;
        ctx.progress.with_mut(|map| {
            map.remove(&task_id);
        });
        ctx.active_stage.set(None);

        let Ok(()) = result else {
            let err = result.unwrap_err();
            if cancel_flag.load(Ordering::Acquire) || matches!(err, TranscodeError::Cancelled) {
                // 取消：不标 Alert，错误详情也不写，状态由下方复位
                cancelled = true;
                log::info!("{name}: cancelled");
            } else {
                // 标记 Alert 后跳到下一个任务；半成品与 cancel 路径同法清理，
                // Re-run 时同步清空旧成品路径/大小，避免镜像残存过期产物。
                log::error!("Failed to process {name}: {err}");
                if let Ok(mut t) = task_arc.lock() {
                    t.discard_output();
                }
                let err_text = err.to_string();
                ctx.touch_entry(task_id, |e| e.error = Some(err_text.clone()));
                ctx.with_task(task_id, |t| t.status = Status::Alert);
                outcome = TaskOutcome::Failed(err_text);
            }
            break 'attempt;
        };

        // 查尺寸 → 调系数 → 决定重试/前进
        let mut size_err: Option<String> = None;
        let decision = ctx
            .with_task(task_id, |t| match t.check_size() {
                Ok(_) => {
                    let excess = excess_for(
                        matches!(t.media_file.r#type(), Some(MediaType::Video(_))),
                        t.output_size,
                        video_limit,
                        image_limit,
                    );
                    let mut can_shrink = false;
                    match excess {
                        Some(e) if e > 1.0 => {
                            if let Some(factor) = t.size_factor.as_mut() {
                                let old = *factor;
                                let new = shrunk_factor(old, e, retry_shrink);
                                can_shrink = new < old;
                                *factor = new;
                                log::warn!(
                                    "{name}: output {:.2} KB over limit ({e:.2}x), \
                                     factor {old:.3} -> {new:.3}",
                                    t.output_size.map_or(0.0, |s| s as f64 / 1024.0),
                                );
                            }
                            t.status = Status::SizeExcess;
                        }
                        Some(_) => t.status = Status::Done,
                        None => t.status = Status::Alert,
                    }
                    decide(excess, can_shrink, retry, max_retry)
                }
                Err(e) => {
                    log::error!("Error check size: {e}");
                    size_err = Some(e.to_string());
                    t.status = Status::Alert;
                    Decision::Advance
                }
            })
            .unwrap_or(Decision::Advance);
        if let Some(msg) = size_err.clone() {
            ctx.touch_entry(task_id, |e| e.error = Some(msg));
        }

        match decision {
            Decision::Retry => {
                retry += 1;
                log::info!("{name}: retrying ({retry}/{max_retry})");
                continue 'attempt;
            }
            Decision::Advance => {
                let done = ctx.tasks.peek().iter().find(|e| e.id == task_id).cloned();
                if let Some(done) = done {
                    let kb = done
                        .mirror
                        .output_size
                        .map_or_else(|| "?".into(), |s| format!("{:.2}KB", s as f64 / 1024.0));
                    match done.mirror.status {
                        Status::Done => {
                            let ms = stopwatch.elapsed_ms();
                            ctx.touch_entry(task_id, |e| e.elapsed_ms = Some(ms));
                            log::info!("{name} -> {kb} in {:.1}s", ms as f64 / 1000.0);
                            outcome = TaskOutcome::Done;
                        }
                        Status::SizeExcess => {
                            log::warn!("{name} still over size limit ({kb})");
                            outcome = TaskOutcome::OverLimit;
                        }
                        Status::Alert => {
                            outcome = TaskOutcome::Failed(
                                size_err.unwrap_or_else(|| "failed to check output size".into()),
                            );
                        }
                        _ => {}
                    }
                }
                break 'attempt;
            }
        }
    }

    ctx.clear_active_task(task_id);
    if cancelled {
        // 半成品输出直接清理，避免残留坏文件
        if let Ok(mut t) = task_arc.lock() {
            t.discard_output();
        }
        ctx.active_stage.set(None);
        ctx.with_task(task_id, |t| t.status = Status::Pending);
        return TaskOutcome::Cancelled;
    }
    outcome
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_arch = "wasm32"))]
    use super::resolve_engine;
    use super::{Decision, decide, set_output_for_run};
    #[cfg(not(target_arch = "wasm32"))] // 唯一模块级使用者是下面两个桌面专属测试
    use crate::transcoder::Engine;

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // resolve_engine 桌面专属（web 矩阵即策略）
    fn resolve_engine_passthrough_valid() {
        assert_eq!(resolve_engine(Engine::Inprocess), Engine::Inprocess);
        // sidecar 直通与否取决于本机 ffmpeg 探测结果，两者都是合法输出
        let sc = resolve_engine(Engine::Sidecar);
        assert!(sc == Engine::Sidecar || sc == Engine::Inprocess);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // resolve_engine 桌面专属（web 矩阵即策略）
    fn resolve_engine_web_engines_fall_back_on_desktop() {
        assert_eq!(resolve_engine(Engine::Webcodecs), Engine::Inprocess);
        assert_eq!(resolve_engine(Engine::FfmpegWasm), Engine::Inprocess);
    }

    #[test]
    fn rerun_uses_current_output_settings_and_clears_old_output() {
        let task = std::sync::Arc::new(std::sync::Mutex::new(crate::transcoder::Transcoder::new(
            crate::media::MediaFile::new(std::path::Path::new("input/clip.mp4")),
        )));
        set_output_for_run(&task, "old", false).unwrap();
        let first = match task.lock() {
            Ok(t) => t.get_output().cloned().unwrap(),
            Err(e) => panic!("task lock poisoned: {e}"),
        };
        match task.lock() {
            Ok(mut t) => {
                t.status = crate::transcoder::Status::Done;
                t.output_size = Some(123);
                t.output_bytes = Some(vec![1, 2, 3]);
            }
            Err(e) => panic!("task lock poisoned: {e}"),
        }
        set_output_for_run(&task, "new", true).unwrap();
        let (second, size, bytes) = match task.lock() {
            Ok(t) => (
                t.get_output().cloned().unwrap(),
                t.output_size,
                t.output_bytes.is_some(),
            ),
            Err(e) => panic!("task lock poisoned: {e}"),
        };
        assert_ne!(first, second);
        assert!(second.starts_with("new"));
        assert!(
            second
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("clip-")
        );
        assert_eq!(size, None);
        assert!(!bytes);
    }

    #[test]
    fn engine_parse_ffmpeg_wasm_roundtrip() {
        use crate::transcoder::Engine;

        let engine = Engine::parse("ffmpeg-wasm").expect("ffmpeg-wasm must parse");
        assert_eq!(engine.as_str(), "ffmpeg-wasm");
        assert_eq!(Engine::parse(engine.as_str()), Some(Engine::FfmpegWasm));
    }

    /// 尺寸重试决策的完整去向表（AGENTS 契约：图片不空转、耗尽停 SizeExcess）。
    #[test]
    fn decide_table_covers_retry_and_advance() {
        // 超限 + 有系数 + 预算未耗尽 → Retry
        assert_eq!(decide(Some(1.2), true, 0, 3), Decision::Retry);
        // 预算耗尽 → Advance（行状态由调用处置为 SizeExcess，不自动转 Done）
        assert_eq!(decide(Some(1.2), true, 3, 3), Decision::Advance);
        // 图片任务（无系数可缩）→ 不空转重试
        assert_eq!(decide(Some(1.2), false, 0, 3), Decision::Advance);
        // 达标 → Advance
        assert_eq!(decide(Some(1.0), true, 0, 3), Decision::Advance);
        // check_size 失败 / 拿不到大小 → Advance（调用处置 Alert）
        assert_eq!(decide(None, true, 0, 3), Decision::Advance);
    }

    #[test]
    fn batch_summary_formats_expected_messages() {
        use super::{BatchSummary, ToastKind, format_batch_summary};

        let empty = BatchSummary::default();
        assert_eq!(format_batch_summary(&empty, "en"), None);

        let all_done = BatchSummary {
            done: 5,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&all_done, "en"),
            Some((ToastKind::Success, "Finished: 5 done".to_string()))
        );
        assert_eq!(
            format_batch_summary(&all_done, "zh-CN"),
            Some((ToastKind::Success, "已完成：5 个完成".to_string()))
        );

        let mixed = BatchSummary {
            done: 3,
            over: 1,
            failed: 2,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&mixed, "en"),
            Some((
                ToastKind::Error,
                "Finished: 3 done, 1 over limit, 2 failed".to_string()
            ))
        );
        assert_eq!(
            format_batch_summary(&mixed, "zh-CN"),
            Some((
                ToastKind::Error,
                "已完成：3 个完成、1 个超限、2 个失败".to_string()
            ))
        );

        let over_only = BatchSummary {
            over: 2,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&over_only, "en"),
            Some((ToastKind::Warn, "Finished: 2 over limit".to_string()))
        );
        assert_eq!(
            format_batch_summary(&over_only, "zh-CN"),
            Some((ToastKind::Warn, "已完成：2 个超限".to_string()))
        );

        let multi_fail = BatchSummary {
            failed: 2,
            single_error: Some(("a.mp4".to_string(), "boom".to_string())),
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&multi_fail, "en"),
            Some((ToastKind::Error, "Finished: 2 failed".to_string()))
        );

        let single_fail = BatchSummary {
            failed: 1,
            single_error: Some(("clip.mp4".to_string(), "invalid data".to_string())),
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&single_fail, "en"),
            Some((ToastKind::Error, "clip.mp4: invalid data".to_string()))
        );

        let cancelled_partial = BatchSummary {
            done: 2,
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&cancelled_partial, "en"),
            Some((ToastKind::Info, "Run cancelled (2 done)".to_string()))
        );
        assert_eq!(
            format_batch_summary(&cancelled_partial, "zh-CN"),
            Some((ToastKind::Info, "已取消运行（2 个完成）".to_string()))
        );

        let cancelled_empty = BatchSummary {
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&cancelled_empty, "en"),
            Some((ToastKind::Info, "Run cancelled".to_string()))
        );
    }

    #[test]
    fn batch_scheduler_scans_skips_done_and_expires_probes() {
        use super::{BatchScheduler, TaskOutcome};
        use crate::app::TaskEntry;
        use crate::media::MediaFile;
        use crate::transcoder::Status;
        use std::path::Path;

        let mut done = TaskEntry::new(MediaFile::new(Path::new("done.mp4")));
        done.mirror.status = Status::Done;
        let probing = TaskEntry::new(MediaFile::new(Path::new("probing.mp4")));
        let mut ready = TaskEntry::new(MediaFile::new(Path::new("ready.mp4")));
        ready.mirror.status = Status::Pending;
        let queue = vec![done.clone(), probing.clone(), ready.clone()];

        let mut sched = BatchScheduler::default();
        let scan1 = sched.scan_queue(&queue);
        assert!(scan1.newly_skipped);
        assert_eq!(scan1.next_ready.as_ref().map(|e| e.id), Some(ready.id));
        assert_eq!(scan1.probing.len(), 1);
        assert_eq!(scan1.probing[0].0, probing.id);
        assert_eq!(sched.completed_count(), 1);

        // Dispatch ready task and simulate worker completion
        sched.mark_dispatched(ready.id);
        sched.mark_in_flight();
        sched.record_worker_done(&TaskOutcome::Done);
        assert_eq!(sched.completed_count(), 2);

        // Next scan sees only probing (done already counted, ready already dispatched)
        let scan2 = sched.scan_queue(&queue);
        assert!(!scan2.newly_skipped);
        assert!(scan2.next_ready.is_none());
        assert_eq!(scan2.probing.len(), 1);

        // Zero-ms timeout immediately expires the probing task and advances completed count
        let expired = sched.take_timed_out_probes(&scan2.probing, 0);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, probing.id);
        assert_eq!(sched.completed_count(), 3);

        // Subsequent scan sees no remaining work
        let scan3 = sched.scan_queue(&queue);
        assert!(scan3.next_ready.is_none());
        assert!(scan3.probing.is_empty());

        // Running queue accepts dynamically appended tasks, and cancelled workers
        // do not inflate completed_count
        let mut appended = TaskEntry::new(MediaFile::new(Path::new("late.mp4")));
        appended.mirror.status = Status::Pending;
        let mut queue2 = queue;
        queue2.push(appended.clone());
        let scan4 = sched.scan_queue(&queue2);
        assert_eq!(scan4.next_ready.as_ref().map(|e| e.id), Some(appended.id));
        sched.mark_dispatched(appended.id);
        sched.mark_in_flight();
        sched.record_worker_done(&TaskOutcome::Cancelled);
        assert_eq!(sched.in_flight, 0);
        assert_eq!(sched.completed_count(), 3);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn threads_per_job_is_always_at_least_one() {
        assert!(super::threads_per_job(0) >= 1);
        assert_eq!(super::threads_per_job(usize::MAX), 1);
    }

    #[test]
    fn set_output_for_run_trims_output_dir() {
        use crate::media::MediaFile;
        use crate::transcoder::Transcoder;
        use std::path::Path;
        use std::sync::{Arc, Mutex};

        let task = Arc::new(Mutex::new(Transcoder::new(MediaFile::new(Path::new(
            "clip.mp4",
        )))));
        super::set_output_for_run(&task, "  /tmp/out-trimmed  ", false).unwrap();
        let t = task.lock().unwrap();
        assert_eq!(
            t.get_output().and_then(|p| p.parent()),
            Some(Path::new("/tmp/out-trimmed"))
        );
    }

    #[test]
    fn decide_stops_retrying_when_factor_cannot_shrink_further() {
        let floor = crate::config::MIN_SIZE_FACTOR;
        let next = crate::transcoder::shrunk_factor(floor, 2.0, 0.9);
        assert_eq!(next, floor);
        assert_eq!(decide(Some(2.0), next < floor, 0, 5), Decision::Advance);
    }
}
