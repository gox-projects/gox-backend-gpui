//! 手势识别状态机（L4 输入转换层，GPUI 移植）：长按 press-and-hold + 轻扫 swipe。
//! 语义逐行对齐 gox-backend/rust/rust/src/gesture.rs —— 与 drag 并行、互不干扰：
//! 两者各自消费同一 pointer_down/move/up 序列，drag 判"位移越阈值的拖拽"，本
//! 状态机判"驻留超时"与"快速定向滑动"。纯逻辑、不依赖 gpui/winit，便于单测；
//! 事件回投由调用方（gpui_app.rs）完成。

/// 手势阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GesturePhase {
    Idle,
    /// 已按下，计时/位移判定中。
    Armed,
    /// 已判为长按（长按时长到），继续移动不再产生 swipe。
    LongPressed,
}

/// 轻扫主方向（按位移较大的轴判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwipeDir {
    Left,
    Right,
    Up,
    Down,
}

/// 手势信号（尚未序列化为 wire）。
#[derive(Debug, Clone, PartialEq)]
pub enum GestureSignal {
    /// 长按触发：node = 按下命中的节点。
    LongPress { node: String },
    /// 轻扫触发：node = 按下命中的节点；dir = 主方向；dx/dy = 总位移。
    Swipe { node: String, dir: SwipeDir, dx: f32, dy: f32 },
}

/// 长按 + 轻扫状态机。
///
/// 时序：
/// - pointer_down：记录起点、节点、起始时刻，进入 Armed。
/// - tick(now)：Armed 且驻留超过 long_press_ms → 发 LongPress，进入 LongPressed。
/// - pointer_move：仅更新末位置（不即时判定 swipe，避免误吞拖拽）。
/// - pointer_up：Armed（未长按）且位移超过 swipe_dist → 发 Swipe（方向按主轴）。
///
/// 长按与轻扫互斥：一旦长按触发，抬起不再发 swipe；一旦位移越过轻扫阈值后
/// 仍驻留到长按时间，也不会补发长按（快速滑动不应触发长按）。
#[derive(Debug, Clone)]
pub struct GestureMachine {
    phase: GesturePhase,
    start_x: f32,
    start_y: f32,
    last_x: f32,
    last_y: f32,
    start_ms: u128,
    node: String,
    long_press_ms: u128,
    swipe_dist: f32,
}

impl GestureMachine {
    /// 默认长按 500ms、轻扫阈值 24px（逻辑像素）。
    pub fn new() -> Self {
        Self::with_config(500, 24.0)
    }

    pub fn with_config(long_press_ms: u128, swipe_dist: f32) -> Self {
        Self {
            phase: GesturePhase::Idle,
            start_x: 0.0,
            start_y: 0.0,
            last_x: 0.0,
            last_y: 0.0,
            start_ms: 0,
            node: String::new(),
            long_press_ms,
            swipe_dist: swipe_dist.max(1.0),
        }
    }

    pub fn phase(&self) -> GesturePhase {
        self.phase
    }

    /// 是否处于进行中的手势（Armed 计时中 / 已长按）：ticker 据此决定是否
    /// 持续逐帧 tick 以判定长按。Idle 时零开销。
    pub fn is_armed(&self) -> bool {
        self.phase != GesturePhase::Idle
    }

    fn clear(&mut self) {
        self.phase = GesturePhase::Idle;
        self.node.clear();
    }

    /// 按下：记录起点与节点，进入 Armed。
    pub fn pointer_down(&mut self, x: f32, y: f32, node: &str, now_ms: u128) {
        self.phase = GesturePhase::Armed;
        self.start_x = x;
        self.start_y = y;
        self.last_x = x;
        self.last_y = y;
        self.start_ms = now_ms;
        self.node = node.to_string();
    }

    /// 指针移动：仅更新末位置（swipe 在抬起时判定）。
    pub fn pointer_move(&mut self, x: f32, y: f32) {
        if self.phase == GesturePhase::Armed {
            self.last_x = x;
            self.last_y = y;
        }
    }

    /// 逐帧推进：Armed 且驻留超过阈值 → 发长按并进入 LongPressed。
    /// 若期间位移已越过轻扫阈值，则判定为"快速滑动"——取消长按可能，
    /// 静默转 Idle，避免滑动中途弹长按菜单。
    pub fn tick(&mut self, now_ms: u128) -> Vec<GestureSignal> {
        if self.phase != GesturePhase::Armed {
            return Vec::new();
        }
        let dx = self.last_x - self.start_x;
        let dy = self.last_y - self.start_y;
        if (dx * dx + dy * dy).sqrt() >= self.swipe_dist {
            // 已越过轻扫阈值：交给 pointer_up 判方向，不再触发长按。
            return Vec::new();
        }
        if now_ms.saturating_sub(self.start_ms) >= self.long_press_ms {
            self.phase = GesturePhase::LongPressed;
            return vec![GestureSignal::LongPress { node: self.node.clone() }];
        }
        Vec::new()
    }

    /// 抬起：Armed（未长按）且位移越过阈值 → 发轻扫；其余仅清理。
    pub fn pointer_up(&mut self, _x: f32, _y: f32) -> Vec<GestureSignal> {
        match self.phase {
            GesturePhase::Armed => {
                let dx = self.last_x - self.start_x;
                let dy = self.last_y - self.start_y;
                if (dx * dx + dy * dy).sqrt() >= self.swipe_dist {
                    let dir = if dx.abs() >= dy.abs() {
                        if dx > 0.0 { SwipeDir::Right } else { SwipeDir::Left }
                    } else if dy > 0.0 {
                        SwipeDir::Down
                    } else {
                        SwipeDir::Up
                    };
                    let node = self.node.clone();
                    self.clear();
                    return vec![GestureSignal::Swipe { node, dir, dx, dy }];
                }
                self.clear();
                Vec::new()
            }
            _ => {
                self.clear();
                Vec::new()
            }
        }
    }

    /// 取消（如窗口失焦 / 拖拽先行触发）：静默清理。
    pub fn cancel(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_and_hold_fires_longpress_once() {
        let mut m = GestureMachine::new();
        m.pointer_down(10.0, 10.0, "cell-1", 1000);
        assert!(m.tick(1000 + 499).is_empty(), "未到阈值不触发");
        assert_eq!(m.tick(1000 + 500), vec![GestureSignal::LongPress { node: "cell-1".into() }]);
        assert_eq!(m.phase(), GesturePhase::LongPressed);
        // LongPressed 后不再重复触发。
        assert!(m.tick(1000 + 800).is_empty());
        // 长按后抬起不发 swipe。
        assert!(m.pointer_up(10.0, 10.0).is_empty());
    }

    #[test]
    fn quick_swipe_fires_direction() {
        let mut m = GestureMachine::new();
        m.pointer_down(100.0, 100.0, "list", 0);
        m.pointer_move(40.0, 102.0); // 左滑 60px
        // 即使驻留超时，越过轻扫阈值后不触发长按。
        assert!(m.tick(600).is_empty());
        assert_eq!(
            m.pointer_up(40.0, 102.0),
            vec![GestureSignal::Swipe { node: "list".into(), dir: SwipeDir::Left, dx: -60.0, dy: 2.0 }]
        );
    }

    #[test]
    fn swipe_uses_major_axis() {
        let mut m = GestureMachine::new();
        m.pointer_down(50.0, 200.0, "list", 0);
        m.pointer_move(55.0, 260.0); // 上滑为主
        assert_eq!(
            m.pointer_up(55.0, 260.0),
            vec![GestureSignal::Swipe { node: "list".into(), dir: SwipeDir::Down, dx: 5.0, dy: 60.0 }]
        );
    }

    #[test]
    fn small_move_release_is_plain_click() {
        let mut m = GestureMachine::new();
        m.pointer_down(10.0, 10.0, "btn", 0);
        m.pointer_move(12.0, 11.0);
        assert!(m.pointer_up(12.0, 11.0).is_empty());
    }

    #[test]
    fn cancel_clears_state() {
        let mut m = GestureMachine::new();
        m.pointer_down(10.0, 10.0, "btn", 0);
        m.cancel();
        assert_eq!(m.phase(), GesturePhase::Idle);
        assert!(m.tick(1000).is_empty());
    }

    #[test]
    fn config_clamps_threshold() {
        let m = GestureMachine::with_config(300, 0.0);
        assert!(m.swipe_dist > 0.0);
    }
}
