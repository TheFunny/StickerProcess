//! Web 端整窗文件/文件夹拖放桥接（wasm32 专属）。
//!
//! 职责：
//! - 注册一次性的 `window` 原生 `dragover` / `dragleave` / `drop` 监听；
//! - 通过 `FileSystemEntry`（`webkitGetAsEntry`）递归展开拖入文件夹；
//! - 通过 `FileReader` 异步读取文件字节；
//! - 经 `tokio::sync::mpsc::UnboundedSender<DropEvent>` 推送给 Dioxus 任务消费，
//!   避免在原生 JS 闭包 / `spawn_local` 上下文直接写 Signal 导致调度死锁，同时消除空闲轮询。

use std::cell::{Cell, RefCell};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;

pub enum DropEvent {
    Hover(bool),
    File { name: String, data: Vec<u8> },
    TooLarge { name: String },
    ReadFailed { name: String, error: String },
}

thread_local! {
    static SENDER: RefCell<Option<UnboundedSender<DropEvent>>> = const { RefCell::new(None) };
    static INSTALLED: Cell<bool> = const { Cell::new(false) };
    static LAST_HOVER_SENT_MS: Cell<f64> = const { Cell::new(0.0) };
}

fn emit(event: DropEvent) {
    SENDER.with(|slot| {
        if let Some(tx) = slot.borrow().as_ref() {
            let _ = tx.send(event);
        }
    });
}

/// 订阅原生拖放事件流；窗口监听幂等安装一次，重挂载时仅替换接收通道。
pub fn subscribe() -> UnboundedReceiver<DropEvent> {
    let (tx, rx) = unbounded_channel();
    SENDER.with(|slot| {
        *slot.borrow_mut() = Some(tx);
    });
    ensure_window_listeners();
    rx
}

fn ensure_window_listeners() {
    let already = INSTALLED.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if already {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };

    // 悬停高亮：dragover 期间 dataTransfer.files 恒空（规范保护模式），须看 types 是否含 "Files"。
    // 节流到 ~100ms 一次避免 dragover 高频刷爆事件通道。
    let hover_cb = Closure::wrap(Box::new(|e: web_sys::DragEvent| {
        let has_files = e
            .data_transfer()
            .and_then(|dt| js_sys::Reflect::get(&dt, &"types".into()).ok())
            .is_some_and(|types| js_sys::Array::from(&types).includes(&"Files".into(), 0));
        if has_files {
            let now = js_sys::Date::now();
            let should_send = LAST_HOVER_SENT_MS.with(|last| {
                if now - last.get() >= 100.0 {
                    last.set(now);
                    true
                } else {
                    false
                }
            });
            if should_send {
                emit(DropEvent::Hover(true));
            }
        }
    }) as Box<dyn FnMut(web_sys::DragEvent)>);
    let _ = window.add_event_listener_with_callback("dragover", hover_cb.as_ref().unchecked_ref());
    hover_cb.forget();

    let leave_cb = Closure::wrap(Box::new(|e: web_sys::DragEvent| {
        let left_window = js_sys::Reflect::get(&e, &"relatedTarget".into())
            .ok()
            .is_none_or(|v| v.is_null() || v.is_undefined());
        if left_window {
            LAST_HOVER_SENT_MS.with(|last| last.set(0.0));
            emit(DropEvent::Hover(false));
        }
    }) as Box<dyn FnMut(web_sys::DragEvent)>);
    let _ = window.add_event_listener_with_callback("dragleave", leave_cb.as_ref().unchecked_ref());
    leave_cb.forget();

    let drop_cb = Closure::wrap(Box::new(|e: web_sys::DragEvent| {
        e.prevent_default();
        LAST_HOVER_SENT_MS.with(|last| last.set(0.0));
        emit(DropEvent::Hover(false));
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
    }) as Box<dyn FnMut(web_sys::DragEvent)>);
    let _ = window.add_event_listener_with_callback("drop", drop_cb.as_ref().unchecked_ref());
    // 泄漏：全局窗口守卫与应用同生命周期（已由 INSTALLED 保证仅安装一次）
    drop_cb.forget();
}

/// FileReader 异步读取文件字节（绕开 dioxus FileData，直接走 web-sys）。
/// 回调闭包由 `keep` 持有到 Promise 结算，结算后摘掉 reader 回调并 drop 闭包。
async fn js_read_file_bytes(file: web_sys::File) -> Result<Vec<u8>, String> {
    type Callbacks = (Closure<dyn FnMut()>, Closure<dyn FnMut()>);
    let reader = web_sys::FileReader::new().map_err(|e| format!("{e:?}"))?;
    let keep: std::rc::Rc<RefCell<Option<Callbacks>>> = Default::default();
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
    reader.set_onload(None);
    reader.set_onerror(None);
    keep.borrow_mut().take();
    let result = settled.map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))?;
    Ok(js_sys::Uint8Array::new(&result).to_vec())
}

/// Web 拖入目录展开：通过 FileSystemEntry（`webkitGetAsEntry`）递归遍历子目录，
/// 收集全部 `File` 对象；无该 API 时返回 `None` 退回 `dt.files()`。
fn collect_dropped_entries(dt: &web_sys::DataTransfer) -> Option<Vec<JsValue>> {
    let items = js_sys::Reflect::get(dt, &"items".into()).ok()?;
    let len = js_sys::Reflect::get(&items, &"length".into())
        .ok()?
        .as_f64()? as u32;
    let mut entries = Vec::new();
    for i in 0..len {
        let Ok(item) = js_sys::Reflect::get(&items, &JsValue::from(i)) else {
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

async fn call_entry_callback(target: &JsValue, method: &str) -> Option<JsValue> {
    let func = js_sys::Reflect::get(target, &JsValue::from_str(method))
        .ok()?
        .dyn_into::<js_sys::Function>()
        .ok()?;
    type EntryCallbacks = (Closure<dyn FnMut(JsValue)>, Closure<dyn FnMut(JsValue)>);
    let keep: std::rc::Rc<RefCell<Option<EntryCallbacks>>> = Default::default();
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

async fn entry_to_file(entry: &JsValue) -> Option<web_sys::File> {
    call_entry_callback(entry, "file")
        .await?
        .dyn_into::<web_sys::File>()
        .ok()
}

async fn read_dir_batch(reader: &JsValue) -> Option<js_sys::Array> {
    call_entry_callback(reader, "readEntries")
        .await?
        .dyn_into::<js_sys::Array>()
        .ok()
}

/// 递归读取 `FileSystemEntry` 列表中的全部文件（目录内自动过滤非支持扩展名与隐藏项）。
async fn flatten_web_entries(initial: Vec<JsValue>) -> Vec<web_sys::File> {
    const MAX_DEPTH: usize = 8;
    const MAX_FILES: usize = 256;
    let mut files = Vec::new();
    let mut stack: Vec<(JsValue, usize, bool)> =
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

fn enqueue_web_file(file: web_sys::File) {
    let name = file.name();
    if file.size() > crate::media::MAX_WEB_INPUT_BYTES as f64 {
        emit(DropEvent::TooLarge { name });
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        match js_read_file_bytes(file).await {
            Ok(bytes) => {
                log::info!("[drop] read ok: {name} ({}B)", bytes.len());
                emit(DropEvent::File { name, data: bytes });
            }
            Err(e) => {
                log::warn!("[drop] read failed: {name}: {e}");
                emit(DropEvent::ReadFailed { name, error: e });
            }
        }
    });
}
