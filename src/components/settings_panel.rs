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
#[cfg(not(target_arch = "wasm32"))]
use crate::config::{MAX_CONCURRENCY, MIN_CONCURRENCY};
use crate::config::{
    Language, MAX_MAX_SIZE_KB, MAX_RESOLUTION, MAX_RETRY_LIMIT, MAX_SHRINK_FACTOR, MAX_SIZE_FACTOR,
    MAX_TARGET_FPS, MIN_MAX_SIZE_KB, MIN_SHRINK_FACTOR, MIN_SIZE_FACTOR, PRESETS, Settings,
    clamp_resolution,
};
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
    #[cfg(not(target_arch = "wasm32"))]
    let dir_editing = use_signal(|| false);
    if !ctx.show_settings.cloned() {
        return rsx! {};
    }
    let loc = locale();
    let factors = ctx.settings.read().duration_factors;
    // 转码期间参数只读：与工具栏输出目录控件的运行中禁用保持一致（界面语言可随时切换）
    let locked = ctx.running.cloned();

    // sidecar 可用性：启动探测缓存；不可用时下拉项置灰并显示后缀。
    // 可用但缺 libvpx-vp9 编码器（极简 ffmpeg 构建）同样视为不可用于转码。
    #[cfg(not(target_arch = "wasm32"))]
    let (sidecar_available, unavailable_suffix) = {
        let probe = crate::sidecar_probe::SidecarProbe::probe();
        let available = probe.as_ref().is_some_and(|p| p.has_vp9);
        let suffix = if available {
            std::borrow::Cow::Borrowed("")
        } else {
            match probe {
                Some(_) => tr!(loc, "settings.engine_missing_vp9"),
                None => tr!(loc, "settings.engine_not_detected"),
            }
        };
        (available, suffix)
    };
    // 引擎下拉仅桌面有意义：web 的引擎矩阵即策略（Engine::for_web），用户选不了
    // 也不该在这看——路由信息 Compatibility Report 已完整呈现。面板行整块不渲染。
    #[cfg(not(target_arch = "wasm32"))]
    let engine_section = {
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
        rsx! {
            div { class: "settings-section", "{section_engine}" }
            div { class: "settings-row",
                span { class: "label", "{engine_label}" }
                select {
                    class: "input",
                    disabled: locked,
                    "aria-label": "{engine_aria}",
                    value: "{ctx.settings.read().engine.as_str()}",
                    onchange: move |evt: Event<FormData>| {
                        let engine = evt.data.value();
                        // 选项固定合法；parse 失败（手改 DOM）兜底默认值
                        ctx.update_settings(move |s| {
                            s.engine = crate::transcoder::Engine::parse(&engine)
                                .unwrap_or_default()
                        });
                    },
                    option { value: "inprocess", "{engine_inprocess}" }
                    option {
                        value: "sidecar",
                        disabled: !sidecar_available,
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
    };
    #[cfg(target_arch = "wasm32")]
    let engine_section = rsx! {};

    // 输出目录仅桌面有意义（web 产物驻内存走下载）；rsx 元素级 #[cfg] 不被
    // 解析，按 engine_select 的 let 双分支先例处理。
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

    let settings_title = tr!(loc, "settings.title");
    let close_title = tr!(loc, "common.close");
    let close_aria = tr!(loc, "settings.close_aria");
    let read_only_hint = tr!(loc, "settings.read_only_hint");
    let lang_section = tr!(loc, "language.section");
    let lang_label = tr!(loc, "language.label");
    let lang_aria = tr!(loc, "language.aria");
    let section_presets = tr!(loc, "settings.section_presets");
    let presets_aria = tr!(loc, "settings.presets_aria");
    let presets_hint = tr!(loc, "settings.presets_hint");
    let section_output = tr!(loc, "settings.section_output");
    let keep_input_name = tr!(loc, "settings.keep_input_name");
    let keep_input_name_hint = tr!(loc, "settings.keep_input_name_hint");
    let section_resolution = tr!(loc, "settings.section_resolution");
    let video_resolution = tr!(loc, "settings.video_resolution");
    let video_width_aria = tr!(loc, "settings.video_width_aria").into_owned();
    let video_height_aria = tr!(loc, "settings.video_height_aria").into_owned();
    let image_resolution = tr!(loc, "settings.image_resolution");
    let image_width_aria = tr!(loc, "settings.image_width_aria").into_owned();
    let image_height_aria = tr!(loc, "settings.image_height_aria").into_owned();
    let resolution_hint = tr!(loc, "settings.resolution_hint");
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
    let webm_duration_patch = tr!(loc, "settings.webm_duration_patch");
    let webm_duration_patch_hint = tr!(loc, "settings.webm_duration_patch_hint");
    let force_fps = tr!(loc, "settings.force_fps");
    let force_fps_aria = tr!(loc, "settings.force_fps_aria").into_owned();
    let force_fps_hint = tr!(loc, "settings.force_fps_hint");
    let reset_label = if reset_armed() {
        tr!(loc, "settings.confirm_reset")
    } else {
        tr!(loc, "settings.reset_defaults")
    };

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
                    div { class: "settings-section", "{lang_section}" }
                    div { class: "settings-row",
                        span { class: "label", "{lang_label}" }
                        select {
                            class: "input",
                            "aria-label": "{lang_aria}",
                            value: "{ctx.settings.read().language.as_str()}",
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
                                    "{item.native_label(loc)}"
                                }
                            }
                        }
                    }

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

                    div { class: "settings-section", "{section_output}" }
                    {output_dir_row}

                div { class: "settings-row",
                    label {
                        class: "label label-check",
                        r#for: "setting-keep-input-name",
                        "{keep_input_name}"
                    }
                    input {
                        id: "setting-keep-input-name",
                        class: "input check",
                        r#type: "checkbox",
                        disabled: locked,
                        checked: ctx.settings.read().keep_input_name,
                        onchange: move |evt: Event<FormData>| {
                            let on = evt.data.checked();
                            ctx.update_settings(move |s| s.keep_input_name = on);
                        },
                    }
                    span { class: "hint", "{keep_input_name_hint}" }
                }

                div { class: "settings-section", "{section_resolution}" }

                div { class: "settings-row",
                    span { class: "label", "{video_resolution}" }
                    div { class: "dim-pair",
                        NumberInput<u32> {
                            value: ctx.settings.read().video_width,
                            min: 0u32,
                            max: MAX_RESOLUTION,
                            disabled: locked,
                            aria_label: Some(video_width_aria),
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.video_width = clamp_resolution(v));
                            },
                        }
                        span { class: "dim-sep", "\u{00d7}" }
                        NumberInput<u32> {
                            value: ctx.settings.read().video_height,
                            min: 0u32,
                            max: MAX_RESOLUTION,
                            disabled: locked,
                            aria_label: Some(video_height_aria),
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.video_height = clamp_resolution(v));
                            },
                        }
                    }
                    span { class: "hint", "{resolution_hint}" }
                }

                div { class: "settings-row",
                    span { class: "label", "{image_resolution}" }
                    div { class: "dim-pair",
                        NumberInput<u32> {
                            value: ctx.settings.read().image_width,
                            min: 0u32,
                            max: MAX_RESOLUTION,
                            disabled: locked,
                            aria_label: Some(image_width_aria),
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.image_width = clamp_resolution(v));
                            },
                        }
                        span { class: "dim-sep", "\u{00d7}" }
                        NumberInput<u32> {
                            value: ctx.settings.read().image_height,
                            min: 0u32,
                            max: MAX_RESOLUTION,
                            disabled: locked,
                            aria_label: Some(image_height_aria),
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.image_height = clamp_resolution(v));
                            },
                        }
                    }
                    span { class: "hint", "{resolution_hint}" }
                }

                div { class: "settings-section", "{section_limits}" }

                div { class: "settings-row",
                    span { class: "label", "{video_max_size}" }
                    NumberInput<u32> {
                        value: ctx.settings.read().video_max_size_kb,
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
                        value: ctx.settings.read().image_max_size_kb,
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
                        value: ctx.settings.read().max_retry,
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
                        value: ctx.settings.read().retry_shrink_factor,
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
                            label { class: "factor-cell",
                                span { class: "label", "{band}" }
                                NumberInput<f64> {
                                    key: "{band}",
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

                div { class: "settings-row",
                    label {
                        class: "label label-check",
                        r#for: "setting-webm-duration-patch",
                        "{webm_duration_patch}"
                    }
                    input {
                        id: "setting-webm-duration-patch",
                        class: "input check",
                        r#type: "checkbox",
                        disabled: locked,
                        checked: ctx.settings.read().webm_duration_patch,
                        onchange: move |evt: Event<FormData>| {
                            let on = evt.data.checked();
                            ctx.update_settings(move |s| s.webm_duration_patch = on);
                        },
                    }
                    span { class: "hint", "{webm_duration_patch_hint}" }
                }

                div { class: "settings-row",
                    span { class: "label", "{force_fps}" }
                    NumberInput<f64> {
                        value: ctx.settings.read().target_fps,
                        min: 0.0,
                        max: MAX_TARGET_FPS,
                        disabled: locked,
                        aria_label: Some(force_fps_aria),
                        on_change: move |v| ctx.update_settings(move |s| s.target_fps = v),
                    }
                    span { class: "hint", "{force_fps_hint}" }
                }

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
