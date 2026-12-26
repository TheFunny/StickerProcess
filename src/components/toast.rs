//! Toast 通知：右下角堆叠，自动消失。
//!
//! 由 `UiState::push_toast` 入队（含 4 秒自动移除），
//! `ToastContainer` 只负责渲染。

use crate::app::UiState;
use crate::i18n::{tr, use_locale};
use dioxus::prelude::*;
use std::borrow::Cow;

#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub text: String,
    /// 消失前的渐出状态（由 push_toast 的定时器置位）。
    pub leaving: bool,
    /// 带撤销按钮（删除任务的回执）。
    pub undo: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToastKind {
    Success,
    Error,
    Warn,
    Info,
}

impl ToastKind {
    fn class(self) -> &'static str {
        match self {
            ToastKind::Success => "toast success",
            ToastKind::Error => "toast error",
            ToastKind::Warn => "toast warn",
            ToastKind::Info => "toast info",
        }
    }

    fn label(self, locale: &str) -> Cow<'static, str> {
        match self {
            ToastKind::Success => tr!(locale, "toast.kind_done"),
            ToastKind::Error => tr!(locale, "toast.kind_error"),
            ToastKind::Warn => tr!(locale, "toast.kind_warn"),
            ToastKind::Info => tr!(locale, "toast.kind_info"),
        }
    }
}

#[component]
pub fn ToastContainer() -> Element {
    let mut ctx = use_context::<UiState>();
    let locale = use_locale();
    let loc = locale();
    let toasts = ctx.toasts.cloned();
    let show_dismiss_all = toasts.len() >= 2;
    let undo_label = tr!(loc, "common.undo");
    let dismiss_aria = tr!(loc, "toast.dismiss_aria");
    let dismiss_all_label = tr!(loc, "toast.dismiss_all");

    rsx! {
        div { class: "toast-container", "aria-live": "polite",
            for toast in toasts {
                div {
                    key: "{toast.id}",
                    role: if toast.kind == ToastKind::Error { "alert" } else { "status" },
                    class: if toast.leaving { "{toast.kind.class()} leaving" } else { "{toast.kind.class()}" },
                    span { class: "toast-kind", "[{toast.kind.label(loc)}]" }
                    span { class: "toast-text", "{toast.text}" }
                    if toast.undo {
                        button {
                            class: "btn btn-mini toast-undo",
                            // 运行中禁用：undo_remove 同一守卫的可见反馈（保槽，跑完可再点）
                            disabled: ctx.running.cloned(),
                            onclick: move |_| ctx.undo_remove(toast.id),
                            "{undo_label}"
                        }
                    }
                    button {
                        class: "btn btn-mini btn-icon toast-close",
                        "aria-label": "{dismiss_aria}",
                        onclick: move |_| ctx.dismiss_toast(toast.id),
                        crate::components::icon::IconClose {}
                    }
                }
            }
            if show_dismiss_all {
                button {
                    class: "btn btn-mini toast-dismiss-all",
                    onclick: move |_| ctx.dismiss_all_toasts(),
                    "{dismiss_all_label}"
                }
            }
        }
    }
}
