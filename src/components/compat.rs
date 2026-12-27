//! 兼容性报告弹窗：引擎 / 资产 / 路由的只读体检。
//!
//! 打开时探测一次（结果缓存进信号；Re-check 重探）。重探**不清空**已有报告，
//! 只把按钮切成 "Re-checking…"：清空会让弹窗高度从满屏塌成一行再撑开，肉眼就是
//! 明显闪烁（桌面 WebView2 上尤其刺眼）。首次打开仍显示 "Detecting…"。
//! 数据层在 `crate::compat`（两平台同名 `collect`），本文件只管渲染。

use crate::app::UiState;
use crate::compat::CompatReport;
use crate::components::modal::Modal;
use crate::i18n::{tr, use_locale};
use dioxus::prelude::*;

#[component]
pub fn CompatModal() -> Element {
    let mut ctx = use_context::<UiState>();
    let locale = use_locale();
    // 探测结果缓存；None = 尚未探测（仅首次打开时出现）
    let mut report = use_signal(|| None::<CompatReport>);
    // Re-check 的触发器：仅凭 report 置 None 不会重跑 effect（依赖没变）
    let mut nonce = use_signal(|| 0u32);
    // 已完成的批次号、语言与相关配置：同配置重开走缓存，变更或 Re-check 时自动重采
    let mut probed = use_signal(|| None::<(u32, &'static str, crate::transcoder::Engine, String)>);
    // 探测代数：快速切换语言/配置时丢弃较晚返回的旧结果，防覆盖新报告
    let mut probe_gen = use_signal(|| 0u64);
    let mut probing = use_signal(|| false);
    let open = ctx.show_compat;

    use_effect(move || {
        let (engine, output_dir) = {
            let s = ctx.settings.read();
            (s.engine, s.output_dir.clone())
        };
        let want = (nonce(), locale(), engine, output_dir);
        if !open.cloned() || *probed.peek() == Some(want.clone()) {
            return;
        }
        let generation = *probe_gen.peek() + 1;
        probe_gen.set(generation);
        probing.set(true);
        let settings = ctx.settings.peek().clone();
        spawn(async move {
            let collected = crate::compat::collect(settings).await;
            if *probe_gen.peek() == generation {
                report.set(Some(collected));
                probed.set(Some(want));
                probing.set(false);
            }
        });
    });

    if !open.cloned() {
        return rsx! {};
    }
    let loc = locale();
    let collected = report.read().clone();
    let title = tr!(loc, "compat_modal.title");
    let aria = tr!(loc, "compat_modal.aria").into_owned();
    let close_title = tr!(loc, "common.close");
    let close_aria = tr!(loc, "compat_modal.close_aria");
    let detecting = tr!(loc, "compat_modal.detecting");
    let footer_hint = tr!(loc, "compat_modal.footer_hint");
    let action_label = if probing() {
        tr!(loc, "compat_modal.rechecking")
    } else {
        tr!(loc, "compat_modal.recheck")
    };

    rsx! {
        Modal {
            aria_label: aria,
            modal_class: "modal modal-settings",
            on_close: move |_| ctx.close_compat(),
            div { class: "modal-head",
                h2 { class: "modal-title", "{title}" }
                button {
                    class: "btn icon",
                    title: "{close_title}",
                    "aria-label": "{close_aria}",
                    onclick: move |_| ctx.close_compat(),
                    crate::components::icon::IconClose {}
                }
            }
            div { class: "modal-body",
                match collected {
                    None => rsx! {
                        span { class: "hint", "{detecting}" }
                    },
                    Some(report) => rsx! {
                        for section in report.sections.iter() {
                            div { class: "settings-section", "{section.title}" }
                            for row in section.rows.iter() {
                                div { class: "compat-row",
                                    span { class: "label", "{row.label}" }
                                    span { class: "compat-state {row.state.css()}", "{row.state.label(loc)}" }
                                    span { class: "compat-detail", "{row.detail}" }
                                }
                            }
                        }
                    },
                }
            }
            div { class: "row modal-actions",
                span { class: "hint", "{footer_hint}" }
                button {
                    class: "btn",
                    // 探测期间禁用：连点会让两批探测并发（结果顺序不定）
                    disabled: probing(),
                    onclick: move |_| {
                        if !probing() {
                            nonce += 1;
                        }
                    },
                    "{action_label}"
                }
            }
        }
    }
}
