//! 兼容性报告（"Compatibility Report" 弹窗的数据层）。
//!
//! 把散在各处的可用性事实收拢成分组行：sidecar 探测缓存、libav 版本、
//! 浏览器 caps、引擎资产可达性、以及 `Engine::for_web` 的路由矩阵。
//! **只读**：不改转码路径、不复刻矩阵（路由行直接调 `Engine::for_web`）。
//!
//! 桌面探测是阻塞的（`ffmpeg -version` 子进程 + 写临时文件测目录可写），统一经
//! `runner::run_blocking` 落到线程池；`collect` 两平台同名同签名，组件侧无分支。

use crate::config::Settings;
use crate::i18n::tr;
use std::borrow::Cow;

/// 单行结论。颜色类名见 `components/compat.rs` 的 `.compat-state.<css>`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatState {
    Ok,
    /// 可用但降级（例如引擎设置会被兜底、输出目录待自动创建）。
    Warn,
    Fail,
    Info,
}

impl CompatState {
    pub fn label(&self, locale: &str) -> Cow<'static, str> {
        match self {
            Self::Ok => tr!(locale, "compat.state_ok"),
            Self::Warn => tr!(locale, "compat.state_warn"),
            Self::Fail => tr!(locale, "compat.state_fail"),
            Self::Info => tr!(locale, "compat.state_info"),
        }
    }

    pub fn css(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Info => "info",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompatRow {
    pub label: String,
    pub state: CompatState,
    pub detail: String,
}

impl CompatRow {
    pub fn new(label: impl Into<String>, state: CompatState, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            state,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompatSection {
    pub title: String,
    pub rows: Vec<CompatRow>,
}

impl CompatSection {
    pub fn new(title: impl Into<String>, rows: Vec<CompatRow>) -> Self {
        Self {
            title: title.into(),
            rows,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompatReport {
    pub sections: Vec<CompatSection>,
}

/// 探测整体失败（线程池 join 失败等）时的兜底报告——不能给用户一个空白弹窗。
/// 桌面专属：web 侧的失败各自降级成 Fail 行，没有"整份报告拿不到"的路径。
#[cfg(not(target_arch = "wasm32"))]
fn failed(locale: &str, detail: impl Into<String>) -> CompatReport {
    CompatReport {
        sections: vec![CompatSection::new(
            tr!(locale, "compat.section_probe"),
            vec![CompatRow::new(
                tr!(locale, "compat.row_compat_probe"),
                CompatState::Fail,
                detail,
            )],
        )],
    }
}

/// 采集兼容性报告（两平台同名同签名：组件 `spawn` 后直接 await）。
#[cfg(not(target_arch = "wasm32"))]
pub async fn collect(settings: Settings) -> CompatReport {
    let loc = settings.language.resolve();
    match crate::runner::run_blocking(move || desktop::collect_blocking(&settings)).await {
        Ok(report) => report,
        Err(e) => failed(loc, tr!(loc, "compat.probe_thread_failed", error = e)),
    }
}

#[cfg(target_arch = "wasm32")]
pub async fn collect(settings: Settings) -> CompatReport {
    web::collect(settings).await
}

#[cfg(not(target_arch = "wasm32"))]
mod desktop {
    use super::{CompatReport, CompatRow, CompatSection, CompatState};
    use crate::config::{OutputDirState, Settings};
    use crate::i18n::tr;
    use ffmpeg_the_third as ffmpeg;
    use std::path::Path;

    pub fn collect_blocking(settings: &Settings) -> CompatReport {
        let loc = settings.language.resolve();
        // 先重探 sidecar 再解析引擎，避免「平台/路由策略」沿用旧缓存与「引擎」段自相矛盾。
        let engines = engine_rows(loc);
        let resolved = crate::runner::resolve_engine(settings.engine);
        CompatReport {
            sections: vec![
                CompatSection::new(
                    tr!(loc, "compat.section_platform"),
                    platform_rows(settings, resolved, loc),
                ),
                CompatSection::new(tr!(loc, "compat.section_engines"), engines),
                CompatSection::new(
                    tr!(loc, "compat.section_output"),
                    vec![output_row(settings, loc)],
                ),
                CompatSection::new(
                    tr!(loc, "compat.section_routing"),
                    vec![CompatRow::new(
                        tr!(loc, "compat.row_all_media"),
                        CompatState::Info,
                        tr!(
                            loc,
                            "compat.routing_desktop_detail",
                            engine = resolved.as_str()
                        ),
                    )],
                ),
            ],
        }
    }

    /// 设置值 vs 实际解析结果：保存了 sidecar 但机器上没有 ffmpeg 时，
    /// 这里能立刻说清"为什么实际跑的是 inprocess"。
    fn platform_rows(
        settings: &Settings,
        resolved: crate::transcoder::Engine,
        loc: &str,
    ) -> Vec<CompatRow> {
        let (state, detail) = if resolved == settings.engine {
            (CompatState::Info, format!("'{}'", settings.engine.as_str()))
        } else {
            (
                CompatState::Warn,
                tr!(
                    loc,
                    "compat.engine_setting_fallback",
                    want = settings.engine.as_str(),
                    actual = resolved.as_str()
                )
                .into_owned(),
            )
        };
        vec![
            CompatRow::new(
                tr!(loc, "compat.row_build"),
                CompatState::Info,
                format!(
                    "{} · {}/{}",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
            ),
            CompatRow::new(tr!(loc, "compat.row_engine_setting"), state, detail),
        ]
    }

    fn engine_rows(loc: &str) -> Vec<CompatRow> {
        let mut rows = Vec::new();
        let ffmpeg_name = if cfg!(target_os = "windows") {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        let sidecar_label = tr!(loc, "compat.row_sidecar_bin", exe = ffmpeg_name);
        match crate::sidecar_probe::SidecarProbe::reprobe() {
            Some(probe) => {
                rows.push(CompatRow::new(
                    sidecar_label,
                    CompatState::Ok,
                    probe.exe.display().to_string(),
                ));
                rows.push(CompatRow::new(
                    tr!(loc, "compat.row_sidecar_vp9"),
                    if probe.has_vp9 {
                        CompatState::Ok
                    } else {
                        CompatState::Fail
                    },
                    if probe.has_vp9 {
                        tr!(loc, "compat.sidecar_vp9_found")
                    } else {
                        tr!(loc, "compat.sidecar_vp9_missing")
                    },
                ));
                let (state, detail) = match ffmpeg_version(&probe.exe) {
                    Some(v) => (CompatState::Info, v),
                    None => (
                        CompatState::Warn,
                        tr!(loc, "compat.sidecar_version_empty").into_owned(),
                    ),
                };
                rows.push(CompatRow::new(
                    tr!(loc, "compat.row_sidecar_version"),
                    state,
                    detail,
                ));
            }
            None => {
                rows.push(CompatRow::new(
                    sidecar_label,
                    CompatState::Fail,
                    tr!(loc, "compat.sidecar_not_found"),
                ));
                rows.push(CompatRow::new(
                    tr!(loc, "compat.row_sidecar_vp9"),
                    CompatState::Info,
                    tr!(loc, "compat.sidecar_vp9_na", exe = ffmpeg_name),
                ));
            }
        }
        // 与 inprocess.rs 同一初始化入口（LazyLock 只跑一次）
        let _ = ffmpeg::init();
        rows.push(CompatRow::new(
            tr!(loc, "compat.row_inprocess_libav"),
            CompatState::Ok,
            format!("avutil {}", version_string(ffmpeg::util::version())),
        ));
        let vp9 = ffmpeg::codec::encoder::find_by_name("libvpx-vp9").is_some();
        rows.push(CompatRow::new(
            tr!(loc, "compat.row_inprocess_vp9"),
            if vp9 {
                CompatState::Ok
            } else {
                CompatState::Fail
            },
            if vp9 {
                tr!(loc, "compat.inprocess_vp9_compiled")
            } else {
                tr!(loc, "compat.inprocess_vp9_missing")
            },
        ));
        rows
    }

    fn output_row(settings: &Settings, loc: &str) -> CompatRow {
        let label = tr!(loc, "compat.row_output_folder");
        let path = settings.output_dir.clone();
        // 空串是可达状态（工具条的 output_dir_state 也为它画红框）：按"未设置"报，
        // 别报成父目录缺失——那是两回事。
        if path.trim().is_empty() {
            return CompatRow::new(label, CompatState::Fail, tr!(loc, "compat.output_not_set"));
        }
        match settings.output_dir_state() {
            OutputDirState::Ok => {
                let writable = settings.output_dir_writable();
                CompatRow::new(
                    label,
                    if writable {
                        CompatState::Ok
                    } else {
                        CompatState::Fail
                    },
                    if writable {
                        tr!(loc, "compat.output_writable", path = path)
                    } else {
                        tr!(loc, "compat.output_not_writable", path = path)
                    },
                )
            }
            OutputDirState::WillCreate => CompatRow::new(
                label,
                CompatState::Warn,
                tr!(loc, "compat.output_will_create", path = path),
            ),
            OutputDirState::Missing => CompatRow::new(
                label,
                CompatState::Fail,
                tr!(loc, "compat.output_parent_missing", path = path),
            ),
        }
    }

    /// libav 版本整数 → "major.minor.micro"（C 宏的位布局 16/8/8）。
    pub(super) fn version_string(v: u32) -> String {
        format!("{}.{}.{}", v >> 16, (v >> 8) & 0xff, v & 0xff)
    }

    /// `ffmpeg -version` 首行；失败/超时/超限/空输出 → None（报告降级为 Warn，不报错中断）。
    /// 阻塞子进程——只在 `collect_blocking` 里调用，已经在 `spawn_blocking` 上。
    fn ffmpeg_version(exe: &Path) -> Option<String> {
        let (status, stdout, _) = crate::sidecar_probe::run_command_bounded(
            exe,
            &["-version"],
            std::time::Duration::from_secs(3),
        )?;
        if !status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&stdout);
        let first = stdout.lines().next()?.trim();
        (!first.is_empty()).then(|| first.to_string())
    }
}

#[cfg(target_arch = "wasm32")]
mod web {
    use super::{CompatReport, CompatRow, CompatSection, CompatState};
    use crate::config::Settings;
    use crate::i18n::tr;
    use crate::media::{ImageType, MediaType, VideoType};
    use crate::transcoder::Engine;
    use crate::transcoder::web::{ProbeDetails, compat_assets, probe_details};

    pub async fn collect(settings: Settings) -> CompatReport {
        let loc = settings.language.resolve();
        let details = probe_details().await;
        let webcodecs_ok = details.is_some_and(|d| d.supported());
        CompatReport {
            sections: vec![
                CompatSection::new(
                    tr!(loc, "compat.section_platform"),
                    platform_rows(&settings, loc),
                ),
                CompatSection::new(
                    tr!(loc, "compat.section_engines"),
                    engine_rows(details, loc),
                ),
                CompatSection::new(
                    tr!(loc, "compat.section_assets"),
                    asset_rows(compat_assets().await, loc),
                ),
                CompatSection::new(
                    tr!(loc, "compat.section_routing"),
                    routing_rows(webcodecs_ok, loc),
                ),
            ],
        }
    }

    fn platform_rows(settings: &Settings, loc: &str) -> Vec<CompatRow> {
        let window = web_sys::window();
        let secure = window.as_ref().is_some_and(|w| w.is_secure_context());
        let user_agent = window
            .as_ref()
            .and_then(|w| w.navigator().user_agent().ok())
            .unwrap_or_default();
        vec![
            CompatRow::new(
                tr!(loc, "compat.row_build"),
                CompatState::Info,
                format!("{} · wasm32", env!("CARGO_PKG_VERSION")),
            ),
            CompatRow::new(
                tr!(loc, "compat.row_engine_setting"),
                CompatState::Info,
                tr!(
                    loc,
                    "compat.engine_setting_web_ignored",
                    engine = settings.engine.as_str()
                ),
            ),
            CompatRow::new(
                tr!(loc, "compat.row_secure_context"),
                if secure {
                    CompatState::Ok
                } else {
                    CompatState::Fail
                },
                if secure {
                    tr!(loc, "compat.secure_yes")
                } else {
                    tr!(loc, "compat.secure_no")
                },
            ),
            CompatRow::new(
                tr!(loc, "compat.row_browser"),
                CompatState::Info,
                truncate(&user_agent, 120),
            ),
        ]
    }

    /// MP4 的 WebCodecs 快路径任一条件缺失都只是**降级**（兜底 ffmpeg.wasm 仍能出
    /// 贴纸，代价是 29.5MB core 下载 + 慢得多），故标 Warn 而不是 Fail；图片路径
    /// 没有兜底，缺 ImageDecoder/OffscreenCanvas 就是 Fail。
    fn engine_rows(details: Option<ProbeDetails>, loc: &str) -> Vec<CompatRow> {
        let Some(d) = details else {
            return vec![CompatRow::new(
                tr!(loc, "compat.row_webcodecs_glue"),
                CompatState::Fail,
                tr!(loc, "compat.webcodecs_glue_missing"),
            )];
        };
        let degraded = |ok: bool| {
            if ok {
                CompatState::Ok
            } else {
                CompatState::Warn
            }
        };
        vec![
            CompatRow::new(
                "WebCodecs VideoEncoder",
                degraded(d.video_encoder),
                if d.video_encoder {
                    tr!(loc, "compat.available")
                } else {
                    tr!(loc, "compat.video_encoder_missing")
                },
            ),
            CompatRow::new(
                "requestVideoFrameCallback",
                degraded(d.rvfc),
                if d.rvfc {
                    tr!(loc, "compat.available")
                } else {
                    tr!(loc, "compat.rvfc_missing")
                },
            ),
            CompatRow::new(
                tr!(loc, "compat.row_webm_muxer"),
                degraded(d.muxer),
                if d.muxer {
                    tr!(loc, "compat.webm_muxer_loaded")
                } else {
                    tr!(loc, "compat.webm_muxer_missing")
                },
            ),
            CompatRow::new(
                tr!(loc, "compat.row_vp9_8bit"),
                degraded(d.vp9_8bit),
                if d.vp9_8bit {
                    tr!(loc, "compat.vp9_8bit_supported")
                } else {
                    tr!(loc, "compat.vp9_8bit_unsupported")
                },
            ),
            CompatRow::new(
                "ImageDecoder",
                degraded(d.image_decoder),
                if d.image_decoder {
                    tr!(loc, "compat.available")
                } else {
                    tr!(loc, "compat.image_decoder_missing")
                },
            ),
            CompatRow::new(
                "OffscreenCanvas.convertToBlob",
                degraded(d.offscreen_canvas),
                if d.offscreen_canvas {
                    tr!(loc, "compat.available")
                } else {
                    tr!(loc, "compat.offscreen_canvas_missing")
                },
            ),
        ]
    }

    fn asset_rows(assets: Option<(Vec<String>, Vec<String>)>, loc: &str) -> Vec<CompatRow> {
        let Some((webcodecs_missing, ffmpeg_missing)) = assets else {
            return vec![CompatRow::new(
                tr!(loc, "compat.row_engine_assets"),
                CompatState::Fail,
                tr!(loc, "compat.engine_assets_failed"),
            )];
        };
        vec![
            missing_row(
                tr!(loc, "compat.row_webcodecs_assets"),
                &webcodecs_missing,
                loc,
            ),
            missing_row(tr!(loc, "compat.row_ffmpeg_assets"), &ffmpeg_missing, loc),
        ]
    }

    /// 资产缺失：最可能的成因就是"忘了把 assets/ 拷到 web 根"（dx 不会拷，
    /// 见 AGENTS 的 Gotchas），故提示直接写出来。
    fn missing_row(label: impl Into<String>, missing: &[String], loc: &str) -> CompatRow {
        if missing.is_empty() {
            CompatRow::new(label, CompatState::Ok, tr!(loc, "compat.assets_reachable"))
        } else {
            let items = missing.join(", ");
            CompatRow::new(
                label,
                CompatState::Fail,
                tr!(loc, "compat.assets_missing", items = items),
            )
        }
    }

    /// 路由矩阵：直接问 `Engine::for_web`（唯一出处），报告只负责展示。
    fn routing_rows(webcodecs_ok: bool, loc: &str) -> Vec<CompatRow> {
        let images_label = tr!(loc, "compat.row_routing_images");
        let cases: [(String, MediaType); 5] = [
            ("mp4".to_string(), MediaType::Video(VideoType::Mp4)),
            ("gif".to_string(), MediaType::Video(VideoType::Gif)),
            ("apng".to_string(), MediaType::Video(VideoType::Apng)),
            ("webm".to_string(), MediaType::Video(VideoType::Webm)),
            (images_label.into_owned(), MediaType::Image(ImageType::Jpg)),
        ];
        cases
            .into_iter()
            .map(|(label, media_type)| {
                let (engine, _kind, pix_fmt) = Engine::for_web(&media_type, webcodecs_ok);
                let detail = match media_type {
                    MediaType::Image(_) => tr!(
                        loc,
                        "compat.routing_images_detail",
                        engine = engine.as_str()
                    )
                    .into_owned(),
                    MediaType::Video(_) => format!("{} · {pix_fmt}", engine.as_str()),
                };
                CompatRow::new(label, CompatState::Info, detail)
            })
            .collect()
    }

    /// 长度截断（按字符，不切坏 UTF-8）。
    fn truncate(s: &str, max: usize) -> String {
        if s.chars().count() <= max {
            return s.to_string();
        }
        let head: String = s.chars().take(max).collect();
        format!("{head}…")
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn version_string_unpacks_avutil_bits() {
        assert_eq!(
            desktop::version_string((59 << 16) | (8 << 8) | 100),
            "59.8.100"
        );
        assert_eq!(desktop::version_string(0), "0.0.0");
    }

    /// 报告必须跟着探测缓存走：探测不到 ffmpeg.exe 时不许写成可用（反之亦然）。
    /// `--nocapture` 下打印整份报告，作为桌面端的实测证据。
    #[test]
    // 环境依赖 + 子进程副作用（collect_blocking 会 spawn `ffmpeg -version`、写探测
    // 文件）：归入 --ignored，单测套件不跑进程；探测存在性由 sidecar_probe 自己的
    // 单测覆盖，此处只验证"报告跟随探测"的映射。
    #[ignore = "spawns a real ffmpeg; run with --ignored"]
    fn sidecar_row_follows_probe() {
        let settings = Settings {
            language: crate::config::Language::En,
            ..Settings::default()
        };
        let report = desktop::collect_blocking(&settings);
        let expected_label = if cfg!(target_os = "windows") {
            "ffmpeg.exe (sidecar)"
        } else {
            "ffmpeg (sidecar)"
        };
        let row = report
            .sections
            .iter()
            .flat_map(|s| &s.rows)
            .find(|r| r.label == expected_label)
            .expect("sidecar row present");
        let expected_fail = crate::sidecar_probe::SidecarProbe::probe().is_none();
        assert_eq!(
            row.state == CompatState::Fail,
            expected_fail,
            "{}",
            row.detail
        );
        assert!(!row.detail.is_empty());
        for section in &report.sections {
            assert!(!section.rows.is_empty(), "empty section {}", section.title);
            println!("[{}]", section.title);
            for r in &section.rows {
                println!("  {} {} — {}", r.state.label("en"), r.label, r.detail);
            }
        }
    }
}
