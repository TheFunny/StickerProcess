//! 拖拽区（整窗接收）。
//!
//! - 桌面端：`ondrop` → `evt.data.files()` → `FileData::path()` 返回完整路径；
//!   悬停高亮挂 `ondragover`（Windows 不触发 dragenter）。
//! - 网页端：原生监听与目录展开收敛在 `app::web_drop`，经 `mpsc` 事件驱动送达，
//!   空闲时零轮询，仅悬停期间运行短时看门狗自动复位高亮。

use crate::app::UiState;
use crate::i18n::{tr, use_locale};
#[cfg(not(target_arch = "wasm32"))]
use dioxus::html::HasFileData;
use dioxus::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

#[component]
pub fn DropZone(children: Element) -> Element {
    let mut dragging = use_signal(|| false);
    let ctx = use_context::<UiState>();
    let locale = use_locale();

    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        use crate::app::web_drop::DropEvent;
        use std::cell::Cell;
        use std::rc::Rc;

        let mut ctx = ctx;
        let mut rx = crate::app::web_drop::subscribe();
        let last_hover_ms = Rc::new(Cell::new(0.0f64));
        spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    DropEvent::Hover(true) => {
                        last_hover_ms.set(js_sys::Date::now());
                        if !*dragging.peek() {
                            dragging.set(true);
                            // 仅在悬停期间挂轻量看门狗：防浏览器未派发 dragleave 时覆盖层滞留。
                            let last = Rc::clone(&last_hover_ms);
                            spawn(async move {
                                loop {
                                    crate::timers::sleep(std::time::Duration::from_millis(120))
                                        .await;
                                    if !*dragging.peek() {
                                        break;
                                    }
                                    if js_sys::Date::now() - last.get() >= 350.0 {
                                        dragging.set(false);
                                        break;
                                    }
                                }
                            });
                        }
                    }
                    DropEvent::Hover(false) => {
                        last_hover_ms.set(0.0);
                        if *dragging.peek() {
                            dragging.set(false);
                        }
                    }
                    DropEvent::Files(files) => {
                        // 逐个串行读取，并在读入 WASM 内存前先做单项上限与队列总预算检查，
                        // 防止一次拖入大目录时并发 FileReader 瞬间撑爆浏览器内存。
                        for file in files {
                            let name = file.name();
                            let size = file.size();
                            if size > crate::media::MAX_WEB_INPUT_BYTES as f64 {
                                let loc = ctx.locale();
                                ctx.push_toast(
                                    crate::components::toast::ToastKind::Warn,
                                    tr!(loc, "drop_zone.web_file_too_large", name = name),
                                );
                                continue;
                            }
                            let size_u64 = if size.is_finite() && size > 0.0 {
                                size as u64
                            } else {
                                0
                            };
                            if ctx.web_queue_bytes().saturating_add(size_u64)
                                > crate::media::MAX_WEB_QUEUE_BYTES as u64
                            {
                                let loc = ctx.locale();
                                ctx.push_toast(
                                    crate::components::toast::ToastKind::Warn,
                                    tr!(loc, "queue.web_queue_too_large", name = name),
                                );
                                continue;
                            }
                            match crate::app::web_drop::read_file_bytes(file).await {
                                Ok(data) => {
                                    log::info!("[drop] read ok: {name} ({}B)", data.len());
                                    ctx.add_file_bytes(name, data);
                                }
                                Err(error) => {
                                    log::warn!("[drop] read failed: {name}: {error}");
                                    let loc = ctx.locale();
                                    ctx.push_toast(
                                        crate::components::toast::ToastKind::Error,
                                        tr!(
                                            loc,
                                            "drop_zone.web_read_failed",
                                            name = name,
                                            error = error
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        });
    });

    rsx! {
        div {
            class: if dragging() { "app dragging" } else { "app" },
            ondragover: move |evt: Event<DragData>| {
                // 文字选择拖动不带文件（files 由 wry 原生文件拖拽合成），不触发覆盖层；
                // web 端高亮由 app::web_drop 原生 dragover 事件驱动，此处仅桌面。
                #[cfg(not(target_arch = "wasm32"))]
                if !dragging() && !evt.data.files().is_empty() {
                    dragging.set(true);
                }
                #[cfg(target_arch = "wasm32")]
                let _ = evt;
            },
            ondragleave: move |_| {
                #[cfg(not(target_arch = "wasm32"))]
                dragging.set(false);
            },
            ondrop: move |evt: Event<DragData>| {
                let _ = &evt; // web 端由 app::web_drop 原生监听摄取
                #[cfg(not(target_arch = "wasm32"))]
                dragging.set(false);
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let mut ctx = ctx;
                    let files: Vec<PathBuf> =
                        evt.data.files().iter().map(|f| f.path()).collect();
                    if !files.is_empty() {
                        ctx.add_files(files);
                    }
                }
            },
            {children}
            if dragging() {
                {
                    let release_text = tr!(locale(), "drop_zone.release_to_add");
                    rsx! {
                        div { class: "drop-overlay",
                            span { class: "drop-overlay-card", "{release_text}" }
                        }
                    }
                }
            }
        }
    }
}
