//! 异步转码循环。
//!
//! 结构（Phase E3/E1）：
//! - [`run_all`]：外层队列循环，逐任务调用 [`run_single_task`]
//! - [`run_single_task`]：单个任务的尝试循环（尺寸重试），返回 [`TaskOutcome`]
//! - 取消：UI 的 cancel 信号经**每任务一个**的 watcher 置位任务内
//!   `Arc<AtomicBool>`，ffmpeg 进程被 kill
//! - 实时进度：`Transcoder::run_with_progress` 经 mpsc 回传（接收端在
//!   `UiState::start_run` 中按 ~10Hz 节流合并）
//! - 错误为 `TranscodeError` 枚举；日志覆盖重试/系数调整/取消/完成

use crate::app::{TaskEntry, UiState};
use crate::components::toast::ToastKind;
use crate::media::MediaType;
#[cfg(not(target_arch = "wasm32"))]
use crate::transcoder::Engine;
use crate::transcoder::{Status, TranscodeError, Transcoder, excess_for, shrunk_factor};
use dioxus::prelude::*;
use std::path::Path;
use std::sync::{Arc, Mutex};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

/// 单个任务的实时进度更新（进度接收循环消费）。
pub struct ProgressUpdate {
    pub index: usize,
    pub pct: f32,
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

/// 一次 attempt 后的去向：超限且预算未耗尽且有系数可缩 → Retry，否则 Advance。
/// 纯函数（表驱动测试）；状态/系数的写回留在 run_single_task 的闭包里。
fn decide(excess: Option<f64>, has_factor: bool, retry: u8, max_retry: u8) -> Decision {
    match excess {
        Some(e) if e > 1.0 && retry < max_retry && has_factor => Decision::Retry,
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
    Single(usize),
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

fn format_batch_summary(summary: &BatchSummary) -> Option<(ToastKind, String)> {
    let mut parts = Vec::new();
    if summary.done > 0 {
        parts.push(format!("{} done", summary.done));
    }
    if summary.over > 0 {
        parts.push(format!("{} over limit", summary.over));
    }
    if summary.failed > 0 {
        parts.push(format!("{} failed", summary.failed));
    }
    if summary.cancelled {
        let msg = if parts.is_empty() {
            "Run cancelled".to_string()
        } else {
            format!("Run cancelled ({})", parts.join(", "))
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
    Some((kind, format!("Finished: {}", parts.join(", "))))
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
    t.set_output_dir(output_dir, keep_input_name)
        .map_err(|e| e.to_string())?;
    t.output_size = None;
    t.output_bytes = None;
    Ok(())
}

/// 探测等待上限：超过即判挂起，置 Alert 跳过。固定 60s 是 ponytail 上限，
/// 长动图的包求和探测远低于此；需要时再按文件类型区分。
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const PROBE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

fn is_probing(ctx: &UiState, index: usize) -> bool {
    ctx.tasks
        .peek()
        .get(index)
        .is_some_and(|e| e.mirror.status == Status::Probing)
}

pub async fn run_tasks(
    mut ctx: UiState,
    progress_tx: tokio::sync::mpsc::UnboundedSender<ProgressUpdate>,
    scope: RunScope,
) {
    // 输出目录失败每轮只弹一次 toast；其余行靠各自的 Alert + 错误详情呈现
    let mut output_toasted = false;
    let mut summary = BatchSummary::default();
    // WebCodecs VP9 caps：每次 Run 探一次（glue 已由探测阶段加载，毫秒级）；
    // 桌面恒 true（wasm 分发不执行，值无消费方）
    #[cfg(target_arch = "wasm32")]
    let webcodecs_ok = crate::transcoder::web::webcodecs_supported().await;
    #[cfg(not(target_arch = "wasm32"))]
    let webcodecs_ok = true;

    match scope {
        RunScope::All => {
            let mut index = 0usize;
            // 动态读取队列长度：允许运行中拖入新文件
            while let Some(entry) = ctx.tasks.cloned().get(index).cloned() {
                if *ctx.cancel.peek() {
                    summary.cancelled = true;
                    break;
                }
                let name = display_file_name(&entry.mirror.input_path).to_string();
                if matches!(entry.mirror.status, Status::Probing) {
                    let mut waited = std::time::Duration::ZERO;
                    while is_probing(&ctx, index) && !*ctx.cancel.peek() && waited < PROBE_TIMEOUT
                    {
                        crate::timers::sleep(PROBE_POLL).await;
                        waited += PROBE_POLL;
                    }
                    if is_probing(&ctx, index) && !*ctx.cancel.peek() {
                        let err = format!("probe timed out after {}s", PROBE_TIMEOUT.as_secs());
                        ctx.touch_entry(index, |e| e.error = Some(err.clone()));
                        ctx.with_task(index, |t| t.status = Status::Alert);
                        summary.record(&name, TaskOutcome::Failed(err));
                        index += 1;
                    }
                    continue;
                }
                // Done 不重跑（用户要重转走行内 Re-run）；整体进度按位次照常推进。
                if entry.mirror.status == Status::Done {
                    let total = ctx.tasks.peek().len().max(1);
                    ctx.overall_progress.set((index + 1) as f32 / total as f32);
                    index += 1;
                    continue;
                }
                let settings = ctx.settings.peek().clone();
                if let Err(msg) = set_output_for_run(
                    &entry.transcoder,
                    &settings.output_dir,
                    settings.keep_input_name,
                ) {
                    ctx.touch_entry(index, |e| e.error = Some(msg.clone()));
                    ctx.with_task(index, |t| t.status = Status::Alert);
                    if !output_toasted {
                        output_toasted = true;
                        ctx.push_toast(ToastKind::Error, msg.clone());
                    }
                    summary.record(&name, TaskOutcome::Failed(msg));
                    let total = ctx.tasks.peek().len().max(1);
                    ctx.overall_progress.set((index + 1) as f32 / total as f32);
                    index += 1;
                    continue;
                }

                let outcome =
                    run_single_task(&mut ctx, &entry, index, progress_tx.clone(), webcodecs_ok)
                        .await;
                let cancelled = matches!(outcome, TaskOutcome::Cancelled);
                summary.record(&name, outcome);
                if cancelled {
                    log::info!("queue cancelled at '{}'", entry.mirror.input_path);
                    break;
                }
                index += 1;
            }
        }
        RunScope::Single(target) => {
            if let Some(entry) = ctx.tasks.cloned().get(target).cloned() {
                let name = display_file_name(&entry.mirror.input_path).to_string();
                let settings = ctx.settings.peek().clone();
                if let Err(msg) = set_output_for_run(
                    &entry.transcoder,
                    &settings.output_dir,
                    settings.keep_input_name,
                ) {
                    ctx.touch_entry(target, |e| e.error = Some(msg.clone()));
                    ctx.with_task(target, |t| t.status = Status::Alert);
                    output_toasted = true;
                    ctx.push_toast(ToastKind::Error, msg.clone());
                    summary.record(&name, TaskOutcome::Failed(msg));
                } else {
                    let outcome = run_single_task(
                        &mut ctx,
                        &entry,
                        target,
                        progress_tx.clone(),
                        webcodecs_ok,
                    )
                    .await;
                    let cancelled = matches!(outcome, TaskOutcome::Cancelled);
                    summary.record(&name, outcome);
                    if !cancelled {
                        ctx.overall_progress.set(1.0);
                    }
                }
            }
        }
    }

    if !output_toasted
        && let Some((kind, msg)) = format_batch_summary(&summary)
    {
        ctx.push_toast(kind, msg);
    }
    ctx.active_task.set(None);
    ctx.active_stage.set(None);
    ctx.cancel.set(false);
    ctx.running.set(false);
}

/// 运行单个任务（含尺寸重试循环）。watcher 每任务一个，跨重试存活。
async fn run_single_task(
    ctx: &mut UiState,
    entry: &TaskEntry,
    index: usize,
    progress_tx: tokio::sync::mpsc::UnboundedSender<ProgressUpdate>,
    webcodecs_ok: bool,
) -> TaskOutcome {
    // 桌面：caps 仅 wasm 分发消费，此处无引用（bool 是 Copy，不影响 wasm 分支使用）
    #[cfg(not(target_arch = "wasm32"))]
    let _ = webcodecs_ok;
    let task_arc = Arc::clone(&entry.transcoder);
    // input_path 在桌面是完整路径（Windows Path 两个分隔符都识别），在 wasm 是
    // file.name（无分隔符）——std 语义都覆盖；非文件路径兜底回原串
    let input_path = &entry.mirror.input_path;
    let name = display_file_name(input_path);

    // 取消桥接：watcher 轮询 UI 信号，置位后 run_with_progress 内 kill ffmpeg
    let Some(cancel_flag) = task_arc.lock().ok().map(|t| Arc::clone(&t.cancel_flag)) else {
        return TaskOutcome::Failed("transcoder lock poisoned".to_string());
    };
    // watcher 闭包 move 一份；转码分支再 clone 一份
    let cancel_flag_watcher = Arc::clone(&cancel_flag);
    let cancel_signal = ctx.cancel; // Signal<bool> is Copy
    let mut watcher = Some(dioxus::prelude::spawn(async move {
        loop {
            if *cancel_signal.read() {
                cancel_flag_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
                // wasm：主动送达 JS；持续保持旗标直到 runner 取消 watcher。
                #[cfg(target_arch = "wasm32")]
                crate::transcoder::web::cancel_active();
            }
            crate::timers::sleep(std::time::Duration::from_millis(100)).await;
        }
    }));
    // 旗标只由 runner 在 attempt 入口清零；引擎入口不再覆盖取消边沿。
    cancel_flag.store(false, std::sync::atomic::Ordering::Relaxed);

    let mut retry: u8 = 0;
    let mut cancelled = false;
    let mut outcome = TaskOutcome::Done;

    'attempt: loop {
        if *ctx.cancel.peek() {
            cancelled = true;
            break 'attempt;
        }
        // 每 attempt 重读设置：入口快照会让运行中改的上限/重试数失效，
        // UI 按实时值判超限颜色而 runner 按旧值判 Done —— 显示互相矛盾
        let settings = ctx.settings.peek().clone();
        let max_retry = settings.max_retry;
        ctx.active_task.set(Some(crate::app::ActiveTask {
            name: name.to_string(),
            retry,
            max_retry,
        }));
        let (video_limit, image_limit) = (settings.video_max_size(), settings.image_max_size());
        let duration_factors = settings.duration_factors;
        let target_fps = settings.target_fps;
        let retry_shrink = settings.retry_shrink_factor;
        let duration_patch = settings.webm_duration_patch;
        let (video_w, video_h) = (settings.video_width, settings.video_height);
        let (image_w, image_h) = (settings.image_width, settings.image_height);

        ctx.with_task(index, |t| {
            t.duration_factors = duration_factors;
            t.target_fps = target_fps;
            t.duration_patch = duration_patch;
            let (w, h) = if matches!(t.media_file.r#type(), Some(MediaType::Video(_))) {
                (video_w, video_h)
            } else {
                (image_w, image_h)
            };
            t.target_width = w;
            t.target_height = h;
            t.status = Status::Processing;
        });
        ctx.progress.set(None);
        ctx.active_stage.set(None);
        ctx.touch_entry(index, |e| e.error = None);
        // 清除旧取消边沿后立即复查，防止清零与 watcher 首次轮询之间的点击丢失。
        if *ctx.cancel.peek() {
            cancelled = true;
            break 'attempt;
        }

        // 后台线程执行转码；不跨 await 持有锁
        // （std::time::Instant 在 wasm 未实现——web 改用 Date::now 计时）
        #[cfg(not(target_arch = "wasm32"))]
        let started = Instant::now();
        #[cfg(target_arch = "wasm32")]
        let started_ms = js_sys::Date::now();
        let result = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let task_arc = Arc::clone(&task_arc);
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
                    let mut last_sent = None;
                    t.run_with_progress(engine, move |pct| {
                        let now = Instant::now();
                        if let Some(prev) = last_sent
                            && now.duration_since(prev) < std::time::Duration::from_millis(50)
                        {
                            return;
                        }
                        last_sent = Some(now);
                        // 发送失败仅意味着接收端已关闭，忽略即可
                        let _ = tx.send(ProgressUpdate { index, pct });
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
                // wasm：两段式（锁内 prepare → await JS 引擎 → 锁内 finish），
                // 锁均不跨 await。重试时 prepare_web_job 以收缩后的因子重算 bitrate。
                let tx = progress_tx.clone();
                // 块作用域收锁：guard 在块尾释放（显式 drop(t) 会让 clippy
                // 误报 await_holding_lock，形状也像真有锁跨 await 的 bug）
                let job_result = {
                    let Ok(mut t) = task_arc.lock() else {
                        // 锁中毒跳过前先收 watcher：否则轮询任务与其 clone 的
                        // cancel_flag 泄漏，该任务下次 Run 秒"取消"
                        if let Some(w) = watcher.take() {
                            w.cancel();
                        }
                        return TaskOutcome::Failed("transcoder lock poisoned".to_string());
                    };
                    t.prepare_web_job(webcodecs_ok)
                };
                match job_result {
                    Ok(job) => {
                        let engine = job.engine;
                        let on_progress = {
                            let tx = tx.clone();
                            move |pct| {
                                let _ = tx.send(ProgressUpdate { index, pct });
                            }
                        };
                        // 穷尽匹配：Engine 类型一路保留，未知引擎串已不可能出现
                        let awaited = match engine {
                            crate::transcoder::Engine::Webcodecs => {
                                crate::transcoder::web::exec_webcodecs(
                                    job,
                                    std::sync::Arc::clone(&cancel_flag),
                                    on_progress,
                                )
                                .await
                            }
                            crate::transcoder::Engine::FfmpegWasm => {
                                let mut stage_sig = ctx.active_stage;
                                crate::transcoder::web::exec_ffmpeg_wasm(
                                    job,
                                    std::sync::Arc::clone(&cancel_flag),
                                    on_progress,
                                    move |stage| stage_sig.set(stage),
                                )
                                .await
                            }
                            crate::transcoder::Engine::Sidecar
                            | crate::transcoder::Engine::Inprocess => {
                                Err(TranscodeError::UnsupportedEngine(engine.as_str()))
                            }
                        };
                        match awaited {
                            Ok(out) => {
                                let result = task_arc.lock().map(|mut t| t.finish_web_job(out));
                                match result {
                                    Ok(inner) => inner,
                                    Err(e) => Err(TranscodeError::Join(e.to_string())),
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                }
            }
        };
        ctx.progress.set(None);
        ctx.active_stage.set(None);
        let Ok(()) = result else {
            let err = result.unwrap_err();
            if *ctx.cancel.peek() || matches!(err, TranscodeError::Cancelled) {
                // 取消：不标 Alert，错误详情也不写，状态由下方复位
                cancelled = true;
                log::info!("{name}: cancelled");
            } else {
                // 与 iced NextProcess(Err) 一致：标记 Alert 后跳到下一个任务。
                // 半成品（无 trailer 的 webm 等）与 cancel 路径同法清理，
                // 不留在输出目录冒充成品。Re-run 时被删的可能是上一次成功
                // 的产物——size 必须一并清掉，否则镜像仍显示 ✓/KB、Reveal 与
                // 预览入口保留，而文件已不存在（with_task 随后同步镜像）。
                log::error!("Failed to process {name}: {err}");
                if let Ok(mut t) = task_arc.lock() {
                    if let Some(out) = t.get_output() {
                        let _ = std::fs::remove_file(out);
                    }
                    t.media_file.clear_output();
                    t.output_size = None;
                    t.output_bytes = None;
                }
                let err_text = err.to_string();
                ctx.touch_entry(index, |e| e.error = Some(err_text.clone()));
                ctx.with_task(index, |t| t.status = Status::Alert);
                outcome = TaskOutcome::Failed(err_text);
            }
            break 'attempt;
        };
        // 与 iced NextProcess(Ok) 一致：查尺寸 → 调系数 → 决定重试/前进
        // check_size 失败（写盘后文件被删/杀软隔离）也要把原因带到行内：
        // 只置 Alert 的话徽标显示 Failed 却无任何错误详情（对齐转码失败路径）
        let mut size_err: Option<String> = None;
        let decision = ctx
            .with_task(index, |t| match t.check_size() {
                Ok(_) => {
                    let excess = excess_for(
                        matches!(t.media_file.r#type(), Some(MediaType::Video(_))),
                        t.output_size,
                        video_limit,
                        image_limit,
                    );
                    match excess {
                        Some(e) if e > 1.0 => {
                            if let Some(factor) = t.size_factor.as_mut() {
                                let old = *factor;
                                let new = shrunk_factor(old, e, retry_shrink);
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
                    decide(excess, t.size_factor.is_some(), retry, max_retry)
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
            ctx.touch_entry(index, |e| e.error = Some(msg));
        }

        match decision {
            Decision::Retry => {
                retry += 1;
                log::info!("{name}: retrying ({retry}/{max_retry})");
                continue 'attempt;
            }
            Decision::Advance => {
                let total = ctx.tasks.peek().len().max(1);
                ctx.overall_progress.set((index + 1) as f32 / total as f32);
                if let Some(done) = ctx.tasks.cloned().get(index) {
                    let kb = done
                        .mirror
                        .output_size
                        .map_or_else(|| "?".into(), |s| format!("{:.2}KB", s as f64 / 1024.0));
                    match done.mirror.status {
                        Status::Done => {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                let ms = started.elapsed().as_millis() as u64;
                                ctx.touch_entry(index, |e| e.elapsed_ms = Some(ms));
                                log::info!("{name} -> {kb} in {:.1}s", ms as f64 / 1000.0);
                            }
                            #[cfg(target_arch = "wasm32")]
                            {
                                let ms = (js_sys::Date::now() - started_ms).max(0.0) as u64;
                                ctx.touch_entry(index, |e| e.elapsed_ms = Some(ms));
                                log::info!("{name} -> {kb} in {:.1}s", ms as f64 / 1000.0);
                            }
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

    if let Some(watcher) = watcher.take() {
        watcher.cancel();
    }

    if cancelled {
        // 半成品输出（无 trailer 的 webm 等）直接清理，避免残留坏文件；
        // 同上：attempt 顶部取消时删掉的可能是 Re-run 前的旧成品，size 与路径一并清
        if let Ok(mut t) = task_arc.lock() {
            if let Some(out) = t.get_output() {
                let _ = std::fs::remove_file(out);
            }
            t.media_file.clear_output();
            t.output_size = None;
            t.output_bytes = None;
        }
        ctx.progress.set(None);
        ctx.active_stage.set(None);
        ctx.with_task(index, |t| t.status = Status::Pending);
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
    fn resolve_engine_webcodecs_falls_back_on_desktop() {
        assert_eq!(resolve_engine(Engine::Webcodecs), Engine::Inprocess);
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
    #[cfg(not(target_arch = "wasm32"))]
    fn resolve_engine_ffmpeg_wasm_falls_back_on_desktop() {
        assert_eq!(resolve_engine(Engine::FfmpegWasm), Engine::Inprocess);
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
        assert_eq!(format_batch_summary(&empty), None);

        let all_done = BatchSummary {
            done: 5,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&all_done),
            Some((ToastKind::Success, "Finished: 5 done".to_string()))
        );

        let mixed = BatchSummary {
            done: 3,
            over: 1,
            failed: 2,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&mixed),
            Some((
                ToastKind::Error,
                "Finished: 3 done, 1 over limit, 2 failed".to_string()
            ))
        );

        let single_fail = BatchSummary {
            failed: 1,
            single_error: Some(("clip.mp4".to_string(), "invalid data".to_string())),
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&single_fail),
            Some((ToastKind::Error, "clip.mp4: invalid data".to_string()))
        );

        let cancelled_partial = BatchSummary {
            done: 2,
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&cancelled_partial),
            Some((ToastKind::Info, "Run cancelled (2 done)".to_string()))
        );

        let cancelled_empty = BatchSummary {
            cancelled: true,
            ..Default::default()
        };
        assert_eq!(
            format_batch_summary(&cancelled_empty),
            Some((ToastKind::Info, "Run cancelled".to_string()))
        );
    }
}
