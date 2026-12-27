//! 任务列表与任务行。
//!
//! 渲染只读显示镜像，不锁 Transcoder（worker 持锁期间 UI 不卡顿）。
//! Phase C：行内进度条 + 转码耗时 + 错误详情悬停提示 + Probing 状态。

use crate::app::{TaskEntry, TaskId, UiState};
use crate::components::number_field::NumberInput;
use crate::i18n::{tr, use_locale};
use crate::transcoder::Status;
use dioxus::prelude::*;

#[component]
pub fn TaskList() -> Element {
    let ctx = use_context::<UiState>();
    let locale = use_locale();
    let loc = locale();
    let row_ids: Vec<TaskId> = ctx.tasks.read().iter().map(|e| e.id).collect();
    let count = row_ids.len();

    let empty_view = if count == 0 {
        // 空状态是唯一一次"告诉用户这工具能吃什么、目标多大"的机会；仅空队列时订阅 settings，
        // 避免非空列表下每次编辑输出目录都触发 TaskList 整表重渲染。
        let (limits, formats, resolution_line) = {
            let s = ctx.settings.read();
            let res_line = if (s.video_width, s.video_height) == (s.image_width, s.image_height) {
                if s.video_width == 0 && s.video_height == 0 {
                    tr!(loc, "task.empty_res_original").into_owned()
                } else {
                    let res = crate::config::format_resolution(s.video_width, s.video_height, loc);
                    tr!(loc, "task.empty_res_same", res = res).into_owned()
                }
            } else {
                let vres = crate::config::format_resolution(s.video_width, s.video_height, loc);
                let ires = crate::config::format_resolution(s.image_width, s.image_height, loc);
                tr!(loc, "task.empty_res_split", vres = vres, ires = ires).into_owned()
            };
            (
                (s.video_max_size_kb, s.image_max_size_kb),
                crate::media::exts().collect::<Vec<_>>().join(" · "),
                res_line,
            )
        };

        #[cfg(target_arch = "wasm32")]
        let empty_lead = tr!(loc, "task.empty_lead_web");
        #[cfg(all(not(target_arch = "wasm32"), target_os = "macos"))]
        let empty_lead = tr!(loc, "task.empty_lead_desktop", shortcut = "⌘O");
        #[cfg(all(not(target_arch = "wasm32"), not(target_os = "macos")))]
        let empty_lead = tr!(loc, "task.empty_lead_desktop", shortcut = "Ctrl+O");

        let target_size_line = tr!(
            loc,
            "task.empty_target_size",
            video = limits.0,
            image = limits.1
        );

        #[cfg(target_arch = "wasm32")]
        let web_limits_line = {
            let text = tr!(loc, "task.empty_web_limits");
            rsx! {
                p { class: "empty-sub", "{text}" }
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let web_limits_line = rsx! {};

        rsx! {
            label { class: "empty-hint", r#for: "add-file-input",
                p { class: "empty-lead", "{empty_lead}" }
                p { class: "empty-sub", "{resolution_line}" }
                p { class: "empty-sub", "{formats}" }
                p { class: "empty-sub", "{target_size_line}" }
                {web_limits_line}
            }
        }
    } else {
        rsx! {}
    };

    rsx! {
        div { class: "task-list grow", role: "list",
            {empty_view}
            for id in row_ids {
                TaskRow { key: "{id}", id }
            }
        }
    }
}

#[component]
fn TaskRow(id: TaskId) -> Element {
    let ctx = use_context::<UiState>();
    // 按行派生进度（以稳定 id 查表）：值不属于本行 → None，值不变不向下游广播——10Hz 进度
    // 写入只唤醒正在转码那几行的 TaskRowView（hooks 先于早退无条件调用）
    let pct = use_memo(move || ctx.progress.read().get(&id).copied());
    // 只订阅大小上限，避免编辑输出目录或其它设置时每键重绘全部任务行
    let limits = use_memo(move || {
        let s = ctx.settings.read();
        (s.video_max_size(), s.image_max_size())
    });
    let entry = ctx.tasks.read().iter().find(|e| e.id == id).cloned();
    let Some(entry) = entry else { return rsx! {} };
    let (video_limit, image_limit) = limits();

    rsx! {
        TaskRowView {
            entry,
            running: ctx.running.cloned(),
            pct: pct.cloned(),
            video_limit,
            image_limit,
        }
    }
}

/// 拆出纯展示子组件：entry 变化时才重渲染本行。
#[component]
fn TaskRowView(
    entry: TaskEntry,
    running: bool,
    pct: Option<f32>,
    video_limit: u64,
    image_limit: u64,
) -> Element {
    let mut ctx = use_context::<UiState>();
    let locale = use_locale();
    let loc = locale();
    let task_id = entry.id;
    // 拖选文字/数字时按下与松开位置不同——click 会落在行上，需与普通点击区分
    let mut mouse_down_at = use_signal(|| None::<(f64, f64)>);

    let status_class = match entry.mirror.status {
        Status::Probing => "badge probing",
        Status::Processing => "badge processing",
        Status::Done => "badge done",
        Status::Alert => "badge alert",
        Status::SizeExcess => "badge size-excess",
        _ => "badge",
    };
    // 与 iced 一致：输出大小颜色区分是否超限（上限由父级 memo 派生，不整份订阅 settings）
    let is_excess = entry
        .size_excess_ratio(video_limit, image_limit)
        .is_some_and(|ratio| ratio > 1.0);
    // 输出产物：名字降为元信息（12px 弱化），大小才是结果本身。
    // 达标与否除颜色外必须有文字标记（色觉障碍用户 + WCAG 1.4.1 不只是颜色）
    let output = entry.mirror.output_size.map(|size| {
        let mark = if is_excess { "!" } else { "✓" };
        (
            entry.mirror.output_file_name.clone().unwrap_or_default(),
            format!("{mark} {}", crate::app::format_bytes(size)),
        )
    });
    let size_class = if is_excess { "size-excess" } else { "size-ok" };
    // 与 iced 一致：系数仅在首次转码（自动初始化）后出现
    let factor_value = entry.mirror.factor;
    // 产物动作落在**文件名**上（size 只读）：桌面在资源管理器/Finder 定位，web 触发下载
    let out_action = crate::app::output_action_label(loc, tr!(loc, "task.download_output"));
    let out_entry = entry.clone();
    // 重试/重跑：同一动作的两种语义（失败后重来 / 已完成后重做），按钮只有图标
    let (retry_label, retry_aria) = if entry.mirror.status == Status::Done {
        (tr!(loc, "task.rerun"), tr!(loc, "task.rerun_aria"))
    } else {
        (tr!(loc, "task.retry"), tr!(loc, "task.retry_aria"))
    };
    let size_factor_title = tr!(loc, "task.size_factor_title");
    let size_factor_aria = tr!(loc, "task.size_factor_aria").into_owned();
    let remove_label = tr!(loc, "task.remove");
    // 转码耗时（成功后保留展示）
    let elapsed_text = entry.mirror.elapsed_ms.map(format_elapsed);
    // 悬停提示：优先错误详情，否则完整路径
    let tooltip = match &entry.mirror.error {
        Some(err) => format!("{}\n{}", entry.mirror.input_path, err),
        None => entry.mirror.input_path.clone(),
    };
    let (file_name, parent_dir) = split_display_path(&entry.mirror.input_path);
    #[cfg(not(target_arch = "wasm32"))]
    let thumb_url: Option<String> = Some(crate::preview::thumb_url(std::path::Path::new(
        &entry.mirror.input_path,
    )));
    #[cfg(target_arch = "wasm32")]
    let thumb_url: Option<String> = entry.mirror.thumb_url.clone();
    #[cfg(target_arch = "wasm32")]
    let out_icon = rsx! { crate::components::icon::IconDownload {} };
    #[cfg(not(target_arch = "wasm32"))]
    let out_icon = rsx! { crate::components::icon::IconOpenExternal {} };

    rsx! {
        div {
            class: "task-row",
            title: "{tooltip}",
            role: "listitem",
            onmousedown: move |evt: Event<MouseData>| {
                let p = evt.data.client_coordinates();
                mouse_down_at.set(Some((p.x, p.y)));
            },
            onclick: move |evt: Event<MouseData>| {
                // 按下与松开位移超过 4px 视为拖选，不打开预览
                let p = evt.data.client_coordinates();
                if let Some((dx, dy)) = mouse_down_at.cloned() {
                    let moved = ((p.x - dx).powi(2) + (p.y - dy).powi(2)).sqrt();
                    if moved > 4.0 {
                        return;
                    }
                }
                ctx.show_preview.set(Some(task_id));
            },
            div { class: "row-main",
                span { class: "{status_class}", "{entry.mirror.status.label(loc)}" }
                span { class: "row-thumb", "aria-hidden": "true",
                    if let Some(src) = thumb_url.as_deref() {
                        img {
                            class: "row-thumb-img",
                            src: "{src}",
                            alt: "",
                            loading: "lazy",
                            decoding: "async",
                        }
                    }
                }
                span { class: "type-tag", if entry.mirror.is_video { "VID" } else { "IMG" } }
                button {
                    id: "task-row-{task_id}",
                    class: "path row-open",
                    onkeydown: move |evt: Event<KeyboardData>| {
                        let key = evt.data.key();
                        if (key == dioxus::html::Key::Delete || key == dioxus::html::Key::Backspace)
                            && !running
                        {
                            evt.prevent_default();
                            ctx.remove_task(task_id);
                        } else if key == dioxus::html::Key::ArrowDown || key == dioxus::html::Key::ArrowUp {
                            evt.prevent_default();
                            let delta = if key == dioxus::html::Key::ArrowDown { 1 } else { -1 };
                            let target = {
                                let ids: Vec<TaskId> =
                                    ctx.tasks.read().iter().map(|e| e.id).collect();
                                adjacent_row_id(&ids, task_id, delta)
                            };
                            if let Some(id) = target {
                                crate::app::focus_element(&format!("task-row-{id}"));
                            }
                        } else if key == dioxus::html::Key::Enter
                            || matches!(&key, dioxus::html::Key::Character(s) if s.as_str() == " ")
                        {
                            // 直接开预览，不依赖随后的 click：click 会被 mouse_down_at 的拖选判定误挡
                            evt.prevent_default();
                            ctx.show_preview.set(Some(task_id));
                        }
                    },
                    span { class: "path-name", "{file_name}" }
                    if let Some(dir) = parent_dir {
                        span { class: "path-dir", "{dir}" }
                    }
                }
                if let Some(pct) = pct {
                    span { class: "pct", "{(pct * 100.0).round()}%" }
                } else if let Some((out_name, size)) = output {
                    span { class: "out-size {size_class}", title: "{out_name}", "{size}" }
                    button {
                        class: "btn btn-mini btn-icon",
                        title: "{out_action} ({out_name})",
                        "aria-label": "{out_action}",
                        onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                        onclick: move |evt: Event<MouseData>| {
                            evt.stop_propagation();
                            ctx.open_or_download_output(&out_entry);
                        },
                        {out_icon}
                    }
                }
                if let Some(elapsed) = elapsed_text {
                    span { class: "elapsed", "{elapsed}" }
                }
                if let Some(factor) = factor_value {
                    span {
                        class: "factor-mini",
                        title: "{size_factor_title}",
                        onclick: move |evt: Event<MouseData>| evt.stop_propagation(),
                        onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                        span { class: "factor-label", "×" }
                        NumberInput<f64> {
                            value: factor,
                            min: crate::config::MIN_SIZE_FACTOR,
                            max: crate::config::MAX_SIZE_FACTOR,
                            disabled: running,
                            aria_label: Some(size_factor_aria),
                            on_change: move |v| {
                                ctx.set_task_factor(task_id, v);
                            },
                        }
                    }
                }
                // Done 也可重跑：Run 只处理未完成任务，重转需先把它退回 Pending
                if matches!(entry.mirror.status, Status::Alert | Status::SizeExcess | Status::Done) {
                    button {
                        class: "btn btn-mini btn-icon",
                        title: "{retry_label}",
                        "aria-label": "{retry_aria}",
                        disabled: running,
                        onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                        onclick: move |evt: Event<MouseData>| {
                            evt.stop_propagation();
                            ctx.retry_task(task_id);
                        },
                        crate::components::icon::IconRetry {}
                    }
                }
                button {
                    class: "btn btn-mini btn-icon btn-remove",
                    title: "{remove_label}",
                    "aria-label": "{remove_label}",
                    disabled: running,
                    onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                    onclick: move |evt: Event<MouseData>| {
                        evt.stop_propagation();
                        ctx.remove_task(task_id);
                    },
                    crate::components::icon::IconClose {}
                }
            }
            // 失败原因必须是行内可见的：原先只有 title 悬停 + 一次性的 toast，
            // 而失败（无编码器 / 时长探测失败 / 输入损坏）是这工具的常态
            if let Some(err) = entry.mirror.error.as_deref() {
                div { class: "row-error", title: "{err}", "{err}" }
            }
        }
    }
}

/// 毫秒 → `12.3s` / `1m02s`。
fn format_elapsed(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}.{:01}s", secs, (ms % 1000) / 100)
    }
}

/// 计算列表上下箭头导航的目标行 id，越界或当前行不存在返回 None。
fn adjacent_row_id(ids: &[TaskId], current: TaskId, delta: isize) -> Option<TaskId> {
    let current_index = ids.iter().position(|&id| id == current)?;
    let target = current_index.checked_add_signed(delta)?;
    ids.get(target).copied()
}

/// 拆分展示路径为 `(文件名, 可选父目录)`，同时兼容 `/` 与 `\` 分隔符。
fn split_display_path(path: &str) -> (&str, Option<&str>) {
    match path.rfind(['/', '\\']) {
        Some(pos) => {
            let file = &path[pos + 1..];
            let dir = &path[..pos];
            if file.is_empty() {
                (path, None)
            } else if dir.is_empty() {
                (file, Some(&path[..=pos]))
            } else {
                (file, Some(dir))
            }
        }
        None => (path, None),
    }
}

#[cfg(test)]
mod tests {
    use super::{adjacent_row_id, split_display_path};

    #[test]
    fn adjacent_row_id_handles_bounds() {
        use crate::app::TaskId;
        let ids = [
            TaskId::from_raw(10),
            TaskId::from_raw(20),
            TaskId::from_raw(30),
        ];
        assert_eq!(adjacent_row_id(&ids, ids[0], -1), None);
        assert_eq!(adjacent_row_id(&ids, ids[0], 1), Some(ids[1]));
        assert_eq!(adjacent_row_id(&ids, ids[1], -1), Some(ids[0]));
        assert_eq!(adjacent_row_id(&ids, ids[2], 1), None);
        assert_eq!(adjacent_row_id(&ids, TaskId::from_raw(99), 1), None);
    }

    #[test]
    fn split_display_path_separates_file_and_parent() {
        assert_eq!(
            split_display_path("/Users/demo/pack/cat.mp4"),
            ("cat.mp4", Some("/Users/demo/pack"))
        );
        assert_eq!(
            split_display_path(r"C:\Users\demo\pack\dog.webp"),
            ("dog.webp", Some(r"C:\Users\demo\pack"))
        );
        assert_eq!(split_display_path("/root.png"), ("root.png", Some("/")));
        assert_eq!(split_display_path("sticker.gif"), ("sticker.gif", None));
        assert_eq!(split_display_path("/trailing/"), ("/trailing/", None));
    }
}
