//! 总体进度条：按已完成数 / 总数推进，支持桌面端多任务并行进度汇总。

use crate::app::{ActiveStage, ActiveTask, UiState};
use crate::i18n::{tr, use_locale};
use dioxus::prelude::*;

fn format_progress_meta(
    cancelling: bool,
    active: &[ActiveTask],
    stage: Option<ActiveStage>,
    locale: &str,
) -> String {
    if cancelling {
        return tr!(locale, "common.cancelling").into_owned();
    }
    let stage_text = stage.map(|st| st.label(locale));
    match (active, stage_text.as_deref()) {
        ([single], Some(st)) => tr!(
            locale,
            "progress.single_stage",
            name = single.name,
            stage = st
        )
        .into_owned(),
        ([single], None) if single.retry > 0 => tr!(
            locale,
            "progress.single_retry",
            name = single.name,
            retry = single.retry,
            max = single.max_retry
        )
        .into_owned(),
        ([single], None) => single.name.clone(),
        ([first, rest @ ..], Some(st)) => tr!(
            locale,
            "progress.multi_stage",
            count = 1 + rest.len(),
            first = first.name,
            rest = rest.len(),
            stage = st
        )
        .into_owned(),
        ([first, rest @ ..], None) => tr!(
            locale,
            "progress.multi",
            count = 1 + rest.len(),
            first = first.name,
            rest = rest.len()
        )
        .into_owned(),
        ([], Some(st)) => st.to_string(),
        ([], None) => tr!(locale, "progress.processing").into_owned(),
    }
}

#[component]
pub fn ProgressBar() -> Element {
    let ctx = use_context::<UiState>();
    let locale = use_locale();
    if !ctx.running.cloned() {
        return rsx! {};
    }
    let loc = locale();
    let total = ctx.tasks.read().len();
    let overall = ctx
        .overall_progress
        .cloned()
        .filter(|_| total > 1)
        .map(|f| {
            let clamped = f.clamp(0.0, 1.0);
            (
                (clamped * 100.0).round(),
                (clamped * total as f32).round() as usize,
            )
        });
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
    let meta_text = format_progress_meta(cancelling, &active, stage, loc);

    rsx! {
        div { class: "progress-stack",
            div { class: "progress-meta",
                span { class: "progress-name", "{meta_text}" }
                span { class: "progress-label", "{task_pct}%" }
            }
            div { class: "task-progress",
                div { class: "task-progress-fill", width: "{task_pct}%" }
            }
            if let Some((overall_pct, finished)) = overall {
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
    use crate::app::{ActiveStage, ActiveTask, TaskId};

    #[test]
    fn format_progress_meta_covers_states() {
        let active = ActiveTask {
            id: TaskId::from_raw(1),
            name: "cat.gif".to_string(),
            retry: 0,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(
                true,
                std::slice::from_ref(&active),
                Some(ActiveStage::LoadingFfmpeg),
                "en"
            ),
            "Cancelling…"
        );
        assert_eq!(
            format_progress_meta(true, std::slice::from_ref(&active), None, "zh-CN"),
            "正在取消…"
        );
        assert_eq!(
            format_progress_meta(
                false,
                std::slice::from_ref(&active),
                Some(ActiveStage::LoadingFfmpeg),
                "en"
            ),
            "cat.gif · Loading FFmpeg engine…"
        );
        assert_eq!(
            format_progress_meta(
                false,
                std::slice::from_ref(&active),
                Some(ActiveStage::LoadingFfmpeg),
                "zh-CN"
            ),
            "cat.gif · 正在加载 FFmpeg 引擎…"
        );
        assert_eq!(
            format_progress_meta(false, std::slice::from_ref(&active), None, "en"),
            "cat.gif"
        );
        let retrying = ActiveTask {
            id: TaskId::from_raw(2),
            name: "cat.gif".to_string(),
            retry: 2,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(false, std::slice::from_ref(&retrying), None, "en"),
            "cat.gif · Retry 2/3"
        );
        assert_eq!(
            format_progress_meta(false, std::slice::from_ref(&retrying), None, "zh-CN"),
            "cat.gif · 第 2/3 次重试"
        );
        let second = ActiveTask {
            id: TaskId::from_raw(3),
            name: "dog.mp4".to_string(),
            retry: 0,
            max_retry: 3,
        };
        assert_eq!(
            format_progress_meta(false, &[active, second], None, "en"),
            "2 running · cat.gif +1"
        );
        assert_eq!(format_progress_meta(false, &[], None, "en"), "Processing…");
    }
}
