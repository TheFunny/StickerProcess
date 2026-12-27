//! 预览弹窗（Phase D 双轨制）：
//!
//! - 输入（可能很大）：走 `preview://` 自定义协议，按需流式读盘
//! - 输出：桌面复用 preview://；web 用 Blob URL，不经过 base64
//!
//! 点击任务行打开；并排展示 原始 vs 输出 与大小对比。
//!
//! 注意：所有 hooks 必须在早退之前无条件调用（dioxus hook 顺序约束）；
//! 输出编码的 effect 必须在闭包内读取 `tasks` 信号建立依赖
//! （dioxus 0.7 的 effect 只因内部读取的信号变化而重跑），并以
//! (输出路径, 大小) 为键去重，避免转码期间进度高频更新导致重复编码。

use crate::app::{TaskEntry, UiState};
use crate::components::modal::Modal;
use crate::i18n::{tr, use_locale};
#[cfg(not(target_arch = "wasm32"))]
use crate::preview;
use dioxus::prelude::*;
#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
use std::path::Path;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc;

/// 输入侧按真实容器选择元素：gif/apng 是动画图片，浏览器不支持在
/// `<video>` 中解码它们。
fn input_is_video(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
        .is_some_and(|e| matches!(e, "mp4" | "webm"))
}

#[component]
pub fn PreviewModal() -> Element {
    let mut ctx = use_context::<UiState>();
    let locale = use_locale();
    let mut bg_mode = use_signal(|| "checker");
    // 桌面输出直接走 preview://；web 侧输出用 Blob URL，避免 base64 放大。
    #[cfg(target_arch = "wasm32")]
    let output_cache = use_hook(|| Rc::new(RefCell::new(None::<((String, u64), String)>)));
    #[cfg(target_arch = "wasm32")]
    let input_cache = use_hook(|| Rc::new(RefCell::new(None::<((String, u64), String)>)));
    // 卸载时释放缓存的 Blob URL（关闭弹窗走下方 early return 分支同样释放）
    #[cfg(target_arch = "wasm32")]
    {
        let (oc, ic) = (output_cache.clone(), input_cache.clone());
        use_drop(move || {
            release_cache(&oc);
            release_cache(&ic);
        });
    }

    // 切换预览项后若当前焦点落在刚变 disabled 的 Prev/Next 按钮上（浏览器会把焦点
    // 掉回 document.body），将焦点拉回 .modal-backdrop 以保持 ←/→ 键盘导航不断。
    use_effect(move || {
        if ctx.show_preview.cloned().is_some() {
            let _ = document::eval(
                "requestAnimationFrame(() => { \
                    const b = document.querySelector('.modal-backdrop'); \
                    if (b && (!b.contains(document.activeElement) || document.activeElement?.disabled)) { \
                        b.focus(); \
                    } \
                })",
            );
        }
    });

    // ---- 渲染 ----
    let current_id = ctx.show_preview.cloned();
    let Some(current_id) = current_id else {
        #[cfg(target_arch = "wasm32")]
        {
            release_cache(&output_cache);
            release_cache(&input_cache);
        }
        return rsx! {};
    };
    let (index, total, prev_id, next_id, entry) = {
        let tasks = ctx.tasks.read();
        let Some(index) = tasks.iter().position(|e| e.id == current_id) else {
            #[cfg(target_arch = "wasm32")]
            {
                release_cache(&output_cache);
                release_cache(&input_cache);
            }
            return rsx! {};
        };
        let prev_id = index
            .checked_sub(1)
            .and_then(|i| tasks.get(i))
            .map(|e| e.id);
        let next_id = tasks.get(index + 1).map(|e| e.id);
        (index, tasks.len(), prev_id, next_id, tasks[index].clone())
    };

    let loc = locale();

    // 上限来自设置（超限判定与任务行一致）
    let (video_limit, image_limit) = {
        let s = ctx.settings.read();
        (s.video_max_size(), s.image_max_size())
    };
    let ratio = entry.size_excess_ratio(video_limit, image_limit);

    // 桌面输出直接复用 preview:// 的有界窗口；仅在已产出有效大小且非转码中时展示，
    // 末尾拼 size 参数用于在尺寸超限重试覆写同一路径时击穿 WebView 缓存。
    #[cfg(not(target_arch = "wasm32"))]
    let output_url = if matches!(entry.mirror.status, crate::transcoder::Status::Processing) {
        None
    } else {
        entry
            .mirror
            .output_path
            .as_deref()
            .zip(entry.mirror.output_size)
            .map(|(p, size)| format!("{}&v={size}", preview::media_url(p)))
    };
    #[cfg(target_arch = "wasm32")]
    let output_url: Option<String> = {
        let key = entry
            .mirror
            .output_file_name
            .clone()
            .zip(entry.mirror.output_size);
        let mut slot = output_cache.borrow_mut();
        match (key.as_ref(), slot.as_ref()) {
            (Some(key), Some((old_key, old_url))) if key == old_key => Some(old_url.clone()),
            _ => {
                if let Some((_, old_url)) = slot.take() {
                    web_sys::Url::revoke_object_url(&old_url).ok();
                }
                let bytes = entry
                    .transcoder
                    .lock()
                    .ok()
                    .and_then(|t| t.output_bytes.clone());
                let url = key.as_ref().and_then(|(name, size)| {
                    bytes
                        .filter(|b| b.len() as u64 == *size)
                        .map(|b| object_url_for(output_mime(Path::new(name)), &b))
                        .filter(|u| !u.is_empty())
                });
                *slot = url
                    .as_ref()
                    .zip(key.as_ref())
                    .map(|(url, (name, size))| ((name.clone(), *size), url.clone()));
                url
            }
        }
    };

    #[cfg(not(target_arch = "wasm32"))]
    let input_url = preview::media_url(Path::new(&entry.mirror.input_path));
    #[cfg(target_arch = "wasm32")]
    let input_url: String = {
        // web：输入字节 → Blob object URL（几 MB 转 data URL 太浪费）；
        // (名字, 大小) 为键缓存，键变 revoke 旧 URL（Blob 构造时已拷贝字节）。
        let key = (entry.mirror.input_path.clone(), entry.mirror.input_size);
        let mut slot = input_cache.borrow_mut();
        match slot.as_ref() {
            Some((k, url)) if *k == key => url.clone(),
            _ => {
                let bytes = entry
                    .transcoder
                    .lock()
                    .ok()
                    .and_then(|t| t.media_file.bytes_arc());
                let mime = input_mime(&key.0);
                let url = object_url_for(mime, bytes.as_deref().unwrap_or(&[]));
                // 只缓存成功值：失败（空串）不入缓存，下次渲染重试
                if url.is_empty() {
                    if let Some((_, old)) = slot.take() {
                        web_sys::Url::revoke_object_url(&old).ok();
                    }
                } else if let Some((_, old)) = slot.replace((key, url.clone())) {
                    web_sys::Url::revoke_object_url(&old).ok();
                }
                url
            }
        }
    };
    let input_video = input_is_video(&entry.mirror.input_path);

    let input_kb = crate::app::format_bytes(entry.mirror.input_size);
    let input_side_label = tr!(loc, "preview.input_label", size = input_kb);
    let output_side_label = entry
        .mirror
        .output_size
        .map(|s| {
            let size = crate::app::format_bytes(s);
            tr!(loc, "preview.output_label_size", size = size)
        })
        .unwrap_or_else(|| tr!(loc, "preview.output_label"));
    let compare = compare_text(&entry, ratio, loc);
    // 产物动作的平台差异（桌面定位 / web 下载）
    let output_action = crate::app::output_action_label(loc, tr!(loc, "preview.download"));
    // data URL 已同步生成：Done/SizeExcess 时必有值；仅剩极端竞态兜底
    let show_loading = matches!(
        entry.mirror.status,
        crate::transcoder::Status::Done | crate::transcoder::Status::SizeExcess
    ) && output_url.is_none();
    let path_meta = match entry.mirror.duration {
        Some(d) => format!("{} \u{00b7} {d:.1}s", entry.mirror.input_path),
        None => entry.mirror.input_path.clone(),
    };
    let bg_cls = bg_mode();
    let out_entry = entry.clone();

    let preview_title = tr!(loc, "preview.title");
    let prev_title = tr!(loc, "preview.prev_title");
    let prev_aria = tr!(loc, "preview.prev_aria");
    let next_title = tr!(loc, "preview.next_title");
    let next_aria = tr!(loc, "preview.next_aria");
    let bg_aria = tr!(loc, "preview.bg_aria");
    let bg_options = [
        ("checker", tr!(loc, "preview.bg_checker")),
        ("light", tr!(loc, "preview.bg_light")),
        ("dark", tr!(loc, "preview.bg_dark")),
    ];
    let close_title = tr!(loc, "common.close");
    let close_aria = tr!(loc, "preview.close_aria");

    rsx! {
        Modal {
            aria_label: preview_title.clone().into_owned(),
            modal_class: "modal preview-modal",
            on_close: move |_| ctx.close_preview(),
            on_keydown: move |evt: Event<KeyboardData>| {
                match evt.data.key() {
                    dioxus::html::Key::ArrowLeft => {
                        if let Some(prev) = prev_id {
                            evt.prevent_default();
                            ctx.show_preview.set(Some(prev));
                        }
                    }
                    dioxus::html::Key::ArrowRight => {
                        if let Some(next) = next_id {
                            evt.prevent_default();
                            ctx.show_preview.set(Some(next));
                        }
                    }
                    _ => {}
                }
            },
            div { class: "modal-head",
                    div { class: "preview-head-left",
                        h2 { class: "modal-title", "{preview_title}" }
                        span { class: "preview-count", "{index + 1} / {total}" }
                        button {
                            class: "btn btn-mini btn-icon",
                            title: "{prev_title}",
                            "aria-label": "{prev_aria}",
                            disabled: prev_id.is_none(),
                            onclick: move |_| {
                                if let Some(prev) = prev_id {
                                    ctx.show_preview.set(Some(prev));
                                }
                            },
                            crate::components::icon::IconChevronLeft {}
                        }
                        button {
                            class: "btn btn-mini btn-icon",
                            title: "{next_title}",
                            "aria-label": "{next_aria}",
                            disabled: next_id.is_none(),
                            onclick: move |_| {
                                if let Some(next) = next_id {
                                    ctx.show_preview.set(Some(next));
                                }
                            },
                            crate::components::icon::IconChevronRight {}
                        }
                    }
                    div { class: "preview-head-right",
                        div { class: "preview-bg-toggle", role: "group", "aria-label": "{bg_aria}",
                            for (mode, label) in bg_options {
                                button {
                                    key: "{mode}",
                                    class: if bg_cls == mode {
                                        "btn btn-mini preview-bg-btn active"
                                    } else {
                                        "btn btn-mini preview-bg-btn"
                                    },
                                    onclick: move |_| bg_mode.set(mode),
                                    "{label}"
                                }
                            }
                        }
                        button {
                            class: "btn icon",
                            title: "{close_title}",
                            "aria-label": "{close_aria}",
                            onclick: move |_| ctx.close_preview(),
                            crate::components::icon::IconClose {}
                        }
                    }
                }
                span { class: "preview-path", title: "{entry.mirror.input_path}", "{path_meta}" }
                // 行内只放一行省略版，完整原因在这里（可换行/滚动）
                if let Some(err) = entry.mirror.error.as_deref() {
                    div { class: "preview-error", "{err}" }
                }

                div { class: "preview-grid",
                    div { class: "preview-pane bg-{bg_cls}",
                        span { class: "label", "{input_side_label}" }
                        if input_video {
                            video {
                                key: "{input_url}",
                                src: "{input_url}",
                                controls: true,
                                loop: true,
                                onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
                            }
                        } else {
                            img { key: "{input_url}", src: "{input_url}" }
                        }
                    }
                    div { class: "preview-pane bg-{bg_cls}",
                        span { class: "label", "{output_side_label}" }
                        {render_output(output_url.as_deref(), entry.mirror.is_video, show_loading, loc)}
                    }
                }

                div { class: "row modal-actions",
                    span {
                        class: match ratio {
                            Some(r) if r > 1.0 => "size-excess",
                            Some(_) => "size-ok",
                            None => "label",
                        },
                        "{compare}"
                    }
                    div { class: "spacer" }
                    // 产物动作：行内标记只读后，这里是"拿到结果"的唯一入口
                    if entry.mirror.output_path.is_some() && entry.mirror.output_size.is_some() {
                        button {
                            class: "btn btn-primary",
                            title: "{output_action}",
                            onclick: move |_| ctx.open_or_download_output(&out_entry),
                            "{output_action}"
                        }
                    }
                }
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn path_ext_str(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

#[cfg(target_arch = "wasm32")]
fn output_mime(path: &Path) -> &'static str {
    // 输出只可能是 .png / .webm；兜底沿用旧默认
    crate::media::mime_for_ext(&path_ext_str(path)).unwrap_or("video/webm")
}

/// 输入侧 MIME（web 预览 Blob URL；桌面走 preview:// 协议）。
#[cfg(target_arch = "wasm32")]
fn input_mime(name: &str) -> &'static str {
    crate::media::mime_for_ext(&path_ext_str(Path::new(name))).unwrap_or("application/octet-stream")
}

/// 字节 → Blob object URL（wasm 输入预览；Blob 构造即拷贝字节）。
#[cfg(target_arch = "wasm32")]
fn object_url_for(mime: &str, bytes: &[u8]) -> String {
    let array = js_sys::Uint8Array::from(bytes);
    let parts = js_sys::Array::of1(&array.into());
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(mime);
    let Ok(blob) = web_sys::Blob::new_with_buffer_source_sequence_and_options(&parts, &opts) else {
        return String::new();
    };
    web_sys::Url::create_object_url_with_blob(&blob).unwrap_or_default()
}

/// 释放缓存的 Blob URL（关闭弹窗 / 卸载）。
#[cfg(target_arch = "wasm32")]
fn release_cache(cache: &RefCell<Option<((String, u64), String)>>) {
    if let Some((_, url)) = cache.borrow_mut().take() {
        web_sys::Url::revoke_object_url(&url).ok();
    }
}

/// 对比行文案：未转码 / 达标 / 超限（含体积变化百分比）。
fn compare_text(entry: &TaskEntry, ratio: Option<f64>, locale: &str) -> String {
    let input = crate::app::format_bytes(entry.mirror.input_size);
    let Some(out) = entry.mirror.output_size else {
        return tr!(locale, "preview.compare_not_transcoded", input = input).into_owned();
    };
    let delta = if entry.mirror.input_size > 0 {
        let pct = ((out as f64 - entry.mirror.input_size as f64) / entry.mirror.input_size as f64
            * 100.0)
            .round() as i64;
        if pct > 0 {
            format!(" (+{pct}%)")
        } else {
            format!(" ({pct}%)")
        }
    } else {
        String::new()
    };
    let arrow = format!("{input} \u{2192} {}{delta}", crate::app::format_bytes(out));
    match ratio {
        // 超限时不能再说 "within limit"（原先只有颜色变红，文字照旧）
        Some(r) if r > 1.0 => {
            let ratio_s = format!("{r:.2}");
            tr!(
                locale,
                "preview.compare_over_limit",
                arrow = arrow,
                ratio = ratio_s
            )
            .into_owned()
        }
        Some(r) => {
            let ratio_s = format!("{r:.2}");
            tr!(
                locale,
                "preview.compare_within_limit",
                arrow = arrow,
                ratio = ratio_s
            )
            .into_owned()
        }
        None => arrow,
    }
}

/// 输出侧内容：有 data URL 按类型渲染；已完成但还在编码 → Loading；否则占位。
/// 收 &str：data URL 可达 ~699KB，调用方正处在渲染路径上，不为传参再拷一次。
fn render_output(url: Option<&str>, is_video: bool, loading: bool, locale: &str) -> Element {
    match url {
        Some(url) if is_video => rsx! {
            video {
                key: "{url}",
                src: "{url}",
                controls: true,
                loop: true,
                onkeydown: move |evt: Event<KeyboardData>| evt.stop_propagation(),
            }
        },
        Some(url) => rsx! {
            img { key: "{url}", src: "{url}" }
        },
        None if loading => {
            let text = tr!(locale, "common.loading");
            rsx! {
                div { class: "preview-empty", "{text}" }
            }
        }
        None => {
            let text = tr!(locale, "preview.not_transcoded_yet");
            rsx! {
                div { class: "preview-empty", "{text}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::compare_text;
    use crate::app::TaskEntry;
    use crate::media::MediaFile;
    use std::path::Path;

    #[test]
    fn compare_text_includes_percentage_delta() {
        let mut entry = TaskEntry::new(MediaFile::new(Path::new("a.mp4")));
        entry.mirror.input_size = 100 * 1024;
        assert_eq!(
            compare_text(&entry, None, "en"),
            "100.00 KB → not transcoded"
        );
        assert_eq!(compare_text(&entry, None, "zh-CN"), "100.00 KB → 尚未转码");

        entry.mirror.output_size = Some(29 * 1024);
        assert_eq!(
            compare_text(&entry, Some(0.5), "en"),
            "100.00 KB → 29.00 KB (-71%)  ✓ within limit (0.50x)"
        );
        assert_eq!(
            compare_text(&entry, Some(0.5), "zh-CN"),
            "100.00 KB → 29.00 KB (-71%)  ✓ 符合限制 (0.50x)"
        );

        entry.mirror.output_size = Some(112 * 1024);
        assert_eq!(
            compare_text(&entry, Some(1.1), "en"),
            "100.00 KB → 112.00 KB (+12%)  ✗ over limit (1.10x)"
        );
    }
}
