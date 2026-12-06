//! UI 组件（Phase A 对等移植；设置面板/预览/toast 属于 Phase B/C/D）。

pub mod compat;
pub mod drop_zone;
pub mod icon;
pub mod modal;
pub mod number_field;
#[cfg(not(target_arch = "wasm32"))]
pub mod output_dir_field;
pub mod preview;
pub mod progress_bar;
pub mod settings_panel;
pub mod summary;
pub mod task_list;
pub mod toast;
pub mod toolbar;
