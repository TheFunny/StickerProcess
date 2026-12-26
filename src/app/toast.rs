//! Toast 通知栈管理与淡出定时器调度。

use super::state::{UiState, UndoSlot};
use crate::components::toast::{Toast, ToastKind};
use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

static TOAST_ID: AtomicU64 = AtomicU64::new(1);

/// Toast 淡出时长（ms）。**与 `app.css` 里 `.toast` 的 transition 时长必须是同一个数**
/// ——两处各持一份，跨文件共享不了：比 CSS 长则通知已全透明却继续占着 DOM，
/// 比 CSS 短则淡出被硬切断。
const TOAST_FADE_MS: u64 = 350;
const MAX_VISIBLE_TOASTS: usize = 4;

/// Cap the toast stack to `max` entries, evicting the oldest non-undo toast first.
/// Returns the evicted toast IDs so callers can drop any associated undo slot.
fn trim_toasts(list: &mut Vec<Toast>, max: usize) -> Vec<u64> {
    let mut evicted = Vec::new();
    while list.len() > max {
        let drop_idx = list.iter().position(|t| !t.undo).unwrap_or(0);
        evicted.push(list.remove(drop_idx).id);
    }
    evicted
}

/// 若撤销槽绑定的 toast 已被移除，释放槽内持有的 `TaskEntry`（避免 Web 端输入/输出字节常驻内存）。
fn release_undo_if_matched(mut undo: Signal<Option<UndoSlot>>, removed_ids: &[u64]) {
    let matched = undo
        .peek()
        .as_ref()
        .is_some_and(|slot| removed_ids.contains(&slot.toast_id));
    if matched {
        undo.set(None);
    }
}

impl UiState {
    /// 推送一条通知。普通通知停留 3.6 秒后渐出移除；错误通知不自动消失，等用户点 ✕
    /// ——失败是这工具的常态，3.6 秒根本看不完原因。返回通知 id。
    pub fn push_toast(&mut self, kind: ToastKind, text: impl Into<String>) -> u64 {
        self.push_toast_inner(kind, text, false)
    }

    /// `undo = true` 的通知带"Undo"按钮，停留更久（3.6s 对"我点错了"太短）。
    pub(super) fn push_toast_inner(
        &mut self,
        kind: ToastKind,
        text: impl Into<String>,
        undo: bool,
    ) -> u64 {
        let toast = Toast {
            id: TOAST_ID.fetch_add(1, Ordering::Relaxed),
            kind,
            text: text.into(),
            leaving: false,
            undo,
        };
        let id = toast.id;
        let mut evicted = Vec::new();
        self.toasts.with_mut(|list| {
            list.push(toast);
            if undo {
                // 撤销槽只有一个：新删除顶掉旧的，旧通知上的 Undo 就成了假按钮
                list.iter_mut().for_each(|t| t.undo = t.id == id);
            }
            evicted = trim_toasts(list, MAX_VISIBLE_TOASTS);
        });
        if !evicted.is_empty() {
            release_undo_if_matched(self.undo, &evicted);
        }
        let hold = match (undo, kind) {
            (true, _) => Some(6000),
            (false, ToastKind::Error) => None,
            (false, _) => Some(3600),
        };
        if let Some(hold) = hold {
            self.fade_out_toast(id, hold);
        }
        id
    }

    /// 用户点 ✕：立即渐出并移除。
    pub fn dismiss_toast(&self, id: u64) {
        self.fade_out_toast(id, 0);
    }

    /// Dismiss all currently visible toasts together.
    pub fn dismiss_all_toasts(&self) {
        let mut toasts = self.toasts;
        let undo = self.undo;
        let ids: Vec<u64> = toasts.with_mut(|list| {
            list.iter_mut()
                .map(|t| {
                    t.leaving = true;
                    t.id
                })
                .collect()
        });
        if ids.is_empty() {
            return;
        }
        release_undo_if_matched(undo, &ids);
        spawn_forever(async move {
            crate::timers::sleep(std::time::Duration::from_millis(TOAST_FADE_MS)).await;
            toasts.with_mut(|list| list.retain(|t| !ids.contains(&t.id)));
        });
    }

    /// 等 `hold_ms` 后渐出，再等淡出时长移除（自动到期与手动关闭共用）。
    fn fade_out_toast(&self, id: u64, hold_ms: u64) {
        let mut toasts = self.toasts;
        let undo = self.undo;
        // spawn_forever 而非 spawn：后者绑定"当前 scope"（= 点 ✕ 的 TaskRow），
        // 行随删除卸载会连带取消计时任务 → toast 永不移除。
        spawn_forever(async move {
            crate::timers::sleep(std::time::Duration::from_millis(hold_ms)).await;
            toasts.with_mut(|list| {
                if let Some(t) = list.iter_mut().find(|t| t.id == id) {
                    t.leaving = true;
                }
            });
            crate::timers::sleep(std::time::Duration::from_millis(TOAST_FADE_MS)).await;
            toasts.with_mut(|list| list.retain(|t| t.id != id));
            release_undo_if_matched(undo, &[id]);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Toast, ToastKind, trim_toasts};

    #[test]
    fn trim_toasts_caps_stack_and_preserves_undo() {
        let make = |id: u64, undo: bool| Toast {
            id,
            kind: ToastKind::Info,
            text: format!("t{id}"),
            leaving: false,
            undo,
        };
        let mut list = vec![
            make(1, true),
            make(2, false),
            make(3, false),
            make(4, false),
            make(5, false),
        ];
        let evicted = trim_toasts(&mut list, 4);
        assert_eq!(evicted, vec![2]);
        let ids: Vec<u64> = list.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 3, 4, 5]);
    }
}
