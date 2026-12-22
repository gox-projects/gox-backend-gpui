//! 物理弹簧动效引擎（从 gox-backend/rust/rust/src/spring.rs 移植）。
//! 语义逐行对齐 gox-core/runtime/scene/spring.go，保证 Skia(Go) / Web(Go) /
//! Rust / GPUI 四端用同一套解析解采样，逐字节一致。
//!
//! 物理模型：m·x'' + c·x' + k·(x - target) = 0
//!   ω0 = √(k/m)，ζ = c/(2√(k·m))
//! 用解析解（非数值积分）以支持任意时刻打断并从当前速度连续续接。

/// 物理弹簧参数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringSpec {
    pub stiffness: f32,
    pub damping: f32,
    pub mass: f32,
}

/// sinc 返回 sin(x)/x，|x| 极小时用泰勒展开 1 - x²/6 避免 0/0 与精度损失。
fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-4 {
        1.0 - x * x / 6.0
    } else {
        x.sin() / x
    }
}

impl SpringSpec {
    /// 各字段有限且满足正数约束。+Inf 满足 >0/>=0，必须显式排除，否则
    /// ω0=sqrt(k/m) 变 Inf、cos(Inf*t)=NaN 污染整条曲线。
    pub fn valid(self) -> bool {
        self.stiffness > 0.0 && self.damping >= 0.0 && self.mass > 0.0
            && self.stiffness.is_finite() && self.damping.is_finite() && self.mass.is_finite()
    }
    /// 派生量校验：valid() 只保证字段本身有限，但 k·m 可下溢成 0（ζ=c/0=Inf）、
    /// ζ² 可上溢成 Inf（极端阻尼），二者都会让解析解产生 NaN。与 gox-core
    /// springSpecNumericallySafe 对齐。
    fn numerically_safe(self) -> bool {
        if !self.valid() {
            return false;
        }
        let km = self.stiffness * self.mass;
        let omega = self.omega0();
        let zeta = self.zeta();
        let zeta2 = zeta * zeta;
        // k/m 下溢成 0 时 omega=0 本身有限，但欠阻尼 wd=0 会除零得 NaN。
        // 与 gox-core springSpecNumericallySafe 对齐：要求 omega>0。
        let a = zeta * omega;
        omega > 0.0 && omega.is_finite() && zeta.is_finite() && zeta2.is_finite()
            && a.is_finite() && km.is_finite() && km > 0.0
    }
    fn omega0(self) -> f32 {
        (self.stiffness / self.mass).sqrt()
    }
    fn zeta(self) -> f32 {
        self.damping / (2.0 * (self.stiffness * self.mass).sqrt())
    }
}

/// 预设对齐 apple_theme.gx 的 Spring{Smooth,Snappy,Bouncy}。
pub fn preset(name: &str) -> Option<SpringSpec> {
    match name.trim().to_ascii_lowercase().as_str() {
        "smooth" => Some(SpringSpec { stiffness: 100.0, damping: 20.0, mass: 1.0 }),
        "snappy" => Some(SpringSpec { stiffness: 225.0, damping: 21.0, mass: 1.0 }),
        "bouncy" => Some(SpringSpec { stiffness: 169.0, damping: 11.7, mass: 1.0 }),
        _ => None,
    }
}

/// 解析弹簧描述串：预设名 / spring(...) / spring(k,c,m)。非法返回 None。
pub fn parse(input: &str) -> Option<SpringSpec> {
    let raw = input.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    let inner = if raw.starts_with("spring(") && raw.ends_with(')') {
        raw[7..raw.len() - 1].trim()
    } else {
        raw.as_str()
    };
    if let Some(s) = preset(inner) {
        return Some(s);
    }
    let parts: Vec<&str> = inner.split(',').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let mut nums = [0.0f32; 3];
    for (i, p) in parts.iter().enumerate() {
        nums[i] = p.trim().parse::<f32>().ok()?;
    }
    let spec = SpringSpec {
        stiffness: nums[0],
        damping: nums[1],
        mass: if parts.len() == 3 { nums[2] } else { 1.0 },
    };
    if spec.numerically_safe() {
        Some(spec)
    } else {
        None
    }
}

/// 一次弹簧运动的连续状态。
#[derive(Clone, Copy, Debug)]
pub struct SpringMotion {
    spec: SpringSpec,
    from: f32,
    target: f32,
    v0: f32,
    start_s: f64,
}

impl SpringMotion {
    pub fn new(spec: SpringSpec, from: f32, target: f32, v0: f32, start_s: f64) -> Self {
        let spec = if spec.numerically_safe() { spec } else { preset("smooth").unwrap() };
        // 非有限运动学输入回退到 0，与 gox-core NewSpringMotion / 本后端 FlingMotion 对齐。
        let from = if from.is_finite() { from } else { 0.0 };
        let target = if target.is_finite() { target } else { 0.0 };
        let v0 = if v0.is_finite() { v0 } else { 0.0 };
        let start_s = if start_s.is_finite() { start_s } else { 0.0 };
        // 有限输入之间的派生量也可能溢出（from-target、a*u0、v0+a*u0 等）。
        // 第三轮复核 #3：数值保护不得改变用户指定的 target，回退为 from=target,
        // v0=0（从目标位置静止起步），与 gox-core NewSpringMotion 对齐。
        let omega = spec.omega0();
        let a = spec.zeta() * omega;
        let u0 = from - target;
        let derived = [u0, a * u0, v0 + a * u0, omega * u0, v0 + omega * u0];
        let (from, v0) = if derived.iter().any(|x| !x.is_finite()) {
            (target, 0.0)
        } else {
            (from, v0)
        };
        SpringMotion { spec, from, target, v0, start_s }
    }

    /// 任意时刻重定向：以当前位置为起点、当前速度为初速，保证速度连续。
    pub fn retarget(&self, new_target: f32, now_s: f64) -> Self {
        let (pos, vel, _) = self.sample(now_s);
        SpringMotion::new(self.spec, pos, new_target, vel, now_s)
    }

    /// 解析解采样，返回 (位置, 速度, 已静止)。与 Go 版 scene.SpringMotion.Sample 对等。
    pub fn sample(&self, now_s: f64) -> (f32, f32, bool) {
        // 非有限时间输入退化为起始时刻取初态，避免污染曲线。与 gox-core 对齐。
        let now_s = if now_s.is_finite() { now_s } else { self.start_s };
        let mut t = now_s - self.start_s;
        if t < 0.0 {
            t = 0.0;
        }
        let omega = self.spec.omega0();
        let zeta = self.spec.zeta();
        // 第三轮复核 #4：omega*t 溢出须区分有阻尼衰减完毕与无阻尼无法计算相位。
        // 有阻尼且 a*t 足够大（exp(-a*t)→0）时收敛到 target；无阻尼（Damping=0）
        // 或衰减不足时保留初态、不谎称收敛。与 gox-core Sample 对齐。
        if !(omega as f64 * t).is_finite() {
            let a = (zeta * omega) as f64;
            if a > 0.0 && (a * t).is_finite() && a * t > 40.0 {
                return (self.target, 0.0, true);
            }
            return (self.from, self.v0, false);
        }
        let u0 = self.from - self.target;
        let v0 = self.v0;
        let (u, du): (f32, f32);
        const EPS: f32 = 1e-6;
        if zeta < 1.0 - EPS {
            // 欠阻尼：用 B*S 替代 (B/wd)*sin(x)，S=t*sinc(x)=sin(x)/wd，
            // 消除 wd 极小时 b=(v0+a*u0)/wd 溢出导致 t=0 丢失初速。与 gox-core 对齐。
            let wd = omega * (1.0 - zeta * zeta).sqrt();
            let a = zeta * omega;
            let x = wd as f64 * t;
            let env = (-a as f64 * t).exp() as f32;
            let c = x.cos() as f32;
            let s = x.sin() as f32;
            let B = v0 + a * u0;
            let S = (t * sinc(x) as f64) as f32;
            let BS = B * S;
            u = env * (u0 * c + BS);
            du = env * (v0 * c - a * BS - u0 * (wd * s));
        } else if zeta > 1.0 + EPS {
            // 过阻尼。快根用 1/(zeta+root) 求：zeta-root 在 zeta 很大时会因
            // sqrt(zeta^2-1) 舍入到 zeta 而灾难性抵消成 0，使慢根错误地变成
            // 0、位置永远卡在起点。数学上 zeta-root = 1/(zeta+root)。
            let root = (zeta * zeta - 1.0).sqrt();
            let sum = zeta + root;
            let r1 = -omega / sum;
            let r2 = -omega * sum;
            let den = r1 - r2;
            let c1 = (v0 - r2 * u0) / den;
            let c2 = (u0 * r1 - v0) / den;
            let e1 = (r1 as f64 * t).exp() as f32;
            let e2 = (r2 as f64 * t).exp() as f32;
            u = c1 * e1 + c2 * e2;
            du = r1 * c1 * e1 + r2 * c2 * e2;
        } else {
            // 临界阻尼
            let c = v0 + omega * u0;
            let env = (-omega as f64 * t).exp() as f32;
            u = (u0 + c * t as f32) * env;
            du = (c - omega * (u0 + c * t as f32)) * env;
        }
        // 相对本次运动实际幅度的静止阈值，而非把幅度下限钉死为 1（否则极小幅度
        // 动画 t=0 即被误判静止、直接跳到目标）。数值下限 1e-12 仅防 u0/v0 同为 0。
        // 与 gox-core SpringMotion.Sample 对齐。
        let mut scale = u0.abs().max((v0.abs() / omega) as f32);
        // 第三轮复核 #2：尺度溢出（极小 omega 配极大 v0）时不得放任 eps=Inf，
        // 否则任意有限速度都会被误判为已静止；退到数值下限回到严格判据。
        if !scale.is_finite() {
            scale = 0.0;
        }
        if scale < 1e-12 {
            scale = 1e-12;
        }
        let eps = 1e-4 * scale;
        // 最终位置/速度兜底：任一非有限则一致回退到收敛态。
        let pos = self.target + u;
        if !pos.is_finite() || !du.is_finite() {
            return (self.target, 0.0, true);
        }
        if u.abs() <= eps && du.abs() <= eps {
            (self.target, 0.0, true)
        } else {
            (pos, du, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_and_parse() {
        assert_eq!(preset("smooth"), Some(SpringSpec { stiffness: 100.0, damping: 20.0, mass: 1.0 }));
        let s = parse("spring(180,18,1)").unwrap();
        assert_eq!((s.stiffness, s.damping, s.mass), (180.0, 18.0, 1.0));
        assert!(parse("spring(0,18)").is_none());
        assert!(parse("nope").is_none());
    }

    #[test]
    fn damped_regimes_and_convergence() {
        for spec in [
            SpringSpec { stiffness: 169.0, damping: 6.0, mass: 1.0 },
            SpringSpec { stiffness: 100.0, damping: 20.0, mass: 1.0 },
            SpringSpec { stiffness: 100.0, damping: 40.0, mass: 1.0 },
        ] {
            let m = SpringMotion::new(spec, 0.0, 1.0, 0.0, 0.0);
            let (pos, vel, settled) = m.sample(5.0);
            assert!(settled, "spec={:?} 未收敛", spec);
            assert!((pos - 1.0).abs() < 1e-3 && vel.abs() < 1e-3);
        }
    }

    #[test]
    fn interruptible_velocity_continuity() {
        let spec = preset("snappy").unwrap();
        let m = SpringMotion::new(spec, 0.0, 1.0, 0.0, 0.0);
        let (p1, v1, _) = m.sample(0.12);
        let m2 = m.retarget(-0.5, 0.12);
        let (p2, v2, _) = m2.sample(0.12);
        assert!((p1 - p2).abs() < 1e-6, "位置不连续 {} {}", p1, p2);
        assert!((v1 - v2).abs() < 1e-6, "速度不连续 {} {}", p1, p2);
    }

    /// 极端过阻尼（zeta=1e8）不得因 zeta-root 抵消而卡死在起点。
    /// 与 gox-core TestSpringOverdampedExtremeZeta 对拍。
    #[test]
    fn overdamped_extreme_zeta_converges() {
        let spec = SpringSpec { stiffness: 1.0, damping: 2e8, mass: 1.0 };
        assert!((spec.zeta() - 1e8).abs() < 1.0);
        let m = SpringMotion::new(spec, 0.0, 1.0, 0.0, 0.0);
        for t in [1e6, 1e8, 1e9] {
            let (p, v, _) = m.sample(t);
            assert!(p.is_finite() && v.is_finite(), "t={t} 非有限: p={p} v={v}");
            assert!(p > 0.0, "极端过阻尼卡死在起点: t={t} p={p}");
        }
        let (p, _, _) = m.sample(1e9);
        assert!(p > 0.9, "极端过阻尼未趋近目标: p={p}");
    }

    /// Valid 必须排除 Inf/NaN，数值不安全 spec 不得进入解析解。
    /// 与 gox-core TestAudit_SpringValidRejectsNonFinite / SpringFiniteExtremeNoNaN 对拍。
    #[test]
    fn valid_rejects_non_finite_and_unsafe() {
        let inf = f32::INFINITY;
        let nan = f32::NAN;
        for s in [
            SpringSpec { stiffness: inf, damping: 0.0, mass: 1.0 },
            SpringSpec { stiffness: 100.0, damping: inf, mass: 1.0 },
            SpringSpec { stiffness: 100.0, damping: 0.0, mass: inf },
            SpringSpec { stiffness: nan, damping: 0.0, mass: 1.0 },
        ] {
            assert!(!s.valid(), "非有限 spec 不应 valid: {:?}", s);
        }
        assert!(parse("spring(Inf, 0, 1)").is_none());
        // 极端有限值：派生量溢出时 new 回退到 smooth，采样不得产生 NaN。
        for s in [
            SpringSpec { stiffness: 1e30, damping: 1.0, mass: 1e30 },
            SpringSpec { stiffness: 1e-30, damping: 1.0, mass: 1e-30 },
            SpringSpec { stiffness: 1.0, damping: 1e30, mass: 1.0 },
        ] {
            let m = SpringMotion::new(s, 0.0, 1.0, 0.0, 0.0);
            for t in [0.0, 0.01, 1.0, 100.0] {
                let (p, v, _) = m.sample(t);
                assert!(p.is_finite() && v.is_finite(), "spec={:?} t={t} 非有限: p={p} v={v}", s);
            }
        }
    }

    /// 极小幅度动画不得在 t=0 被判静止。
    /// 与 gox-core TestAudit_SpringTinyAmplitudeNotSkipped 对拍。
    #[test]
    fn tiny_amplitude_not_skipped() {
        let m = SpringMotion::new(preset("smooth").unwrap(), 0.0, 1e-5, 0.0, 0.0);
        let (p, _, settled) = m.sample(0.0);
        assert!(!settled, "极小幅度动画 t=0 被误判静止, p={p}");
        assert!(p.abs() < 1e-9, "t=0 应仍在起点附近, p={p}");
        let (p_end, _, settled_end) = m.sample(3.0);
        assert!(settled_end, "长时间后应静止");
        assert!((p_end - 1e-5).abs() < 1e-8, "收敛目标错误: {p_end}");
    }

    /// 评审 P2-#12：omega=0 下溢（k 极小/m 极大）、非有限运动学输入、非有限时间
    /// 输入都不得污染采样。与 gox-core physics_extreme_test.go 对拍。
    #[test]
    fn extreme_numeric_inputs_stay_finite() {
        // omega=0 下溢：numerically_safe 应拒绝，new 回退 smooth。
        let underflow = SpringSpec { stiffness: f32::from_bits(1), damping: 0.0, mass: 1e30 };
        assert!(!underflow.numerically_safe(), "omega=0 下溢 spec 必须被拒绝");
        let m = SpringMotion::new(underflow, 0.0, 1.0, 0.0, 0.0);
        for t in [0.0, 0.01, 1.0] {
            let (p, v, _) = m.sample(t);
            assert!(p.is_finite() && v.is_finite(), "omega=0 下溢 t={t} 非有限: p={p} v={v}");
        }
        // 非有限运动学输入回退 0 + 非有限时间取初态。
        let spec = preset("snappy").unwrap();
        for (from, target, v0, now) in [
            (f32::INFINITY, 1.0, 0.0, 0.0),
            (0.0, f32::NAN, 0.0, 0.0),
            (0.0, 1.0, f32::INFINITY, 0.0),
        ] {
            let m = SpringMotion::new(spec, from, target, v0, now);
            for t in [0.0, 0.1, 1.0] {
                let (p, v, _) = m.sample(t);
                assert!(p.is_finite() && v.is_finite(), "非有限输入 t={t} 非有限: p={p} v={v}");
            }
        }
        let m = SpringMotion::new(spec, 0.0, 1.0, 0.0, 0.0);
        for now in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let (p, v, _) = m.sample(now);
            assert!(p.is_finite() && v.is_finite(), "非有限时间 {now} 非有限: p={p} v={v}");
        }
        // 第二轮复核 #4：有限输入之间派生量溢出（u0、v0+a*u0、最终位置/速度、omega*t）。
        for (from, target, v0, now) in [
            (1e30, -1e30, 0.0, 0.0),
            (1e30, -1e30, 1e30, 0.0),
            (1e30, 1e30, 1e30, 0.0),
            (0.0, 1.0, 0.0, 1e30),
        ] {
            let m = SpringMotion::new(spec, from, target, v0, now);
            for t in [0.0, 0.1, 1.0, 100.0] {
                let (p, v, _) = m.sample(t);
                assert!(p.is_finite() && v.is_finite(), "派生量溢出 t={t} 非有限: p={p} v={v}");
            }
        }
    }

    /// 第三轮复核 #2-#4：数值保护不得破坏物理语义，与 gox-core
    /// physics_semantics_test.go 对拍。
    #[test]
    fn numeric_guards_preserve_semantics() {
        // #2 欠阻尼 b=(v0+a*u0)/wd 溢出时 t=0 应保留初速。
        let soft = SpringSpec { stiffness: 1e-20, damping: 0.0, mass: 1.0 };
        let m = SpringMotion::new(soft, 0.0, 0.0, 1e30, 0.0);
        let (p, v, settled) = m.sample(0.0);
        assert!(p.is_finite() && v.is_finite(), "欠阻尼 t=0 非有限: p={p} v={v}");
        assert!(!settled, "t=0 带初速不应判定已静止");
        assert!((v - 1e30).abs() / 1e30 < 1e-4, "t=0 应保留初速 1e30: v={v}");

        // #3 派生量溢出回退应保留 target（from=target, v0=0）。
        let spec = preset("snappy").unwrap();
        let m = SpringMotion::new(spec, f32::MAX, -f32::MAX, 0.0, 0.0);
        let (p, v, settled) = m.sample(0.0);
        assert!(p == -f32::MAX && v == 0.0 && settled,
            "回退应保留 target=-f32::MAX 并静止: p={p} v={v} settled={settled}");

        // #4 无阻尼弹簧超大时间不得判定已收敛；有阻尼应正常收敛。
        let undamped = SpringSpec { stiffness: 1e30, damping: 0.0, mass: 1.0 };
        let m = SpringMotion::new(undamped, 0.0, 1.0, 0.0, 0.0);
        let (p, v, settled) = m.sample(1e300);
        assert!(p.is_finite() && v.is_finite(), "无阻尼超大时间非有限: p={p} v={v}");
        assert!(!settled, "无阻尼弹簧永不衰减，不得判定已收敛");
        let damped = SpringMotion::new(spec, 0.0, 1.0, 0.0, 0.0);
        let (p, _, settled) = damped.sample(1e300);
        assert!(settled && (p - 1.0).abs() < 1e-6, "有阻尼超大时间应收敛到 1: p={p} settled={settled}");
    }
}
