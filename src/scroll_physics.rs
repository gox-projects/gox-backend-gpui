//! 滚动手感物理模型（GPUI 移植）。语义逐行对齐 gox-core/runtime/scene/scroll_physics.go
//! 与 gox-backend/rust/rust/src/scroll_physics.rs，保证四端（Skia/Web/Rust/GPUI）
//! 惯性滑行与橡皮筋回弹逐值一致。纯逻辑无渲染依赖。
//!
//! 与 Rust 版唯一的模块路径差异：回弹弹簧用 `crate::spring`（本后端已同源移植的
//! 解析弹簧引擎），其余公式、常量、状态机逐行相同。

use crate::spring;

/// 惯性滑行：速度按指数衰减，位移用解析积分，帧率无关。
///   v(t) = v0·e^(-t/τ)
///   x(t) = from + v0·τ·(1 - e^(-t/τ))
#[derive(Clone, Copy, Debug)]
pub struct FlingMotion {
    from: f32,
    v0: f32,
    tau: f32,
    start_s: f64,
}

/// iOS 风格减速时间常数（秒）。v0·tau 是一次轻扫的总滑行距离。
pub const DEFAULT_FLING_TAU: f32 = 0.33;
const FLING_STOP_VEL: f32 = 8.0;

/// f64::expm1 的等价实现（Rust stable 标准库无内建 expm1，对齐 Go math.Expm1）。
/// 入参 x=-t/tau<=0：|x| 小时用泰勒展开避免 exp(x)-1 的灾难性抵消，大 |x| 时
/// exp(x)-1 平滑无抵消问题。
#[inline]
fn expm1(x: f64) -> f64 {
    if x.abs() < 1e-4 {
        x + x * x * 0.5 + x * x * x / 6.0 + x * x * x * x / 24.0
    } else {
        x.exp() - 1.0
    }
}

impl FlingMotion {
    pub fn new(from: f32, v0: f32, tau: f32, start_s: f64) -> Self {
        // 非有限输入回退：NaN 不满足 <=0 判断、+Inf 也不满足，若不显式处理
        // 会经 exp/乘法传播出 NaN。与 gox-core NewFlingMotion 对齐。
        let tau = if tau <= 0.0 || !tau.is_finite() { DEFAULT_FLING_TAU } else { tau };
        let from = if from.is_finite() { from } else { 0.0 };
        let v0 = if v0.is_finite() { v0 } else { 0.0 };
        let start_s = if start_s.is_finite() { start_s } else { 0.0 };
        // 第三轮复核 #5：不能按「最坏同向」一概钳制——反向运动时渐近终点
        // from+v0*tau 可能完全可表示，保守钳制会改变运动轨迹。用 mul_add(FMA)
        // 一次舍入求渐近终点，仅当结果真正不可表示时才按运动方向反推最大安全初速。
        // 与 gox-core NewFlingMotion 对齐。
        let v0 = if v0 != 0.0 {
            let end_pos = v0.mul_add(tau, from);
            if !end_pos.is_finite() {
                let end_cap = f32::copysign(f32::MAX, v0);
                let safe_v0 = end_cap / tau - from / tau;
                if safe_v0.is_finite() {
                    f32::copysign(safe_v0.abs() * (1.0 - 1e-7), v0)
                } else {
                    let mut v = v0;
                    while v != 0.0 {
                        if v.mul_add(tau, from).is_finite() { break; }
                        v *= 0.5;
                    }
                    v
                }
            } else {
                v0
            }
        } else {
            v0
        };
        FlingMotion { from, v0, tau, start_s }
    }

    /// 返回 (位置, 速度, 是否已静止)。速度低于阈值时报告静止，但位置仍取
    /// 当前解析值而非直接跳到渐近终点——后者会造成 v_stop*tau 的可见跳变。
    /// 与 gox-core/runtime/scene/scroll_physics.go 逐行对齐。
    pub fn sample(&self, now_s: f64) -> (f32, f32, bool) {
        // 非有限时间输入退化为起始时刻取初态，避免污染曲线。与 gox-core 对齐。
        let now_s = if now_s.is_finite() { now_s } else { self.start_s };
        let mut t = now_s - self.start_s;
        if t < 0.0 { t = 0.0; }
        let decay = (-t / self.tau as f64).exp() as f32;
        let v = self.v0 * decay;
        // -expm1(-t/tau) 代替 1-exp：小 t 下保持相对精度，语义对齐 gox-core
        // 的 math.Expm1（见本文件 expm1 辅助函数）。
        // mul_add(FMA) 计算 from + v0*(tau*factor)：即便中间乘积超出 f32 范围，
        // 只要最终位置可表示（如反向大位移）仍得有限结果，避免误截断。
        let factor = -expm1(-t / self.tau as f64) as f32;
        let pos = self.v0.mul_add(self.tau * factor, self.from);
        if v.abs() < FLING_STOP_VEL {
            return (pos, 0.0, true);
        }
        (pos, v, false)
    }
}

/// 橡皮筋饱和系数（相对视口尺寸）。
pub const RUBBER_CONSTANT: f32 = 0.55;

/// 把越界位移 x（px，正值）压缩为显示位移：(c·x)/(c+x)，c=RUBBER_CONSTANT·extent。
/// x<=0 返回 0；extent<=0 时按 1 处理避免除零。
pub fn rubber_band(x: f32, extent: f32) -> f32 {
    if x <= 0.0 || x.is_nan() { return 0.0; }
    // extent 非有限回退到 1，避免 c=Inf 时 c/x=Inf、Inf/Inf=NaN。
    let extent = if extent <= 0.0 || !extent.is_finite() { 1.0 } else { extent };
    let c = RUBBER_CONSTANT * extent;
    // 等价变形 c/(1+c/x)：x 极大时 c*x 会溢出成 Inf，此式稳定收敛到 c。
    c / (1.0 + c / x)
}

// ---- 单容器滚动惯性状态机（纯逻辑，渲染端仅做写回） ----

/// 滚轮速度增益：delta_px 转成初速度的系数（px/s per px）。
/// 一次 40px 的滚轮跳变 → 初速 40*12=480px/s → 惯性滑行约 480*0.33≈158px。
const FLING_GAIN: f32 = 12.0;
/// 初速上限，防止连续快速滚轮叠加出失控速度。
const FLING_MAX_VEL: f32 = 6000.0;

/// 单个滚动容器的惯性状态。
///
/// 语义：滚轮 delta 立即加到 pos（即时跟手），同时把速度记入 fling；随后每帧
/// `tick` 用解析解推进惯性。pos 允许越过 [min,max]（over-scroll），写回显示值时
/// 越界部分经 `rubber_band` 压缩；`tick` 末尾若速度衰减到静止且仍越界，则用
/// 弹簧把 pos 拉回最近边界，形成回弹。
#[derive(Clone, Debug)]
pub struct ScrollFling {
    pos: f32,
    vel: f32,
    min: f32,
    max: f32,
    extent: f32,
    last_s: f64,
    /// 回弹弹簧：Some((motion, target))，越界回位期间生效。
    rebound: Option<(spring::SpringMotion, f32)>,
}

impl ScrollFling {
    pub fn new(pos: f32, min: f32, max: f32, extent: f32, now_s: f64) -> Self {
        ScrollFling { pos, vel: 0.0, min, max, extent, last_s: now_s, rebound: None }
    }

    /// 更新边界/视口（场景帧到达后调用），不改变位置。
    pub fn set_bounds(&mut self, min: f32, max: f32, extent: f32) {
        self.min = min;
        self.max = max;
        self.extent = extent;
    }

    pub fn is_active(&self) -> bool {
        self.vel.abs() >= FLING_STOP_VEL || self.rebound.is_some()
    }

    /// 只读观测：当前内部物理位置（未叠加橡皮筋压缩）。供真实场景回放/诊断使用。
    pub fn pos(&self) -> f32 { self.pos }
    /// 只读观测：当前速度（px/s）。
    pub fn velocity(&self) -> f32 { self.vel }
    /// 只读观测：是否处于越界回弹态。
    pub fn is_rebounding(&self) -> bool { self.rebound.is_some() }

    /// 滚轮冲量：delta_px（px，向下为正）立即改 pos，并叠加到惯性速度。
    pub fn kick(&mut self, delta_px: f32, now_s: f64) {
        // 先把上一帧到现在的惯性推进到"当下"，保证速度连续。
        self.advance(now_s);
        self.pos += delta_px;
        self.vel = (self.vel + delta_px * FLING_GAIN).clamp(-FLING_MAX_VEL, FLING_MAX_VEL);
        self.rebound = None; // 用户再次滚动，取消回弹（速度连续）。
        self.last_s = now_s;
    }

    /// 把内部状态推进到 now_s（不改显示值）。
    fn advance(&mut self, now_s: f64) {
        let dt = (now_s - self.last_s).max(0.0) as f32;
        if dt <= 0.0 {
            return;
        }
        if let Some((motion, _target)) = self.rebound {
            let (p, _v, settled) = motion.sample(now_s);
            if settled {
                self.pos = self.clamp_to_bounds(p);
                self.vel = 0.0;
                self.rebound = None;
            } else {
                self.pos = p;
            }
        } else {
            // 指数衰减位移：pos += v*tau*(1-e^(-dt/tau))；v 同步衰减。
            let decay = (-dt / self.pos_tau()).exp();
            self.pos += self.vel * self.pos_tau() * (1.0 - decay);
            self.vel *= decay;
            if self.vel.abs() < FLING_STOP_VEL {
                self.vel = 0.0;
            }
        }
        self.last_s = now_s;
    }

    fn pos_tau(&self) -> f32 { DEFAULT_FLING_TAU }

    fn clamp_to_bounds(&self, p: f32) -> f32 {
        p.max(self.min).min(self.max)
    }

    /// 每帧推进并返回当前应写回 scroll-top 的显示值（含橡皮筋压缩）。
    pub fn tick(&mut self, now_s: f64) -> f32 {
        self.advance(now_s);
        // 惯性已停且仍越界 → 启动回弹。
        if self.rebound.is_none() && self.vel == 0.0 {
            let target = self.clamp_to_bounds(self.pos);
            if (self.pos - target).abs() > 0.5 {
                let spec = spring::preset("smooth").unwrap();
                let motion = spring::SpringMotion::new(spec, self.pos, target, 0.0, now_s);
                self.rebound = Some((motion, target));
                return self.rubber_display(self.pos);
            }
        }
        self.rubber_display(self.pos)
    }

    /// 越界压缩：上限越界向下压、下限越界向上压，界内原样。
    fn rubber_display(&self, p: f32) -> f32 {
        if p > self.max {
            self.max + rubber_band(p - self.max, self.extent)
        } else if p < self.min {
            self.min - rubber_band(self.min - p, self.extent)
        } else {
            p
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fling_monotonic_and_stops() {
        let m = FlingMotion::new(0.0, 1000.0, 0.33, 0.0);
        let (p, v, settled) = m.sample(3.0);
        assert!(settled);
        // 连续逼近：静止位置略低于渐近终点，残差 ≤ FLING_STOP_VEL*tau。
        let asymptote = 1000.0 * 0.33;
        assert!(p <= asymptote + 1e-3 && asymptote - p <= FLING_STOP_VEL * 0.33 + 1e-3,
            "静止位置超出渐近终点残差范围: {}", p);
        assert_eq!(v, 0.0);
    }

    #[test]
    fn fling_interruptible() {
        let m = FlingMotion::new(0.0, 1000.0, 0.33, 0.0);
        let (p1, v1, _) = m.sample(0.15);
        let m2 = FlingMotion::new(p1, v1, 0.33, 0.15);
        let (p2, v2, _) = m2.sample(0.15);
        assert!((p1 - p2).abs() < 1e-5 && (v1 - v2).abs() < 1e-5);
    }

    #[test]
    fn rubber_band_saturates() {
        let c = 0.55 * 600.0;
        assert_eq!(rubber_band(-10.0, 600.0), 0.0);
        let got = rubber_band(100.0, 600.0);
        assert!((got - (c * 100.0) / (c + 100.0)).abs() < 1e-4);
        assert!(rubber_band(10000.0, 600.0) <= c + 1e-3);
    }

    #[test]
    fn fling_state_coasts_then_stops_in_bounds() {
        let mut s = ScrollFling::new(0.0, 0.0, 2000.0, 600.0, 0.0);
        s.kick(40.0, 0.0); // 初速 480px/s，pos=40
        assert!(s.is_active());
        let mut last = 0.0f32;
        for i in 1..=200 {
            last = s.tick(i as f64 * 0.016);
        }
        assert!(!s.is_active(), "最终应静止");
        assert!(last > 100.0 && last <= 2000.0, "应惯性滑行一段且在界内: {}", last);
    }

    #[test]
    fn fling_state_rubber_band_and_rebound() {
        // 内容很短（max=100），大力上滚越过下边界 → 应橡皮筋压缩后回弹到界内。
        let mut s = ScrollFling::new(50.0, 0.0, 100.0, 600.0, 0.0);
        s.kick(600.0, 0.0); // 越界冲量
        let over = s.tick(0.0);
        assert!(over > 100.0, "越界应显示橡皮筋位移: {}", over);
        // 推进足够久，回弹把位置拉回 max=100。
        let mut last = over;
        for i in 1..=400 {
            last = s.tick(i as f64 * 0.016);
        }
        assert!(!s.is_active(), "回弹后应静止");
        assert!((last - 100.0).abs() < 1.0, "应回弹到 max: {}", last);
    }

    /// 与 gox-backend/rust/rust/src/scroll_physics.rs 逐值对拍的 golden 断言：
    /// 同一 FlingMotion/RubberBand 输入在四端必须给出相同数值（f32 舍入级）。
    #[test]
    fn golden_values_match_rust_backend() {
        // FlingMotion(0,1000,0.33,0) 在 t=0.1/0.2/0.5 的 (pos, vel)
        let m = FlingMotion::new(0.0, 1000.0, 0.33, 0.0);
        // 期望值由解析解 x(t)=v0·τ(1-e^(-t/τ))、v(t)=v0·e^(-t/τ) 算出。
        let cases = [
            (0.1f64, 86.269_684f32, 738.576_72f32),
            (0.2, 149.986_46, 545.495_6),
            (0.5, 257.474_28, 219.774_89),
        ];
        for (t, want_p, want_v) in cases {
            let (p, v, settled) = m.sample(t);
            assert!(!settled);
            assert!((p - want_p).abs() < 1e-3, "t={t} pos {p} vs {want_p}");
            assert!((v - want_v).abs() < 1e-2, "t={t} vel {v} vs {want_v}");
        }
        // RubberBand(100,600) ≈ 76.744；(c·x)/(c+x), c=0.55·600=330
        let rb = rubber_band(100.0, 600.0);
        assert!((rb - 76.744_186).abs() < 1e-3, "rubber={rb}");
    }

    /// 停止瞬间位置连续性：相邻帧位移不得超过速度所隐含的步长。
    /// 与 gox-core TestFlingStopPositionContinuity 对拍。
    #[test]
    fn fling_stop_position_continuity() {
        let m = FlingMotion::new(0.0, 1000.0, DEFAULT_FLING_TAU, 0.0);
        let dt = 1.0 / 60.0;
        let (mut prev_p, mut prev_v) = (0.0f32, 1000.0f32);
        for i in 1..=600 {
            let now = i as f64 * dt;
            let (p, v, settled) = m.sample(now);
            let jump = (p - prev_p).abs();
            let max_step = prev_v.abs() * dt as f32 * 1.2 + 0.01;
            assert!(jump <= max_step,
                "停止瞬间位置跳变: frame={i} prev={prev_p} p={p} jump={jump} max={max_step} vel={v} settled={settled}");
            prev_p = p;
            prev_v = v;
            if settled { break; }
        }
    }

    /// 极小初速不得在起点跳到渐近终点。
    #[test]
    fn fling_tiny_initial_velocity_no_jump() {
        let m = FlingMotion::new(10.0, 5.0, DEFAULT_FLING_TAU, 0.0);
        let (p, v, settled) = m.sample(0.0);
        assert!((p - 10.0).abs() < 1e-6, "极小初速起点跳变: {p}");
        assert!(settled && v == 0.0);
    }

    /// 非有限输入必须安全回退，不得产生 NaN/Inf。
    /// 与 gox-core TestAudit_FlingNonFiniteInputs / RubberBandNonFiniteExtent 对拍。
    #[test]
    fn non_finite_inputs_safe() {
        let nan = f32::NAN;
        let inf = f32::INFINITY;
        for (from, v0, tau, start) in [
            (0.0, 1000.0, nan, 0.0),
            (0.0, 1000.0, inf, 0.0),
            (nan, 1000.0, 0.33, 0.0),
            (inf, 1000.0, 0.33, 0.0),
            (0.0, nan, 0.33, 0.0),
            (0.0, inf, 0.33, 0.0),
            (0.0, 1000.0, 0.33, nan),
        ] {
            let m = FlingMotion::new(from, v0, tau, start as f64);
            let (p, v, _) = m.sample(0.1);
            assert!(p.is_finite() && v.is_finite(), "非有限输出 p={p} v={v}");
        }
        for extent in [inf, nan] {
            let got = rubber_band(100.0, extent);
            assert!(got.is_finite(), "extent={extent} 产生 {got}");
        }
    }

    /// 橡皮筋极大输入不得溢出成 Inf，应饱和到 c。
    #[test]
    fn rubber_band_extreme_input_finite() {
        let c = RUBBER_CONSTANT * 600.0;
        for x in [1e30f32, 1e38] {
            let got = rubber_band(x, 600.0);
            assert!(got.is_finite(), "x={x} 非有限: {got}");
            assert!(got <= c + 1e-3, "x={x} 超过饱和上限: {got}");
        }
    }

    #[test]
    fn kick_cancels_rebound_with_continuous_velocity() {
        let mut s = ScrollFling::new(150.0, 0.0, 100.0, 600.0, 0.0);
        // 小速度冲量让惯性迅速停下；逐帧推进直到捕捉到回弹态。
        s.kick(8.0, 0.0);
        let mut hit_t = 0.0f64;
        for i in 1..=200 {
            let t = i as f64 * 0.016;
            s.tick(t);
            if s.rebound.is_some() {
                hit_t = t;
                break;
            }
        }
        assert!(s.rebound.is_some(), "应进入回弹态: pos={}", s.pos);
        s.kick(-30.0, hit_t); // 用户反向滚动
        assert!(s.rebound.is_none(), "再次滚动应取消回弹");
        assert!(s.vel < 0.0, "反向滚动速度应为负: {}", s.vel);
    }

    /// 评审 P2-#12：v0*tau 溢出与非有限时间输入不得产生 NaN/Inf。
    /// 与 gox-core physics_extreme_test.go 对拍。
    #[test]
    fn extreme_numeric_inputs_stay_finite() {
        let m = FlingMotion::new(0.0, 1e30, 1e30, 0.0);
        for t in [0.0, 0.1, 1.0] {
            let (p, v, _) = m.sample(t);
            assert!(p.is_finite() && v.is_finite(), "v0*tau 溢出 t={t} 非有限: p={p} v={v}");
        }
        let m = FlingMotion::new(0.0, 1000.0, DEFAULT_FLING_TAU, 0.0);
        for now in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (p, v, _) = m.sample(now);
            assert!(p.is_finite() && v.is_finite(), "非有限时间 {now} 非有限: p={p} v={v}");
        }
        // 第二轮复核 #3：from + v0*tau 最终位置溢出（大正数/大负数起点）。
        for (from, v0, tau) in [(1e30, 1e30, 2.0), (-1e30, -1e30, 2.0), (1e30, 1e30, 0.33)] {
            let m = FlingMotion::new(from, v0, tau, 0.0);
            for t in [0.0, 0.1, 1.0, 100.0] {
                let (p, v, _) = m.sample(t);
                assert!(p.is_finite() && v.is_finite(), "最终位置溢出 t={t} 非有限: p={p} v={v}");
            }
        }
    }

    /// 第三轮复核 #5：反向运动渐近终点可表示时不得被过度钳制。
    /// 与 gox-core physics_semantics_test.go 对拍。
    #[test]
    fn reverse_motion_not_over_clamped() {
        let m = FlingMotion::new(1e30, -1e30, 2.0, 0.0);
        let (p, _, _) = m.sample(100.0);
        assert!(p.is_finite(), "反向运动位置非有限: p={p}");
        assert!((p - (-1e30)).abs() / 1e30 < 1e-4,
            "反向运动渐近位置应约 -1e30（未被过度钳制），实际 {p}");
        let m2 = FlingMotion::new(-1e30, 1e30, 2.0, 0.0);
        let (p2, _, _) = m2.sample(100.0);
        assert!((p2 - 1e30).abs() / 1e30 < 1e-4,
            "对称反向运动渐近位置应约 1e30，实际 {p2}");
    }
}
