//! 数值输入组件（泛型统一 u8 / u32 / f64）。
//!
//! 失焦/回车提交语义：聚焦期间仅更新本地草稿，避免键入中间态引起光标跳动或
//! 频繁触发保存；在 `onblur` 或按 `Enter` 时解析、钳制并回调 `on_change`；
//! 按 `Escape` 放弃草稿并失焦，非编辑态直接镜像外部值（重试自动缩放立即可见）。

use dioxus::prelude::*;

/// 数值输入支持的类型约束。`pretty` 控制非编辑态的显示格式
/// （浮点去尾零，整数原样）。
pub trait NumEdit: Copy + PartialEq + PartialOrd + std::fmt::Display + std::str::FromStr {
    /// 移动端虚拟键盘提示（整数 `"numeric"`，浮点 `"decimal"`）。
    fn input_mode() -> &'static str;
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
            fn input_mode() -> &'static str {
                "numeric"
            }
            fn parse_num(s: &str) -> Option<Self> {
                let trimmed = s.trim();
                if let Ok(v) = trimmed.parse::<$t>() {
                    return Some(v);
                }
                // 负数或超范围整数按方向饱和，由 clamp_to 钳制到 [min, max]，不静默丢弃用户输入
                trimmed
                    .parse::<i128>()
                    .ok()
                    .map(|v| v.clamp(<$t>::MIN as i128, <$t>::MAX as i128) as $t)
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
    fn input_mode() -> &'static str {
        "decimal"
    }
    fn parse_num(s: &str) -> Option<Self> {
        // "NaN"/"inf" 能被 Rust parse 成功；放进 Settings 后 toml 序列化
        // 永久失败、码率算式变 0 —— 只接受有限值；同时兼容欧陆小数逗号 `,`。
        let trimmed = s.trim();
        let normalized = if trimmed.contains(',') && !trimmed.contains('.') {
            std::borrow::Cow::Owned(trimmed.replace(',', "."))
        } else {
            std::borrow::Cow::Borrowed(trimmed)
        };
        normalized.parse::<f64>().ok().filter(|v| v.is_finite())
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

/// 仅在用户实际改过文本（`dirty` 且与进入编辑时的展示文本不同）时解析并提交，
/// 避免 >3 位小数的 `f64`（如超限收缩后的 factor `0.7138294`）仅被 Tab 聚焦+失焦就
/// 四舍五入回写并把 `Done` 任务打回 `Pending`。
fn resolve_commit<T: NumEdit>(
    draft: &str,
    initial_display: &str,
    dirty: bool,
    value: T,
    min: T,
    max: T,
) -> Option<T> {
    if !dirty || draft.trim() == initial_display {
        return None;
    }
    commit_draft(draft, min, max).filter(|&v| v != value)
}

#[component]
pub fn NumberInput<T: NumEdit + 'static>(
    value: T,
    min: T,
    max: T,
    disabled: bool,
    on_change: EventHandler<T>,
    #[props(default)] aria_label: Option<String>,
) -> Element {
    let mut draft = use_signal(String::new);
    let mut initial_display = use_signal(String::new);
    let mut editing = use_signal(|| false);
    let mut dirty = use_signal(|| false);
    let mut commit = move || {
        if editing() {
            let was_dirty = *dirty.peek();
            editing.set(false);
            dirty.set(false);
            if disabled {
                return;
            }
            if let Some(v) = resolve_commit(
                &draft.peek(),
                &initial_display.peek(),
                was_dirty,
                value,
                min,
                max,
            ) {
                on_change.call(v);
            }
        }
    };

    rsx! {
        input {
            class: "input num",
            r#type: "text",
            inputmode: T::input_mode(),
            disabled,
            "aria-label": aria_label,
            value: if editing() { draft.cloned() } else { value.pretty() },
            onfocus: move |_| {
                let shown = value.pretty();
                editing.set(true);
                dirty.set(false);
                initial_display.set(shown.clone());
                draft.set(shown);
            },
            onblur: move |_| commit(),
            oninput: move |evt: Event<FormData>| {
                dirty.set(true);
                draft.set(evt.data.value());
            },
            onkeydown: move |evt: Event<KeyboardData>| {
                match evt.data.key() {
                    dioxus::html::Key::Enter => {
                        evt.prevent_default();
                        commit();
                        let _ = document::eval("document.activeElement?.blur()");
                    }
                    dioxus::html::Key::Escape => {
                        evt.prevent_default();
                        evt.stop_propagation();
                        editing.set(false);
                        dirty.set(false);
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
        assert_eq!(commit_draft("-5", 16u32, 4096u32), Some(16));
        assert_eq!(commit_draft("999999999999", 16u32, 4096u32), Some(4096));
        assert_eq!(commit_draft("9999", 16u32, 4096u32), Some(4096));
        assert_eq!(commit_draft("", 16u32, 4096u32), None);
        assert_eq!(commit_draft("abc", 0.1f64, 10.0f64), None);
        assert_eq!(commit_draft("1.25", 0.1f64, 10.0f64), Some(1.25));
        assert_eq!(commit_draft("0,75", 0.1f64, 10.0f64), Some(0.75));
        assert_eq!(commit_draft("1,2.3", 0.1f64, 10.0f64), None);
        assert_eq!(u32::input_mode(), "numeric");
        assert_eq!(f64::input_mode(), "decimal");
    }

    #[test]
    fn untouched_blur_does_not_truncate_high_precision_f64() {
        let value = 0.7138294f64;
        let shown = value.pretty();
        assert_eq!(shown, "0.714");
        // Untouched focus+blur must not emit a rounded 0.714 mutation
        assert_eq!(
            resolve_commit(&shown, &shown, false, value, 0.05, 10.0),
            None
        );
        // Editing back to the original formatted display also must not truncate
        assert_eq!(
            resolve_commit(" 0.714 ", &shown, true, value, 0.05, 10.0),
            None
        );
        // Genuine edit commits normally
        assert_eq!(
            resolve_commit("0.8", &shown, true, value, 0.05, 10.0),
            Some(0.8)
        );
    }
}
