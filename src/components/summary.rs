//! 列表底部的结果汇总 + 输出目录入口。
//!
//! 批量跑完之后，"几个成了 / 几个超限 / 几个失败 / 一共多大"是用户立刻要看的，
//! 而"打开输出目录"是紧接着的动作（桌面端）。此前两者都没有：只能逐行数。

use crate::app::UiState;
use crate::i18n::{tr, use_locale};
use crate::transcoder::Status;
use dioxus::prelude::*;

#[component]
pub fn SummaryBar() -> Element {
    let ctx = use_context::<UiState>();
    let locale = use_locale();
    let (total, probing, done, over, failed, bytes) = {
        let list = ctx.tasks.read();
        let (mut probing, mut done, mut over, mut failed, mut bytes) =
            (0usize, 0usize, 0usize, 0usize, 0u64);
        for task in list.iter() {
            match task.mirror.status {
                Status::Probing => probing += 1,
                Status::Done => {
                    done += 1;
                    bytes += task.mirror.output_size.unwrap_or(0);
                }
                // 超限也是"跑完了"，产物同样计入总量（用户要按它决定要不要调小）
                Status::SizeExcess => {
                    over += 1;
                    bytes += task.mirror.output_size.unwrap_or(0);
                }
                Status::Alert => failed += 1,
                _ => {}
            }
        }
        (list.len(), probing, done, over, failed, bytes)
    };
    if total == 0 {
        return rsx! {};
    }
    let loc = locale();

    #[cfg(target_arch = "wasm32")]
    let download_btn = if done > 0 {
        let mut ctx = ctx;
        let running = ctx.running.cloned();
        let title = tr!(loc, "toolbar.download_all_title");
        let label = tr!(loc, "summary.download_all_count", count = done);
        rsx! {
            div { class: "spacer" }
            button {
                class: "btn btn-mini btn-primary summary-download",
                title: "{title}",
                disabled: running,
                onclick: move |_| ctx.download_all(),
                crate::components::icon::IconDownload {}
                "{label}"
            }
        }
    } else {
        rsx! {}
    };
    #[cfg(not(target_arch = "wasm32"))]
    let download_btn = rsx! {};

    let done_text = tr!(loc, "summary.done", done = done, total = total);
    let probing_text = tr!(loc, "summary.probing", count = probing);
    let over_text = tr!(loc, "summary.over_limit", count = over);
    let failed_text = tr!(loc, "summary.failed", count = failed);
    let total_size_text = tr!(
        loc,
        "summary.total_size",
        size = crate::app::format_bytes(bytes)
    );

    // 桌面专属按钮（"打开输出目录"）已挪到工具栏的输出目录行——那里才是它的位置
    rsx! {
        div { class: "row summary",
            span { class: "summary-item", "{done_text}" }
            if probing > 0 {
                span { class: "summary-item", "{probing_text}" }
            }
            if over > 0 {
                span { class: "summary-item summary-over", "{over_text}" }
            }
            if failed > 0 {
                span { class: "summary-item summary-failed", "{failed_text}" }
            }
            if bytes > 0 {
                span { class: "summary-item", "{total_size_text}" }
            }
            {download_btn}
        }
    }
}
