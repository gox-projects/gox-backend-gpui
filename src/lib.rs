//! GoX GPUI 后端：用 Zed 官方 GPUI（crates.io `gpui` 0.3.0）渲染 GoX 的增量 GRX 帧。
//!
//! 与 gox-backend（wgpu）/ skia 后端并列的第三种 GPU 后端。增量模式契合点：
//! Host 侧协议（C ABI + GRX 帧）不变，后端把镜像树作为 GPUI Entity，
//! delta → patch → notify，GPUI 保留模式自己 diff 并重绘。
//!
//! C ABI（gxgpui_* 前缀，与 gox-backend/rust 的 gx_window_* 平行）：
//! - gxgpui_available() -> 1/0
//! - gxgpui_window_create(title, w, h, cb, ctx) -> handle
//! - gxgpui_window_draw(handle, buf, len) -> 0/错误码
//! - gxgpui_window_close(handle)

pub mod animation;
pub mod binprotocol;
pub mod canvas;
pub mod canvas_bitmap;
pub mod delta;
pub mod events;
pub mod frame;
pub mod gesture;
pub mod gpui_app;
pub mod image;
pub mod mirror;
pub mod readback;
pub mod scroll_physics;
pub mod scrollbar;
pub mod spring;
pub mod sticky;

use futures::channel::mpsc;
use gpui::Size;
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;

/// 应用线程通道（进程级单例：GPUI Application 每进程一次）。
static APP_TX: OnceLock<mpsc::UnboundedSender<gpui_app::FrameMsg>> = OnceLock::new();

/// 窗口句柄（v1 单窗口）。保存标题供 native-window 像素回读按 WM_NAME 定位窗口。
pub struct WindowHandle {
    pub title: String,
}

/// GPUI 编译进本 .so 即视为可用（真实窗口需要显示器，离屏不支持）。
#[no_mangle]
pub extern "C" fn gxgpui_available() -> c_int {
    1
}

/// 创建窗口并启动 GPUI 应用线程（首窗调用；后续 create 复用同一 App）。
#[no_mangle]
pub extern "C" fn gxgpui_window_create(
    title: *const c_char,
    w: c_int,
    h: c_int,
    cb: events::EventCallback,
    ctx: *mut std::os::raw::c_void,
) -> *mut std::os::raw::c_void {
    if title.is_null() || w <= 0 || h <= 0 {
        return std::ptr::null_mut();
    }
    let title = unsafe { std::ffi::CStr::from_ptr(title) }
        .to_string_lossy()
        .to_string();
    events::set_event_sink(cb, ctx);

    // 标题需在 app 线程（run_app 拥有）与窗口句柄（readback 按 WM_NAME 定位）各持一份。
    let app_title = title.clone();
    APP_TX.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded::<gpui_app::FrameMsg>();
        std::thread::Builder::new()
            .name("gx-gpui-app".into())
            .spawn(move || {
                gpui_app::run_app(app_title, Size::new(w as f32, h as f32), rx);
            })
            .expect("spawn gx-gpui-app thread");
        tx
    });
    Box::into_raw(Box::new(WindowHandle { title })) as *mut std::os::raw::c_void
}

/// 传入一帧（全量 GRX1/GRX3）。拷贝后经 channel 投递给 GPUI 应用线程。
/// 返回 0=ok，1=参数错，2=通道关闭。
#[no_mangle]
pub extern "C" fn gxgpui_window_draw(
    handle: *mut std::os::raw::c_void,
    buf: *const u8,
    len: c_int,
) -> c_int {
    if handle.is_null() || buf.is_null() || len <= 0 {
        return 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf, len as usize) };
    let Some(tx) = APP_TX.get() else {
        return 2;
    };
    if tx
        .unbounded_send(gpui_app::FrameMsg::Frame(slice.to_vec()))
        .is_err()
    {
        return 2;
    }
    0
}

/// 关闭窗口：投递 Shutdown 并释放句柄。
#[no_mangle]
pub extern "C" fn gxgpui_window_close(handle: *mut std::os::raw::c_void) {
    if handle.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(handle as *mut WindowHandle) });
    if let Some(tx) = APP_TX.get() {
        let _ = tx.unbounded_send(gpui_app::FrameMsg::Shutdown);
    }
}
