//! 设置面板：模态对话框，改动即时生效（桌面 300ms 去抖落盘，wasm 即时写 localStorage）。
//!
//! 覆盖设置项：界面语言、预设、输出目录、重试次数、视频/图片大小上限、重试缩放系数、
//! 时长→系数表、强制帧率、引擎与并行数（桌面）。主题三选一在工具栏 ⋯ 菜单（低频动作
//! 归溢出菜单——面板里那份是重复控件，已删）。

use crate::app::UiState;
use crate::components::modal::Modal;
use crate::components::number_field::NumberInput;
#[cfg(not(target_arch = "wasm32"))]
use crate::components::output_dir_field::{OutputDirField, output_dir_view};
use crate::config::{
    Language, MAX_MAX_SIZE_KB, MAX_RESOLUTION, MAX_RETRY_LIMIT, MAX_SHRINK_FACTOR, MAX_SIZE_FACTOR,
    MAX_TARGET_FPS, MIN_MAX_SIZE_KB, MIN_SHRINK_FACTOR, MIN_SIZE_FACTOR, PRESETS, Settings,
    clamp_resolution,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::config::{MAX_CONCURRENCY, MIN_CONCURRENCY};
use crate::i18n::{tr, use_locale};
use dioxus::prelude::*;

/// 时长→系数表的固定区间标签，与 `Settings::duration_factors` 下标对应。
const FACTOR_BANDS: [&str; 6] = ["<1s", "<2s", "<3s", "<5s", "<8s", "\u{2265}8s"];

#[component]
pub fn SettingsPanel() -> Element {
    let mut ctx = use_context::<UiState>();
    let locale = use_locale();
    // Reset Defaults 的二次确认态（4s 无第二次点击自动解除；代数防旧定时器提前撤防）
    let mut reset_armed = use_signal(|| false);
    let mut reset_nonce = use_signal(|| 0u32);
    use_effect(move || {
        if !ctx.show_settings.cloned() && *reset_armed.peek() {
            reset_armed.set(false);
        }
    });
    if !ctx.show_settings.cloned() {
        return rsx! {};
    }

    let loc = locale();
    // 转码期间参数只读：与工具栏输出目录控件的运行中禁用保持一致（界面语言可随时切换）
    let locked = ctx.running.cloned();
    let settings_title = tr!(loc, "settings.title");
    let close_title = tr!(loc, "common.close");
    let close_aria = tr!(loc, "settings.close_aria");
    let read_only_hint = tr!(loc, "settings.read_only_hint");
    let reset_label = if reset_armed() {
        tr!(loc, "settings.confirm_reset")
    } else {
        tr!(loc, "settings.reset_defaults")
    };

    #[cfg(not(target_arch = "wasm32"))]
    let engine_section = rsx! { EngineSection { loc, locked } };
    #[cfg(target_arch = "wasm32")]
    let engine_section = rsx! {};

    rsx! {
        Modal {
            aria_label: settings_title.clone().into_owned(),
            modal_class: "modal modal-settings",
            on_close: move |_| ctx.close_settings(),
            // 标题固定在顶、只有正文滚动；关闭收进右上角的 X（原底部 Close 按钮）
            div { class: "modal-head",
                h2 { class: "modal-title", "{settings_title}" }
                button {
                    class: "btn icon",
                    title: "{close_title}",
                    "aria-label": "{close_aria}",
                    onclick: move |_| ctx.close_settings(),
                    crate::components::icon::IconClose {}
                }
            }
            div { class: "modal-body",
                if locked {
                    span { class: "hint", "{read_only_hint}" }
                }
                LanguageSection { loc }
                PresetsSection { loc, locked }
                OutputSection { loc, locked }
                ResolutionSection { loc, locked }
                LimitsSection { loc, locked }
                {engine_section}
            }
            div { class: "row modal-actions",
                button {
                    class: if reset_armed() { "btn btn-danger" } else { "btn" },
                    disabled: locked,
                    // 一键清空全部调参且立即落盘、无撤销——要求二次确认
                    onclick: move |_| {
                        if !reset_armed() {
                            reset_armed.set(true);
                            let next = *reset_nonce.peek() + 1;
                            reset_nonce.set(next);
                            spawn(async move {
                                crate::timers::sleep(std::time::Duration::from_secs(4)).await;
                                if *reset_nonce.peek() == next {
                                    reset_armed.set(false);
                                }
                            });
                            return;
                        }
                        reset_armed.set(false);
                        let next = *reset_nonce.peek() + 1;
                        reset_nonce.set(next);
                        // 恢复默认值但保留用户已选择的输出目录、主题与界面语言
                        ctx.update_settings(|s| {
                            let dir = s.output_dir.clone();
                            let theme = s.theme;
                            let language = s.language;
                            *s = Settings::default();
                            s.output_dir = dir;
                            s.theme = theme;
                            s.language = language;
                        });
                    },
                    "{reset_label}"
                }
            }
        }
    }
}

#[component]
fn CheckboxRow(
    id: &'static str,
    label: String,
    hint: String,
    checked: bool,
    disabled: bool,
    on_change: EventHandler<bool>,
) -> Element {
    rsx! {
        div { class: "settings-row",
            label { class: "label label-check", r#for: "{id}", "{label}" }
            input {
                id: "{id}",
                class: "input check",
                r#type: "checkbox",
                disabled,
                checked,
                onchange: move |evt: Event<FormData>| on_change.call(evt.data.checked()),
            }
            span { class: "hint", "{hint}" }
        }
    }
}

#[component]
fn LanguageSection(loc: &'static str) -> Element {
    let mut ctx = use_context::<UiState>();
    let lang_section = tr!(loc, "language.section");
    let lang_label = tr!(loc, "language.label");
    let lang_aria = tr!(loc, "language.aria");

    let current_lang = ctx.settings.read().language;

    rsx! {
        div { class: "settings-section", "{lang_section}" }
        div { class: "settings-row",
            span { class: "label", "{lang_label}" }
            select {
                class: "input",
                "aria-label": "{lang_aria}",
                value: "{current_lang.as_str()}",
                onchange: move |evt: Event<FormData>| {
                    let raw = evt.data.value();
                    ctx.update_settings(move |s| {
                        s.language = Language::parse(&raw).unwrap_or_default();
                    });
                },
                for item in Language::ALL {
                    option {
                        key: "{item.as_str()}",
                        value: "{item.as_str()}",
                        selected: item == current_lang,
                        "{item.native_label(loc)}"
                    }
                }
            }
        }
    }
}

#[component]
fn PresetsSection(loc: &'static str, locked: bool) -> Element {
    let mut ctx = use_context::<UiState>();
    let section_presets = tr!(loc, "settings.section_presets");
    let presets_aria = tr!(loc, "settings.presets_aria");
    #[cfg(not(target_arch = "wasm32"))]
    let presets_hint = tr!(loc, "settings.presets_hint");
    #[cfg(target_arch = "wasm32")]
    let presets_hint = tr!(loc, "settings.presets_hint_web");

    rsx! {
        div { class: "settings-section", "{section_presets}" }
        div { class: "settings-group",
            div { class: "preset-bar", role: "group", "aria-label": "{presets_aria}",
                for preset in PRESETS {
                    {
                        let active = ctx.settings.read().matches_preset(&preset);
                        rsx! {
                            button {
                                key: "{preset.id}",
                                class: if active { "btn preset-btn active" } else { "btn preset-btn" },
                                title: "{preset.hint(loc)}",
                                disabled: locked,
                                onclick: move |_| {
                                    ctx.update_settings(move |s| s.apply_preset(&preset));
                                },
                                "{preset.label(loc)}"
                            }
                        }
                    }
                }
            }
            span { class: "hint", "{presets_hint}" }
        }
    }
}

#[component]
fn OutputSection(loc: &'static str, locked: bool) -> Element {
    let mut ctx = use_context::<UiState>();
    #[cfg(not(target_arch = "wasm32"))]
    let dir_editing = use_signal(|| false);

    // 输出目录仅桌面有意义（web 产物驻内存走下载）；rsx 元素级 #[cfg] 不被解析，采用 let 双分支。
    #[cfg(not(target_arch = "wasm32"))]
    let output_dir_row = {
        let dir_view = output_dir_view(&ctx, dir_editing(), loc);
        let save_to_label = tr!(loc, "toolbar.save_to");
        rsx! {
            div { class: "settings-group",
                div { class: "settings-row",
                    span { class: "label", "{save_to_label}" }
                    OutputDirField {
                        disabled: locked,
                        dir_bad: dir_view.bad,
                        editing: dir_editing,
                    }
                }
                if let Some((text, cls)) = dir_view.hint {
                    div { class: "hint settings-row-hint{cls}", "{text}" }
                }
            }
        }
    };
    #[cfg(target_arch = "wasm32")]
    let output_dir_row = rsx! {};

    let section_output = tr!(loc, "settings.section_output");
    rsx! {
        div { class: "settings-section", "{section_output}" }
        {output_dir_row}
        CheckboxRow {
            id: "setting-keep-input-name",
            label: tr!(loc, "settings.keep_input_name").into_owned(),
            hint: tr!(loc, "settings.keep_input_name_hint").into_owned(),
            checked: ctx.settings.read().keep_input_name,
            disabled: locked,
            on_change: move |on| ctx.update_settings(move |s| s.keep_input_name = on),
        }
    }
}

#[component]
fn ResolutionRow(
    label: String,
    width: u32,
    height: u32,
    width_aria: String,
    height_aria: String,
    hint: String,
    disabled: bool,
    on_width: EventHandler<u32>,
    on_height: EventHandler<u32>,
) -> Element {
    rsx! {
        div { class: "settings-row",
            span { class: "label", "{label}" }
            div { class: "dim-pair",
                NumberInput<u32> {
                    value: width,
                    min: 0u32,
                    max: MAX_RESOLUTION,
                    disabled,
                    aria_label: Some(width_aria),
                    on_change: move |v| on_width.call(clamp_resolution(v)),
                }
                span { class: "dim-sep", "\u{00d7}" }
                NumberInput<u32> {
                    value: height,
                    min: 0u32,
                    max: MAX_RESOLUTION,
                    disabled,
                    aria_label: Some(height_aria),
                    on_change: move |v| on_height.call(clamp_resolution(v)),
                }
            }
            span { class: "hint", "{hint}" }
        }
    }
}

#[component]
fn ResolutionSection(loc: &'static str, locked: bool) -> Element {
    let mut ctx = use_context::<UiState>();
    let (video_width, video_height, image_width, image_height) = {
        let s = ctx.settings.read();
        (s.video_width, s.video_height, s.image_width, s.image_height)
    };
    let section_resolution = tr!(loc, "settings.section_resolution");
    let resolution_hint = tr!(loc, "settings.resolution_hint").into_owned();

    rsx! {
        div { class: "settings-section", "{section_resolution}" }
        ResolutionRow {
            label: tr!(loc, "settings.video_resolution").into_owned(),
            width: video_width,
            height: video_height,
            width_aria: tr!(loc, "settings.video_width_aria").into_owned(),
            height_aria: tr!(loc, "settings.video_height_aria").into_owned(),
            hint: resolution_hint.clone(),
            disabled: locked,
            on_width: move |v| ctx.update_settings(move |s| s.video_width = v),
            on_height: move |v| ctx.update_settings(move |s| s.video_height = v),
        }
        ResolutionRow {
            label: tr!(loc, "settings.image_resolution").into_owned(),
            width: image_width,
            height: image_height,
            width_aria: tr!(loc, "settings.image_width_aria").into_owned(),
            height_aria: tr!(loc, "settings.image_height_aria").into_owned(),
            hint: resolution_hint,
            disabled: locked,
            on_width: move |v| ctx.update_settings(move |s| s.image_width = v),
            on_height: move |v| ctx.update_settings(move |s| s.image_height = v),
        }
    }
}

#[component]
fn LimitsSection(loc: &'static str, locked: bool) -> Element {
    let mut ctx = use_context::<UiState>();
    let (
        video_max_kb,
        image_max_kb,
        max_retry_val,
        shrink_val,
        factors,
        duration_patch,
        target_fps,
    ) = {
        let s = ctx.settings.read();
        (
            s.video_max_size_kb,
            s.image_max_size_kb,
            s.max_retry,
            s.retry_shrink_factor,
            s.duration_factors,
            s.webm_duration_patch,
            s.target_fps,
        )
    };
    let section_limits = tr!(loc, "settings.section_limits");
    let video_max_size = tr!(loc, "settings.video_max_size");
    let video_max_size_aria = tr!(loc, "settings.video_max_size_aria").into_owned();
    let video_max_size_hint = tr!(loc, "settings.video_max_size_hint");
    let image_max_size = tr!(loc, "settings.image_max_size");
    let image_max_size_aria = tr!(loc, "settings.image_max_size_aria").into_owned();
    let image_max_size_hint = tr!(loc, "settings.image_max_size_hint");
    let max_retry = tr!(loc, "settings.max_retry");
    let max_retry_hint = tr!(loc, "settings.max_retry_hint");
    let retry_shrink_factor = tr!(loc, "settings.retry_shrink_factor");
    let retry_shrink_factor_hint = tr!(loc, "settings.retry_shrink_factor_hint");
    let duration_factors = tr!(loc, "settings.duration_factors");
    let duration_factors_hint = tr!(loc, "settings.duration_factors_hint");
    let force_fps = tr!(loc, "settings.force_fps");
    let force_fps_aria = tr!(loc, "settings.force_fps_aria").into_owned();
    let force_fps_hint = tr!(loc, "settings.force_fps_hint");

    rsx! {
        div { class: "settings-section", "{section_limits}" }

        div { class: "settings-row",
            span { class: "label", "{video_max_size}" }
            NumberInput<u32> {
                value: video_max_kb,
                min: MIN_MAX_SIZE_KB,
                max: MAX_MAX_SIZE_KB,
                disabled: locked,
                aria_label: Some(video_max_size_aria),
                on_change: move |v| ctx.update_settings(move |s| s.video_max_size_kb = v),
            }
            span { class: "hint", "{video_max_size_hint}" }
        }

        div { class: "settings-row",
            span { class: "label", "{image_max_size}" }
            NumberInput<u32> {
                value: image_max_kb,
                min: MIN_MAX_SIZE_KB,
                max: MAX_MAX_SIZE_KB,
                disabled: locked,
                aria_label: Some(image_max_size_aria),
                on_change: move |v| ctx.update_settings(move |s| s.image_max_size_kb = v),
            }
            span { class: "hint", "{image_max_size_hint}" }
        }

        div { class: "settings-row",
            span { class: "label", "{max_retry}" }
            NumberInput<u8> {
                value: max_retry_val,
                min: 0u8,
                max: MAX_RETRY_LIMIT,
                disabled: locked,
                aria_label: Some(max_retry.clone().into_owned()),
                on_change: move |v| ctx.update_settings(move |s| s.max_retry = v),
            }
            span { class: "hint", "{max_retry_hint}" }
        }

        div { class: "settings-row",
            span { class: "label", "{retry_shrink_factor}" }
            NumberInput<f64> {
                value: shrink_val,
                min: MIN_SHRINK_FACTOR,
                max: MAX_SHRINK_FACTOR,
                disabled: locked,
                aria_label: Some(retry_shrink_factor.clone().into_owned()),
                on_change: move |v| ctx.update_settings(move |s| s.retry_shrink_factor = v),
            }
            span { class: "hint", "{retry_shrink_factor_hint}" }
        }

        div { class: "settings-group",
            span { class: "label", "{duration_factors}" }
            div { class: "factor-grid",
                for (index, band) in FACTOR_BANDS.iter().enumerate() {
                    label { key: "{band}", class: "factor-cell",
                        span { class: "label", "{band}" }
                        NumberInput<f64> {
                            value: factors[index],
                            min: MIN_SIZE_FACTOR,
                            max: MAX_SIZE_FACTOR,
                            disabled: locked,
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.duration_factors[index] = v);
                            },
                        }
                    }
                }
            }
            span { class: "hint", "{duration_factors_hint}" }
        }

        CheckboxRow {
            id: "setting-webm-duration-patch",
            label: tr!(loc, "settings.webm_duration_patch").into_owned(),
            hint: tr!(loc, "settings.webm_duration_patch_hint").into_owned(),
            checked: duration_patch,
            disabled: locked,
            on_change: move |on| ctx.update_settings(move |s| s.webm_duration_patch = on),
        }

        div { class: "settings-row",
            span { class: "label", "{force_fps}" }
            NumberInput<f64> {
                value: target_fps,
                min: 0.0,
                max: MAX_TARGET_FPS,
                disabled: locked,
                aria_label: Some(force_fps_aria),
                on_change: move |v| ctx.update_settings(move |s| s.target_fps = v),
            }
            span { class: "hint", "{force_fps_hint}" }
        }
    }
}

/// 引擎与并发配置仅桌面有意义（web 端矩阵即策略且始终串行）。
#[cfg(not(target_arch = "wasm32"))]
#[component]
fn EngineSection(loc: &'static str, locked: bool) -> Element {
    let mut ctx = use_context::<UiState>();
    let probe = crate::sidecar_probe::SidecarProbe::probe();
    let sidecar_available = probe.as_ref().is_some_and(|p| p.has_vp9);
    let unavailable_suffix = if sidecar_available {
        std::borrow::Cow::Borrowed("")
    } else {
        match probe {
            Some(_) => tr!(loc, "settings.engine_missing_vp9"),
            None => tr!(loc, "settings.engine_not_detected"),
        }
    };
    let exe = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let sidecar_label = tr!(
        loc,
        "settings.engine_sidecar",
        exe = exe,
        suffix = unavailable_suffix
    );
    let section_engine = tr!(loc, "settings.section_engine");
    let engine_label = tr!(loc, "settings.engine_label");
    let engine_aria = tr!(loc, "settings.engine_aria");
    let engine_inprocess = tr!(loc, "settings.engine_inprocess");
    let parallel_jobs_label = tr!(loc, "settings.parallel_jobs");
    let parallel_jobs_hint = tr!(loc, "settings.parallel_jobs_hint");

    let current_engine = ctx.settings.read().engine;

    rsx! {
        div { class: "settings-section", "{section_engine}" }
        div { class: "settings-row",
            span { class: "label", "{engine_label}" }
            select {
                class: "input",
                disabled: locked,
                "aria-label": "{engine_aria}",
                value: "{current_engine.as_str()}",
                onchange: move |evt: Event<FormData>| {
                    let engine = evt.data.value();
                    // 选项固定合法；parse 失败（手改 DOM）兜底默认值
                    ctx.update_settings(move |s| {
                        s.engine = crate::transcoder::Engine::parse(&engine).unwrap_or_default()
                    });
                },
                option {
                    value: "inprocess",
                    selected: current_engine == crate::transcoder::Engine::Inprocess,
                    "{engine_inprocess}"
                }
                option {
                    value: "sidecar",
                    disabled: !sidecar_available,
                    selected: current_engine == crate::transcoder::Engine::Sidecar,
                    "{sidecar_label}"
                }
            }
        }
        div { class: "settings-row",
            span { class: "label", "{parallel_jobs_label}" }
            NumberInput<u8> {
                value: ctx.settings.read().concurrency,
                min: MIN_CONCURRENCY,
                max: MAX_CONCURRENCY,
                disabled: locked,
                aria_label: Some(parallel_jobs_label.into_owned()),
                on_change: move |v| ctx.update_settings(move |s| s.concurrency = v),
            }
            span { class: "hint", "{parallel_jobs_hint}" }
        }
    }
}
