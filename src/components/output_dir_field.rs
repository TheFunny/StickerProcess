//! 桌面端输出目录输入与校验状态（工具栏与设置面板共用）。

use crate::app::UiState;
use crate::config::OutputDirState;
use crate::i18n::{tr, use_locale};
use dioxus::prelude::*;
use std::borrow::Cow;

pub struct OutputDirView {
    pub state: OutputDirState,
    pub bad: bool,
    pub hint: Option<(Cow<'static, str>, &'static str)>,
}

/// 派生输出目录的校验状态与提示文案；编辑中隐藏提示以避免布局跳动。
pub fn output_dir_view(ctx: &UiState, editing: bool, locale: &str) -> OutputDirView {
    let (current_dir, state) = {
        let s = ctx.settings.read();
        (s.output_dir.clone(), s.output_dir_state())
    };
    let write_failed = (ctx.dir_write_ok)().is_some_and(|(p, ok)| p == current_dir && !ok);
    let (bad, hint) = match state {
        OutputDirState::Missing => (true, Some((tr!(locale, "output_dir.not_found"), " danger"))),
        OutputDirState::Ok if write_failed => (
            true,
            Some((tr!(locale, "output_dir.not_writable"), " danger")),
        ),
        OutputDirState::WillCreate => (false, Some((tr!(locale, "output_dir.will_create"), ""))),
        OutputDirState::Ok => (false, None),
    };
    OutputDirView {
        state,
        bad,
        hint: if editing { None } else { hint },
    }
}

#[component]
pub fn OutputDirField(
    disabled: bool,
    dir_bad: bool,
    mut editing: Signal<bool>,
    #[props(default)] placeholder: Option<String>,
) -> Element {
    let mut ctx = use_context::<UiState>();
    let locale = use_locale();
    let loc = locale();
    let aria_label = tr!(loc, "output_dir.aria");
    let choose_label = tr!(loc, "output_dir.choose_folder");

    rsx! {
        div { class: "dir-field",
            input {
                class: if dir_bad {
                    "input grow invalid-dir"
                } else {
                    "input grow"
                },
                r#type: "text",
                "aria-label": "{aria_label}",
                placeholder: placeholder.as_deref().unwrap_or(""),
                value: "{ctx.settings.read().output_dir}",
                disabled,
                oninput: move |evt: Event<FormData>| {
                    let value = evt.data.value();
                    ctx.update_settings(move |s| s.output_dir = value);
                },
                onfocus: move |_| editing.set(true),
                onblur: move |_| {
                    editing.set(false);
                    ctx.check_output_dir_writable();
                },
            }
            button {
                class: "btn icon dir-pick",
                title: "{choose_label}",
                "aria-label": "{choose_label}",
                disabled,
                onclick: move |_| ctx.pick_output_dir(),
                crate::components::icon::IconFolder {}
            }
        }
    }
}
