//! GPUI 应用层：单窗口 + 镜像 Entity + 场景树→GPUI 元素映射。
//!
//! 集成模型（GPUI 拥有事件循环，与 wgpu 后端的被动驱动模式不同）：
//!   Go Host ──gxgpui_window_draw(bytes)──▶ futures channel
//!     ──▶ GPUI App 内 spawn 的 async 任务消费
//!     ──▶ Mirror Entity patch（apply_frame）
//!     ──▶ cx.notify() ──▶ GPUI 保留模式 diff 元素树并重绘脏部分
//! Go Host 侧协议（GRX 全量帧 + C ABI）不变。

use crate::frame::Mirror;
use crate::mirror::{parse_hex_color, SceneNode};
use crate::binprotocol::NodeType;
use futures::{channel::mpsc, StreamExt};
use gpui::{
    div, px, rgb, AnyElement, App, AppContext, AsyncApp, Bounds, ClickEvent, Context, ElementId,
    Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    Size, StatefulInteractiveElement, Styled, TitlebarOptions, Window, WindowBounds, WindowOptions,
};

/// 应用线程消息。
pub enum FrameMsg {
    Frame(Vec<u8>),
    Shutdown,
}

/// 根视图：只持镜像 Entity。GPUI 在每帧回调 render，读取镜像树映射成元素。
pub struct FrameView {
    mirror: Entity<Mirror>,
    /// resize 订阅保活（observe_window_bounds 返回的 Subscription 被丢弃即停）。
    _resize_sub: Option<gpui::Subscription>,
}

impl Render for FrameView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 窗口级 pointer_move / key 监听：paint 期注册（GPUI 每帧清空重注册），
        // 事件 JSON 协议与 rust 后端一致（Go Host 翻译层零改动）。
        window.on_mouse_event(|ev: &gpui::MouseMoveEvent, _phase, _window, _app| {
            crate::events::fire_event(
                "pointer_move",
                "",
                "",
                f32::from(ev.position.x),
                f32::from(ev.position.y),
            );
        });
        window.on_key_event(|ev: &gpui::KeyDownEvent, _phase, _window, _app| {
            let k = &ev.keystroke;
            crate::events::fire_event_full(
                "key",
                "",
                if ev.is_held { "repeat" } else { "down" },
                &crate::events::key_name(&k.key),
                0.0,
                0.0,
                &crate::events::mods_str(k.modifiers),
                0.0,
                0.0,
            );
        });

        let tree = self.mirror.read(cx).root.clone();
        match tree {
            Some(root) => render_node(&root, cx),
            None => div().size_full().bg(rgb(0x101014)).into_any_element(),
        }
    }
}

/// 场景树 → GPUI 元素映射（v1 子集：div 布局/背景/圆角/内边距/gap/flex 对齐
/// + 文本 + click 事件）。未识别属性静默忽略，跟随 GoX 其余后端的容错口径。
fn render_node(n: &SceneNode, cx: &mut Context<FrameView>) -> AnyElement {
    if n.typ == NodeType::Text {
        let mut el = div()
            .text_size(px(n.px("font-size").unwrap_or(14.0)))
            .text_color(rgb(parse_hex_color(n.prop("color").unwrap_or("#ffffff"))));
        if let Some(w) = n.weight_prop() {
            el = el.font_weight(if w >= 600.0 { FontWeight::BOLD } else { FontWeight::NORMAL });
        }
        if !n.text.is_empty() {
            el = el.child(n.text.clone());
        }
        return el.into_any_element();
    }

    let mut el = div().flex().flex_direction(flex_direction(n));
    if let Some(w) = n.px("width") {
        el = el.w(px(w));
    }
    if let Some(h) = n.px("height") {
        el = el.h(px(h));
    }
    if let Some(bg) = n.prop("bg").or(n.prop("background-color")) {
        el = el.bg(rgb(parse_hex_color(bg)));
    }
    if let Some(r) = n.px("border-radius") {
        el = el.rounded(px(r));
    }
    if let Some(p) = n.px("padding") {
        el = el.p(px(p));
    }
    if let Some(g) = n.px("gap") {
        el = el.gap(px(g));
    }
    match n.prop("align-items") {
        Some("center") => el = el.items_center(),
        Some("flex-end") => el = el.items_end(),
        Some("flex-start") => el = el.items_start(),
        _ => {}
    }
    match n.prop("justify-content") {
        Some("center") => el = el.justify_center(),
        Some("flex-end") => el = el.justify_end(),
        Some("space-between") => el = el.justify_between(),
        _ => {}
    }
    // click 事件：节点声明了 onclick/ontap → 挂 stateful id + on_click，
    // 命中测试交给 GPUI（这正是相对自研 hit 的简化点）。注意 .id() 会把
    // Div 变成 Stateful<Div>（类型变化），所以放在 children 之后收尾。
    for c in &n.children {
        el = el.child(render_node(c, cx));
    }
    if n.events.iter().any(|e| e == "click" || e == "tap") {
        let nid = n.nid;
        return el
            .id(ElementId::Name(SharedString::from(format!("n{}", nid))))
            .on_click(cx.listener(move |_this, ev: &ClickEvent, _window, _cx| {
                // gpui-ce 0.3：ClickEvent 是枚举（Mouse/Keyboard/Touch）。
                let (x, y) = match ev {
                    ClickEvent::Mouse(m) => {
                        (f32::from(m.up.position.x), f32::from(m.up.position.y))
                    }
                    _ => (0.0, 0.0),
                };
                crate::events::fire_event("click", &nid.to_string(), "onclick", x, y);
            }))
            .into_any_element();
    }
    el.into_any_element()
}

fn flex_direction(n: &SceneNode) -> gpui::FlexDirection {
    match n.prop("flex-direction") {
        Some("row") => gpui::FlexDirection::Row,
        Some("row-reverse") => gpui::FlexDirection::RowReverse,
        Some("column-reverse") => gpui::FlexDirection::ColumnReverse,
        // GoX 默认 column（对齐 CSS/RN 语义）。
        _ => gpui::FlexDirection::Column,
    }
}

impl SceneNode {
    /// font-weight 属性（数值）。
    fn weight_prop(&self) -> Option<f32> {
        self.prop("font-weight")
            .and_then(|v| v.trim().parse::<f32>().ok())
    }
}

/// 启动 GPUI 应用线程（每个进程一次；多窗口为 M2 任务）。
/// 阻塞直到应用退出（在专用线程上调用）。
pub fn run_app(title: String, size: Size<f32>, mut rx: mpsc::UnboundedReceiver<FrameMsg>) {
    // GPUI 初始化失败（无显示器/X server 不可达）在 crate 内部 panic——
    // 跨 FFI 的 unwind 会 abort 整个宿主进程。这里 catch 住转成清晰错误信息，
    // 让 Host 侧收到的是「窗口创建失败」而非进程崩溃。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        run_app_inner(title, size, rx)
    }));
    if result.is_err() {
        eprintln!(
            "[gox-backend-gpui] GPUI 初始化失败：需要显示器/桌面会话（X11/Wayland）。\n\
             离屏/CI 环境请使用 wgpu 后端的 offscreen 探针，或 xvfb-run 提供虚拟显示。"
        );
    }
}

fn run_app_inner(title: String, size: Size<f32>, mut rx: mpsc::UnboundedReceiver<FrameMsg>) {
    gpui_ce_platform::application().run(move |cx: &mut App| {
        let mirror = cx.new(|_| Mirror::default());
        let bounds = Bounds::centered(None, Size::new(px(size.width), px(size.height)), cx);
        let _window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(SharedString::from(title)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| {
                    let view = cx.new(|_| FrameView {
                        mirror: mirror.clone(),
                        _resize_sub: None,
                    });
                    // resize → kind=resize / event=onResize（width/height 承载
                    // 新视口逻辑尺寸，node_id 为空，与 rust 后端 resize 事件同构）。
                    view.update(cx, |this, cx| {
                        let sub = cx.observe_window_bounds(window, |_this, window, _cx| {
                            let size = window.viewport_size();
                            crate::events::fire_event_full(
                                "resize",
                                "",
                                "onResize",
                                "",
                                0.0,
                                0.0,
                                "",
                                f32::from(size.width),
                                f32::from(size.height),
                            );
                        });
                        this._resize_sub = Some(sub);
                    });
                    view
                },
            )
            .expect("open window");

        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(msg) = rx.next().await {
                match msg {
                    FrameMsg::Frame(bytes) => {
                        let _ = mirror.update(cx, |m, cx| {
                            let _ = m.apply_frame(&bytes);
                            cx.notify();
                        });
                    }
                    FrameMsg::Shutdown => break,
                }
            }
        })
        .detach();
    });
}
