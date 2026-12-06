//! 设置面板：模态对话框，改动即时生效并即时落盘。
//!
//! 覆盖设置项：输出目录、重试次数、视频/图片大小上限、重试缩放系数、
//! 时长→系数表、强制帧率、引擎（桌面）。主题三选一在工具栏 ⋯ 菜单（低频动作
//! 归溢出菜单——面板里那份是重复控件，已删）。
//! 码率基准 / ffmpeg 路径 / 语言 / 并行数为规划中的可选项，暂不开放。

use crate::app::UiState;
use crate::components::number_field::NumberInput;
#[cfg(not(target_arch = "wasm32"))]
use crate::config::OutputDirState;
use crate::config::{
    MAX_MAX_SIZE_KB, MAX_RESOLUTION, MAX_RETRY_LIMIT, MAX_SHRINK_FACTOR, MAX_SIZE_FACTOR,
    MAX_TARGET_FPS, MIN_MAX_SIZE_KB, MIN_SHRINK_FACTOR, MIN_SIZE_FACTOR, Settings,
    clamp_resolution,
};
use dioxus::prelude::*;

/// 时长→系数表的固定区间标签，与 `Settings::duration_factors` 下标对应。
const FACTOR_BANDS: [&str; 6] = ["<1s", "<2s", "<3s", "<5s", "<8s", "\u{2265}8s"];

#[component]
pub fn SettingsPanel() -> Element {
    let mut ctx = use_context::<UiState>();
    // Reset Defaults 的二次确认态（4s 无第二次点击自动解除；代数防旧定时器提前撤防）
    let mut reset_armed = use_signal(|| false);
    let mut reset_nonce = use_signal(|| 0u32);
    use_effect(move || {
        if !ctx.show_settings.cloned() && *reset_armed.peek() {
            reset_armed.set(false);
        }
    });
    #[cfg(not(target_arch = "wasm32"))]
    let mut dir_editing = use_signal(|| false);
    if !ctx.show_settings.cloned() {
        return rsx! {};
    }
    let factors = ctx.settings.read().duration_factors;
    // 转码期间面板只读：与工具栏输出目录控件的运行中禁用保持一致，参数只在空闲时可改
    let locked = ctx.running.cloned();

    // sidecar 可用性：启动探测缓存；不可用时下拉项置灰并显示后缀。
    // 可用但缺 libvpx-vp9 编码器（极简 ffmpeg 构建）同样视为不可用于转码。
    #[cfg(not(target_arch = "wasm32"))]
    let (sidecar_available, unavailable_suffix) = {
        let probe = crate::sidecar_probe::SidecarProbe::probe();
        let available = probe.as_ref().is_some_and(|p| p.has_vp9);
        let suffix = if available {
            ""
        } else {
            match probe {
                Some(_) => " — missing libvpx-vp9 encoder",
                None => " — ffmpeg not detected",
            }
        };
        (available, suffix)
    };
    // 引擎下拉仅桌面有意义：web 的引擎矩阵即策略（Engine::for_web），用户选不了
    // 也不该在这看——路由信息 Compatibility Report 已完整呈现。面板行整块不渲染。
    #[cfg(not(target_arch = "wasm32"))]
    let engine_section = rsx! {
        div { class: "settings-section", "Engine" }
        div { class: "settings-row",
            span { class: "label", "Engine" }
            select {
                class: "input",
                disabled: locked,
                "aria-label": "Transcode engine",
                value: "{ctx.settings.read().engine.as_str()}",
                onchange: move |evt: Event<FormData>| {
                    let engine = evt.data.value();
                    // 选项固定合法；parse 失败（手改 DOM）兜底默认值
                    ctx.update_settings(move |s| {
                        s.engine = crate::transcoder::Engine::parse(&engine)
                            .unwrap_or_default()
                    });
                },
                option {
                    value: "sidecar",
                    disabled: !sidecar_available,
                    if cfg!(target_os = "windows") {
                        "Sidecar (ffmpeg.exe){unavailable_suffix}"
                    } else {
                        "Sidecar (ffmpeg){unavailable_suffix}"
                    }
                }
                option { value: "inprocess", "In-process (libav)" }
            }
        }
    };
    #[cfg(target_arch = "wasm32")]
    let engine_section = rsx! {};

    // 输出目录仅桌面有意义（web 产物驻内存走下载）；rsx 元素级 #[cfg] 不被
    // 解析，按 engine_select 的 let 双分支先例处理。
    #[cfg(not(target_arch = "wasm32"))]
    let output_dir_row = {
        let (current_dir, dir_state) = {
            let s = ctx.settings.read();
            (s.output_dir.clone(), s.output_dir_state())
        };
        let write_failed = (ctx.dir_write_ok)().is_some_and(|(p, ok)| p == current_dir && !ok);
        let (dir_bad, dir_hint) = match dir_state {
            OutputDirState::Missing => (true, Some(("Folder not found", " danger"))),
            OutputDirState::Ok if write_failed => {
                (true, Some(("Folder is not writable", " danger")))
            }
            OutputDirState::WillCreate => (false, Some(("Will be created when you run", ""))),
            OutputDirState::Ok => (false, None),
        };
        let dir_hint = if dir_editing() { None } else { dir_hint };
        rsx! {
            div { class: "settings-group",
                div { class: "settings-row",
                    span { class: "label", "Save to" }
                    // 与工具栏同一套：选择按钮做进输入框内，面板里也保持一致
                    div { class: "dir-field",
                        input {
                            class: if dir_bad {
                                "input grow invalid-dir"
                            } else {
                                "input grow"
                            },
                            r#type: "text",
                            disabled: locked,
                            "aria-label": "Output folder",
                            value: "{current_dir}",
                            oninput: move |evt: Event<FormData>| {
                                let value = evt.data.value();
                                ctx.update_settings(move |s| s.output_dir = value);
                            },
                            onfocus: move |_| dir_editing.set(true),
                            onblur: move |_| {
                                dir_editing.set(false);
                                ctx.check_output_dir_writable();
                            },
                        }
                        button {
                            class: "btn icon dir-pick",
                            disabled: locked,
                            title: "Choose output folder",
                            "aria-label": "Choose output folder",
                            onclick: move |_| ctx.pick_output_dir(),
                            crate::components::icon::IconFolder {}
                        }
                    }
                }
                if let Some((text, cls)) = dir_hint {
                    div { class: "hint settings-row-hint{cls}", "{text}" }
                }
            }
        }
    };
    #[cfg(target_arch = "wasm32")]
    let output_dir_row = rsx! {};

    rsx! {
        div {
            class: "modal-backdrop",
            tabindex: 0,
            role: "dialog",
            "aria-modal": "true",
            "aria-label": "Settings",
            onmounted: move |evt: Event<MountedData>| {
                spawn(async move {
                    let _ = evt.data.set_focus(true).await;
                });
            },
            onkeydown: move |evt: Event<KeyboardData>| {
                if evt.data.key() == dioxus::html::Key::Escape {
                    ctx.close_settings();
                }
            },
            onclick: move |_| ctx.close_settings(),
            div {
                class: "modal modal-settings",
                onclick: move |evt: Event<MouseData>| evt.stop_propagation(),
                // 标题固定在顶、只有正文滚动；关闭收进右上角的 X（原底部 Close 按钮）
                div { class: "modal-head",
                    h2 { class: "modal-title", "Settings" }
                    button {
                        class: "btn icon",
                        title: "Close",
                        "aria-label": "Close settings",
                        onclick: move |_| ctx.close_settings(),
                        crate::components::icon::IconClose {}
                    }
                }
                div { class: "modal-body",
                    if locked {
                        span { class: "hint", "Read-only while transcoding" }
                    }
                    div { class: "settings-section", "Output" }
                    {output_dir_row}

                div { class: "settings-row",
                    label {
                        class: "label label-check",
                        r#for: "setting-keep-input-name",
                        "Keep input file name"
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
                    span { class: "hint", "Output: input-name-timestamp.webm (off = timestamp only)" }
                }

                div { class: "settings-section", "Resolution" }

                div { class: "settings-row",
                    span { class: "label", "Video resolution (px)" }
                    div { class: "dim-pair",
                        NumberInput<u32> {
                            value: ctx.settings.read().video_width,
                            min: 0u32,
                            max: MAX_RESOLUTION,
                            disabled: locked,
                            aria_label: Some("Video width"),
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
                            aria_label: Some("Video height"),
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.video_height = clamp_resolution(v));
                            },
                        }
                    }
                    span { class: "hint", "0 = auto / original (Telegram: 512\u{00d7}512)" }
                }

                div { class: "settings-row",
                    span { class: "label", "Image resolution (px)" }
                    div { class: "dim-pair",
                        NumberInput<u32> {
                            value: ctx.settings.read().image_width,
                            min: 0u32,
                            max: MAX_RESOLUTION,
                            disabled: locked,
                            aria_label: Some("Image width"),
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
                            aria_label: Some("Image height"),
                            on_change: move |v| {
                                ctx.update_settings(move |s| s.image_height = clamp_resolution(v));
                            },
                        }
                    }
                    span { class: "hint", "0 = auto / original (Telegram: 512\u{00d7}512)" }
                }

                div { class: "settings-section", "Size limits & retries" }

                div { class: "settings-row",
                    span { class: "label", "Video max size (KB)" }
                    NumberInput<u32> {
                        value: ctx.settings.read().video_max_size_kb,
                        min: MIN_MAX_SIZE_KB,
                        max: MAX_MAX_SIZE_KB,
                        disabled: locked,
                        aria_label: Some("Video max size in KB"),
                        on_change: move |v| ctx.update_settings(move |s| s.video_max_size_kb = v),
                    }
                    span { class: "hint", "Telegram's own limit is 256 KB" }
                }

                div { class: "settings-row",
                    span { class: "label", "Image max size (KB)" }
                    NumberInput<u32> {
                        value: ctx.settings.read().image_max_size_kb,
                        min: MIN_MAX_SIZE_KB,
                        max: MAX_MAX_SIZE_KB,
                        disabled: locked,
                        aria_label: Some("Image max size in KB"),
                        on_change: move |v| ctx.update_settings(move |s| s.image_max_size_kb = v),
                    }
                    span { class: "hint", "Telegram's own limit is 512 KB" }
                }

                div { class: "settings-row",
                    span { class: "label", "Max retry" }
                    NumberInput<u8> {
                        value: ctx.settings.read().max_retry,
                        min: 0u8,
                        max: MAX_RETRY_LIMIT,
                        disabled: locked,
                        aria_label: Some("Max retry"),
                        on_change: move |v| ctx.update_settings(move |s| s.max_retry = v),
                    }
                    span { class: "hint", "Extra attempts while the result is still over the limit" }
                }

                div { class: "settings-row",
                    span { class: "label", "Retry shrink factor" }
                    NumberInput<f64> {
                        value: ctx.settings.read().retry_shrink_factor,
                        min: MIN_SHRINK_FACTOR,
                        max: MAX_SHRINK_FACTOR,
                        disabled: locked,
                        aria_label: Some("Retry shrink factor"),
                        on_change: move |v| ctx.update_settings(move |s| s.retry_shrink_factor = v),
                    }
                    span { class: "hint", "factor ÷ excess × this, applied per retry" }
                }

                div { class: "settings-group",
                    span { class: "label", "Duration factors (bitrate patch)" }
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
                    span { class: "hint", "Starting size factor by clip length; GIF gets ×0.75 on top" }
                }

                div { class: "settings-row",
                    label {
                        class: "label label-check",
                        r#for: "setting-webm-duration-patch",
                        "Patch webm duration"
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
                    span { class: "hint", "Reports a 100 ms duration so Telegram's length check passes; off keeps the encoder's value" }
                }

                div { class: "settings-row",
                    span { class: "label", "Force FPS (0 = auto)" }
                    NumberInput<f64> {
                        value: ctx.settings.read().target_fps,
                        min: 0.0,
                        max: MAX_TARGET_FPS,
                        disabled: locked,
                        aria_label: Some("Force FPS"),
                        on_change: move |v| ctx.update_settings(move |s| s.target_fps = v),
                    }
                    span { class: "hint", "0 keeps the source frame rate" }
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
                            // 恢复默认值但保留用户已选择的输出目录与主题外观
                            ctx.update_settings(|s| {
                                let dir = s.output_dir.clone();
                                let theme = s.theme;
                                *s = Settings::default();
                                s.output_dir = dir;
                                s.theme = theme;
                            });
                        },
                        if reset_armed() { "Confirm reset?" } else { "Reset Defaults" }
                    }
                }
            }
        }
    }
}
