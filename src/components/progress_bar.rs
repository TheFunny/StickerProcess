//! 总体进度条：按已完成数 / 总数推进，支持桌面端多任务并行进度汇总。

use crate::app::{ActiveTask, UiState};
use dioxus::prelude::*;

fn format_progress_meta(
    cancelling: bool,
    active: &[ActiveTask],
    stage: Option<&str>,
) -> String {
    if cancelling {
        return "Cancelling…".to_string();
    }
    match (active, stage) {
        ([single], Some(st)) => format!("{} \u{00b7} {st}", single.name),
        ([single], None) if single.retry > 0 => {
            format!(
                "{} \u{00b7} Retry {}/{}",
                single.name, single.retry, single.max_retry
            )
        }
        ([single], None) => single.name.clone(),
        ([first, rest @ ..], Some(st)) => {
            format!(
                "{} running \u{00b7} {} +{} \u{00b7} {st}",
                1 + rest.len(),
                first.name,
                rest.len()
            )
        }
        ([first, rest @ ..], None) => {
            format!(
                "{} running \u{00b7} {} +{}",
                1 + rest.len(),
                first.name,
                rest.len()
            )
        }
        ([], Some(st)) => st.to_string(),
        ([], None) => "Processing…".to_string(),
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
    let finished = (fraction * total as f32).round() as usize;
    let active = ctx.active_task.cloned();
    // 单并发取当前任务进度；多并发取所有活动任务的平均进度（无活动任务时填 0 防高度跳动）
    let task_pct = {
        let map = ctx.progress.read();
        if active.is_empty() {
            0.0
        } else {
            let sum: f32 = active
                .iter()
                .map(|a| map.get(&a.id).copied().unwrap_or(0.0).clamp(0.0, 1.0))
                .sum();
            (sum / active.len() as f32 * 100.0).round()
        }
    };
    let cancelling = ctx.cancel.cloned();
    let stage = ctx.active_stage.cloned();
    let meta_text = format_progress_meta(cancelling, &active, stage);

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
            id: 1,
            name: "cat.gif".to_string(),
            retry: 0,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(true, std::slice::from_ref(&active), Some("Loading FFmpeg engine…")),
            "Cancelling…"
        );
        assert_eq!(
            format_progress_meta(false, std::slice::from_ref(&active), Some("Loading FFmpeg engine…")),
            "cat.gif · Loading FFmpeg engine…"
        );
        assert_eq!(
            format_progress_meta(false, std::slice::from_ref(&active), None),
            "cat.gif"
        );
        let retrying = ActiveTask {
            id: 2,
            name: "cat.gif".to_string(),
            retry: 2,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(false, std::slice::from_ref(&retrying), None),
            "cat.gif · Retry 2/3"
        );
        let second = ActiveTask {
            id: 3,
            name: "dog.mp4".to_string(),
            retry: 0,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(false, &[active, second], None),
            "2 running · cat.gif +1"
        );
        assert_eq!(format_progress_meta(false, &[], None), "Processing…");
    }
}
