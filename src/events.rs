//! GPUI 事件回传：GPUI 节点/窗口事件 → C ABI 回调（对齐 gox-backend/rust 的
//! InputEvent JSON 协议，Go Host 侧零改动）。
//!
//! 协议字段（与 protocol::InputEvent 对齐）：kind / node_id / event / text /
//! x / y / mods / width / height。resize 用 width/height 承载新视口；
//! key 的名字走 text（winit Debug 风格），phase（down/repeat）走 event。

use std::ffi::CString;
use std::sync::Mutex;

pub type EventCallback =
    extern "C" fn(ctx: *mut std::os::raw::c_void, json: *const std::os::raw::c_char);

/// 事件回调槽：window_create 时写入（ctx 存 usize 使其满足 Send）。
static EVENT_SINK: Mutex<Option<(EventCallback, usize)>> = Mutex::new(None);

pub fn set_event_sink(cb: EventCallback, ctx: *mut std::os::raw::c_void) {
    *EVENT_SINK.lock().unwrap() = Some((cb, ctx as usize));
}

/// 回传事件 JSON（全量变体：resize 等需要 width/height 的事件走这里）。
pub fn fire_event_full(
    kind: &str,
    node_id: &str,
    event: &str,
    text: &str,
    x: f32,
    y: f32,
    mods: &str,
    width: f32,
    height: f32,
) {
    let sink = EVENT_SINK.lock().unwrap().clone();
    let Some((cb, ctx)) = sink else { return };
    let obj = serde_json::json!({
        "kind": kind,
        "node_id": node_id,
        "event": event,
        "text": text,
        "x": x,
        "y": y,
        "mods": mods,
        "width": width,
        "height": height,
    });
    let c = match CString::new(obj.to_string()) {
        Ok(c) => c,
        Err(_) => return,
    };
    cb(ctx as *mut _, c.as_ptr());
}

/// 无 text/mods/尺寸事件的便捷入口（click 等；保持 v1 签名不变）。
pub fn fire_event(kind: &str, node_id: &str, event: &str, x: f32, y: f32) {
    fire_event_full(kind, node_id, event, "", x, y, "", 0.0, 0.0);
}

/// 动画/过渡合成事件回投（onTransitionStart/End、onAnimationStart/End）。
/// 字段与 rust 后端 protocol::InputEvent 的 animation/transition 构造器对齐：
/// kind="transition"/"animation"，event=JSX 原生事件名，text 放 animation 名或
/// property 名的兜底，并携带 animation_name/property_name/elapsed_time/pseudo_element。
/// Go 侧 InputEvent（window.go/event.go）已按这些 snake_case 键反序列化。
pub fn fire_anim_event(
    kind: &str,
    node_id: &str,
    event: &str,
    animation_name: &str,
    property_name: &str,
    elapsed: f32,
    pseudo: &str,
) {
    let sink = EVENT_SINK.lock().unwrap().clone();
    let Some((cb, ctx)) = sink else { return };
    let obj = serde_json::json!({
        "kind": kind,
        "node_id": node_id,
        "event": event,
        "text": if animation_name.is_empty() { property_name } else { animation_name },
        "x": 0.0,
        "y": 0.0,
        "mods": "",
        "width": 0.0,
        "height": 0.0,
        "animation_name": animation_name,
        "property_name": property_name,
        "elapsed_time": elapsed,
        "pseudo_element": pseudo,
    });
    let c = match CString::new(obj.to_string()) {
        Ok(c) => c,
        Err(_) => return,
    };
    cb(ctx as *mut _, c.as_ptr());
}

/// 手势信号回投（onLongPress / onSwipe）。协议与 rust 后端
/// protocol::InputEvent 的 fire_gesture_signals 对齐：kind=click、
/// event=onLongPress/onSwipe、value=方向描述（swipe）、x/y 为指针位置。
/// Go 侧 inputEvent.value 字段早已支持，派发助手按 event 名路由到节点 handler。
pub fn fire_gesture_event(
    node_id: &str,
    event: &str,
    value: &str,
    x: f32,
    y: f32,
) {
    let sink = EVENT_SINK.lock().unwrap().clone();
    let Some((cb, ctx)) = sink else { return };
    let obj = serde_json::json!({
        "kind": "click",
        "node_id": node_id,
        "event": event,
        "text": "",
        "x": x,
        "y": y,
        "mods": "",
        "value": value,
        "width": 0.0,
        "height": 0.0,
    });
    if let Ok(c) = CString::new(obj.to_string()) {
        cb(ctx as *mut _, c.as_ptr());
    }
}

/// UTF-8 字节偏移 → UTF-16 code unit 偏移。
/// 官方 gpui 0.3.0 未导出该函数（GPUI-CE 有），故在此内联等价实现，供
/// EntityInputHandler::selected_text_range 回读 IME 文本长度使用。
/// 超出末尾的偏移返回文本 UTF-16 全长；落在字符中部按 "该字符之前" 计。
pub fn utf8_to_utf16_offset(text: &str, utf8_offset: usize) -> usize {
    text.char_indices()
        .take_while(|(offset, _)| *offset < utf8_offset)
        .map(|(_, character)| character.len_utf16())
        .sum()
}

/// GPUI Keystroke.key → winit Debug 风格名（对齐 rust 后端 key_name 口径，
/// Go 翻译层按这些名字消费方向键/导航键；字符键原样透传）。
pub fn key_name(gpui_key: &str) -> String {
    match gpui_key {
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "enter" => "Enter",
        "escape" => "Escape",
        "backspace" => "Backspace",
        "tab" => "Tab",
        "delete" => "Delete",
        "space" => "Space",
        other => other,
    }
    .to_string()
}

/// GPUI Modifiers → 固定顺序串 "ctrl+shift+alt+super"（翻译层按 contains 判断）。
pub fn mods_str(m: gpui::Modifiers) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if m.control {
        parts.push("ctrl");
    }
    if m.shift {
        parts.push("shift");
    }
    if m.alt {
        parts.push("alt");
    }
    if m.platform {
        parts.push("super");
    }
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 进程内捕获槽（env var 会被并行测试互相污染，测试间共享进程环境）。
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    extern "C" fn test_cb(_ctx: *mut std::os::raw::c_void, json: *const std::os::raw::c_char) {
        let s = unsafe { std::ffi::CStr::from_ptr(json) }
            .to_string_lossy()
            .to_string();
        *LAST.lock().unwrap() = s;
    }

    fn last_event() -> serde_json::Value {
        serde_json::from_str(&LAST.lock().unwrap().clone()).unwrap()
    }

    // 并行测试各用独立捕获槽 + 全局 sink 互斥（EVENT_SINK 是单槽全局）。
    static SINK_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static LAST_CLICK: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    static LAST_RESIZE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    extern "C" fn click_cb(_ctx: *mut std::os::raw::c_void, json: *const std::os::raw::c_char) {
        let s = unsafe { std::ffi::CStr::from_ptr(json) }
            .to_string_lossy()
            .to_string();
        *LAST_CLICK.lock().unwrap() = s;
    }

    extern "C" fn resize_cb(_ctx: *mut std::os::raw::c_void, json: *const std::os::raw::c_char) {
        let s = unsafe { std::ffi::CStr::from_ptr(json) }
            .to_string_lossy()
            .to_string();
        *LAST_RESIZE.lock().unwrap() = s;
    }

    #[test]
    fn fire_event_json_protocol_fields() {
        let _g = SINK_GUARD.lock().unwrap();
        set_event_sink(click_cb, std::ptr::null_mut());
        fire_event("click", "42", "onclick", 12.5, 8.0);
        let v: serde_json::Value =
            serde_json::from_str(&LAST_CLICK.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "click");
        assert_eq!(v["node_id"], "42");
        assert_eq!(v["event"], "onclick");
        assert_eq!(v["x"], 12.5);
        assert_eq!(v["y"], 8.0);
        assert_eq!(v["mods"], "");
    }

    #[test]
    fn utf8_to_utf16_offset_handles_multibyte() {
        // ASCII 一一对应；emoji 4 字节 = 2 code unit；中文 3 字节 = 1 code unit。
        assert_eq!(utf8_to_utf16_offset("ABC", 3), 3);
        // "A😀B"：UTF-8 长 6，UTF-16 长 4（A=1 + 😀=2 + B=1）。
        assert_eq!(utf8_to_utf16_offset("A😀B", 6), 4); // 整串 UTF-16 长度
        assert_eq!(utf8_to_utf16_offset("A😀B", 1), 1); // 落在 emoji 之前
        assert_eq!(utf8_to_utf16_offset("A😀B", 2), 3); // 偏移落在 emoji 内部，计到该字符结束（A+😀=1+2）
        assert_eq!(utf8_to_utf16_offset("中文", 6), 2);
        assert_eq!(utf8_to_utf16_offset("A😀B", 100), 4); // 超出末尾返回全长
    }

    #[test]
    fn key_name_maps_navigation_keys() {
        assert_eq!(key_name("left"), "ArrowLeft");
        assert_eq!(key_name("up"), "ArrowUp");
        assert_eq!(key_name("home"), "Home");
        assert_eq!(key_name("enter"), "Enter");
        assert_eq!(key_name("backspace"), "Backspace");
        assert_eq!(key_name("pageup"), "PageUp");
        // 字符键原样透传。
        assert_eq!(key_name("s"), "s");
        assert_eq!(key_name("A"), "A");
    }

    #[test]
    fn mods_str_fixed_order() {
        let m = gpui::Modifiers {
            control: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(mods_str(m), "ctrl+shift");
        let none = gpui::Modifiers::default();
        assert_eq!(mods_str(none), "");
        let all = gpui::Modifiers {
            control: true,
            shift: true,
            alt: true,
            platform: true,
            function: false,
        };
        assert_eq!(mods_str(all), "ctrl+shift+alt+super");
    }

    #[test]
    fn full_event_carries_width_height() {
        let _g = SINK_GUARD.lock().unwrap();
        set_event_sink(resize_cb, std::ptr::null_mut());
        fire_event_full("resize", "", "onResize", "", 0.0, 0.0, "", 1024.0, 768.0);
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "resize");
        assert_eq!(v["event"], "onResize");
        assert_eq!(v["width"], 1024.0);
        assert_eq!(v["height"], 768.0);
    }

    #[test]
    fn ime_commit_event_carries_utf8_text() {
        // IME 上屏的中文经 text 字段原样回传（Go 侧 ime_commit → InputChar 拼接）。
        let _g = SINK_GUARD.lock().unwrap();
        set_event_sink(resize_cb, std::ptr::null_mut());
        fire_event_full("ime_commit", "", "onInput", "中文", 0.0, 0.0, "", 0.0, 0.0);
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "ime_commit");
        assert_eq!(v["text"], "中文");
        assert_eq!(v["event"], "onInput");
    }

    #[test]
    fn ime_preedit_event_carries_utf8_text() {
        let _g = SINK_GUARD.lock().unwrap();
        set_event_sink(resize_cb, std::ptr::null_mut());
        fire_event_full("ime_preedit", "", "onInput", "zhong", 0.0, 0.0, "", 0.0, 0.0);
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "ime_preedit");
        assert_eq!(v["text"], "zhong");
    }

    #[test]
    fn gesture_event_carries_direction_value() {
        let _g = SINK_GUARD.lock().unwrap();
        set_event_sink(resize_cb, std::ptr::null_mut());
        fire_gesture_event("list", "onSwipe", "left:-60.0,2.0", 40.0, 102.0);
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "click");
        assert_eq!(v["node_id"], "list");
        assert_eq!(v["event"], "onSwipe");
        assert_eq!(v["value"], "left:-60.0,2.0");
        assert_eq!(v["x"], 40.0);

        fire_gesture_event("cell", "onLongPress", "", 10.0, 20.0);
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["event"], "onLongPress");
        assert_eq!(v["value"], "");
    }

    #[test]
    fn anim_event_carries_full_protocol_fields() {
        let _g = SINK_GUARD.lock().unwrap();
        set_event_sink(resize_cb, std::ptr::null_mut());
        fire_anim_event("transition", "42", "onTransitionEnd", "", "opacity", 0.16, "");
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "transition");
        assert_eq!(v["node_id"], "42");
        assert_eq!(v["event"], "onTransitionEnd");
        assert_eq!(v["property_name"], "opacity");
        assert!((v["elapsed_time"].as_f64().unwrap() - 0.16).abs() < 0.001);
        assert_eq!(v["text"], "opacity"); // property 兜底到 text

        fire_anim_event("animation", "7", "onAnimationEnd", "fade", "", 1.5, "::before");
        let v: serde_json::Value =
            serde_json::from_str(&LAST_RESIZE.lock().unwrap().clone()).unwrap();
        assert_eq!(v["kind"], "animation");
        assert_eq!(v["animation_name"], "fade");
        assert_eq!(v["pseudo_element"], "::before");
        assert_eq!(v["text"], "fade"); // animation 名兜底到 text
    }
}
