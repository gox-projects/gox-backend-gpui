//! GPUI 应用层：单窗口 + 镜像 Entity + 场景树→GPUI 元素映射。
//!
//! 集成模型（GPUI 拥有事件循环，与 wgpu 后端的被动驱动模式不同）：
//!   Go Host ──gxgpui_window_draw(bytes)──▶ futures channel
//!     ──▶ GPUI App 内 spawn 的 async 任务消费
//!     ──▶ Mirror Entity patch（apply_frame）
//!     ──▶ cx.notify() ──▶ GPUI 保留模式 diff 元素树并重绘脏部分
//! Go Host 侧协议（GRX 全量帧 + C ABI）不变。

use crate::frame::Mirror;
use crate::mirror::SceneNode;
use crate::binprotocol::NodeType;
use futures::{channel::mpsc, StreamExt};
use gpui::{
    anchored, canvas as gpui_canvas, deferred, div, point, px, rgba, AnyElement, App,
    AppContext, AsyncApp, Bounds, ClickEvent, Context, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    Overflow, ParentElement, Pixels, Point, Render, SharedString, Size, StatefulInteractiveElement,
    Styled, StyledImage, TaskExt, TitlebarOptions, UTF16Selection, Window, WindowBounds,
    WindowOptions,
};
use crate::animation::{self, Animator};
use crate::gesture::{GestureMachine, GestureSignal, SwipeDir};
use crate::scroll_physics::ScrollFling;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// IME 文本输入焦点：根 div track_focus，让平台把 IME commit/preedit 送到
    /// EntityInputHandler（GX 的输入框是自绘的，不占 GPUI 原生焦点，故全局一个
    /// 焦点句柄即可；真正聚焦哪个输入框由 Go 侧 focusToken 决定）。
    focus_handle: FocusHandle,
    /// 最近一次 IME 文本，供平台 IME 通过 text_for_range 回读上下文。
    ime_text: String,
    /// 动画采样引擎：每帧把目标 props 插值写进临时树（transition / 声明式 animation）。
    animator: Animator,
    /// 动画时钟基准（对齐 rust 后端 Renderer.anim_origin）。
    anim_origin: Instant,
    /// 滚动容器 handle（按 nid）：overflow:scroll 节点挂 ScrollHandle，
    /// sticky 后代读取最近滚动祖先的 offset 做吸附补偿。
    scroll_handles: HashMap<u64, gpui::ScrollHandle>,
    /// 滚动惯性状态（按 nid）：窗口级捕获滚轮 delta 注入 kick，
    /// ticker 每帧 tick 写回 ScrollHandle::set_offset（含橡皮筋压缩 + 回弹）。
    scroll_flings: HashMap<u64, ScrollFling>,
    /// 滚动条透明度（f32 bits，ticker 每帧按 idle 算 target 写回；canvas paint
    /// 闭包经 Arc 共享读取，画苹果风格圆角 thumb）。
    scrollbar_alpha: Arc<AtomicU32>,
    /// 最近一次滚动活动时刻（算 idle 淡出，对齐 rust scrollbar idle_ms）。
    scroll_last_active: Instant,
    /// 长按/轻扫手势状态机：元素级 pointer_down 记命中节点，窗口级
    /// move/up 喂位置，ticker 里 tick 发长按、up 发轻扫。
    gesture: GestureMachine,
    /// 手势/滚动物理统一单调时钟基准（与 anim_origin 同一时刻，保证
    /// kick/tick 与动画采样共用时间轴）。
    motion_origin: Instant,
    /// 动画 ticker 保活（drop 即停止周期 notify）。
    _anim_ticker: Option<gpui::Task<()>>,
}

impl Render for FrameView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 视图句柄：窗口事件闭包（'static）经它读/写 FrameView 的物理状态。
        // GPUI 每帧清空并重新注册窗口级监听，故闭包每帧新建、句柄始终有效。
        let view = cx.entity();
        // 窗口级 pointer_move 监听：paint 期注册（GPUI 每帧清空重注册），
        // 事件 JSON 协议与 rust 后端一致（Go Host 翻译层零改动）。
        // 同时喂手势状态机（仅更新末位置，swipe 在抬起时判定）。
        {
            let v = view.clone();
            window.on_mouse_event(move |ev: &gpui::MouseMoveEvent, _phase, _window, app| {
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
                v.update(app, |this, _cx| this.gesture.pointer_move(x, y));
                crate::events::fire_event("pointer_move", "", "", x, y);
            });
        }
        // L4 原生输入诊断：窗口级按下/抬起（与 on_click 命中测试共用 GPUI 事件系统）。
        window.on_mouse_event(|ev: &gpui::MouseDownEvent, _phase, _window, _app| {
            crate::events::fire_event(
                "pointer_down",
                "",
                "",
                f32::from(ev.position.x),
                f32::from(ev.position.y),
            );
        });
        // 抬起：喂手势状态机 → 发轻扫信号。长按由 ticker 里 gesture.tick 发。
        {
            let v = view.clone();
            window.on_mouse_event(move |ev: &gpui::MouseUpEvent, _phase, _window, app| {
                let x = f32::from(ev.position.x);
                let y = f32::from(ev.position.y);
                v.update(app, |this, _cx| {
                    for sig in this.gesture.pointer_up(x, y) {
                        Self::fire_gesture(sig, x, y);
                    }
                });
                crate::events::fire_event("pointer_up", "", "", x, y);
            });
        }
        // 滚轮接管：GPUI 原生 overflow:scroll 在 Bubble 阶段线性改 offset（无惯性、
        // 硬 clamp）。这里在 Capture 阶段 stop_propagation 阻止原生，改为把 delta
        // 注入 ScrollFling 物理引擎（即时跟手 + 指数惯性 + 橡皮筋 + 回弹），
        // ticker 每帧 tick 后写回 ScrollHandle::set_offset。对齐 rust 后端手感。
        {
            let v = view.clone();
            window.on_mouse_event(move |ev: &gpui::ScrollEvent, phase, window, app| {
                if phase != gpui::DispatchPhase::Capture {
                    return;
                }
                let line_h = window.line_height();
                let dx = f32::from(ev.delta.pixel_delta(line_h).x);
                let dy = f32::from(ev.delta.pixel_delta(line_h).y);
                let px = f32::from(ev.position.x);
                let py = f32::from(ev.position.y);
                let handled = v.update(app, |this, _cx| this.on_scroll_capture(px, py, dx, dy));
                if handled {
                    // 命中滚动容器并已接管：阻止 GPUI 原生 Bubble 阶段线性滚动。
                    app.stop_propagation();
                }
            });
        }

        let raw_tree = self.mirror.read(cx).root.clone();
        // 动画采样：对齐 rust 后端 Renderer::prepare——按当前时间推进 Animator，
        // 把插值值写进一棵临时树供本帧渲染（不污染常驻镜像树）。
        // 时钟基准 anim_origin 在 FrameView 创建时归零，与 rust anim_origin 同语义。
        let now_ms = self.anim_origin.elapsed().as_millis();
        self.animator.set_now(now_ms);
        let has_anim = raw_tree
            .as_ref()
            .map(|r| animation::tree_has_animation(r))
            .unwrap_or(false);
        let tree: Option<Arc<SceneNode>> = if has_anim || self.animator.is_active() {
            raw_tree.as_ref().map(|r| {
                let mut styled = self.animator.apply(r);
                // 组透明度：祖先累积 alpha × 自身 opacity，写回临时树（对齐 rust）。
                animation::apply_group_opacity(&mut styled);
                Arc::new(styled)
            })
        } else {
            raw_tree.clone()
        };
        // 动画合成事件（transition*/animation*）回投 Go：与 rust 后端
        // lib.rs 的 take_anim_events → InputEvent::animation/transition 同构。
        for ev in self.animator.take_events() {
            crate::events::fire_anim_event(
                ev.kind,
                &ev.node_id,
                ev.native,
                &ev.name,
                &ev.property,
                ev.elapsed,
                &ev.pseudo,
            );
        }
        // 根背景色铺满整窗（对齐 rust 后端 render.rs::apply_frame 把 root.bg
        // 作为 surface 清屏色的语义）。场景根节点可能写死 height（如 demo
        // 的 640），全屏/最大化后窗口变大，只靠根节点自身的 bg 盒子会在下方
        // 露出窗口底色——表现为"右边/下方留白"。外层 size_full 容器统一用
        // root.bg 填充，保证任何视口尺寸下背景铺满；内容布局保持原尺寸不变。
        let root_bg = tree
            .as_ref()
            .and_then(|r| r.prop("bg").or_else(|| r.prop("background-color")))
            .and_then(crate::canvas::color_rgba)
            .unwrap_or(0x0b10_20ff);
        let scene = match tree {
            Some(root) => render_node(
                &root,
                TextInherit::default(),
                cx,
                &mut self.scroll_handles,
                0.0,
                &self.scrollbar_alpha,
            ),
            None => div().into_any_element(),
        };
        // 窗口级键盘监听：不能在 render() 里调 window.on_key_event——该 API 只能在
        // dispatch 节点打开的 paint 上下文调用（DispatchTree::active_node unwrap
        // panic）。挂到根元素 capture 相：覆盖全窗口、不依赖焦点、单相单次回调。
        // IME 文本（中文等）不走 key 事件，走下方 InputHandler → ime_commit。
        // view 句柄在 render 开头已取，此处直接复用。
        let focus_handle = self.focus_handle.clone();
        div()
            .size_full()
            .bg(rgba(root_bg))
            .track_focus(&self.focus_handle)
            .capture_key_down(|ev: &gpui::KeyDownEvent, _window, _app| {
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
            })
            .child(scene)
            // IME 文本输入：paint 期注册 InputHandler，平台把 commit/preedit 送到
            // EntityInputHandler，再经 C ABI 回传 Go 侧（ime_commit/ime_preedit）。
            // 必须 absolute 脱离 flex 流，否则全屏 canvas 会把 scene 挤出视口（黑屏）。
            .child({
                let mut ime_layer = gpui_canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus_handle,
                            ElementInputHandler::new(bounds, view.clone()),
                            cx,
                        );
                    },
                );
                ime_layer.style().position = Some(gpui::Position::Absolute);
                let zero = gpui::Length::Definite(px(0.0).into());
                {
                    let s = ime_layer.style();
                    s.inset.top = Some(zero.clone());
                    s.inset.right = Some(zero.clone());
                    s.inset.bottom = Some(zero.clone());
                    s.inset.left = Some(zero);
                }
                ime_layer
            })
            .into_any_element()
    }
}

impl FrameView {
    /// 把手势状态机产出的信号回投为 wire 事件（对齐 rust 后端
    /// lib.rs::fire_gesture_signals）：kind=click、event=onLongPress/onSwipe、
    /// value=方向:dx,dy。Go 侧派发助手按 event 名路由到节点 handler。
    fn fire_gesture(sig: GestureSignal, x: f32, y: f32) {
        match sig {
            GestureSignal::LongPress { node } => {
                crate::events::fire_gesture_event(&node, "onLongPress", "", x, y);
            }
            GestureSignal::Swipe { node, dir, dx, dy } => {
                let d = match dir {
                    SwipeDir::Left => "left",
                    SwipeDir::Right => "right",
                    SwipeDir::Up => "up",
                    SwipeDir::Down => "down",
                };
                crate::events::fire_gesture_event(
                    &node,
                    "onSwipe",
                    &format!("{d}:{dx:.1},{dy:.1}"),
                    x,
                    y,
                );
            }
        }
    }

    /// 滚轮捕获（Capture 阶段）：找到指针命中的滚动容器，把 delta 注入
    /// ScrollFling。返回是否命中并已处理（命中则调用方 stop_propagation 阻止
    /// GPUI 原生线性滚动）。时间基准 motion_origin 与 ticker 共用。
    fn on_scroll_capture(&mut self, px_pos: f32, py_pos: f32, _dx: f32, dy: f32) -> bool {
        // 只处理垂直滚动（GoX 场景绝大多数为纵向列表/内容）；横向留原生。
        if dy == 0.0 {
            return false;
        }
        // 命中判定：用各 ScrollHandle 的 bounds 与 pointer 位置比对，取面积最小
        // （最内层）的包含者。bounds/prepaint 后才有值，首帧前为空则交回原生。
        let mut hit: Option<(u64, f32)> = None; // (nid, area)
        for (&nid, handle) in self.scroll_handles.iter() {
            let b = handle.bounds();
            let l = f32::from(b.left());
            let t = f32::from(b.top());
            let h = f32::from(b.size.height);
            let w = f32::from(b.size.width);
            if w <= 0.0 || h <= 0.0 {
                continue;
            }
            if px_pos >= l && px_pos <= l + w && py_pos >= t && py_pos <= t + h {
                let area = w * h;
                match hit {
                    None => hit = Some((nid, area)),
                    Some((_, best_area)) if area < best_area => hit = Some((nid, area)),
                    _ => {}
                }
            }
        }
        let Some((nid, _)) = hit else { return false };

        // GPUI offset.y 向下滚动为负；原生 scroll_offset.y += delta_y 说明
        // delta_y 向下滚为负。ScrollFling 的 scroll-top 向下为正，故取 -dy。
        let delta_top = -dy;
        let now_s = self.motion_origin.elapsed().as_secs_f64();
        let handle = self.scroll_handles.get(&nid).cloned().unwrap();
        let cur_top = -f32::from(handle.offset().y); // offset.y 负 → scroll-top 正
        let max_top = f32::from(handle.max_offset().y).max(0.0);
        let extent = f32::from(handle.bounds().size.height);
        let fling = self.scroll_flings.entry(nid).or_insert_with(|| {
            ScrollFling::new(cur_top, 0.0, max_top, extent, now_s)
        });
        fling.set_bounds(0.0, max_top, extent);
        fling.kick(delta_top, now_s);
        // 即时跟手：kick 后立刻写回显示值（含橡皮筋压缩），不等下一 tick。
        let display = fling.tick(now_s);
        handle.set_offset(gpui::point(px(0.0), px(-display)));
        // 滚动活动：重置滚动条 idle 计时并显示滚动条（对齐 rust 后端 activity）。
        self.scroll_last_active = Instant::now();
        self.scrollbar_alpha
            .store(1.0f32.to_bits(), Ordering::Relaxed);
        true
    }

    /// 滚动惯性每帧推进：tick 所有活跃 ScrollFling，写回对应 ScrollHandle。
    /// 返回本帧是否有滚动位置变化（供 ticker 决定是否 notify）。
    fn tick_scroll_flings(&mut self) -> bool {
        if self.scroll_flings.is_empty() {
            return false;
        }
        let now_s = self.motion_origin.elapsed().as_secs_f64();
        let mut updates: Vec<(u64, f32)> = Vec::new();
        for (&nid, f) in self.scroll_flings.iter_mut() {
            if f.is_active() {
                updates.push((nid, f.tick(now_s)));
            }
        }
        self.scroll_flings.retain(|_, f| f.is_active());
        for (nid, display) in updates {
            if let Some(handle) = self.scroll_handles.get(&nid) {
                // GPUI offset.y 向下滚动为负；display 是 scroll-top（向下为正）。
                handle.set_offset(gpui::point(px(0.0), px(-display)));
            }
        }
        !self.scroll_flings.is_empty()
    }

    /// 滚动条淡入淡出每帧推进（对齐 rust render.rs::scrollbar_target_alpha）。
    /// 任一滚动容器内容溢出即 has_bar；滚动后 idle 1.2s 保持、1.2~1.7s 淡出、
    /// 之后归零。返回本帧 alpha 是否变化（供 ticker 决定 notify）。
    fn tick_scrollbar(&mut self) -> bool {
        let has_bar = self.scroll_handles.values().any(|h| {
            f32::from(h.max_offset().y) > 0.5 || f32::from(h.offset().y).abs() > 0.5
        });
        let idle_ms = self.scroll_last_active.elapsed().as_millis();
        let target = crate::scrollbar::target_alpha(idle_ms, has_bar);
        let old = f32::from_bits(self.scrollbar_alpha.load(Ordering::Relaxed));
        if (target - old).abs() > 0.001 {
            self.scrollbar_alpha
                .store(target.to_bits(), Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// 手势长按每帧判定：ticker 调用，产出的信号回投 wire。
    fn tick_gesture(&mut self) {
        let now_ms = self.motion_origin.elapsed().as_millis();
        let sigs = self.gesture.tick(now_ms);
        for sig in sigs {
            Self::fire_gesture(sig, 0.0, 0.0);
        }
    }
}

/// 平台 IME 文本输入 → Go 侧事件：GX 的输入框是自绘节点，不占 GPUI 原生焦点，
/// 根 view 常驻聚焦并把 commit/preedit 经 C ABI 回传；Go 侧 ime_commit 分支按
/// focusToken 决定写入哪个输入框（与 rust/web 后端同协议）。
impl EntityInputHandler for FrameView {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        // 镜像最近一次 IME 文本供平台回读；GX 完整文档在 Go 侧，这里只提供
        // 组合窗口内的片段，避免 IME 读回越界。
        *adjusted_range = Some(range.clone());
        let s: String = self
            .ime_text
            .chars()
            .skip(range.start)
            .take(range.end.saturating_sub(range.start))
            .collect();
        Some(s)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = crate::events::utf8_to_utf16_offset(&self.ime_text, self.ime_text.len());
        Some(UTF16Selection { range: end..end, reversed: false })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        // 组合结束：发空 preedit 让 Go 侧清理预编辑态（GX 预制 Input 暂不渲染 preedit）。
        crate::events::fire_event_full(
            "ime_preedit", "", "onInput", "", 0.0, 0.0, "", 0.0, 0.0,
        );
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // IME 上屏 / 平台直接文本输入：UTF-8 原文回传（中文按 rune 由 Go 侧拼接）。
        self.ime_text = text.to_string();
        crate::events::fire_event_full(
            "ime_commit", "", "onInput", text, 0.0, 0.0, "", 0.0, 0.0,
        );
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // IME 组合中（预编辑）：回传 preedit；Go 侧当前只记录不消费，真实文本
        // 在 unmark/commit 时通过 replace_text_in_range 落定。
        self.ime_text = new_text.to_string();
        crate::events::fire_event_full(
            "ime_preedit", "", "onInput", new_text, 0.0, 0.0, "", 0.0, 0.0,
        );
    }

    fn bounds_for_range(
        &mut self,
        _range: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

/// 文本样式继承链（对齐 rust 后端 paint.rs::TextInherit 语义）：color /
/// font-size / font-weight / text-align / white-space / letter-spacing /
/// line-height 沿祖先链继承，节点自身 props 覆盖继承值。bg / 布局属性不继承。
#[derive(Clone, Copy)]
struct TextInherit {
    color: u32,
    size: f32,
    weight: Option<f32>,
    /// line-height（像素，0=默认 1.35×size）。GPUI 默认行高是黄金比例
    /// 1.618×字号，与 rust 后端（cosmic-text Metrics，1.35×size）差 20%，
    /// 必须显式对齐，否则同一场景 GPUI 端内容整体偏长。
    line_h: f32,
    /// text-align（CSS 继承）。缺省 Start（等价 left/start）。
    align: gpui::TextAlign,
    /// white-space（CSS 继承）。GPUI 只有 Normal/Nowrap 两值；pre/pre-wrap
    /// 归 Nowrap（不折行），normal/pre-line 归 Normal（与 rust white_space_nowrap 同口径）。
    ws: gpui::WhiteSpace,
    /// letter-spacing 字间距（像素，CSS 继承）。None=未设置（GPUI 默认 0）。
    letter_spacing: Option<f32>,
    /// line-clamp 行数（CSS -webkit-line-clamp，0=不限）。虽非 CSS 继承属性，
    /// 但约束容器内文本布局，沿祖先链传递（对齐 rust TextInherit）。
    line_clamp: usize,
    /// text-overflow:ellipsis（CSS 继承）。单行溢出截断+省略号。
    ellipsis: bool,
}

impl Default for TextInherit {
    fn default() -> Self {
        TextInherit {
            color: 0xFFFFFFFF,
            size: 14.0,
            weight: None,
            line_h: 0.0,
            align: gpui::TextAlign::Left,
            ws: gpui::WhiteSpace::Normal,
            letter_spacing: None,
            line_clamp: 0,
            ellipsis: false,
        }
    }
}

/// line-height 属性语义（与 rust 后端 style.rs line_height_of 一致）：
/// 值 < 4 视为字号倍数，≥ 4 视为像素。返回像素值（0=未设置）。
fn line_height_px(n: &SceneNode, size: f32) -> f32 {
    let Some(v) = n.px("line-height") else {
        return 0.0;
    };
    if v <= 0.0 {
        return 0.0;
    }
    if v < 4.0 {
        v * size
    } else {
        v
    }
}

/// CSS `text-align` → GPUI TextAlign，对齐 rust 后端 style.rs::text_align_of：
/// center→Center，right/end→Right，其余（left/start/justify/缺省）→Start。
/// 返回 None 表示属性未出现（继承父值）。
fn text_align_of(n: &SceneNode) -> Option<gpui::TextAlign> {
    use gpui::TextAlign;
    match n.prop("text-align").map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "center" => Some(TextAlign::Center),
        Some(v) if v == "right" || v == "end" => Some(TextAlign::Right),
        Some(v) if v == "left" || v == "start" => Some(TextAlign::Left),
        // justify 等 GPUI 无对应值：保持 Start（与 rust text_align_of 兜底 0 一致）。
        _ => None,
    }
}

/// CSS `white-space` → GPUI WhiteSpace。GPUI 仅 Normal/Nowrap 两值：
/// nowrap/pre → Nowrap（不折行），normal/pre-line/pre-wrap → Normal。
/// 与 rust 后端 white_space_nowrap 口径一致；缺省返回 None（继承父值）。
fn white_space_of(n: &SceneNode) -> Option<gpui::WhiteSpace> {
    use gpui::WhiteSpace;
    match n.prop("white-space").map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "nowrap" || v == "pre" => Some(WhiteSpace::Nowrap),
        Some(v) if v == "normal" || v == "pre-line" || v == "pre-wrap" => Some(WhiteSpace::Normal),
        _ => None,
    }
}

/// CSS `cursor` 关键字 → GPUI CursorStyle，对齐 Skia 后端 glwindow.updateHoverCursor
/// 与 CSS 标准关键字。GPUI 没有 cursor() 便捷 setter，走 style.mouse_cursor 字段；
/// div 的 should_insert_hitbox 会检测该字段自动插入命中框，故无需额外 on_hover。
/// 返回 None 表示未声明 / 不认识（保留系统默认，不插入命中框）。
fn cursor_style_of(n: &SceneNode) -> Option<gpui::CursorStyle> {
    use gpui::CursorStyle;
    let v = n.prop("cursor").map(|s| s.trim().to_ascii_lowercase())?;
    Some(match v.as_str() {
        "auto" | "default" | "initial" | "inherit" | "unset" => CursorStyle::Arrow,
        "text" | "input" | "vertical-text" => CursorStyle::IBeam,
        "crosshair" => CursorStyle::Crosshair,
        "pointer" | "hand" => CursorStyle::PointingHand,
        "grab" => CursorStyle::OpenHand,
        "grabbing" => CursorStyle::ClosedHand,
        "ew-resize" | "col-resize" | "e-resize" | "w-resize" => CursorStyle::ResizeLeftRight,
        "ns-resize" | "row-resize" | "n-resize" | "s-resize" => CursorStyle::ResizeUpDown,
        "nesw-resize" => CursorStyle::ResizeUpRightDownLeft,
        "nwse-resize" => CursorStyle::ResizeUpLeftDownRight,
        "not-allowed" | "no-drop" => CursorStyle::OperationNotAllowed,
        "alias" | "copy" | "link" | "cell" | "help" | "wait" | "progress" | "move" => {
            // GPUI 无精确对应，退化为默认箭头（仍插入命中框以体现"声明了 cursor"）。
            CursorStyle::Arrow
        }
        _ => return None,
    })
}

/// 自身 props 覆盖继承值，得到向子节点传递的继承样式。
/// text-align / white-space / letter-spacing 均为 CSS 继承属性（对齐 rust TextInherit::derive）。
fn inherit_from(n: &SceneNode, inh: TextInherit) -> TextInherit {
    TextInherit {
        color: n
            .prop("color")
            .and_then(|c| crate::canvas::color_rgba(c))
            .unwrap_or(inh.color),
        size: n.px("font-size").unwrap_or(inh.size),
        weight: n.weight_prop().or(inh.weight),
        line_h: line_height_px(n, n.px("font-size").unwrap_or(inh.size)).max(if n.px("line-height").is_none() { inh.line_h } else { 0.0 }),
        align: text_align_of(n).unwrap_or(inh.align),
        ws: white_space_of(n).unwrap_or(inh.ws),
        letter_spacing: n.px("letter-spacing").or(inh.letter_spacing),
        line_clamp: n
            .prop("line-clamp")
            .and_then(parse_line_clamp)
            .unwrap_or(inh.line_clamp),
        ellipsis: n
            .prop("text-overflow")
            .map(|v| v.trim().eq_ignore_ascii_case("ellipsis"))
            .unwrap_or(inh.ellipsis),
    }
}

/// CSS line-clamp 行数（对齐 rust style.rs::line_clamp_of）：
/// 正整数有效；0/auto/none/非法=不限。
fn parse_line_clamp(v: &str) -> Option<usize> {
    let s = v.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("none") {
        return Some(0);
    }
    // 非法/负数/0 一律视为"不限"(0)，覆盖继承值（对齐 rust line_clamp_of）。
    Some(s.parse::<f32>().ok().filter(|&n| n > 0.0).map(|n| n as usize).unwrap_or(0))
}

/// Fragment 透明摊平（与 rust 后端 paint.rs flat_children 同语义）：组件包装层
/// 不产生布局盒子，children 直接参与父容器 flex 排版。GPUI 没有
/// display:contents，用「展开 children」达到同等效果——否则 Row > Card 的
/// 多层组件包装会让横排退化成竖排（实测踩坑）。
fn flat_children(n: &SceneNode) -> Vec<&SceneNode> {
    fn go<'a>(n: &'a SceneNode, out: &mut Vec<&'a SceneNode>) {
        for c in &n.children {
            if c.typ == NodeType::Fragment {
                go(c, out);
            } else {
                out.push(c);
            }
        }
    }
    let mut out = Vec::new();
    go(n, &mut out);
    out
}

/// 场景树 → GPUI 元素映射（v1 子集：div 布局/背景/圆角/内边距/gap/flex 对齐
/// + 文本 + click 事件）。未识别属性静默忽略，跟随 GoX 其余后端的容错口径。
fn render_node(
    n: &SceneNode,
    inh: TextInherit,
    cx: &mut Context<FrameView>,
    scrolls: &mut HashMap<u64, gpui::ScrollHandle>,
    scroll_y: f32,
    bar_alpha: &Arc<AtomicU32>,
) -> AnyElement {
    // Fragment：透明包装，理论上已被 flat_children 展开；直接递归兜底。
    if n.typ == NodeType::Fragment {
        let my = inherit_from(n, inh);
        // 官方 gpui 0.3.0 无 flex_direction(value) setter（只有 flex_col/flex_row 便捷方法），
        // 动态方向直接写 style().flex_direction。
        let mut wrapper = div().flex();
        wrapper.style().flex_direction = Some(flex_direction(n));
        for c in flat_children(n) {
            wrapper = wrapper.child(render_node(c, my, cx, &mut *scrolls, scroll_y, bar_alpha));
        }
        return wrapper.into_any_element();
    }
    if n.typ == NodeType::Text {
        let my = inherit_from(n, inh);
        let lh = if my.line_h > 0.0 { my.line_h } else { my.size * 1.35 };
        // 文本语义三件套：text-align / white-space / letter-spacing（CSS 继承，
        // 已由 inherit_from 沿祖先链解析 + 自身 props 覆盖）。对齐 rust 后端
        // paint.rs 的 align_offset / white_space_nowrap / letter_spacing 口径。
        // 官方 gpui 0.3.0 无 whitespace(value) setter（只有 whitespace_normal/nowrap
        // 便捷方法）；文本样式收进 style().text 子结构，动态值直接写 text.white_space。
        let mut el = div()
            .text_size(px(my.size))
            .line_height(px(lh))
            .text_color(rgba(my.color))
            .text_align(my.align);
        el.style().text.white_space = Some(my.ws);
        // letter-spacing：官方 gpui 0.3.0 完全移除了字间距字段（CE 版有），
        // 无法原生映射。继承链仍照常解析（见 inherit_from），但渲染层暂不应用。
        // 若后续官方补回该能力，在此按 px(ls) 落回即可。
        let _ = my.letter_spacing;
        if let Some(w) = my.weight {
            el = el.font_weight(FontWeight(w));
        }
        // line-clamp / text-overflow:ellipsis：官方 gpui 0.3.0 原生支持
        // （TextStyle.line_clamp / text_overflow），对齐 rust 后端截断+省略号语义。
        if my.line_clamp > 0 {
            el = el.line_clamp(my.line_clamp);
        }
        if my.ellipsis {
            el = el.text_overflow(gpui::TextOverflow::Truncate("…".into()));
        }
        if !n.text.is_empty() {
            el = el.child(n.text.clone());
        }
        return el.into_any_element();
    }

    let my = inherit_from(n, inh);
    // canvas 节点（图标/画布/spinner）：三档分流，对齐 rust 后端 canvas 协议：
    //   1) Props["canvas-cmds"] 非空 → v2 位图命令流（持久 Pixmap + 变换/混合/局部擦除），
    //      经 tiny-skia 执行 → BGRA → RenderImage → 官方 img 元素渲染；
    //   2) Props["canvas-ops"] 含 "clear" → v1 矢量重放无 BlendMode::Clear，改把 v1 ops
    //      转成 v2 cmds 走位图流，保证局部擦除逐值对齐 paint_clear；
    //   3) 其余 v1 ops → GPUI paint 阶段矢量重放（rect/circle/line/path，清晰、零位图）。
    // 尺寸取 width/height 属性；canvas 节点无子节点。
    if n.kind.eq_ignore_ascii_case("canvas") {
        let cmds_json = n.prop("canvas-cmds").unwrap_or("").to_string();
        let ops_json = n.prop("canvas-ops").unwrap_or("").to_string();
        let (cw, ch) = (
            n.px("width").unwrap_or(24.0),
            n.px("height").unwrap_or(24.0),
        );
        let nid_key = format!("c{}", n.nid);
        let (wu, hu) = (cw.max(1.0) as u32, ch.max(1.0) as u32);

        // 档 1/2：位图流（v2 命令 或 含 clear 的 v1）。
        let bitmap_cmds = if !cmds_json.is_empty() {
            Some(crate::canvas_bitmap::decode(&cmds_json))
        } else {
            let ops = crate::canvas::decode(&ops_json);
            if crate::canvas::has_clear_op(&ops) {
                let converted = crate::canvas::v1_ops_to_cmds_json(&ops);
                Some(crate::canvas_bitmap::decode(&converted))
            } else {
                None
            }
        };
        if let Some(cmds) = bitmap_cmds {
            if !cmds.is_empty() {
                if let Some(render) = crate::canvas_bitmap::render_image(&nid_key, &cmds, wu, hu) {
                    return gpui::img(gpui::ImageSource::Render(render))
                        .object_fit(gpui::ObjectFit::Fill)
                        .w(px(cw))
                        .h(px(ch))
                        .into_any_element();
                }
            }
        }

        // 档 3：v1 矢量重放（原路径不变）。
        if ops_json.is_empty() {
            return div().w(px(cw)).h(px(ch)).into_any_element();
        }
        return gpui_canvas(
            |_bounds, _window, _cx| (),
            move |bounds, _prep, window, _cx| {
                let ops = crate::canvas::decode(&ops_json);
                crate::canvas::paint_ops(window, bounds.origin, &ops);
            },
        )
        .w(px(cw))
        .h(px(ch))
        .into_any_element();
    }
    // img 原语：<img src>（data URI / 本地路径）走自解码 → 官方 RenderImage。
    // object-fit 对齐 rust 后端 ObjectFit（CSS fill/contain/cover/none 语义）。
    if n.kind.eq_ignore_ascii_case("img") {
        let src = n.prop("src").unwrap_or("").to_string();
        let (iw, ih) = (
            n.px("width").unwrap_or(24.0),
            n.px("height").unwrap_or(24.0),
        );
        let fit = match n.prop("object-fit").map(|s| s.trim().to_ascii_lowercase()) {
            Some(v) if v == "fill" => gpui::ObjectFit::Fill,
            Some(v) if v == "cover" => gpui::ObjectFit::Cover,
            Some(v) if v == "none" => gpui::ObjectFit::None,
            Some(v) if v == "scale-down" => gpui::ObjectFit::ScaleDown,
            _ => gpui::ObjectFit::Contain, // contain 为 CSS 默认
        };
        if let Some(render) = crate::image::load(&src) {
            return gpui::img(gpui::ImageSource::Render(render))
                .object_fit(fit)
                .w(px(iw))
                .h(px(ih))
                .into_any_element();
        }
        // 解码失败：保留占位盒（对齐 rust 后端安全跳过绘制、不破坏布局）。
        return div().w(px(iw)).h(px(ih)).into_any_element();
    }
    let mut el = div().flex();
    el.style().flex_direction = Some(flex_direction(n));
    if let Some(w) = n.px("width") {
        el = el.w(px(w));
    }
    if let Some(h) = n.px("height") {
        el = el.h(px(h));
    }
    // min/max 尺寸约束：GPUI 无便捷 setter，直接写 style().min_size/max_size
    // （Size<Length>，缺省 Size::auto()）。对齐 CSS/Rust 后端 min/max-width/height。
    {
        let st = el.style();
        if let Some(v) = n.px("min-width") {
            st.min_size.width = Some(gpui::Length::Definite(px(v).into()));
        }
        if let Some(v) = n.px("min-height") {
            st.min_size.height = Some(gpui::Length::Definite(px(v).into()));
        }
        if let Some(v) = n.px("max-width") {
            st.max_size.width = Some(gpui::Length::Definite(px(v).into()));
        }
        if let Some(v) = n.px("max-height") {
            st.max_size.height = Some(gpui::Length::Definite(px(v).into()));
        }
    }
    // cursor：CSS 光标关键字 → 系统光标。GPUI 无 cursor() setter，走
    // style.mouse_cursor 字段（div 的 should_insert_hitbox 会据此自动插命中框）。
    // 对齐 Skia 后端 glwindow.updateHoverCursor / CSS 标准关键字。
    if let Some(cursor) = cursor_style_of(n) {
        el.style().mouse_cursor = Some(cursor);
    }
    // flex 布局因子（grow/shrink/basis）：对齐 rust 后端 paint.rs 与 CSS/RN 语义。
    // 此前 GPUI 完全忽略 flex-grow，导致「列表吃掉剩余空间、底栏钉底」等布局
    // 无法生效（曾被迫改用显式 height 绕过）。GPUI 的 Style 默认 grow=0、
    // shrink=1、basis=auto，与 CSS 一致；这里只在属性出现时覆盖，缺省不动。
    let flex = parse_flex(n);
    if let Some(grow) = flex.grow {
        el = el.flex_grow(grow);
    }
    if let Some(shrink) = flex.shrink {
        el = el.flex_shrink(shrink);
    }
    if let Some(basis) = flex.basis {
        el = el.flex_basis(px(basis));
    }
    if let Some(bg) = n
        .prop("bg")
        .or_else(|| n.prop("background"))
        .or_else(|| n.prop("background-color"))
        .or_else(|| n.prop("background-image"))
    {
        // 官方 gpui 0.3.0 支持 2 色标线性渐变背景（Background::LinearGradient）。
        // 先试 linear-gradient(...)，再回退纯色；解析失败保持不着色而非灰兜底。
        if let Some(grad) = crate::canvas::parse_gradient_background(bg) {
            el = el.bg(grad);
        } else if let Some(c) = crate::canvas::color_rgba(bg) {
            el = el.bg(rgba(c));
        }
    }
    if let Some(r) = n.px("border-radius") {
        el = el.rounded(px(r));
    } else if let Some(pct) = n
        .prop("border-radius")
        .and_then(|v| v.trim().strip_suffix('%'))
        .and_then(|v| v.parse::<f32>().ok())
    {
        // "50%" 按盒子短边换算（CSS 圆形头像口径，与 rust 后端 paint.rs 一致；
        // 显式宽高缺省时忽略——showcase 无此场景）。
        if let (Some(w), Some(h)) = (n.px("width"), n.px("height")) {
            el = el.rounded(px(w.min(h).max(0.0) * pct / 100.0));
        }
    }
    // 四角独立圆角 [TL,TR,BR,BL]：单角属性缺省沿用统一 border-radius（与
    // rust 后端 paint.rs corners 语义一致）。
    {
        let corner = [
            (n.px("border-top-left-radius"), "top_left"),
            (n.px("border-top-right-radius"), "top_right"),
            (n.px("border-bottom-right-radius"), "bottom_right"),
            (n.px("border-bottom-left-radius"), "bottom_left"),
        ];
        let base = n.px("border-radius");
        if corner.iter().any(|(v, _)| v.is_some()) {
            let style = el.style();
            for (v, k) in corner {
                let Some(v) = v.or(base) else { continue };
                let len: gpui::AbsoluteLength = px(v).into();
                match k {
                    "top_left" => style.corner_radii.top_left = Some(len),
                    "top_right" => style.corner_radii.top_right = Some(len),
                    "bottom_right" => style.corner_radii.bottom_right = Some(len),
                    "bottom_left" => style.corner_radii.bottom_left = Some(len),
                    _ => {}
                }
            }
        }
    }
    // box-shadow：苹果主题的卡片/分组/浮层阴影（GX token 如 "0 2px 8px 0 #00000033"）。
    // Web/Rust 后端都支持，GPUI 此前完全忽略导致卡片"贴"在背景上、缺层次感。
    // 用 gpui 原生 BoxShadow（真实高斯），与 Rust/Web 的 24 层近似视觉口径一致。
    if let Some(bs) = n.prop("box-shadow").and_then(crate::canvas::parse_box_shadow) {
        el = el.shadow(vec![bs]);
    }
    // CSS border：border=颜色（rgba/hex/命名），border-width=宽度（默认四边
    // 一致；Radio 外圈、卡片 hairline、Tooltip 边框都走这条）。颜色解析失败
    // 不画边（与 rust 后端容错一致）。
    //
    // 单边边框（RN 分隔线 borderBottomWidth:0.5 等）：声明了任一单边 width
    // 时统一 border 让位（与 rust 后端 paint.rs edges 互斥语义一致）——未
    // 声明的边回退到 border-width（缺省 0），即只画声明的边。
    let edge_w = [
        n.px("border-top-width"),
        n.px("border-right-width"),
        n.px("border-bottom-width"),
        n.px("border-left-width"),
    ];
    if edge_w.iter().any(|e| e.is_some()) {
        if let Some(c) = n
            .prop("border-color")
            .or(n.prop("border"))
            .and_then(crate::canvas::color_rgba)
        {
            let def_w = n.px("border-width").unwrap_or(0.0);
            let [t, r, btm, l] = edge_w;
            let style = el.style();
            style.border_widths.top = Some(gpui::AbsoluteLength::Pixels(px(t.unwrap_or(def_w))));
            style.border_widths.right = Some(gpui::AbsoluteLength::Pixels(px(r.unwrap_or(def_w))));
            style.border_widths.bottom =
                Some(gpui::AbsoluteLength::Pixels(px(btm.unwrap_or(def_w))));
            style.border_widths.left = Some(gpui::AbsoluteLength::Pixels(px(l.unwrap_or(def_w))));
            el = el.border_color(rgba(c));
        }
    } else if let Some(bc) = n.prop("border").or(n.prop("border-color")) {
        if let Some(c) = crate::canvas::color_rgba(bc) {
            el = el.border_color(rgba(c));
            let bw = n.px("border-width").unwrap_or(1.0);
            el = el.border(px(bw));
        }
    }
    // padding：1~4 值 CSS 简写 + 逐边 + RN horizontal/vertical，级联顺序对齐
    // rust 后端 paint.rs（简写 → horizontal/vertical → 逐边最高优先）。此前
    // GPUI 只认单值 px("padding")，"10 20" 这类多值静默失效。
    {
        let mut edges: [f32; 4] = [0.0; 4];
        if let Some(e) = n.prop("padding").and_then(parse_edges) {
            edges = e;
        }
        if let Some(v) = n.px("padding-horizontal") {
            edges[1] = v;
            edges[3] = v;
        }
        if let Some(v) = n.px("padding-vertical") {
            edges[0] = v;
            edges[2] = v;
        }
        for (key, i) in [
            ("padding-top", 0),
            ("padding-right", 1),
            ("padding-bottom", 2),
            ("padding-left", 3),
        ] {
            if let Some(v) = n.px(key) {
                edges[i] = v;
            }
        }
        // 仅在任一值非 0 时写，避免覆盖 GPUI 默认（无 padding）。
        if edges.iter().any(|v| *v != 0.0) {
            let st = el.style();
            st.padding.top = Some(px(edges[0]).into());
            st.padding.right = Some(px(edges[1]).into());
            st.padding.bottom = Some(px(edges[2]).into());
            st.padding.left = Some(px(edges[3]).into());
        }
    }
    // margin：1~4 值 CSS 简写 + 逐边 + RN horizontal/vertical，同上级联顺序。
    // GPUI 此前完全未读 margin（三端矩阵宣称支持），组件/tran 场景的留白失效。
    {
        let mut edges: [f32; 4] = [0.0; 4];
        if let Some(e) = n.prop("margin").and_then(parse_edges) {
            edges = e;
        }
        if let Some(v) = n.px("margin-horizontal") {
            edges[1] = v;
            edges[3] = v;
        }
        if let Some(v) = n.px("margin-vertical") {
            edges[0] = v;
            edges[2] = v;
        }
        for (key, i) in [
            ("margin-top", 0),
            ("margin-right", 1),
            ("margin-bottom", 2),
            ("margin-left", 3),
        ] {
            if let Some(v) = n.px(key) {
                edges[i] = v;
            }
        }
        if edges.iter().any(|v| *v != 0.0) {
            let st = el.style();
            let len = |v: f32| Some(gpui::Length::Definite(px(v).into()));
            st.margin.top = len(edges[0]);
            st.margin.right = len(edges[1]);
            st.margin.bottom = len(edges[2]);
            st.margin.left = len(edges[3]);
        }
    }
    // gap：简写兜底双轴；column-gap 覆盖横向(width)、row-gap 覆盖纵向(height)，
    // 对齐 rust paint.rs（CSS 语义，修正旧版拿 column-gap 顶替 gap）。
    {
        let base = n.px("gap");
        let col = n.px("column-gap").or(base);
        let row = n.px("row-gap").or(base);
        if col.is_some() || row.is_some() {
            let st = el.style();
            if let Some(v) = col {
                st.gap.width = Some(px(v).into());
            }
            if let Some(v) = row {
                st.gap.height = Some(px(v).into());
            }
        }
    }
    // CSS position: absolute（checkbox 勾、Switch 滑块等）：脱离 flex 流，
    // 相对最近 positioned 祖先偏移。taffy 的 Relative 是默认值且即 positioned，
    // 方框上的 position:relative 无需显式写。
    let is_scrim = n
        .prop("gx-role")
        .map(|s| s.trim().eq_ignore_ascii_case("scrim"))
        .unwrap_or(false);
    if n.prop("position")
        .map(|s| s.trim().eq_ignore_ascii_case("absolute"))
        .unwrap_or(false)
        || is_scrim
    {
        // scrim 遮罩脱离流、铺满视口（对齐 rust emit 的全屏覆盖）。
        el.style().position = Some(gpui::Position::Absolute);
    }
    if is_scrim {
        let zero = gpui::Length::Definite(px(0.0).into());
        let st = el.style();
        st.inset.top = Some(zero);
        st.inset.bottom = Some(zero);
        st.inset.left = Some(zero);
        st.inset.right = Some(zero);
    }
    // CSS position:sticky：GPUI 无原生 sticky，用 relative inset 补偿滚动偏移实现。
    // 滚动容器（overflow:scroll）递归 children 时把自己的 ScrollHandle.offset().y
    // 作为 scroll_y 传下来；这里把 sticky 节点相对下移 scroll_y，抵消容器内容上移，
    // 视觉上吸附在视口顶部。sticky_top_delta 负责边界（未越界时不补偿，随内容正常滚动）。
    // 近似：content_y=0（假设 sticky 元素位于滚动内容顶部，即最常见的表头/工具栏场景）。
    let is_sticky = n
        .prop("position")
        .map(|s| s.trim().eq_ignore_ascii_case("sticky"))
        .unwrap_or(false);
    let sticky_top = if is_sticky && scroll_y > 0.0 {
        let top = n.px("top");
        let bottom = n.px("bottom");
        let elem_h = n.px("height").unwrap_or(0.0);
        let delta = crate::sticky::sticky_top_delta(scroll_y, 0.0, top, bottom, f32::NAN, elem_h);
        Some(delta)
    } else {
        None
    };

    // inset：top/right/bottom/left（可为负，如勾标记 top:-2）。
    for (k, v) in [
        ("top", sticky_top.or_else(|| n.px("top"))),
        ("right", n.px("right")),
        ("bottom", n.px("bottom")),
        ("left", n.px("left")),
    ] {
        let Some(v) = v else { continue };
        let len = gpui::Length::Definite(px(v).into());
        let style = el.style();
        match k {
            "top" => style.inset.top = Some(len),
            "right" => style.inset.right = Some(len),
            "bottom" => style.inset.bottom = Some(len),
            "left" => style.inset.left = Some(len),
            _ => {}
        }
    }
    // CSS opacity（组语义，对齐 rust 后端 apply_group_opacity）：GPUI 的
    // .opacity() 是合成组透明，父祖自动影响子孙，无需手动累积。
    if let Some(o) = n.prop("opacity").and_then(|s| s.trim().parse::<f32>().ok()) {
        el = el.opacity(o.clamp(0.0, 1.0));
    }
    // CSS overflow：hidden/clip 裁剪、scroll/auto 可滚动，对齐 rust 后端
    // parse_style.overflow。GPUI 的 style.overflow 两轴独立（Option<Overflow>），
    // CSS 单值同时作用于两轴。scroll 需 id 才能跨帧保留滚动偏移，
    // 见下方收尾处统一挂 id。
    let (ov_x, ov_y) = parse_overflow(n);
    el.style().overflow.x = Some(ov_x);
    el.style().overflow.y = Some(ov_y);
    let overflow_scroll = ov_x == Overflow::Scroll || ov_y == Overflow::Scroll;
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
    // flex-wrap / align-content：多行 flex 布局，对齐 rust paint.rs 的
    // wrap_of / align_content_of（三端矩阵宣称支持，GPUI 此前未映射）。
    el = match flex_wrap(n) {
        gpui::FlexWrap::Wrap => el.flex_wrap(),
        gpui::FlexWrap::WrapReverse => el.flex_wrap_reverse(),
        gpui::FlexWrap::NoWrap => el,
    };
    if let Some(ac) = align_content_of(n) {
        el.style().align_content = Some(ac);
    }
    // children：按 z-index 稳定排序后添加（对齐 rust 后端 paint.rs 的
    // sort_by_key z_index：负值垫底、正值置顶、同值保持文档序）。GPUI 没有
    // 元素级 z-index，靠子元素添加顺序决定绘制/命中前后（后添加者在上）。
    // flat_children 先展开 Fragment（透明包装），与 rust 端口径一致。
    let mut kids = flat_children(n);
    kids.sort_by_key(|c| z_index_of(c));
    // overflow:scroll 容器：取/建跨帧 ScrollHandle 并 track，递归 children 时把
    // 自己的垂直滚动偏移传下去，供 sticky 后代计算吸附补偿。
    let mut child_scroll_y = scroll_y;
    if overflow_scroll {
        let handle = scrolls.entry(n.nid).or_insert_with(gpui::ScrollHandle::new).clone();
        child_scroll_y = f32::from(handle.offset().y);
    }
    for c in kids {
        el = el.child(render_node(c, my, cx, &mut *scrolls, child_scroll_y, bar_alpha));
    }
    // 苹果风格滚动条 thumb：用 canvas 画在容器右内侧（overlay，不占布局）。
    // 关键：canvas 作为滚动容器的子元素会被 with_element_offset 平移，故 paint
    // 闭包忽略传入的 canvas bounds，改从 ScrollHandle 读容器稳定坐标 + 当前
    // offset/max_offset 算绝对坐标，thumb 钉在右内侧不随内容滚动（对齐 rust
    // paint.rs::scrollbar_geometry + render.rs 的 overlay 绘制）。
    if overflow_scroll {
        if let Some(handle) = scrolls.get(&n.nid).cloned() {
            let alpha_cell = bar_alpha.clone();
            el = el.child(
                gpui_canvas(
                    move |_bounds, _window, _cx| handle.clone(),
                    move |_bounds, handle, window, _cx| {
                        let alpha = f32::from_bits(alpha_cell.load(Ordering::Relaxed));
                        if alpha <= 0.01 {
                            return;
                        }
                        let b = handle.bounds();
                        let ch = f32::from(b.size.height);
                        let cw = f32::from(b.size.width);
                        let cx0 = f32::from(b.left());
                        let cy0 = f32::from(b.top());
                        // scroll-top（向下为正）= -offset.y；内容高 = 视口 + max_offset。
                        let scroll_top = -f32::from(handle.offset().y);
                        let max_off = f32::from(handle.max_offset().y).max(0.0);
                        let content_h = ch + max_off;
                        if let Some(sb) = crate::scrollbar::geometry(
                            cx0, cy0, cw, ch, content_h, scroll_top, alpha,
                        ) {
                            let a = (sb.alpha * 0.55 * 255.0) as u8;
                            window.paint_quad(
                                gpui::fill(
                                    gpui::Bounds {
                                        origin: point(px(sb.x), px(sb.thumb_y)),
                                        size: Size::new(
                                            px(crate::scrollbar::SB_TRACK_W),
                                            px(sb.thumb_h),
                                        ),
                                    },
                                    gpui::Rgba {
                                        r: 120.0 / 255.0,
                                        g: 120.0 / 255.0,
                                        b: 128.0 / 255.0,
                                        a: a as f32 / 255.0,
                                    },
                                )
                                .corner_radii(px(crate::scrollbar::SB_TRACK_W * 0.5)),
                            );
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            );
        }
    }
    // click 事件：节点声明了任意交互事件（onClick/onTap/onInput…）→ 挂 stateful
    // id + on_click，命中测试交给 GPUI（这正是相对自研 hit 的简化点）。事件名
    // 回传节点声明的第一个事件（Input 是 onInput，Button 是 onClick），host 翻译
    // 层按名字派发对应 handler。overflow:scroll 也需 id 才能跨帧保留滚动偏移。
    // 注意 .id() 会把 Div 变成 Stateful<Div>（类型变化），所以放在 children 之后收尾。
    // pointer-events:none：节点自身不作为鼠标目标（仍绘制，后代照常命中，CSS
    // 命中语义，对齐 rust paint.rs:2033）。此处跳过 on_click 挂载——GPUI 的 hitbox
    // 由 click 监听器触发插入，不挂即不命中；后代元素各自独立渲染，不受影响。
    let pe_none = n
        .prop("pointer-events")
        .map(|s| s.trim().eq_ignore_ascii_case("none"))
        .unwrap_or(false);
    let has_events = !n.events.is_empty();
    let mut out: AnyElement = if has_events || overflow_scroll {
        let nid = n.nid;
        let ev_name = n
            .events
            .first()
            .cloned()
            .unwrap_or_else(|| "onClick".to_string());
        let mut el = el.id(ElementId::Name(SharedString::from(format!("n{}", nid))));
        // overflow:scroll 容器 track ScrollHandle：让 sticky 后代能读滚动偏移，
        // 同时与 element id 一起跨帧保留滚动位置。
        if overflow_scroll {
            if let Some(handle) = scrolls.get(&nid).cloned() {
                el = el.track_scroll(&handle);
            }
        }
        if has_events && !pe_none {
            // 手势起点：元素级按下记录命中节点 + 坐标，喂长按/轻扫状态机。
            // 用 cx.listener 拿 &mut FrameView；时间基准 motion_origin 与 ticker 共用。
            let g_nid = nid.to_string();
            el.on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _window, _cx| {
                    let now_ms = this.motion_origin.elapsed().as_millis();
                    this.gesture.pointer_down(
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        &g_nid,
                        now_ms,
                    );
                }),
            )
            .on_click(cx.listener(move |_this, ev: &ClickEvent, _window, _cx| {
                // 官方 gpui 0.3.0：ClickEvent 是枚举（Mouse/Keyboard/Touch）。
                let (x, y) = match ev {
                    ClickEvent::Mouse(m) => {
                        (f32::from(m.up.position.x), f32::from(m.up.position.y))
                    }
                    _ => (0.0, 0.0),
                };
                crate::events::fire_event("click", &nid.to_string(), &ev_name, x, y);
            }))
            .into_any_element()
        } else {
            el.into_any_element()
        }
    } else {
        el.into_any_element()
    };

    // 浮层定位（gx-role=popover）：用 GPUI 原生 deferred + anchored 把菜单浮在
    // 上层并按 placement 贴锚点，自带窗口避让（SwitchAnchor），对齐 rust
    // paint.rs place_overlay 的 side/align 语义。popover 在 flex 流里排在
    // trigger 之后，其布局原点即"trigger 下方"，anchored 以此为锚点：
    // bottom-start(TopLeft) 原位贴锚、top-*(Bottom*) 翻到锚点上方。
    // scrim 遮罩已在属性阶段设为 absolute+inset0 铺满，这里用 deferred 提升
    // 到普通内容之上、popover 之下（priority 0）。
    if n.prop("gx-role").map(|s| s.eq_ignore_ascii_case("popover")).unwrap_or(false) {
        let (side, align, offset) = parse_placement(n);
        let anchor = placement_anchor(side, align);
        // anchored 以 popover 自身布局原点为锚点；该原点已在 trigger 下方，
        // 故 offset 只做微调（bottom 向下、top 向上各 offset px）。
        let off = if side == "top" { -offset } else { offset };
        out = deferred(anchored().anchor(anchor).offset(point(px(0.0), px(off))).child(out))
            .into_any_element();
    } else if is_scrim {
        out = deferred(out).into_any_element();
    }
    out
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

/// CSS 1~4 值简写解析（padding/margin 通用），对齐 rust 后端 style.rs::parse_edges：
///   1 值=四边；2 值=上下/左右；3 值=上/左右/下；4 值=上/右/下/左。
/// 返回 [top, right, bottom, left]；非法或 0 值返回 None。
fn parse_edges(s: &str) -> Option<[f32; 4]> {
    let parts: Vec<f32> = s
        .split_whitespace()
        .map(|t| t.trim().trim_end_matches("px").trim().parse::<f32>())
        .collect::<Result<_, _>>()
        .ok()?;
    match parts.len() {
        1 => Some([parts[0]; 4]),
        2 => Some([parts[0], parts[1], parts[0], parts[1]]),
        3 => Some([parts[0], parts[1], parts[2], parts[1]]),
        4 => Some([parts[0], parts[1], parts[2], parts[3]]),
        _ => None,
    }
}

/// CSS `flex-wrap` → GPUI FlexWrap，对齐 rust paint.rs::wrap_of。
fn flex_wrap(n: &SceneNode) -> gpui::FlexWrap {
    match n.prop("flex-wrap").map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "wrap" => gpui::FlexWrap::Wrap,
        Some(v) if v == "wrap-reverse" => gpui::FlexWrap::WrapReverse,
        _ => gpui::FlexWrap::NoWrap,
    }
}

/// CSS `align-content` → GPUI AlignContent，对齐 rust paint.rs::align_content_of。
fn align_content_of(n: &SceneNode) -> Option<gpui::AlignContent> {
    use gpui::AlignContent;
    match n.prop("align-content").map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "center" => Some(AlignContent::Center),
        Some(v) if v == "flex-start" || v == "start" => Some(AlignContent::FlexStart),
        Some(v) if v == "flex-end" || v == "end" => Some(AlignContent::FlexEnd),
        Some(v) if v == "space-between" => Some(AlignContent::SpaceBetween),
        Some(v) if v == "space-around" => Some(AlignContent::SpaceAround),
        Some(v) if v == "space-evenly" => Some(AlignContent::SpaceEvenly),
        Some(v) if v == "stretch" => Some(AlignContent::Stretch),
        _ => None,
    }
}

/// flex 布局因子。None 表示属性未出现（保留 GPUI 默认 grow=0/shrink=1/basis=auto）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct FlexStyle {
    grow: Option<f32>,
    shrink: Option<f32>,
    /// flex-basis 像素值（0 等分值场景关键：basis=auto 时 flex:1 无法等分）。
    basis: Option<f32>,
}

/// 解析 flex 相关属性，语义对齐 rust 后端 paint.rs（CSS / React Native Yoga）：
///   - `flex: none`     → grow=0, shrink=0
///   - `flex: auto`     → grow=1, shrink=1
///   - `flex: <n>`      → grow=n, shrink=1, basis=0（Taffy 默认 basis=auto 会按内容
///                        宽度打底，等分/铺满必须 basis=0）
///   - `flex: g s [b]`  → grow=g, shrink=s, basis=b（b 可为 px 数值）
///   - 显式 `flex-grow`/`flex-shrink`/`flex-basis` 覆盖简写值
/// grow/shrink 均 clamp 到 >=0（GPUI/taffy 要求非负）。非法/缺省忽略。
fn parse_flex(n: &SceneNode) -> FlexStyle {
    let mut out = FlexStyle {
        grow: None,
        shrink: None,
        basis: None,
    };
    if let Some(raw) = n.prop("flex") {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "none" => {
                out.grow = Some(0.0);
                out.shrink = Some(0.0);
            }
            "auto" => {
                out.grow = Some(1.0);
                out.shrink = Some(1.0);
            }
            _ => {
                let parts: Vec<&str> = s.split_whitespace().collect();
                if parts.len() == 1 {
                    if let Ok(num) = parts[0].parse::<f32>() {
                        out.grow = Some(num.max(0.0));
                        out.shrink = Some(1.0);
                        out.basis = Some(0.0);
                    }
                } else if parts.len() >= 2 {
                    if let (Ok(g), Ok(sh)) = (parts[0].parse::<f32>(), parts[1].parse::<f32>()) {
                        out.grow = Some(g.max(0.0));
                        out.shrink = Some(sh.max(0.0));
                    }
                    if let Some(b) = parts.get(2).and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok()) {
                        out.basis = Some(b);
                    }
                }
            }
        }
    }
    // 显式 longhand 覆盖简写。
    if let Some(v) = n.px("flex-grow") {
        out.grow = Some(v.max(0.0));
    }
    if let Some(v) = n.px("flex-shrink") {
        out.shrink = Some(v.max(0.0));
    }
    if let Some(v) = n.px("flex-basis") {
        out.basis = Some(v);
    }
    out
}

/// CSS `overflow` → GPUI 两轴 Overflow（对齐 rust 后端 parse_style.overflow）：
/// hidden→Hidden、scroll/auto→Scroll、clip→Clip、其余（含 visible/缺省）→Visible。
/// 返回 (x, y)；CSS 单值同时作用于两轴。
fn parse_overflow(n: &SceneNode) -> (Overflow, Overflow) {
    let ov = match n.prop("overflow").map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "hidden" => Overflow::Hidden,
        Some(v) if v == "scroll" || v == "auto" => Overflow::Scroll,
        Some(v) if v == "clip" => Overflow::Clip,
        _ => Overflow::Visible,
    };
    (ov, ov)
}

/// `z-index` → i32（对齐 rust 后端 parse_style：parse_px 后转 i32，缺省 0）。
/// 负数垫底、正数置顶，同值保持文档序（稳定排序）。
fn z_index_of(n: &SceneNode) -> i32 {
    n.prop("z-index")
        .and_then(|s| s.trim().trim_end_matches("px").parse::<f32>().ok())
        .unwrap_or(0.0) as i32
}

/// 解析浮层定位协议 gx-placement / gx-offset（与 rust paint.rs parse_placement
/// 同语义）：side ∈ {bottom,top}，align ∈ {start,center,end}，offset 默认 6px。
/// 非法/缺省回退 (bottom, start, 6.0)。
fn parse_placement(n: &SceneNode) -> (&'static str, &'static str, f32) {
    let raw = n.prop("gx-placement").unwrap_or("").trim().to_ascii_lowercase();
    let parts: Vec<&str> = raw.split('-').collect();
    let side = match parts.first().copied() {
        Some("top") => "top",
        _ => "bottom",
    };
    let align = match parts.get(1).copied() {
        Some("center") => "center",
        Some("end") => "end",
        _ => "start",
    };
    let offset = n.px("gx-offset").unwrap_or(6.0);
    (side, align, offset)
}

/// placement → GPUI anchored 的锚角：side 决定浮层贴锚点的上/下边，
/// align 决定左/中/右。bottom-start → 左上角贴锚点（浮层在锚点下方），
/// top-end → 右下角贴锚点（浮层在锚点上方、右对齐）。与 rust place_overlay
/// 的 side/align 语义对齐；GPUI anchored 自带窗口避让（SwitchAnchor）。
fn placement_anchor(side: &str, align: &str) -> gpui::Anchor {
    match (side, align) {
        ("top", "start") => gpui::Anchor::BottomLeft,
        ("top", "center") => gpui::Anchor::BottomCenter,
        ("top", "end") => gpui::Anchor::BottomRight,
        ("bottom", "center") => gpui::Anchor::TopCenter,
        ("bottom", "end") => gpui::Anchor::TopRight,
        _ => gpui::Anchor::TopLeft,
    }
}

impl SceneNode {
    /// font-weight / weight 属性（对齐 rust 后端 font_weight_from_props 语义）：
    /// "bold"/"bolder"→700、"normal"/"lighter"→400、数值 clamp(100..900)。
    fn weight_prop(&self) -> Option<f32> {
        let raw = self.prop("font-weight").or(self.prop("weight"))?;
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            return None;
        }
        if t == "bold" || t == "bolder" {
            return Some(700.0);
        }
        if t == "normal" || t == "lighter" {
            return Some(400.0);
        }
        t.trim_end_matches("px").parse::<f32>().ok().map(|v| v.clamp(100.0, 900.0))
    }
}

/// 启动 GPUI 应用线程（每个进程一次；多窗口为 M2 任务）。
/// 阻塞直到应用退出（在专用线程上调用）。
pub fn run_app(title: String, size: Size<f32>, rx: mpsc::UnboundedReceiver<FrameMsg>) {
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
    gpui_platform::application().run(move |cx: &mut App| {
        let mirror = cx.new(|_| Mirror::default());
        let bounds = Bounds::centered(None, Size::new(px(size.width), px(size.height)), cx);
        // 官方 gpui 0.3.0 open_window 返回 Task<Result<WindowHandle>>（CE 版同步返回），
        // build 闭包要求 'static：先 clone 一份 mirror 交给闭包，原件留给下方 spawn 投帧。
        // 按官方范式 detach_and_log_err：窗口创建失败记录日志而非 panic（FFI 边界安全）。
        let view_mirror = mirror.clone();
        cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(SharedString::from(title)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| FrameView {
                        mirror: view_mirror.clone(),
                        _resize_sub: None,
                        focus_handle: cx.focus_handle(),
                        ime_text: String::new(),
                        animator: Animator::new(),
                        anim_origin: Instant::now(),
                        scroll_handles: HashMap::new(),
                        scroll_flings: HashMap::new(),
                        scrollbar_alpha: Arc::new(AtomicU32::new(0.0f32.to_bits())),
                        // 初始设为很久以前 → 首帧 alpha=0（滚动条隐藏，对齐 rust
                        // 后端 scrollbar_alpha 初始 0）；只有实际滚动才显示。
                        scroll_last_active: Instant::now() - Duration::from_secs(10),
                        gesture: GestureMachine::new(),
                        motion_origin: Instant::now(),
                        _anim_ticker: None,
                    });
                    // 根 view 常驻聚焦：GX 自绘输入框不占 GPUI 原生焦点，须主动
                    // focus 才能让平台把 IME commit/preedit 送进 InputHandler。
                    let fh = view.read(cx).focus_handle.clone();
                    fh.focus(window, cx);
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
                    // 动画 ticker：GPUI 是保留模式，transition/声明式动画需逐帧采样。
                    // 每 ~16ms 检查镜像树是否声明动画或 Animator 仍有活跃过渡，
                    // 是则 notify 触发下一帧 render（render 内做采样 + 事件回投）。
                    // WeakEntity 升级失败（窗口关闭）即退出；Task 存入 view 保活。
                    let weak = view.downgrade();
                    let ticker = cx.spawn(async move |cx: &mut AsyncApp| {
                        loop {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(16))
                                .await;
                            let Some(view) = weak.upgrade() else { break };
                            // 一次 update 内完成：滚动惯性逐帧推进（写回 offset）、
                            // 手势长按判定（回投事件），并汇总是否需要下一帧重绘。
                            let need = view.update(cx, |this, cx| {
                                let scroll_moved = this.tick_scroll_flings();
                                let bar_alpha_changed = this.tick_scrollbar();
                                this.tick_gesture();
                                let gesture_armed = this.gesture.is_armed();
                                let tree_anim = this
                                    .mirror
                                    .read(cx)
                                    .root
                                    .as_ref()
                                    .map(|r| animation::tree_has_animation(r))
                                    .unwrap_or(false);
                                tree_anim
                                    || this.animator.is_active()
                                    || scroll_moved
                                    || bar_alpha_changed
                                    || gesture_armed
                            });
                            if need {
                                let _ = view.update(cx, |_, cx| cx.notify());
                            }
                        }
                    });
                    view.update(cx, |this, _cx| this._anim_ticker = Some(ticker));
                    view
                },
            )
            .detach_and_log_err(cx);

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

#[cfg(test)]
mod tests {
    use super::*;

    fn node(props: &[(&str, &str)]) -> SceneNode {
        SceneNode {
            typ: NodeType::Div,
            kind: "div".into(),
            id: String::new(),
            nid: 1,
            text: String::new(),
            props: props
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            events: vec![],
            children: vec![],
        }
    }

    #[test]
    fn overflow_maps_css_values() {
        assert_eq!(parse_overflow(&node(&[])), (Overflow::Visible, Overflow::Visible));
        assert_eq!(
            parse_overflow(&node(&[("overflow", "hidden")])),
            (Overflow::Hidden, Overflow::Hidden)
        );
        assert_eq!(
            parse_overflow(&node(&[("overflow", "clip")])),
            (Overflow::Clip, Overflow::Clip)
        );
        assert_eq!(
            parse_overflow(&node(&[("overflow", "scroll")])),
            (Overflow::Scroll, Overflow::Scroll)
        );
        assert_eq!(
            parse_overflow(&node(&[("overflow", "auto")])),
            (Overflow::Scroll, Overflow::Scroll)
        );
        // 大小写 + 空白容错；非法/visible 回退 visible。
        assert_eq!(
            parse_overflow(&node(&[("overflow", "  HIDDEN ")])),
            (Overflow::Hidden, Overflow::Hidden)
        );
        assert_eq!(
            parse_overflow(&node(&[("overflow", "visible")])),
            (Overflow::Visible, Overflow::Visible)
        );
        assert_eq!(
            parse_overflow(&node(&[("overflow", "weird")])),
            (Overflow::Visible, Overflow::Visible)
        );
    }

    #[test]
    fn flex_grow_maps_to_taffy_factor() {
        // 缺省：不覆盖 GPUI 默认（grow=0/shrink=1/basis=auto）。
        assert_eq!(
            parse_flex(&node(&[])),
            FlexStyle {
                grow: None,
                shrink: None,
                basis: None,
            }
        );
        // flex-grow 单值（含 px 后缀），对齐 rust parse_px + max(0)。
        assert_eq!(
            parse_flex(&node(&[("flex-grow", "1")])),
            FlexStyle {
                grow: Some(1.0),
                shrink: None,
                basis: None,
            }
        );
        assert_eq!(
            parse_flex(&node(&[("flex-grow", "2.5px")])),
            FlexStyle {
                grow: Some(2.5),
                shrink: None,
                basis: None,
            }
        );
        // 负值 clamp 到 0；非法值忽略。
        assert_eq!(
            parse_flex(&node(&[("flex-grow", "-3")])),
            FlexStyle {
                grow: Some(0.0),
                shrink: None,
                basis: None,
            }
        );
        assert_eq!(
            parse_flex(&node(&[("flex-grow", "auto")])),
            FlexStyle {
                grow: None,
                shrink: None,
                basis: None,
            }
        );
    }

    #[test]
    fn flex_shorthand_maps_css_rn_semantics() {
        // flex:1 == grow1/shrink1/basis0（Taffy basis=auto 会按内容宽度打底，必须 0）。
        assert_eq!(
            parse_flex(&node(&[("flex", "1")])),
            FlexStyle {
                grow: Some(1.0),
                shrink: Some(1.0),
                basis: Some(0.0),
            }
        );
        assert_eq!(
            parse_flex(&node(&[("flex", "2")])),
            FlexStyle {
                grow: Some(2.0),
                shrink: Some(1.0),
                basis: Some(0.0),
            }
        );
        // flex:none → 不伸不缩；flex:auto → 伸+缩、basis 保持 auto。
        assert_eq!(
            parse_flex(&node(&[("flex", "none")])),
            FlexStyle {
                grow: Some(0.0),
                shrink: Some(0.0),
                basis: None,
            }
        );
        assert_eq!(
            parse_flex(&node(&[("flex", "auto")])),
            FlexStyle {
                grow: Some(1.0),
                shrink: Some(1.0),
                basis: None,
            }
        );
        // flex: g s [b] 三值形态。
        assert_eq!(
            parse_flex(&node(&[("flex", "1 0 40px")])),
            FlexStyle {
                grow: Some(1.0),
                shrink: Some(0.0),
                basis: Some(40.0),
            }
        );
        // 大小写/空白容错。
        assert_eq!(
            parse_flex(&node(&[("flex", "  NONE ")])),
            FlexStyle {
                grow: Some(0.0),
                shrink: Some(0.0),
                basis: None,
            }
        );
    }

    #[test]
    fn flex_longhand_overrides_shorthand() {
        // 显式 flex-grow/shrink/basis 覆盖 flex 简写（对齐 rust 后端顺序）。
        assert_eq!(
            parse_flex(&node(&[("flex", "none"), ("flex-grow", "2"), ("flex-basis", "10px")])),
            FlexStyle {
                grow: Some(2.0),
                shrink: Some(0.0),
                basis: Some(10.0),
            }
        );
    }

    #[test]
    fn z_index_parses_signed_px_and_default() {
        assert_eq!(z_index_of(&node(&[])), 0);
        assert_eq!(z_index_of(&node(&[("z-index", "5")])), 5);
        assert_eq!(z_index_of(&node(&[("z-index", "-3")])), -3);
        assert_eq!(z_index_of(&node(&[("z-index", "12px")])), 12);
        assert_eq!(z_index_of(&node(&[("z-index", "2.9")])), 2); // 截断对齐 rust `as i32`
        assert_eq!(z_index_of(&node(&[("z-index", "auto")])), 0); // 非法回退
    }

    #[test]
    fn z_index_stable_sort_keeps_document_order() {
        // 稳定排序：同 z-index 的节点保持原文档序。
        let mut nodes = vec![
            node(&[("z-index", "1")]),
            node(&[("z-index", "-1")]),
            node(&[("z-index", "1")]),
            node(&[]), // 默认 0
        ];
        nodes.sort_by_key(|c| z_index_of(c));
        let zs: Vec<i32> = nodes.iter().map(|c| z_index_of(c)).collect();
        assert_eq!(zs, vec![-1, 0, 1, 1]);
    }

    #[test]
    fn placement_maps_side_align_and_offset() {
        // 默认 bottom-start，offset 6。
        assert_eq!(parse_placement(&node(&[])), ("bottom", "start", 6.0));
        assert_eq!(
            parse_placement(&node(&[("gx-placement", "bottom-end"), ("gx-offset", "10")])),
            ("bottom", "end", 10.0)
        );
        assert_eq!(
            parse_placement(&node(&[("gx-placement", "top-start"), ("gx-offset", "2px")])),
            ("top", "start", 2.0)
        );
        // 大小写/空白容错；center；非法 side 回退 bottom。
        assert_eq!(
            parse_placement(&node(&[("gx-placement", "  TOP-CENTER ")])),
            ("top", "center", 6.0)
        );
        assert_eq!(
            parse_placement(&node(&[("gx-placement", "left-start")])),
            ("bottom", "start", 6.0)
        );
    }

    #[test]
    fn placement_to_anchor_corners() {
        // bottom-start → 浮层左上角贴锚点；top-end → 右下角贴锚点（与 rust
        // place_overlay 的 side/align 语义一致）。GPUI anchored 自动窗口避让。
        assert!(matches!(placement_anchor("bottom", "start"), gpui::Anchor::TopLeft));
        assert!(matches!(placement_anchor("bottom", "end"), gpui::Anchor::TopRight));
        assert!(matches!(placement_anchor("bottom", "center"), gpui::Anchor::TopCenter));
        assert!(matches!(placement_anchor("top", "start"), gpui::Anchor::BottomLeft));
        assert!(matches!(placement_anchor("top", "end"), gpui::Anchor::BottomRight));
        assert!(matches!(placement_anchor("top", "center"), gpui::Anchor::BottomCenter));
    }

    #[test]
    fn parse_edges_shorthand_1_to_4_values() {
        // 1~4 值 CSS 简写，对齐 rust style.rs::parse_edges。
        assert_eq!(parse_edges("10"), Some([10.0, 10.0, 10.0, 10.0]));
        assert_eq!(parse_edges("10px"), Some([10.0, 10.0, 10.0, 10.0]));
        assert_eq!(parse_edges("10 20"), Some([10.0, 20.0, 10.0, 20.0]));
        assert_eq!(parse_edges("10 20 30"), Some([10.0, 20.0, 30.0, 20.0]));
        assert_eq!(parse_edges("10 20 30 40"), Some([10.0, 20.0, 30.0, 40.0]));
        assert_eq!(
            parse_edges(" 1px 2px  3px 4px "),
            Some([1.0, 2.0, 3.0, 4.0])
        );
        // 非法/空/超量返回 None（走缺省）。
        assert_eq!(parse_edges(""), None);
        assert_eq!(parse_edges("a b"), None);
        assert_eq!(parse_edges("1 2 3 4 5"), None);
    }

    #[test]
    fn flex_wrap_parses_css_values() {
        assert!(matches!(flex_wrap(&node(&[])), gpui::FlexWrap::NoWrap));
        assert!(matches!(
            flex_wrap(&node(&[("flex-wrap", "wrap")])),
            gpui::FlexWrap::Wrap
        ));
        assert!(matches!(
            flex_wrap(&node(&[("flex-wrap", "wrap-reverse")])),
            gpui::FlexWrap::WrapReverse
        ));
        assert!(matches!(
            flex_wrap(&node(&[("flex-wrap", "nowrap")])),
            gpui::FlexWrap::NoWrap
        ));
        // 大小写/空白容错；非法回退 NoWrap。
        assert!(matches!(
            flex_wrap(&node(&[("flex-wrap", "  WRAP ")])),
            gpui::FlexWrap::Wrap
        ));
        assert!(matches!(
            flex_wrap(&node(&[("flex-wrap", "bogus")])),
            gpui::FlexWrap::NoWrap
        ));
    }

    #[test]
    fn align_content_parses_css_values() {
        use gpui::AlignContent;
        assert!(matches!(align_content_of(&node(&[])), None));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "center")])),
            Some(AlignContent::Center)
        ));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "flex-start")])),
            Some(AlignContent::FlexStart)
        ));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "start")])),
            Some(AlignContent::FlexStart)
        ));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "space-between")])),
            Some(AlignContent::SpaceBetween)
        ));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "space-evenly")])),
            Some(AlignContent::SpaceEvenly)
        ));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "stretch")])),
            Some(AlignContent::Stretch)
        ));
        assert!(matches!(
            align_content_of(&node(&[("align-content", "bogus")])),
            None
        ));
    }

    // ===== P1 文本/交互类：text-align / white-space / letter-spacing / cursor =====

    #[test]
    fn text_align_maps_css_values() {
        use gpui::TextAlign;
        assert!(matches!(text_align_of(&node(&[])), None), "未声明继承父值");
        assert!(matches!(
            text_align_of(&node(&[("text-align", "center")])),
            Some(TextAlign::Center)
        ));
        assert!(matches!(
            text_align_of(&node(&[("text-align", "right")])),
            Some(TextAlign::Right)
        ));
        assert!(
            matches!(
                text_align_of(&node(&[("text-align", "end")])),
                Some(TextAlign::Right)
            ),
            "end 与 right 等价（对齐 rust text_align_of）"
        );
        assert!(matches!(
            text_align_of(&node(&[("text-align", "left")])),
            Some(TextAlign::Left)
        ));
        assert!(matches!(
            text_align_of(&node(&[("text-align", "start")])),
            Some(TextAlign::Left)
        ));
        // 大小写 / 空白容错。
        assert!(matches!(
            text_align_of(&node(&[("text-align", "  CENTER ")])),
            Some(TextAlign::Center)
        ));
        // justify GPUI 无对应值 → 不覆盖（继承父值，对齐 rust 兜底 0）。
        assert!(matches!(
            text_align_of(&node(&[("text-align", "justify")])),
            None
        ));
    }

    #[test]
    fn white_space_maps_css_values() {
        use gpui::WhiteSpace;
        assert!(matches!(white_space_of(&node(&[])), None));
        assert!(matches!(
            white_space_of(&node(&[("white-space", "nowrap")])),
            Some(WhiteSpace::Nowrap)
        ));
        assert!(
            matches!(
                white_space_of(&node(&[("white-space", "pre")])),
                Some(WhiteSpace::Nowrap)
            ),
            "pre 归 Nowrap（对齐 rust white_space_nowrap）"
        );
        assert!(matches!(
            white_space_of(&node(&[("white-space", "normal")])),
            Some(WhiteSpace::Normal)
        ));
        assert!(matches!(
            white_space_of(&node(&[("white-space", "pre-wrap")])),
            Some(WhiteSpace::Normal)
        ));
        assert!(matches!(
            white_space_of(&node(&[("white-space", "  NOWRAP ")])),
            Some(WhiteSpace::Nowrap)
        ));
        assert!(matches!(
            white_space_of(&node(&[("white-space", "bogus")])),
            None
        ));
    }

    #[test]
    fn line_clamp_parses_css_values() {
        assert_eq!(parse_line_clamp("3"), Some(3));
        assert_eq!(parse_line_clamp("2.9"), Some(2)); // 截断对齐 rust `as usize`
        assert_eq!(parse_line_clamp("0"), Some(0));
        assert_eq!(parse_line_clamp("auto"), Some(0));
        assert_eq!(parse_line_clamp("none"), Some(0));
        assert_eq!(parse_line_clamp(""), Some(0));
        assert_eq!(parse_line_clamp("-1"), Some(0)); // 负数过滤
        assert_eq!(parse_line_clamp("bogus"), Some(0));
    }

    #[test]
    fn text_overflow_and_line_clamp_inherit() {
        let parent = inherit_from(
            &node(&[("line-clamp", "2"), ("text-overflow", "ellipsis")]),
            TextInherit::default(),
        );
        assert_eq!(parent.line_clamp, 2);
        assert!(parent.ellipsis);
        // 未声明则继承父值。
        let child = inherit_from(&node(&[]), parent);
        assert_eq!(child.line_clamp, 2);
        assert!(child.ellipsis);
        // 自身覆盖 line-clamp 不影响 ellipsis。
        let override_ = inherit_from(&node(&[("line-clamp", "4")]), parent);
        assert_eq!(override_.line_clamp, 4);
        assert!(override_.ellipsis);
    }

    #[test]
    fn cursor_maps_css_keywords() {
        use gpui::CursorStyle;
        assert!(
            matches!(cursor_style_of(&node(&[])), None),
            "未声明保留系统默认"
        );
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "pointer")])),
            Some(CursorStyle::PointingHand)
        ));
        assert!(
            matches!(
                cursor_style_of(&node(&[("cursor", "hand")])),
                Some(CursorStyle::PointingHand)
            ),
            "hand 别名"
        );
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "text")])),
            Some(CursorStyle::IBeam)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "crosshair")])),
            Some(CursorStyle::Crosshair)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "grab")])),
            Some(CursorStyle::OpenHand)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "grabbing")])),
            Some(CursorStyle::ClosedHand)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "ew-resize")])),
            Some(CursorStyle::ResizeLeftRight)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "ns-resize")])),
            Some(CursorStyle::ResizeUpDown)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "not-allowed")])),
            Some(CursorStyle::OperationNotAllowed)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "default")])),
            Some(CursorStyle::Arrow)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "  POINTER ")])),
            Some(CursorStyle::PointingHand)
        ));
        assert!(matches!(
            cursor_style_of(&node(&[("cursor", "bogus")])),
            None
        ));
    }

    #[test]
    fn text_inherit_overrides_and_inherits() {
        // 自身 props 覆盖继承值。
        let parent = TextInherit::default();
        let child = inherit_from(
            &node(&[("text-align", "center"), ("letter-spacing", "2.5px")]),
            parent,
        );
        assert!(matches!(child.align, gpui::TextAlign::Center));
        assert_eq!(
            child.letter_spacing,
            Some(2.5),
            "letter-spacing 纯数值/px 解析"
        );
        // 未声明则该字段继承父值。
        let grandchild = inherit_from(&node(&[]), child);
        assert!(
            matches!(grandchild.align, gpui::TextAlign::Center),
            "text-align 继承"
        );
        assert_eq!(grandchild.letter_spacing, Some(2.5), "letter-spacing 继承");
        // 单独覆盖某一字段不影响其余继承字段。
        let overriding = inherit_from(&node(&[("text-align", "right")]), child);
        assert!(matches!(overriding.align, gpui::TextAlign::Right));
        assert_eq!(overriding.letter_spacing, Some(2.5));
        // 纯数值 letter-spacing（无 px 后缀）。
        let numeric = inherit_from(&node(&[("letter-spacing", "1")]), parent);
        assert_eq!(numeric.letter_spacing, Some(1.0));
    }

    #[test]
    fn white_space_inherits_when_undeclared() {
        let parent = inherit_from(&node(&[("white-space", "nowrap")]), TextInherit::default());
        assert!(matches!(parent.ws, gpui::WhiteSpace::Nowrap));
        let child = inherit_from(&node(&[]), parent);
        assert!(
            matches!(child.ws, gpui::WhiteSpace::Nowrap),
            "white-space 继承"
        );
    }
}
