//! 总体进度条：沿用 `(index+1)/len` 语义，运行中才显示（与 iced 一致）。

use crate::app::{ActiveTask, UiState};
use dioxus::prelude::*;

fn format_progress_meta(
    cancelling: bool,
    active: Option<&ActiveTask>,
    stage: Option<&str>,
) -> String {
    if cancelling {
        return "Cancelling…".to_string();
    }
    match (active, stage) {
        (Some(a), Some(st)) => format!("{} \u{00b7} {st}", a.name),
        (Some(a), None) if a.retry > 0 => {
            format!("{} \u{00b7} Retry {}/{}", a.name, a.retry, a.max_retry)
        }
        (Some(a), None) => a.name.clone(),
        (None, Some(st)) => st.to_string(),
        (None, None) => "Processing…".to_string(),
    }
}

#[component]
pub fn ProgressBar() -> Element {
    let ctx = use_context::<UiState>();
    if !ctx.running.cloned() {
        return rsx! {};
    }
    let fraction = ctx.overall_progress.cloned().clamp(0.0, 1.0);
    let overall_pct = (fraction * 100.0).round();
    let total = ctx.tasks.read().len();
    // 文字与条共用 overall_progress（按位次推进，失败/超限任务也算走过），
    // 不另数 Status::Done——否则失败任务会让条走了、数字不动
    let finished = (fraction * total as f32).round() as usize;
    // 当前任务的细粒度进度。放在页面底部而不是任务行内：行内进度条出现/消失会改变行高，
    // 把下面的行推来推去；任务行高度必须恒定。
    // 没有进行中任务时填 0 而不是隐藏：条消失会让下面的总进度条上下跳
    let task_pct = ctx
        .progress
        .cloned()
        .map_or(0.0, |(_, p)| (p.clamp(0.0, 1.0) * 100.0).round());
    let cancelling = ctx.cancel.cloned();
    let active = ctx.active_task.cloned();
    let stage = ctx.active_stage.cloned();
    let meta_text = format_progress_meta(cancelling, active.as_ref(), stage);

    rsx! {
        div { class: "progress-stack",
            div { class: "progress-meta",
                span { class: "progress-name", "{meta_text}" }
                span { class: "progress-label", "{task_pct}%" }
            }
            div { class: "task-progress",
                div { class: "task-progress-fill", width: "{task_pct}%" }
            }
            if total > 1 {
                div { class: "row",
                    div { class: "progress-track grow",
                        div { class: "progress-fill", width: "{overall_pct}%" }
                    }
                    // 原先绝对定位在 track 上方 + track 的 overflow:hidden → 从未显示过
                    span { class: "progress-label", "{finished} / {total}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::format_progress_meta;
    use crate::app::ActiveTask;

    #[test]
    fn format_progress_meta_covers_states() {
        let active = ActiveTask {
            name: "cat.gif".to_string(),
            retry: 0,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(true, Some(&active), Some("Loading FFmpeg engine…")),
            "Cancelling…"
        );
        assert_eq!(
            format_progress_meta(false, Some(&active), Some("Loading FFmpeg engine…")),
            "cat.gif · Loading FFmpeg engine…"
        );
        assert_eq!(
            format_progress_meta(false, Some(&active), None),
            "cat.gif"
        );
        let retrying = ActiveTask {
            name: "cat.gif".to_string(),
            retry: 2,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(false, Some(&retrying), None),
            "cat.gif · Retry 2/3"
        );
        assert_eq!(
            format_progress_meta(false, None, None),
            "Processing…"
        );
    }
}
