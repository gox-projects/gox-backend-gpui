//! GPUI 事件回传：GPUI 节点事件 → C ABI 回调（对齐 gox-backend/rust 的
//! InputEvent JSON 协议，Go Host 侧零改动）。

use std::ffi::CString;
use std::sync::Mutex;

pub type EventCallback = extern "C" fn(ctx: *mut std::os::raw::c_void, json: *const std::os::raw::c_char);

/// 事件回调槽：window_create 时写入（ctx 存 usize 使其满足 Send）。
static EVENT_SINK: Mutex<Option<(EventCallback, usize)>> = Mutex::new(None);

pub fn set_event_sink(cb: EventCallback, ctx: *mut std::os::raw::c_void) {
    *EVENT_SINK.lock().unwrap() = Some((cb, ctx as usize));
}

/// 回传事件 JSON（协议字段与 rust 后端 InputEvent::to_json 一致：
/// kind / node_id / event / text / x / y / mods）。
pub fn fire_event(kind: &str, node_id: &str, event: &str, x: f32, y: f32) {
    let sink = EVENT_SINK.lock().unwrap().clone();
    let Some((cb, ctx)) = sink else { return };
    let obj = serde_json::json!({
        "kind": kind,
        "node_id": node_id,
        "event": event,
        "text": "",
        "x": x,
        "y": y,
        "mods": "",
    });
    let c = match CString::new(obj.to_string()) {
        Ok(c) => c,
        Err(_) => return,
    };
    cb(ctx as *mut _, c.as_ptr());
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn test_cb(_ctx: *mut std::os::raw::c_void, json: *const std::os::raw::c_char) {
        unsafe {
            let s = std::ffi::CStr::from_ptr(json).to_string_lossy().to_string();
            std::env::set_var("GPUI_TEST_LAST_EVENT", s);
        }
    }

    #[test]
    fn fire_event_json_protocol_fields() {
        set_event_sink(test_cb, std::ptr::null_mut());
        fire_event("click", "42", "onclick", 12.5, 8.0);
        let v: serde_json::Value =
            serde_json::from_str(&std::env::var("GPUI_TEST_LAST_EVENT").unwrap()).unwrap();
        assert_eq!(v["kind"], "click");
        assert_eq!(v["node_id"], "42");
        assert_eq!(v["event"], "onclick");
        assert_eq!(v["x"], 12.5);
        assert_eq!(v["y"], 8.0);
        assert_eq!(v["mods"], "");
    }
}
