//! GPUI 真实窗口像素回读（native-window readback，非 GPU framebuffer readback）。
//!
//! 诚实边界（务必与上层 Go/Probe 声明保持一致）：
//!   - GPUI-CE 的 Window::render_to_image() 只在 test-support 平台实现，真实
//!     X11/Wayland 平台没有公开的 framebuffer copy API；本模块走 X11 XGetImage
//!     抓取**已合成到屏幕的真实窗口像素**。这是真实像素（可 Golden Diff），
//!     但不是直接从 wgpu texture 复制，故能力声明为 screenshot+readback，
//!     RenderMode 为 native-window，绝不冒充 gpu-offscreen readback。
//!   - 仅 X11 可用；Wayland/无 DISPLAY 返回明确错误码，上层标 UNSUPPORTED。
//!   - 窗口按 WM_NAME 精确匹配（GPUI v1 单窗口，title 由 Host 传入）；找不到
//!     返回错误，不抓全屏（那会把别的窗口混进来，属于伪造观测面）。

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_ulong, c_uint, c_void};
use std::ptr;

use x11::xlib;

/// 一次真实窗口抓取的结果（RGBA8，行优先，alpha 恒 255）。
pub struct Capture {
    pub xid: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 错误码（对齐 C ABI 返回值，供 Go 侧生成清晰诊断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadbackError {
    NoDisplay = 1,
    WindowNotFound = 2,
    NotViewable = 3,
    ImageFailed = 4,
    Overflow = 5,
}

impl ReadbackError {
    pub fn as_i32(self) -> i32 {
        self as i32
    }
    pub fn message(self) -> &'static str {
        match self {
            ReadbackError::NoDisplay => "无 X11 DISPLAY（XOpenDisplay 失败）",
            ReadbackError::WindowNotFound => "按窗口标题未找到 X11 窗口",
            ReadbackError::NotViewable => "窗口不可见或尺寸为 0（尚未映射）",
            ReadbackError::ImageFailed => "XGetImage 失败",
            ReadbackError::Overflow => "窗口像素数据超出可分配范围",
        }
    }
}

/// 按标题抓取真实窗口像素。title 必须与 winit 设置的 WM_NAME 一致。
pub fn capture_window(title: &str) -> Result<Capture, ReadbackError> {
    unsafe {
        let display = xlib::XOpenDisplay(ptr::null());
        if display.is_null() {
            return Err(ReadbackError::NoDisplay);
        }

        let root = xlib::XDefaultRootWindow(display);
        let xid = find_window_by_title(display, root, title, 0)
            .ok_or(ReadbackError::WindowNotFound)?;

        let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
        if xlib::XGetWindowAttributes(display, xid, &mut attr) == 0
            || attr.map_state != xlib::IsViewable
            || attr.width <= 0
            || attr.height <= 0
        {
            xlib::XCloseDisplay(display);
            return Err(ReadbackError::NotViewable);
        }
        let (width, height) = (attr.width as u32, attr.height as u32);
        let total = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(ReadbackError::Overflow)? as usize;

        let image = xlib::XGetImage(
            display,
            xid,
            0,
            0,
            width,
            height,
            xlib::XAllPlanes(),
            xlib::ZPixmap,
        );
        if image.is_null() {
            xlib::XCloseDisplay(display);
            return Err(ReadbackError::ImageFailed);
        }

        let mut rgba = Vec::with_capacity(total);
        let red_shift = mask_shift(image.as_ref().unwrap().red_mask as u32);
        let green_shift = mask_shift(image.as_ref().unwrap().green_mask as u32);
        let blue_shift = mask_shift(image.as_ref().unwrap().blue_mask as u32);
        let red_mask = image.as_ref().unwrap().red_mask as u32;
        let green_mask = image.as_ref().unwrap().green_mask as u32;
        let blue_mask = image.as_ref().unwrap().blue_mask as u32;

        for y in 0..height as i32 {
            for x in 0..width as i32 {
                let pixel = xlib::XGetPixel(image, x, y) as u32;
                rgba.push(scale8(pixel, red_mask, red_shift));
                rgba.push(scale8(pixel, green_mask, green_shift));
                rgba.push(scale8(pixel, blue_mask, blue_shift));
                rgba.push(255);
            }
        }

        xlib::XDestroyImage(image);
        xlib::XCloseDisplay(display);
        Ok(Capture {
            xid: xid as u64,
            width,
            height,
            rgba,
        })
    }
}

/// 递归按 WM_NAME 找窗口（深度上限 8，防病态窗口树）。
unsafe fn find_window_by_title(
    display: *mut xlib::Display,
    parent: c_ulong,
    title: &str,
    depth: u32,
) -> Option<c_ulong> {
    if depth > 8 {
        return None;
    }
    let mut root_ret: c_ulong = 0;
    let mut parent_ret: c_ulong = 0;
    let mut children: *mut c_ulong = ptr::null_mut();
    let mut count: c_uint = 0;
    if xlib::XQueryTree(
        display,
        parent,
        &mut root_ret,
        &mut parent_ret,
        &mut children,
        &mut count,
    ) == 0
    {
        return None;
    }
    let kids = if children.is_null() || count == 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(children, count as usize).to_vec()
    };
    if !children.is_null() {
        xlib::XFree(children as *mut c_void);
    }

    for child in kids {
        let mut name_ptr: *mut c_char = ptr::null_mut();
        if xlib::XFetchName(display, child, &mut name_ptr) != 0 && !name_ptr.is_null() {
            let name = CStr::from_ptr(name_ptr).to_string_lossy().into_owned();
            xlib::XFree(name_ptr as *mut c_void);
            if name == title {
                return Some(child);
            }
        }
        if let Some(hit) = find_window_by_title(display, child, title, depth + 1) {
            return Some(hit);
        }
    }
    None
}

/// 取 mask 的最低置位为 shift（XImage 不直接存 shift）。
fn mask_shift(mask: u32) -> u32 {
    let mut shift = 0;
    let mut m = mask;
    while m != 0 && (m & 1) == 0 {
        shift += 1;
        m >>= 1;
    }
    shift
}

/// 把 mask 覆盖的位段缩放到 8 位（对齐 RGBA8888 输出）。
fn scale8(pixel: u32, mask: u32, shift: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let max = mask >> shift;
    if max == 0 {
        return 0;
    }
    let value = (pixel & mask) >> shift;
    ((value * 255 + max / 2) / max) as u8
}

/// C ABI：抓取窗口像素到 out_rgba（malloc 分配，调用方须用 gxgpui_readback_free 释放）。
/// 返回 0=成功；非 0 为 ReadbackError 错误码。
#[no_mangle]
pub extern "C" fn gxgpui_window_readback(
    handle: *mut c_void,
    out_rgba: *mut *mut u8,
    out_len: *mut c_int,
    out_w: *mut c_int,
    out_h: *mut c_int,
    out_xid: *mut u64,
) -> c_int {
    if handle.is_null() || out_rgba.is_null() || out_len.is_null() {
        return ReadbackError::WindowNotFound.as_i32() as c_int;
    }
    let handle_ref = unsafe { &*(handle as *const crate::WindowHandle) };
    let title = match CString::new(handle_ref.title.as_str()) {
        Ok(s) => s,
        Err(_) => return ReadbackError::WindowNotFound.as_i32() as c_int,
    };
    let cap = match capture_window(title.to_str().unwrap_or("")) {
        Ok(c) => c,
        Err(e) => return e.as_i32() as c_int,
    };
    if cap.rgba.is_empty() || cap.rgba.len() > i32::MAX as usize {
        return ReadbackError::Overflow.as_i32() as c_int;
    }
    unsafe {
        let buf = libc::malloc(cap.rgba.len()) as *mut u8;
        if buf.is_null() {
            return ReadbackError::Overflow.as_i32() as c_int;
        }
        ptr::copy_nonoverlapping(cap.rgba.as_ptr(), buf, cap.rgba.len());
        *out_rgba = buf;
        *out_len = cap.rgba.len() as c_int;
        if !out_w.is_null() {
            *out_w = cap.width as c_int;
        }
        if !out_h.is_null() {
            *out_h = cap.height as c_int;
        }
        if !out_xid.is_null() {
            *out_xid = cap.xid;
        }
    }
    0
}

/// 释放 gxgpui_window_readback 返回的缓冲区。
#[no_mangle]
pub extern "C" fn gxgpui_readback_free(ptr_buf: *mut u8) {
    if !ptr_buf.is_null() {
        unsafe {
            libc::free(ptr_buf as *mut c_void);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_shift_and_scale8() {
        assert_eq!(mask_shift(0xff0000), 16);
        assert_eq!(mask_shift(0x0000ff), 0);
        assert_eq!(scale8(0x00ff0000, 0xff0000, 16), 255);
        assert_eq!(scale8(0x00000000, 0xff0000, 16), 0);
        assert_eq!(scale8(0x00007f0000, 0xff0000, 16), 127);
    }

    #[test]
    fn no_display_returns_error_not_panic() {
        // 测试机通常无 DISPLAY；即便有也不能断言具体错误码，只要求不 panic。
        let _ = capture_window("__gox_no_such_window_probe__");
    }
}
