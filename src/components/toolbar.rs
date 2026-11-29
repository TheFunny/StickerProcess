//! 工具栏：添加文件、运行/取消、设置入口 + "⋯" 溢出菜单（清空完成、下载全部、主题）。
//!
//! 改动背景（批次二实验）：按钮一多，640px 最小窗口就满了（7 个文字按钮实测只剩
//! ~10px 余量）。低频动作（清空完成 / 下载全部 / 主题三档）收进溢出菜单，主题由
//! "循环切换"改为"三选一 + 当前项打勾"——循环按钮看不出有哪几档，也看不出当前在
//! 哪一档；工具栏只留入口（Add File）、绝对主操作（Run）、以及成对出现的 Cancel。
//!
//! Phase B：输出目录直接读写 `Settings`（即时同步落盘）；重试次数移入设置面板。
//! web：输出目录行整体不渲染（产物驻内存走下载）。

use crate::app::UiState;
#[cfg(not(target_arch = "wasm32"))]
use crate::config::OutputDirState;
use crate::transcoder::Status;
use dioxus::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

/// 文件选择器 accept 属性（与 rfd 对话框共用 media::dotted_exts 的拼装）。
fn file_accept() -> String {
    crate::media::dotted_exts().join(",")
}

fn is_macos_runtime() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        cfg!(target_os = "macos")
    }
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|w| w.navigator().platform().ok())
            .is_some_and(|p| p.to_ascii_uppercase().contains("MAC"))
    }
}

/// 主题三档（溢出菜单里的单选项）。
const THEMES: [(&str, &str); 3] = [
    ("system", "System (follow OS)"),
    ("light", "Light"),
    ("dark", "Dark"),
];

#[component]
pub fn Toolbar() -> Element {
    let mut ctx = use_context::<UiState>();
    let running = ctx.running.cloned();
    let cancelling = ctx.cancel.cloned();
    let theme = ctx.settings.read().theme.clone();
    // 不 clone 任务列表：只读一遍算标志（工具栏会随 tasks 信号重渲染）
    let (has_done, has_failed_or_over, runnable, empty) = {
        let list = ctx.tasks.read();
        (
            list.iter().any(|e| e.mirror.status == Status::Done),
            list.iter()
                .any(|e| matches!(e.mirror.status, Status::Alert | Status::SizeExcess)),
            list.iter().any(|e| e.mirror.status != Status::Done),
            list.is_empty(),
        )
    };
    // Run 不可用时说明原因（disabled 按钮的 title 只有在去掉 pointer-events 后才显示）
    let macos = is_macos_runtime();
    let run_shortcut = if macos { "⌘↩" } else { "Ctrl+Enter" };
    #[cfg(not(target_arch = "wasm32"))]
    let add_file_title = {
        let open_shortcut = if macos { "⌘O" } else { "Ctrl+O" };
        format!("Add files ({open_shortcut})")
    };
    #[cfg(target_arch = "wasm32")]
    let add_file_title = "Add files".to_string();
    let run_title = if empty {
        "Add files first".to_string()
    } else if !runnable {
        "Every task is done — use a row's Re-run to transcode it again".to_string()
    } else {
        format!("Transcode every task that is not done yet ({run_shortcut})")
    };

    // web：产物驻内存，一键打包全部 Done 为单个 ZIP 下载
    #[cfg(target_arch = "wasm32")]
    let extra_btn = rsx! {
        button {
            class: "menu-item",
            role: "menuitem",
            title: "Download all finished stickers as a ZIP archive",
            disabled: running || !has_done,
            onclick: move |_| {
                ctx.menu_open.set(false);
                ctx.download_all();
            },
            "Download All"
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let extra_btn = rsx! {};

    // 正在编辑路径时不弹说明行——逐键变化会让提示反复出现/消失，把下面的
    // 任务列表顶来顶去（红框不引起重排，编辑期间保留）。
    #[cfg(not(target_arch = "wasm32"))]
    let mut dir_editing = use_signal(|| false);
    #[cfg(not(target_arch = "wasm32"))]
    let (current_dir, dir_state) = {
        let s = ctx.settings.read();
        (s.output_dir.clone(), s.output_dir_state())
    };
    #[cfg(not(target_arch = "wasm32"))]
    let write_failed = (ctx.dir_write_ok)().is_some_and(|(p, ok)| p == current_dir && !ok);
    #[cfg(not(target_arch = "wasm32"))]
    let (dir_bad, dir_hint) = match dir_state {
        OutputDirState::Missing => (true, Some(("Folder not found", " danger"))),
        // 存在但是写不进去（只读/ACL）：以前会一路通过校验、跑到写盘才炸
        OutputDirState::Ok if write_failed => {
            (true, Some(("Folder is not writable", " danger")))
        }
        OutputDirState::WillCreate => (false, Some(("Will be created when you run", ""))),
        OutputDirState::Ok => (false, None),
    };
    #[cfg(not(target_arch = "wasm32"))]
    let dir_hint = match dir_editing() {
        true => None,
        false => dir_hint,
    };

    // 输出目录仅桌面有意义（web 无文件系统），整行 let 双分支。
    #[cfg(not(target_arch = "wasm32"))]
    let output_row = rsx! {
        div { class: "row",
            span { class: "label", "Save to" }
            // 选择按钮做成输入框内的后缀图标；"打开目录"放在本行最右
            div { class: "dir-field",
                input {
                    class: if dir_bad {
                        "input grow invalid-dir"
                    } else {
                        "input grow"
                    },
                    r#type: "text",
                    "aria-label": "Output folder",
                    placeholder: "Type output directory here",
                    value: "{ctx.settings.read().output_dir}",
                    disabled: running,
                    oninput: move |evt: Event<FormData>| {
                        let value = evt.data.value();
                        ctx.update_settings(move |s| s.output_dir = value);
                    },
                    onfocus: move |_| dir_editing.set(true),
                    onblur: move |_| {
                        dir_editing.set(false);
                        // 真写一个临时文件才算数；有副作用，故只挂失焦而不是每键
                        ctx.check_output_dir_writable();
                    },
                }
                button {
                    class: "btn icon dir-pick",
                    title: "Choose output folder",
                    "aria-label": "Choose output folder",
                    disabled: running,
                    onclick: move |_| ctx.pick_output_dir(),
                    crate::components::icon::IconFolder {}
                }
            }
            button {
                class: "btn icon",
                title: if cfg!(target_os = "macos") {
                    "Open output folder in Finder"
                } else if cfg!(target_os = "windows") {
                    "Open output folder in Explorer"
                } else {
                    "Open output folder in File Manager"
                },
                "aria-label": "Open output folder",
                // 目录还不存在时不可点（Explorer 会报错），与"将自动创建"区分开
                disabled: dir_state != OutputDirState::Ok,
                onclick: move |_| {
                    // UiState 是 Copy：拿一份局部可变绑定去调 &mut 方法
                    let mut ctx = ctx;
                    ctx.open_output_dir();
                },
                crate::components::icon::IconOpenExternal {}
            }
        }
        if let Some((text, cls)) = dir_hint {
            div { class: "hint{cls}", "{text}" }
        }
    };
    #[cfg(target_arch = "wasm32")]
    let output_row = rsx! {};

    rsx! {
        div { class: "row",
            // label 包住 input：点击由浏览器在同一次用户手势内原生转给 input。
            // 不经 document::eval——IPC 异步回到 webview 时可能已超出用户激活窗口，
            // 文件框会静默不弹。input 只是视觉隐藏（非 display:none），Tab 可达、
            // Enter/Space 原生打开选择框。运行中也允许追加，与拖拽一致。
            label {
                class: "btn file-pick",
                title: "{add_file_title}",
                "Add File"
            input {
                id: "add-file-input",
                class: "file-input",
                r#type: "file",
                multiple: true,
                accept: "{file_accept()}",
                onchange: move |evt: Event<FormData>| {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let files: Vec<PathBuf> =
                            evt.data.files().iter().map(|f| f.path()).collect();
                        if !files.is_empty() {
                            ctx.add_files(files);
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        for f in evt.data.files() {
                            let name = f.name();
                            if f.size() > crate::media::MAX_WEB_INPUT_BYTES as u64 {
                                ctx.push_toast(
                                    crate::components::toast::ToastKind::Warn,
                                    format!("{name} exceeds the 64 MiB browser input limit"),
                                );
                                continue;
                            }
                            spawn(async move {
                                if let Ok(bytes) = f.read_bytes().await {
                                    ctx.add_file_bytes(name, bytes.to_vec());
                                }
                            });
                        }
                    }
                    // 必须清空 value：input 保留上次选择，浏览器只在选中的
                    // 列表与 value 不同时才再触发 change —— 删掉任务后重选
                    // 同一文件会静默失败
                    let _ = document::eval(
                        "document.getElementById('add-file-input').value = ''",
                    );
                },
            }
            }
            div { class: "spacer" }
            button {
                id: "settings-btn",
                class: "btn icon",
                title: "Settings",
                "aria-label": "Settings",
                onclick: move |_| ctx.show_settings.set(true),
                crate::components::icon::IconSettings {}
            }
            // Run 与 Cancel 是同一处状态机：进行中显示 Cancel，否则显示 Run
            if running {
                button {
                    class: "btn btn-danger run-slot",
                    disabled: cancelling,
                    title: if cancelling {
                        "Cancelling…".to_string()
                    } else {
                        format!("Cancel the running job ({run_shortcut})")
                    },
                    onclick: move |_| ctx.cancel.set(true),
                    if cancelling { "Cancelling…" } else { "Cancel" }
                }
            } else {
                button {
                    class: "btn btn-primary run-slot",
                    title: "{run_title}",
                    disabled: !runnable,
                    onclick: move |_| ctx.start_run(),
                    "Run"
                }
            }
            div { class: "menu-wrap",
                button {
                    id: "more-btn",
                    class: "btn icon",
                    title: "More actions",
                    "aria-label": "More actions",
                    "aria-expanded": if (ctx.menu_open)() { "true" } else { "false" },
                    "aria-haspopup": "menu",
                    onclick: move |_| {
                        let open = (ctx.menu_open)();
                        ctx.menu_open.set(!open);
                    },
                    crate::components::icon::IconMore {}
                }
                if (ctx.menu_open)() {
                    // 点击外部关闭（透明满屏捕获层）
                    div { class: "menu-catch", onclick: move |_| ctx.menu_open.set(false) }
                    div {
                        class: "menu",
                        role: "menu",
                        "aria-label": "More actions",
                        tabindex: -1,
                        // 打开即把焦点移入菜单；Esc / Tab 关闭并把焦点还给 ⋯ 按钮
                        onmounted: move |evt: Event<MountedData>| {
                            spawn(async move {
                                let _ = evt.data.set_focus(true).await;
                            });
                        },
                        onkeydown: move |evt: Event<KeyboardData>| {
                            let key = evt.data.key();
                            if key == dioxus::html::Key::Escape {
                                ctx.menu_open.set(false);
                                crate::app::focus_element("more-btn");
                            } else if key == dioxus::html::Key::Tab {
                                evt.prevent_default();
                                ctx.menu_open.set(false);
                                crate::app::focus_element("more-btn");
                            } else if key == dioxus::html::Key::ArrowDown || key == dioxus::html::Key::ArrowUp {
                                evt.prevent_default();
                                let dir: i32 = if key == dioxus::html::Key::ArrowDown { 1 } else { -1 };
                                // 只在可用项间循环；焦点不在菜单内时从首/末项进入
                                let _ = document::eval(&format!(
                                    "(() => {{ const items = [...document.querySelectorAll('.menu [role^=menuitem]:not(:disabled)')]; const n = items.length; if (!n) return; const i = items.indexOf(document.activeElement); items[i < 0 ? (({dir} > 0) ? 0 : n - 1) : (i + {dir} + n) % n].focus(); }})()"
                                ));
                            }
                        },
                        button {
                            class: "menu-item",
                            role: "menuitem",
                            disabled: running || !has_failed_or_over,
                            onclick: move |_| {
                                ctx.menu_open.set(false);
                                ctx.retry_failed();
                            },
                            "Retry Failed"
                        }
                        button {
                            class: "menu-item",
                            role: "menuitem",
                            disabled: running || !has_done,
                            onclick: move |_| {
                                ctx.menu_open.set(false);
                                ctx.clear_done();
                            },
                            "Clear Done"
                        }
                        button {
                            class: "menu-item",
                            role: "menuitem",
                            disabled: running || empty,
                            onclick: move |_| {
                                ctx.menu_open.set(false);
                                ctx.clear_all();
                            },
                            "Clear All"
                        }
                        {extra_btn}
                        button {
                            class: "menu-item",
                            role: "menuitem",
                            onclick: move |_| {
                                ctx.menu_open.set(false);
                                ctx.show_compat.set(true);
                            },
                            "Compatibility Report"
                        }
                        div { class: "menu-sep", role: "separator" }
                        // 主题：三选一（原先是一个看不出档位的循环按钮）
                        for (value, label) in THEMES {
                            button {
                                class: "menu-item",
                                role: "menuitemradio",
                                "aria-checked": if theme == value { "true" } else { "false" },
                                onclick: move |_| {
                                    ctx.menu_open.set(false);
                                    ctx.update_settings(move |s| s.theme = value.to_string());
                                },
                                span { "{label}" }
                                if theme == value {
                                    span { class: "menu-check", crate::components::icon::IconCheck {} }
                                }
                            }
                        }
                    }
                }
            }
        }
        {output_row}
    }
}
