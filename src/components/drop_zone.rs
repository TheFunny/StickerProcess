//! 拖拽区（整窗接收）。
//!
//! 已验证路径（spike/dioxus-dnd-demo, Dioxus 0.7.10）：
//! Windows 下 `ondrop` → `evt.data.files()` → `FileData::path()` 返回完整路径；
//! 悬停高亮挂 `ondragover`（Windows 不触发 dragenter）。

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

use crate::app::UiState;
use crate::i18n::{tr, use_locale};
#[cfg(not(target_arch = "wasm32"))]
use dioxus::html::HasFileData;
use dioxus::prelude::*;
#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

/// 原生 drop 监听（'static 闭包）与应用状态之间用待处理队列桥接：
/// 守卫只推队列；DropZone 挂载后启动的 dioxus 任务排空队列并调用
/// add_file_bytes（dioxus 执行器上下文内写信号，避免调度重入挂起）。
#[cfg(target_arch = "wasm32")]
mod drop_bridge {
    use super::*;

    pub enum DropError {
        TooLarge { name: String },
        ReadFailed { name: String, error: String },
    }

    // wasm32 单线程：thread_local RefCell 足够（push 来自 JS 回调、drain 在 dioxus
    // 任务，均主线程）
    thread_local! {
        pub static PENDING: RefCell<Vec<(String, Vec<u8>)>> = const { RefCell::new(Vec::new()) };
        // 读取失败同样走队列：JS 闭包/spawn_local 上下文直接写信号会死锁
        // （AGENTS wasm 坑 #2），与成功路径同一唤醒机制。
        pub static ERRORS: RefCell<Vec<DropError>> = const { RefCell::new(Vec::new()) };
    }

    fn wake() {
        // 唤醒排空任务：写一个普通 JS 全局标志，排空任务轮询它
        js_sys::Reflect::set(
            &js_sys::global(),
            &"_dropPending".into(),
            &wasm_bindgen::JsValue::from_f64(js_sys::Math::random()),
        )
        .ok();
    }

    pub fn push(name: String, data: Vec<u8>) {
        PENDING.with(|q| q.borrow_mut().push((name, data)));
        wake();
    }

    pub fn push_error(err: DropError) {
        ERRORS.with(|q| q.borrow_mut().push(err));
        wake();
    }
}

/// FileReader 异步读取文件字节（绕开 dioxus FileData，直接走 web-sys）。
/// 回调闭包由 `keep` 持有到 Promise 结算，结算后摘掉 reader 回调并 drop 闭包：
/// 原先 `forget()` 让每个拖入文件的 ArrayBuffer（≤64MB）常驻到刷新页面；
/// 且只挂 onload，读取失败时 Promise 永不结算、任务永久挂起。
#[cfg(target_arch = "wasm32")]
async fn js_read_file_bytes(file: web_sys::File) -> Result<Vec<u8>, String> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    type Callbacks = (Closure<dyn FnMut()>, Closure<dyn FnMut()>);
    let reader = web_sys::FileReader::new().map_err(|e| format!("{e:?}"))?;
    let keep: std::rc::Rc<std::cell::RefCell<Option<Callbacks>>> = Default::default();
    let mut init = {
        let reader = reader.clone();
        let keep = keep.clone();
        move |resolve: js_sys::Function, reject: js_sys::Function| {
            let onload = Closure::once({
                let reader = reader.clone();
                let resolve = resolve.clone();
                let reject = reject.clone();
                move || match reader.result() {
                    Ok(result) => {
                        resolve.call1(&JsValue::NULL, &result).ok();
                    }
                    Err(e) => {
                        reject.call1(&JsValue::NULL, &e).ok();
                    }
                }
            });
            let onerror = Closure::once({
                let reject = reject.clone();
                move || {
                    reject
                        .call1(&JsValue::NULL, &JsValue::from_str("file read failed"))
                        .ok();
                }
            });
            reader.set_onload(Some(onload.as_ref().unchecked_ref()));
            reader.set_onerror(Some(onerror.as_ref().unchecked_ref()));
            *keep.borrow_mut() = Some((onload, onerror));
            if let Err(e) = reader.read_as_array_buffer(&file) {
                reject.call1(&JsValue::NULL, &e).ok();
            }
        }
    };
    let promise = js_sys::Promise::new(&mut init);
    let settled = wasm_bindgen_futures::JsFuture::from(promise).await;
    // 结算即释放：JS 不会再回调，摘掉 reader 引用并 drop 闭包
    reader.set_onload(None);
    reader.set_onerror(None);
    keep.borrow_mut().take();
    let result = settled.map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))?;
    Ok(js_sys::Uint8Array::new(&result).to_vec())
}

/// Web 拖入目录展开：通过 FileSystemEntry（`webkitGetAsEntry`）递归遍历子目录，
/// 收集全部 `File` 对象；无该 API 时返回 `None` 退回 `dt.files()`。
#[cfg(target_arch = "wasm32")]
fn collect_dropped_entries(dt: &web_sys::DataTransfer) -> Option<Vec<wasm_bindgen::JsValue>> {
    let items = js_sys::Reflect::get(dt, &"items".into()).ok()?;
    let len = js_sys::Reflect::get(&items, &"length".into())
        .ok()?
        .as_f64()? as u32;
    let mut entries = Vec::new();
    for i in 0..len {
        let Ok(item) = js_sys::Reflect::get(&items, &wasm_bindgen::JsValue::from(i)) else {
            continue;
        };
        let Ok(func) = js_sys::Reflect::get(&item, &"webkitGetAsEntry".into()) else {
            return None;
        };
        let Ok(func) = func.dyn_into::<js_sys::Function>() else {
            return None;
        };
        if let Ok(entry) = func.call0(&item)
            && !entry.is_null()
            && !entry.is_undefined()
        {
            entries.push(entry);
        }
    }
    (!entries.is_empty()).then_some(entries)
}

#[cfg(target_arch = "wasm32")]
async fn call_entry_callback(
    target: &wasm_bindgen::JsValue,
    method: &str,
) -> Option<wasm_bindgen::JsValue> {
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    let func = js_sys::Reflect::get(target, &JsValue::from_str(method))
        .ok()?
        .dyn_into::<js_sys::Function>()
        .ok()?;
    type EntryCallbacks = (Closure<dyn FnMut(JsValue)>, Closure<dyn FnMut(JsValue)>);
    let keep: std::rc::Rc<std::cell::RefCell<Option<EntryCallbacks>>> = Default::default();
    let mut init = {
        let keep = keep.clone();
        move |resolve: js_sys::Function, reject: js_sys::Function| {
            let ok_cb = Closure::once(move |v: JsValue| {
                let _ = resolve.call1(&JsValue::NULL, &v);
            });
            let reject_cb = reject.clone();
            let err_cb = Closure::once(move |e: JsValue| {
                let _ = reject_cb.call1(&JsValue::NULL, &e);
            });
            let ok_js = ok_cb.as_ref().unchecked_ref::<JsValue>().clone();
            let err_js = err_cb.as_ref().unchecked_ref::<JsValue>().clone();
            *keep.borrow_mut() = Some((ok_cb, err_cb));
            if let Err(e) = func.call2(target, &ok_js, &err_js) {
                let _ = reject.call1(&JsValue::NULL, &e);
            }
        }
    };
    let res = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::new(&mut init)).await;
    keep.borrow_mut().take();
    res.ok()
}

#[cfg(target_arch = "wasm32")]
async fn entry_to_file(entry: &wasm_bindgen::JsValue) -> Option<web_sys::File> {
    call_entry_callback(entry, "file")
        .await?
        .dyn_into::<web_sys::File>()
        .ok()
}

#[cfg(target_arch = "wasm32")]
async fn read_dir_batch(reader: &wasm_bindgen::JsValue) -> Option<js_sys::Array> {
    call_entry_callback(reader, "readEntries")
        .await?
        .dyn_into::<js_sys::Array>()
        .ok()
}

/// 递归读取 `FileSystemEntry` 列表中的全部文件（目录内自动过滤非支持扩展名与隐藏项）。
#[cfg(target_arch = "wasm32")]
async fn flatten_web_entries(initial: Vec<wasm_bindgen::JsValue>) -> Vec<web_sys::File> {
    const MAX_DEPTH: usize = 8;
    const MAX_FILES: usize = 256;
    let mut files = Vec::new();
    let mut stack: Vec<(wasm_bindgen::JsValue, usize, bool)> =
        initial.into_iter().rev().map(|e| (e, 0, false)).collect();
    while let Some((entry, depth, from_dir)) = stack.pop() {
        if files.len() >= MAX_FILES {
            break;
        }
        let is_dir = js_sys::Reflect::get(&entry, &"isDirectory".into())
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let name = js_sys::Reflect::get(&entry, &"name".into())
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        if from_dir && name.starts_with('.') {
            continue;
        }
        if is_dir {
            if depth >= MAX_DEPTH {
                continue;
            }
            let Ok(create_fn) = js_sys::Reflect::get(&entry, &"createReader".into())
                .and_then(|f| f.dyn_into::<js_sys::Function>())
            else {
                continue;
            };
            let Ok(reader) = create_fn.call0(&entry) else {
                continue;
            };
            let mut children = Vec::new();
            loop {
                let Some(batch) = read_dir_batch(&reader).await else {
                    break;
                };
                if batch.length() == 0 {
                    break;
                }
                for item in batch.iter() {
                    children.push(item);
                }
            }
            for child in children.into_iter().rev() {
                stack.push((child, depth + 1, true));
            }
        } else {
            if from_dir {
                let supported = name
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| crate::media::is_supported(ext));
                if !supported {
                    continue;
                }
            }
            if let Some(file) = entry_to_file(&entry).await {
                files.push(file);
            }
        }
    }
    files
}

#[cfg(target_arch = "wasm32")]
fn enqueue_web_file(file: web_sys::File) {
    let name = file.name();
    if file.size() > crate::media::MAX_WEB_INPUT_BYTES as f64 {
        drop_bridge::push_error(drop_bridge::DropError::TooLarge { name });
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        match js_read_file_bytes(file).await {
            Ok(bytes) => {
                log::info!("[drop] read ok: {name} ({}B)", bytes.len());
                drop_bridge::push(name, bytes);
            }
            Err(e) => {
                log::warn!("[drop] read failed: {name}: {e}");
                drop_bridge::push_error(drop_bridge::DropError::ReadFailed { name, error: e });
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
use drop_bridge::{ERRORS, PENDING};

#[component]
pub fn DropZone(children: Element) -> Element {
    let mut dragging = use_signal(|| false);
    let ctx = use_context::<UiState>();
    let locale = use_locale();

    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        // 一次挂载只启动一个排空循环；重渲染不会叠加 200ms 轮询任务。
        let mut ctx = ctx;
        spawn(async move {
            let mut last_seen = 0f64;
            loop {
                crate::timers::sleep(std::time::Duration::from_millis(100)).await;
                let hover = js_sys::Reflect::get(&js_sys::global(), &"_dropHover".into())
                    .ok()
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let fresh = js_sys::Date::now() - hover < 350.0;
                if dragging() != fresh {
                    dragging.set(fresh);
                }
                let pending_now = js_sys::Reflect::get(&js_sys::global(), &"_dropPending".into())
                    .ok()
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                if pending_now == last_seen {
                    continue;
                }
                last_seen = pending_now;
                let batch: Vec<(String, Vec<u8>)> =
                    PENDING.with(|q| std::mem::take(&mut *q.borrow_mut()));
                for (name, data) in batch {
                    log::info!("[drop] queue drain: {name}");
                    ctx.add_file_bytes(name, data);
                }
                let errors: Vec<drop_bridge::DropError> =
                    ERRORS.with(|q| std::mem::take(&mut *q.borrow_mut()));
                if !errors.is_empty() {
                    let loc = ctx.settings.peek().language.resolve();
                    for err in errors {
                        let msg = match err {
                            drop_bridge::DropError::TooLarge { name } => {
                                tr!(loc, "drop_zone.web_file_too_large", name = name)
                            }
                            drop_bridge::DropError::ReadFailed { name, error } => {
                                tr!(
                                    loc,
                                    "drop_zone.web_read_failed",
                                    name = name,
                                    error = error
                                )
                            }
                        };
                        ctx.push_toast(crate::components::toast::ToastKind::Error, msg);
                    }
                }
            }
        });
    });

    #[cfg(target_arch = "wasm32")]
    use_effect(move || {
        let window = match web_sys::window() {
            Some(w) => w,
            None => return,
        };
        // 悬停高亮：dioxus ondragover 同样走异步管线不可靠——原生 dragover 给
        // 全局时间戳打点（仅文件拖拽），排空任务按新鲜度翻转 dragging 信号。
        // 注意：dragover 期间 dataTransfer.files 恒空（规范保护模式，文件仅
        // drop 时刻可见），判断文件拖拽要看 types 是否含 "Files"。
        let hover_cb = wasm_bindgen::closure::Closure::wrap(Box::new(|e: web_sys::DragEvent| {
            let has_files = e
                .data_transfer()
                .and_then(|dt| js_sys::Reflect::get(&dt, &"types".into()).ok())
                .is_some_and(|types| js_sys::Array::from(&types).includes(&"Files".into(), 0));
            if has_files {
                let _ = js_sys::Reflect::set(
                    &js_sys::global(),
                    &"_dropHover".into(),
                    &wasm_bindgen::JsValue::from_f64(js_sys::Date::now()),
                );
            }
        })
            as Box<dyn FnMut(web_sys::DragEvent)>);
        let _ =
            window.add_event_listener_with_callback("dragover", hover_cb.as_ref().unchecked_ref());
        hover_cb.forget();
        let leave_cb = wasm_bindgen::closure::Closure::wrap(Box::new(|e: web_sys::DragEvent| {
            let left_window = js_sys::Reflect::get(&e, &"relatedTarget".into())
                .ok()
                .is_none_or(|v| v.is_null() || v.is_undefined());
            if left_window {
                let _ = js_sys::Reflect::set(
                    &js_sys::global(),
                    &"_dropHover".into(),
                    &wasm_bindgen::JsValue::from_f64(0.0),
                );
            }
        })
            as Box<dyn FnMut(web_sys::DragEvent)>);
        let _ =
            window.add_event_listener_with_callback("dragleave", leave_cb.as_ref().unchecked_ref());
        leave_cb.forget();
        let cb = wasm_bindgen::closure::Closure::wrap(Box::new(move |e: web_sys::DragEvent| {
            e.prevent_default();
            // 清除悬停戳：drop 后覆盖层立即消失（不等 500ms 过期）
            let _ = js_sys::Reflect::set(
                &js_sys::global(),
                &"_dropHover".into(),
                &wasm_bindgen::JsValue::from_f64(0.0),
            );
            let Some(dt) = e.data_transfer() else {
                return;
            };
            if let Some(entries) = collect_dropped_entries(&dt) {
                wasm_bindgen_futures::spawn_local(async move {
                    for file in flatten_web_entries(entries).await {
                        enqueue_web_file(file);
                    }
                });
                return;
            }
            let Some(files) = dt.files() else {
                return;
            };
            for i in 0..files.length() {
                if let Some(file) = files.item(i) {
                    enqueue_web_file(file);
                }
            }
        })
            as Box<dyn FnMut(web_sys::DragEvent)>);
        let _ = window.add_event_listener_with_callback("drop", cb.as_ref().unchecked_ref());
        // 泄漏：全局守卫与应用同生命周期
        cb.forget();
    });

    rsx! {
        div {
            class: "app",
            ondragover: move |evt: Event<DragData>| {
                // 文字选择拖动不带文件（files 由 wry 原生文件拖拽合成），不触发覆盖层
                // web 端高亮由原生 dragover 时间戳 + 排空任务维护，此处仅桌面。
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
                let _ = &evt; // web 端 evt 不用（原生守卫摄取）
                #[cfg(not(target_arch = "wasm32"))]
                dragging.set(false);
                // 与文件选择一致：运行中也允许追加（沿用 iced 订阅语义）
                // web 端摄取由原生 drop 守卫完成（本监听 prevent_default 异步生效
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
