//! 根组件与全局状态模块入口：
//!
//! - [`state`]：`UiState`、`TaskMirror`、`TaskEntry` 与基础读写入口
//! - [`queue`]：入队去重、后台探测、撤销与运行启动
//! - [`toast`]：Toast 通知栈与淡出调度
//! - [`platform`]：文件管理器、原生对话框、preview:// 白名单与 Web 下载

mod platform;
mod queue;
mod state;
mod toast;
#[cfg(target_arch = "wasm32")]
pub mod web_drop;

#[cfg(not(target_arch = "wasm32"))]
pub use platform::file_manager_name;
pub use platform::output_action_label;
pub use state::{ActiveStage, ActiveTask, TaskEntry, TaskId, UiState, focus_element, format_bytes};

use crate::components::{
    drop_zone::DropZone, progress_bar::ProgressBar, settings_panel::SettingsPanel,
    task_list::TaskList, toolbar::Toolbar,
};
use crate::config;
use dioxus::prelude::*;

/// 窗口级原生监听桥（只装一次）：弹窗焦点陷阱 + 全局快捷键。
fn native_bridge_js() -> String {
    #[cfg(target_arch = "wasm32")]
    let open_branch = "";
    #[cfg(not(target_arch = "wasm32"))]
    let open_branch =
        "else if (e.key === 'o' || e.key === 'O') { e.preventDefault(); dioxus.send('open'); }";
    format!(
        r#"
if (!window.__stp_keys) {{
    window.__stp_keys = true;
    window.addEventListener('keydown', (e) => {{
        if (e.key === 'Escape') {{
            if (document.activeElement && document.activeElement.matches('input.num')) {{
                return;
            }}
            dioxus.send('escape');
            return;
        }}
        // 弹窗打开时 Tab 在弹窗内循环（初始焦点在 backdrop 上，第一次 Tab 进正文）
        if (e.key === 'Tab') {{
            const modal = document.querySelector('.modal');
            if (modal) {{
                const stops = [...modal.querySelectorAll('button, input, select, textarea, a[href], video[controls], [tabindex]')]
                    .filter((el) => el.tabIndex >= 0 && !el.disabled && el.offsetParent !== null);
                if (!stops.length) {{ e.preventDefault(); return; }}
                const first = stops[0], last = stops[stops.length - 1], active = document.activeElement;
                const inside = modal.contains(active);
                if (e.shiftKey) {{
                    if (!inside || active === first) {{ e.preventDefault(); last.focus(); }}
                }} else if (!inside || active === last) {{
                    e.preventDefault(); first.focus();
                }}
            }}
        }}
        const isMac = navigator.platform.toUpperCase().includes('MAC');
        const mod = isMac ? (e.metaKey && !e.ctrlKey) : (e.ctrlKey && !e.metaKey);
        if (!mod || e.altKey || e.repeat) return;
        if (e.key === 'Enter') {{
            e.preventDefault();
            if (document.activeElement && document.activeElement.matches('input.num')) {{
                document.activeElement.blur();
                setTimeout(() => dioxus.send('run'), 20);
            }} else {{
                dioxus.send('run');
            }}
        }}
        {open_branch}
    }}, true);
    dioxus.send('ready');
}}
await new Promise(() => {{}});
"#
    )
}

#[component]
pub fn App() -> Element {
    let ctx = UiState {
        tasks: use_signal(Vec::new),
        settings: use_signal(config::load),
        show_settings: use_signal(|| false),
        show_preview: use_signal(|| None),
        show_compat: use_signal(|| false),
        menu_open: use_signal(|| false),
        running: use_signal(|| false),
        overall_progress: use_signal(|| None::<f32>),
        progress: use_signal(std::collections::HashMap::new),
        active_task: use_signal(Vec::new),
        active_stage: use_signal(|| None),
        #[cfg(not(target_arch = "wasm32"))]
        save_pending: use_signal(|| false),
        #[cfg(not(target_arch = "wasm32"))]
        save_epoch: use_signal(|| 0u64),
        #[cfg(not(target_arch = "wasm32"))]
        dir_write_ok: use_signal(|| None),
        cancel: use_signal(|| false),
        cancel_flag: use_signal(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))),
        toasts: use_signal(Vec::new),
        undo: use_signal(|| None),
    };

    // 主题属性挂到 <html>，CSS 变量按 [data-theme="dark"] 覆盖；随设置持久化。
    let theme = use_memo(move || ctx.settings.read().theme);
    use_effect(move || match theme() {
        config::Theme::System => {
            document::eval(
                "(() => {
                    const mq = window.matchMedia('(prefers-color-scheme: dark)');
                    const apply = () => document.documentElement.setAttribute('data-theme', mq.matches ? 'dark' : 'light');
                    window.__stp_theme_handler && mq.removeEventListener('change', window.__stp_theme_handler);
                    window.__stp_theme_handler = apply;
                    mq.addEventListener('change', apply);
                    apply();
                })()",
            );
        }
        mode => {
            let attr = match mode {
                config::Theme::Dark => "dark",
                config::Theme::Light | config::Theme::System => "light",
            };
            document::eval(&format!(
                "window.__stp_theme_handler && (() => {{
                    window.matchMedia('(prefers-color-scheme: dark)')
                        .removeEventListener('change', window.__stp_theme_handler);
                    window.__stp_theme_handler = null;
                }})();
                document.documentElement.setAttribute('data-theme', '{attr}')"
            ));
        }
    });

    use_context_provider(move || ctx);

    // 语言属性挂到 <html lang="...">，便于浏览器字体回退与无障碍读屏；随设置持久化。
    let locale = crate::i18n::use_locale();
    use_effect(move || {
        let lang = locale();
        document::eval(&format!("document.documentElement.lang = '{lang}'"));
    });

    // 设置去抖的关窗兜底：300ms 窗口内改完就关会丢尾写。
    #[cfg(not(target_arch = "wasm32"))]
    let _save_on_close = dioxus::desktop::use_wry_event_handler(move |event, _| {
        use dioxus::desktop::WindowEvent;
        use dioxus::desktop::tao::event::Event;
        if matches!(
            event,
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } | Event::LoopDestroyed
        ) && ctx.save_pending.cloned()
        {
            let mut writer = ctx;
            writer.flush_settings_on_close();
        }
    });

    // 全局快捷键走 window 级原生监听 + eval 通道回传
    use_effect(move || {
        let mut ctx = ctx;
        let mut keys = document::eval(&native_bridge_js());
        spawn(async move {
            loop {
                let msg = match keys.recv::<String>().await {
                    Ok(msg) => msg,
                    Err(e) => {
                        log::error!("key bridge closed: {e}");
                        break;
                    }
                };
                if msg == "escape" {
                    if ctx.menu_open.cloned() {
                        ctx.menu_open.set(false);
                        focus_element("more-btn");
                    } else if ctx.show_settings.cloned() {
                        ctx.close_settings();
                    } else if ctx.show_preview.cloned().is_some() {
                        ctx.close_preview();
                    } else if ctx.show_compat.cloned() {
                        ctx.close_compat();
                    }
                    continue;
                }
                if ctx.menu_open.cloned()
                    || ctx.show_settings.cloned()
                    || ctx.show_preview.cloned().is_some()
                    || ctx.show_compat.cloned()
                {
                    continue;
                }
                match msg.as_str() {
                    "run" => ctx.start_run_or_cancel(),
                    "ready" => log::info!("key bridge installed"),
                    #[cfg(not(target_arch = "wasm32"))]
                    "open" => ctx.pick_input_files(),
                    _ => {}
                }
            }
        });
    });

    // 网页端 PWA：注册 Service Worker 离线缓存壳与 29.5 MB ffmpeg-core-st.wasm
    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        document::eval(
            "if ('serviceWorker' in navigator && (location.protocol === 'https:' || location.hostname === 'localhost' || location.hostname === '127.0.0.1')) {
                navigator.serviceWorker.register('./sw.js', { scope: './' }).catch(() => {});
            }",
        );
    });

    #[cfg(target_arch = "wasm32")]
    let pwa_head = rsx! {
        document::Link { rel: "manifest", href: "manifest.webmanifest" }
        document::Meta { name: "theme-color", content: "#3b82f6" }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let pwa_head = rsx! {};

    let app_title = crate::i18n::tr!(locale(), "app.title");

    rsx! {
        document::Title { "{app_title}" }
        document::Meta { name: "description", content: "Convert images and videos into Telegram stickers — right in your browser, nothing uploaded." }
        document::Meta { property: "og:title", content: "Sticker Process" }
        document::Meta { property: "og:description", content: "Image/video → Telegram sticker converter running fully client-side (WASM)." }
        document::Meta { property: "og:type", content: "website" }
        document::Meta { property: "og:image", content: "og-image.png" }
        document::Link { rel: "icon", r#type: "image/png", href: "favicon.png" }
        {pwa_head}
        style { {include_str!("../app.css")} }
        DropZone {
            Toolbar {}
            TaskList {}
            crate::components::summary::SummaryBar {}
            ProgressBar {}
            SettingsPanel {}
            crate::components::compat::CompatModal {}
            crate::components::preview::PreviewModal {}
            crate::components::toast::ToastContainer {}
        }
    }
}
