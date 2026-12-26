//! 通用模态框容器：统一 backdrop、无障碍属性、自动聚焦、Esc/点击遮罩关闭。

use dioxus::prelude::*;

#[component]
pub fn Modal(
    #[props(into)] aria_label: String,
    modal_class: &'static str,
    on_close: EventHandler<()>,
    #[props(default)] on_keydown: Option<EventHandler<Event<KeyboardData>>>,
    children: Element,
) -> Element {
    rsx! {
        div {
            class: "modal-backdrop",
            tabindex: 0,
            role: "dialog",
            "aria-modal": "true",
            "aria-label": "{aria_label}",
            onmounted: move |evt: Event<MountedData>| {
                spawn(async move {
                    let _ = evt.data.set_focus(true).await;
                });
            },
            onkeydown: move |evt: Event<KeyboardData>| {
                if evt.data.key() == dioxus::html::Key::Escape {
                    on_close.call(());
                } else if let Some(handler) = on_keydown {
                    handler.call(evt);
                }
            },
            onclick: move |_| on_close.call(()),
            div {
                class: "{modal_class}",
                onclick: move |evt: Event<MouseData>| evt.stop_propagation(),
                {children}
            }
        }
    }
}
