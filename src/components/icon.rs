//! 内联 SVG 图标（16×16 网格，颜色跟随 `currentColor`）。
//!
//! 刻意不用文字符号（⚙ ▶ ■）：同一码位在不同字体下字形差异很大，Windows 上
//! 还常落到 emoji 字体渲成彩色方块；SVG 在 WebView2 与浏览器里完全一致。
//! 图形只用基本图元或短路径，避免抄错长路径渲染成乱码。

use dioxus::prelude::*;

/// 设置：三档滑杆（比齿轮在小尺寸下更易辨认，且只用矩形拼得出来）。
#[component]
pub fn IconSettings() -> Element {
    rsx! {
        svg { class: "ico", view_box: "0 0 16 16",
            // 三条轨道
            rect { x: "2", y: "3.25", width: "12", height: "1.5", rx: "0.75" }
            rect { x: "2", y: "7.25", width: "12", height: "1.5", rx: "0.75" }
            rect { x: "2", y: "11.25", width: "12", height: "1.5", rx: "0.75" }
            // 每档的旋钮
            rect { x: "9.5", y: "1.75", width: "2", height: "4.5", rx: "0.75" }
            rect { x: "4.5", y: "5.75", width: "2", height: "4.5", rx: "0.75" }
            rect { x: "8", y: "9.75", width: "2", height: "4.5", rx: "0.75" }
        }
    }
}

/// 重试 / 重跑：270° 圆弧 + 缺口处指向弧线前进方向的箭头。
#[component]
pub fn IconRetry() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            // 圆心 (8,8)、半径 4.6：12 点 → **逆时针** 270° → 3 点，右上留缺口。
            // sweep 必须为 0：12 点→3 点的"顺时针大弧"在几何上不存在，写 1 会让
            // 渲染器放大椭圆去凑，画出来是个歪块（实测过）。
            path { d: "M8 3.4A4.6 4.6 0 1 0 12.6 8" }
            // 箭头贴在弧线末端 (12.6,8) 上方，指向切线方向（上）
            path { class: "ico-head", d: "M12.6 4.1 14.7 7.7 10.5 7.7Z" }
        }
    }
}

/// 移除任务：交叉线。
#[component]
pub fn IconClose() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            path { d: "M4.2 4.2 11.8 11.8M11.8 4.2 4.2 11.8" }
        }
    }
}

/// 选择文件夹（输出目录输入框内的后缀按钮）。
#[component]
pub fn IconFolder() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            // 经典文件夹轮廓：左上角折起一个标签
            path { d: "M2 5.6h4.2l1.4 1.8h6.4v6.2H2z" }
        }
    }
}

/// 在资源管理器里打开目录（箭头出框；与"选择文件夹"区分开）。
#[component]
pub fn IconOpenExternal() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            // 缺右上角的框
            path { d: "M6.6 3.4H3.4v9.2h9.2V9.4" }
            // 右上角的外跳箭头
            path { d: "M9.4 3.4h3.2v3.2M12.6 3.4 7.8 8.2" }
        }
    }
}

/// 溢出菜单（"⋯"）：三个实心圆点。
#[component]
pub fn IconMore() -> Element {
    rsx! {
        svg { class: "ico", view_box: "0 0 16 16",
            circle { cx: "3.5", cy: "8", r: "1.4" }
            circle { cx: "8", cy: "8", r: "1.4" }
            circle { cx: "12.5", cy: "8", r: "1.4" }
        }
    }
}

/// 当前选中项的标记（对勾）。
#[component]
pub fn IconCheck() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            path { d: "M3 8.5 6.5 12 13 4.5" }
        }
    }
}

/// 下载输出文件（web 任务行 / 汇总栏）。
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[component]
pub fn IconDownload() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            path { d: "M8 2.8v7.6M5.2 7.8 8 10.6l2.8-2.8" }
            path { d: "M2.8 11.4v1.8h10.4v-1.8" }
        }
    }
}

/// 上一项（预览导航）。
#[component]
pub fn IconChevronLeft() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            path { d: "M10 3.5 5.5 8 10 12.5" }
        }
    }
}

/// 下一项（预览导航）。
#[component]
pub fn IconChevronRight() -> Element {
    rsx! {
        svg { class: "ico ico-stroke", view_box: "0 0 16 16",
            path { d: "M6 3.5 10.5 8 6 12.5" }
        }
    }
}
