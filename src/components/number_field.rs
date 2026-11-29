//! 数值输入组件（泛型统一 u8 / u32 / f64）。
//!
//! 即时提交语义：每次有效键入立即解析并回调 on_change（factor 只在
//! gen_command 时被读取，中间值无害）；聚焦时显示本地草稿避免光标跳动，
//! 失焦/重渲染后非编辑态直接镜像外部值——重试自动缩放等外部变化立即可见。
//!
//! 键入期间的中间值提交只影响 Transcoder，不影响显示（显示走草稿），
//! 因此不存在"提交后跳回旧值"的窗口。

use dioxus::prelude::*;

/// 数值输入支持的类型约束。`pretty` 控制非编辑态的显示格式
/// （浮点去尾零，整数原样）。
pub trait NumEdit: Copy + PartialEq + PartialOrd + std::fmt::Display + std::str::FromStr {
    /// 解析失败时返回 None 的类型化包装（FromStr::Err 不统一，这里抹平）。
    fn parse_num(s: &str) -> Option<Self>;
    fn clamp_to(self, min: Self, max: Self) -> Self;
    fn pretty(self) -> String;
}

/// 解析并钳制草稿值；空串或非法输入返回 None（放弃本次修改）。
fn commit_draft<T: NumEdit>(raw: &str, min: T, max: T) -> Option<T> {
    T::parse_num(raw).map(|v| v.clamp_to(min, max))
}

macro_rules! impl_num_edit_int {
    ($t:ty) => {
        impl NumEdit for $t {
            fn parse_num(s: &str) -> Option<Self> {
                s.trim().parse::<$t>().ok()
            }
            fn clamp_to(self, min: Self, max: Self) -> Self {
                self.clamp(min, max)
            }
            fn pretty(self) -> String {
                self.to_string()
            }
        }
    };
}

impl_num_edit_int!(u8);
impl_num_edit_int!(u32);

impl NumEdit for f64 {
    fn parse_num(s: &str) -> Option<Self> {
        // "NaN"/"inf" 能被 Rust parse 成功；放进 Settings 后 toml 序列化
        // 永久失败、码率算式变 0 —— 只接受有限值。
        s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
    }
    fn clamp_to(self, min: Self, max: Self) -> Self {
        self.clamp(min, max)
    }
    fn pretty(self) -> String {
        // 最多 3 位小数、去掉尾随 0
        let s = format!("{self:.3}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

#[component]
pub fn NumberInput<T: NumEdit + 'static>(
    value: T,
    min: T,
    max: T,
    disabled: bool,
    on_change: EventHandler<T>,
    #[props(default)] aria_label: Option<&'static str>,
) -> Element {
    let mut draft = use_signal(String::new);
    let mut editing = use_signal(|| false);

    rsx! {
        input {
            class: "input num",
            r#type: "text",
            disabled,
            "aria-label": aria_label,
            value: if editing() { draft.cloned() } else { value.pretty() },
            onfocus: move |_| {
                editing.set(true);
                draft.set(value.pretty());
            },
            onblur: move |_| {
                if editing() {
                    editing.set(false);
                    if let Some(v) = commit_draft(&draft.peek(), min, max)
                        && v != value
                    {
                        on_change.call(v);
                    }
                }
            },
            oninput: move |evt: Event<FormData>| {
                draft.set(evt.data.value());
            },
            onkeydown: move |evt: Event<KeyboardData>| {
                match evt.data.key() {
                    dioxus::html::Key::Enter => {
                        evt.prevent_default();
                        if editing() {
                            editing.set(false);
                            if let Some(v) = commit_draft(&draft.peek(), min, max)
                                && v != value
                            {
                                on_change.call(v);
                            }
                        }
                        let _ = document::eval("document.activeElement?.blur()");
                    }
                    dioxus::html::Key::Escape => {
                        evt.prevent_default();
                        evt.stop_propagation();
                        editing.set(false);
                        let _ = document::eval("document.activeElement?.blur()");
                    }
                    _ => {}
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f64_rejects_non_finite() {
        assert!(f64::parse_num("NaN").is_none());
        assert!(f64::parse_num("inf").is_none());
        assert_eq!(f64::parse_num(" 0.96 "), Some(0.96));
    }

    #[test]
    fn commit_draft_clamps_and_rejects_invalid() {
        assert_eq!(commit_draft("512", 16u32, 4096u32), Some(512));
        assert_eq!(commit_draft("5", 16u32, 4096u32), Some(16));
        assert_eq!(commit_draft("9999", 16u32, 4096u32), Some(4096));
        assert_eq!(commit_draft("", 16u32, 4096u32), None);
        assert_eq!(commit_draft("abc", 0.1f64, 10.0f64), None);
        assert_eq!(commit_draft("1.25", 0.1f64, 10.0f64), Some(1.25));
    }
}
