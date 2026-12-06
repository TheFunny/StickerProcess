//! 任务列表与任务行。
//!
//! 渲染只读显示镜像，不锁 Transcoder（worker 持锁期间 UI 不卡顿）。
//! Phase C：行内进度条 + 转码耗时 + 错误详情悬停提示 + Probing 状态。

use crate::app::{TaskEntry, UiState};
use crate::components::number_field::NumberInput;
#[cfg(target_arch = "wasm32")]
use crate::components::toast::ToastKind;
use crate::transcoder::Status;
use dioxus::prelude::*;

#[component]
pub fn TaskList() -> Element {
    let ctx = use_context::<UiState>();
    let rows: Vec<(usize, u64)> = ctx
        .tasks
        .read()
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.id))
        .collect();
    let count = rows.len();
    // 空状态是唯一一次"告诉用户这工具能吃什么、目标多大"的机会
    let (limits, formats, resolution_line) = {
        let s = ctx.settings.read();
        let res_line = if (s.video_width, s.video_height) == (s.image_width, s.image_height) {
            if s.video_width == 0 && s.video_height == 0 {
                "Video → webm · image → png, original resolution".to_string()
            } else {
                let res = crate::config::format_resolution(s.video_width, s.video_height);
                format!("Video → webm · image → png, scaled to fit {res}")
            }
        } else {
            let vres = crate::config::format_resolution(s.video_width, s.video_height);
            let ires = crate::config::format_resolution(s.image_width, s.image_height);
            format!("Video → webm ({vres}) · image → png ({ires})")
        };
        (
            (s.video_max_size_kb, s.image_max_size_kb),
            crate::media::exts().collect::<Vec<_>>().join(" · "),
            res_line,
        )
    };

    #[cfg(target_arch = "wasm32")]
    let empty_lead = "Drop files here, or click to add";
    #[cfg(all(not(target_arch = "wasm32"), target_os = "macos"))]
    let empty_lead = "Drop files here, or click to add (⌘O)";
    #[cfg(all(not(target_arch = "wasm32"), not(target_os = "macos")))]
    let empty_lead = "Drop files here, or click to add (Ctrl+O)";

    #[cfg(target_arch = "wasm32")]
    let web_limits_line = rsx! {
        p { class: "empty-sub",
            "Browser limits: ≤ 64 MiB/file · ≤ 128 MiB queue · animated WebP exports first frame"
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let web_limits_line = rsx! {};

    rsx! {
        div { class: "task-list grow", role: "list",
            if count == 0 {
                label { class: "empty-hint", r#for: "add-file-input",
                    p { class: "empty-lead", "{empty_lead}" }
                    p { class: "empty-sub", "{resolution_line}" }
                    p { class: "empty-sub", "{formats}" }
                    p { class: "empty-sub",
                        "Target size: video ≤ {limits.0} KB · image ≤ {limits.1} KB"
                    }
                    {web_limits_line}
                }
            }
            for (index, id) in rows {
                TaskRow { key: "{id}", index }
            }
        }
    }
}

#[component]
fn TaskRow(index: usize) -> Element {
    let ctx = use_context::<UiState>();
    // 按行派生进度：值不属于本行 → None，值不变不向下游广播——10Hz 进度
    // 写入只唤醒正在转码那一行的 TaskRowView（hooks 先于早退无条件调用）
    let pct = use_memo(move || {
        let current = *ctx.progress.read();
        current.filter(|(i, _)| *i == index).map(|(_, p)| p)
    });
    let entry = ctx.tasks.read().get(index).cloned();
    let Some(entry) = entry else { return rsx! {} };

    rsx! { TaskRowView { entry, index, running: ctx.running.cloned(), pct: pct.cloned() } }
}

/// 拆出纯展示子组件：entry 变化时才重渲染本行。
#[component]
fn TaskRowView(entry: TaskEntry, index: usize, running: bool, pct: Option<f32>) -> Element {
    let mut ctx = use_context::<UiState>();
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
    // 与 iced 一致：输出大小颜色区分是否超限（上限来自设置）
    let settings = ctx.settings.read();
    let (video_limit, image_limit) = (settings.video_max_size(), settings.image_max_size());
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
    let out_action = if cfg!(target_arch = "wasm32") {
        "Download output"
    } else if cfg!(target_os = "macos") {
        "Reveal in Finder"
    } else if cfg!(target_os = "windows") {
        "Reveal in Explorer"
    } else {
        "Reveal in File Manager"
    };
    // wasm 下载：渲染期只持 Arc（O(1)），点击时才锁内克隆字节——原先是每次
    // 渲染都锁 Transcoder + 克隆 ≤512KB，设置面板每敲一个键全部 Done 行重拷
    #[cfg(target_arch = "wasm32")]
    let transcoder = entry.transcoder.clone();
    // 选中输出文件用（onclick 闭包捕获，桌面专属）
    #[cfg(not(target_arch = "wasm32"))]
    let select_path = entry.mirror.output_path.clone();
    // 重试/重跑：同一动作的两种语义（失败后重来 / 已完成后重做），按钮只有图标
    let retry_label = if entry.mirror.status == Status::Done {
        "Re-run"
    } else {
        "Retry"
    };
    // 转码耗时（成功后保留展示）
    let elapsed_text = entry.mirror.elapsed_ms.map(format_elapsed);
    // 悬停提示：优先错误详情，否则完整路径
    let tooltip = match &entry.mirror.error {
        Some(err) => format!("{}\n{}", entry.mirror.input_path, err),
        None => entry.mirror.input_path.clone(),
    };
    let (file_name, parent_dir) = split_display_path(&entry.mirror.input_path);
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
                ctx.show_preview.set(Some(index));
            },
            div { class: "row-main",
                span { class: "{status_class}", "{entry.mirror.status.label()}" }
                span { class: "type-tag", if entry.mirror.is_video { "VID" } else { "IMG" } }
                button {
                    id: "task-row-{entry.id}",
                    class: "path row-open",
                    onkeydown: move |evt: Event<KeyboardData>| {
                        let key = evt.data.key();
                        if (key == dioxus::html::Key::Delete || key == dioxus::html::Key::Backspace)
                            && !running
                        {
                            evt.prevent_default();
                            ctx.remove_task(index);
                        } else if key == dioxus::html::Key::ArrowDown || key == dioxus::html::Key::ArrowUp {
                            evt.prevent_default();
                            let delta = if key == dioxus::html::Key::ArrowDown { 1 } else { -1 };
                            let target = {
                                let ids: Vec<u64> = ctx.tasks.read().iter().map(|e| e.id).collect();
                                adjacent_row_id(&ids, index, delta)
                            };
                            if let Some(id) = target {
                                crate::app::focus_element(&format!("task-row-{id}"));
                            }
                        } else if key == dioxus::html::Key::Enter
                            || matches!(&key, dioxus::html::Key::Character(s) if s.as_str() == " ")
                        {
                            // 直接开预览，不依赖随后的 click：click 会被 mouse_down_at 的拖选判定误挡
                            evt.prevent_default();
                            ctx.show_preview.set(Some(index));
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
                            // 在文件管理器中定位并选中输出文件
                            #[cfg(not(target_arch = "wasm32"))]
                            if let Some(path) = select_path.as_ref() {
                                ctx.reveal_output_file(path);
                            }
                            #[cfg(target_arch = "wasm32")]
                            {
                                // web：从内存 output_bytes 触发浏览器下载
                                // （已用 CDP 下载目录做过落盘验证）
                                let name = entry
                                    .mirror
                                    .output_file_name
                                    .clone()
                                    .unwrap_or_else(|| "sticker.webm".into());
                                let bytes = transcoder
                                    .lock()
                                    .ok()
                                    .and_then(|t| t.output_bytes.clone());
                                match bytes {
                                    Some(bytes)
                                        if crate::transcoder::web::sticker_download(
                                            &bytes, &name,
                                        )
                                        .is_ok() => {}
                                    // 失败原先只写 log（wasm 无日志后端 = 静默），给用户看得见的反馈
                                    _ => {
                                        ctx.push_toast(ToastKind::Error, "Download failed");
                                    }
                                }
                            }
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
                        title: "Size factor (higher = bigger file)",
                        onclick: move |evt: Event<MouseData>| evt.stop_propagation(),
                        onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                        span { class: "factor-label", "×" }
                        NumberInput<f64> {
                            value: factor,
                            min: crate::config::MIN_SIZE_FACTOR,
                            max: crate::config::MAX_SIZE_FACTOR,
                            disabled: running,
                            aria_label: Some("Size factor"),
                            on_change: move |v| {
                                ctx.set_task_factor(index, v);
                            },
                        }
                    }
                }
                // Done 也可重跑：Run 只处理未完成任务，重转需先把它退回 Pending
                if matches!(entry.mirror.status, Status::Alert | Status::SizeExcess | Status::Done) {
                    button {
                        class: "btn btn-mini btn-icon",
                        title: "{retry_label}",
                        "aria-label": "{retry_label} this task",
                        disabled: running,
                        onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                        onclick: move |evt: Event<MouseData>| {
                            evt.stop_propagation();
                            ctx.retry_task(index);
                        },
                        crate::components::icon::IconRetry {}
                    }
                }
                button {
                    class: "btn btn-mini btn-icon btn-remove",
                    title: "Remove task",
                    "aria-label": "Remove task",
                    disabled: running,
                    onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                    onclick: move |evt: Event<MouseData>| {
                        evt.stop_propagation();
                        ctx.remove_task(index);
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

/// 计算列表上下箭头导航的目标行 id，越界返回 None。
fn adjacent_row_id(ids: &[u64], current_index: usize, delta: isize) -> Option<u64> {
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
        let ids = [10, 20, 30];
        assert_eq!(adjacent_row_id(&ids, 0, -1), None);
        assert_eq!(adjacent_row_id(&ids, 0, 1), Some(20));
        assert_eq!(adjacent_row_id(&ids, 1, -1), Some(10));
        assert_eq!(adjacent_row_id(&ids, 2, 1), None);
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
