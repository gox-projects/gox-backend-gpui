//! 声明式动画 + 过渡插值引擎（从 gox-backend/rust/rust/src/style.rs 移植）。
//!
//! GoX 的 animation/transition 由后端每帧采样插值写回节点 props（core 只提供
//! 协议）。本模块纯操作 SceneNode.props，与 rust 后端同源同语义，保证四端
//! （Skia/Web/Rust/GPUI）动画行为一致。GPUI 侧由帧循环驱动 set_now + apply，
//! 采样结果写进临时树供本帧渲染，产出事件经 events::fire_anim_event 回投 Go。

use crate::mirror::SceneNode;
use crate::spring::{self, SpringMotion, SpringSpec};
use std::collections::HashMap;

// ---------------- 缓动 ----------------

/// 缓动函数。四档关键字走 Web 标准 cubic-bezier 曲线；自定义 cubic-bezier(x1,y1,x2,y2)
/// 与 CSS 语义一致（控制点 x 限 0..=1，y 不限，与浏览器一致）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Easing {
    Linear,
    Ease,
    EaseIn,
    EaseOut,
    EaseInOut,
    CubicBezier(f32, f32, f32, f32),
}

impl Easing {
    fn points(self) -> (f32, f32, f32, f32) {
        match self {
            Easing::Linear => (0.0, 0.0, 1.0, 1.0),
            Easing::Ease => (0.25, 0.1, 0.25, 1.0),
            Easing::EaseIn => (0.42, 0.0, 1.0, 1.0),
            Easing::EaseOut => (0.0, 0.0, 0.58, 1.0),
            Easing::EaseInOut => (0.42, 0.0, 0.58, 1.0),
            Easing::CubicBezier(x1, y1, x2, y2) => (x1, y1, x2, y2),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TransitionItem {
    pub property: String,
    pub duration: f32, // ms
    pub delay: f32,    // ms
    pub easing: Easing,
    pub spring: Option<SpringSpec>,
}

#[inline]
fn cubic_bezier_at(s: f32, p1: f32, p2: f32) -> f32 {
    let one_s = 1.0 - s;
    3.0 * one_s * one_s * s * p1 + 3.0 * one_s * s * s * p2 + s * s * s
}

#[inline]
fn cubic_bezier_slope(s: f32, p1: f32, p2: f32) -> f32 {
    let one_s = 1.0 - s;
    3.0 * one_s * one_s * p1 + 6.0 * one_s * s * (p2 - p1) + 3.0 * s * s * (1.0 - p2)
}

/// 求 Web 标准 cubic-bezier 在进度 t（时间比 0..=1）下的输出。
pub fn easing_value(e: Easing, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t == 0.0 || t == 1.0 {
        return t;
    }
    let (x1, y1, x2, y2) = e.points();
    if x1 == y1 && x2 == y2 {
        return t;
    }
    let mut s = t;
    let mut solved = false;
    for _ in 0..8 {
        let x = cubic_bezier_at(s, x1, x2) - t;
        if x.abs() < 1e-6 {
            solved = true;
            break;
        }
        let d = cubic_bezier_slope(s, x1, x2);
        if d.abs() < 1e-6 {
            break;
        }
        s -= x / d;
        s = s.clamp(0.0, 1.0);
    }
    if !solved {
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        s = t;
        for _ in 0..24 {
            let cx = cubic_bezier_at(s, x1, x2);
            if (cx - t).abs() < 1e-6 {
                break;
            }
            if cx < t {
                lo = s;
            } else {
                hi = s;
            }
            s = (lo + hi) * 0.5;
        }
    }
    cubic_bezier_at(s.clamp(0.0, 1.0), y1, y2)
}

fn parse_duration_token(t: &str) -> Option<f32> {
    if let Some(x) = t.strip_suffix("ms") {
        return x.parse::<f32>().ok();
    }
    if let Some(x) = t.strip_suffix('s') {
        return x.parse::<f32>().ok().map(|v| v * 1000.0);
    }
    t.parse::<f32>().ok()
}

fn parse_cubic_bezier(t: &str) -> Option<Easing> {
    let low = t.to_ascii_lowercase();
    let inner = low.strip_prefix("cubic-bezier(")?.strip_suffix(')')?;
    let p: Vec<&str> = inner.split(',').collect();
    if p.len() != 4 {
        return None;
    }
    let x1 = p[0].trim().parse::<f32>().ok()?;
    let y1 = p[1].trim().parse::<f32>().ok()?;
    let x2 = p[2].trim().parse::<f32>().ok()?;
    let y2 = p[3].trim().parse::<f32>().ok()?;
    if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
        return None;
    }
    Some(Easing::CubicBezier(
        x1.clamp(0.0, 1.0),
        y1,
        x2.clamp(0.0, 1.0),
        y2,
    ))
}

fn split_transition_segments(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            ',' if depth == 0 => {
                out.push(s[start..i].to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].to_string());
    out
}

fn transition_tokens(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in seg.chars() {
        match c {
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                if depth > 0 {
                    depth -= 1;
                }
                cur.push(c);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn parse_transition(s: &str) -> Vec<TransitionItem> {
    if s.trim().is_empty() || s.trim().eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for seg in split_transition_segments(s) {
        let seg = seg.trim();
        if seg.is_empty() || seg.eq_ignore_ascii_case("none") {
            continue;
        }
        let mut it = TransitionItem {
            property: String::new(),
            duration: 0.0,
            delay: 0.0,
            easing: Easing::Ease,
            spring: None,
        };
        let mut durations_seen = 0;
        for tok in transition_tokens(seg) {
            let t = tok.to_ascii_lowercase();
            if t.starts_with("spring") || t == "snappy" || t == "smooth" || t == "bouncy" {
                if let Some(spec) = spring::parse(&t) {
                    it.spring = Some(spec);
                }
            } else if let Some(cb) = parse_cubic_bezier(&t) {
                it.easing = cb;
            } else if let Some(v) = parse_duration_token(&t) {
                if durations_seen == 0 {
                    it.duration = v;
                } else if durations_seen == 1 {
                    it.delay = v;
                }
                durations_seen += 1;
            } else {
                match t.as_str() {
                    "linear" => it.easing = Easing::Linear,
                    "ease-in" => it.easing = Easing::EaseIn,
                    "ease-out" => it.easing = Easing::EaseOut,
                    "ease-in-out" => it.easing = Easing::EaseInOut,
                    "ease" => it.easing = Easing::Ease,
                    _ => {
                        if it.property.is_empty() {
                            it.property = t.clone();
                        }
                    }
                }
            }
        }
        if !it.property.is_empty() && (it.duration > 0.0 || it.spring.is_some()) {
            out.push(it);
        }
    }
    out
}

// ---------------- 可插值值 ----------------

#[derive(Clone, Debug, PartialEq)]
enum AnimValue {
    Number(f32),
    Color((u8, u8, u8, u8)),
    /// transform 三分量：本后端不渲染 transform，但保留插值以对齐事件/props 语义。
    Transform(Tf),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Tf {
    translate_x: f32,
    translate_y: f32,
    scale: f32,
    scale_x: f32,
    scale_y: f32,
    rotate: f32,
}

impl Default for Tf {
    fn default() -> Self {
        Tf { translate_x: 0.0, translate_y: 0.0, scale: 1.0, scale_x: 1.0, scale_y: 1.0, rotate: 0.0 }
    }
}

pub fn parse_px(s: &str) -> Option<f32> {
    s.trim().trim_end_matches("px").trim().parse::<f32>().ok()
}

pub fn parse_color_rgba(s: &str) -> Option<(u8, u8, u8, u8)> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(h) = s.strip_prefix('#') {
        let expand = |x: &str| -> String {
            if x.len() == 3 {
                x.chars().map(|c| format!("{}{}", c, c)).collect()
            } else {
                x.to_string()
            }
        };
        let h = expand(h);
        if h.len() == 6 {
            return Some((
                u8::from_str_radix(&h[0..2], 16).ok()?,
                u8::from_str_radix(&h[2..4], 16).ok()?,
                u8::from_str_radix(&h[4..6], 16).ok()?,
                255,
            ));
        }
        if h.len() == 8 {
            return Some((
                u8::from_str_radix(&h[0..2], 16).ok()?,
                u8::from_str_radix(&h[2..4], 16).ok()?,
                u8::from_str_radix(&h[4..6], 16).ok()?,
                u8::from_str_radix(&h[6..8], 16).ok()?,
            ));
        }
    }
    if s.starts_with("rgba(") && s.ends_with(')') {
        let p: Vec<&str> = s[5..s.len() - 1].split(',').collect();
        if p.len() == 4 {
            let r = p[0].trim().parse().ok()?;
            let g = p[1].trim().parse().ok()?;
            let b = p[2].trim().parse().ok()?;
            let a: f32 = p[3].trim().parse().ok()?;
            let av = if a > 1.0 { a as u8 } else { (a * 255.0) as u8 };
            return Some((r, g, b, av));
        }
    }
    if s.starts_with("rgb(") && s.ends_with(')') {
        let p: Vec<&str> = s[4..s.len() - 1].split(',').collect();
        if p.len() == 3 {
            return Some((
                p[0].trim().parse().ok()?,
                p[1].trim().parse().ok()?,
                p[2].trim().parse().ok()?,
                255,
            ));
        }
    }
    None
}

fn parse_angle(s: &str) -> f32 {
    let s = s.trim().to_ascii_lowercase();
    if let Some(v) = s.strip_suffix("deg") {
        return v.trim().parse().unwrap_or(0.0);
    }
    if let Some(v) = s.strip_suffix("rad") {
        return v.trim().parse::<f32>().unwrap_or(0.0).to_degrees();
    }
    if let Some(v) = s.strip_suffix("turn") {
        return v.trim().parse::<f32>().unwrap_or(0.0) * 360.0;
    }
    s.parse().unwrap_or(0.0)
}

fn parse_transform(s: &str) -> Tf {
    let mut t = Tf::default();
    let low = s.to_ascii_lowercase();
    if let Some(i) = low.find("translate(") {
        if let Some(j) = s[i..].find(')') {
            let inner = &s[i + "translate(".len()..i + j];
            let parts: Vec<&str> = inner.split(',').collect();
            if let Some(v) = parts.get(0).and_then(|x| parse_px(x)) {
                t.translate_x = v;
            }
            if let Some(v) = parts.get(1).and_then(|x| parse_px(x)) {
                t.translate_y = v;
            }
        }
    }
    if let Some(i) = low.find("translatex(") {
        if let Some(j) = s[i..].find(')') {
            if let Some(v) = parse_px(&s[i + "translatex(".len()..i + j]) {
                t.translate_x = v;
            }
        }
    }
    if let Some(i) = low.find("translatey(") {
        if let Some(j) = s[i..].find(')') {
            if let Some(v) = parse_px(&s[i + "translatey(".len()..i + j]) {
                t.translate_y = v;
            }
        }
    }
    if let Some(i) = low.find("scale(") {
        if let Some(j) = s[i..].find(')') {
            let inner = &s[i + "scale(".len()..i + j];
            let parts: Vec<&str> = inner.split(',').collect();
            if let Some(v) = parts.get(0).and_then(|x| parse_px(x)) {
                if v > 0.0 {
                    t.scale = v;
                }
            }
            if let Some(v) = parts.get(1).and_then(|x| parse_px(x)) {
                if v > 0.0 {
                    t.scale_y = v / t.scale;
                }
            }
        }
    }
    if let Some(i) = low.find("scalex(") {
        if let Some(j) = s[i..].find(')') {
            if let Some(v) = parse_px(&s[i + "scalex(".len()..i + j]) {
                t.scale_x = v;
            }
        }
    }
    if let Some(i) = low.find("scaley(") {
        if let Some(j) = s[i..].find(')') {
            if let Some(v) = parse_px(&s[i + "scaley(".len()..i + j]) {
                t.scale_y = v;
            }
        }
    }
    if let Some(i) = low.find("rotate(") {
        if let Some(j) = s[i..].find(')') {
            t.rotate = parse_angle(&s[i + "rotate(".len()..i + j]);
        }
    }
    t
}

impl AnimValue {
    fn parse_key(property: &str, raw: &str) -> Option<Self> {
        if is_color_prop(property) {
            return parse_color_rgba(raw).map(Self::Color);
        }
        if property.eq_ignore_ascii_case("transform") {
            return Some(Self::Transform(parse_transform(raw)));
        }
        parse_px(raw).map(Self::Number)
    }

    fn parse(property: &str, props: &HashMap<String, String>) -> Option<Self> {
        let raw = props.get(property)?.as_str();
        Self::parse_key(property, raw)
    }

    fn lerp(&self, to: &Self, t: f32) -> Self {
        match (self, to) {
            (Self::Number(a), Self::Number(b)) => Self::Number(a + (b - a) * t),
            (Self::Color((ar, ag, ab, aa)), Self::Color((br, bg, bb, ba))) => {
                let ch = |a: u8, b: u8| -> u8 {
                    let v = a as f32 + (b as f32 - a as f32) * t;
                    v.round().clamp(0.0, 255.0) as u8
                };
                Self::Color((ch(*ar, *br), ch(*ag, *bg), ch(*ab, *bb), ch(*aa, *ba)))
            }
            (Self::Transform(a), Self::Transform(b)) => Self::Transform(Tf {
                translate_x: a.translate_x + (b.translate_x - a.translate_x) * t,
                translate_y: a.translate_y + (b.translate_y - a.translate_y) * t,
                scale: a.scale + (b.scale - a.scale) * t,
                scale_x: a.scale_x + (b.scale_x - a.scale_x) * t,
                scale_y: a.scale_y + (b.scale_y - a.scale_y) * t,
                rotate: a.rotate + (b.rotate - a.rotate) * t,
            }),
            _ => self.clone(),
        }
    }

    fn to_prop(&self) -> String {
        match self {
            Self::Number(v) => format!("{:.3}", v),
            Self::Color((r, g, b, a)) => format!("#{:02x}{:02x}{:02x}{:02x}", r, g, b, a),
            Self::Transform(t) => format!(
                "translate({:.3}px, {:.3}px) rotate({:.3}deg) scale({:.3}) scaleX({:.3}) scaleY({:.3})",
                t.translate_x, t.translate_y, t.rotate, t.scale, t.scale_x, t.scale_y
            ),
        }
    }
}

fn is_color_prop(property: &str) -> bool {
    matches!(
        property.to_ascii_lowercase().as_str(),
        "color" | "bg" | "background" | "border" | "border-color" | "shadow-color"
    )
}

const ANIMATABLE_PROPS: &[&str] = &[
    "opacity", "width", "height", "font-size", "padding", "margin", "gap", "row-gap",
    "column-gap", "border-radius", "border-width", "top", "right", "bottom", "left",
    "min-width", "max-width", "min-height", "max-height", "flex-grow", "flex-shrink",
    "z-index", "line-height", "letter-spacing", "scroll-top", "scroll-left", "color", "bg",
    "background", "border", "transform",
];

// ---------------- 声明式动画 ----------------

#[derive(Clone, Debug)]
pub struct Keyframe {
    pub offset: f32,
    pub props: HashMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct AnimationSpec {
    pub duration_ms: i64,
    pub iterations: i64, // -1 = infinite
    pub keyframes: Vec<Keyframe>,
}

impl AnimationSpec {
    pub fn sample_blink(&self, now_ms: i64) -> Option<f32> {
        if self.duration_ms <= 0 {
            return None;
        }
        if self.iterations > 0 && now_ms >= self.duration_ms * self.iterations {
            return None;
        }
        let phase = now_ms % self.duration_ms;
        Some(if phase * 2 < self.duration_ms { 1.0 } else { 0.0 })
    }

    pub fn sample_keyframes(&self, now_ms: i64) -> Vec<(String, String)> {
        if self.keyframes.is_empty() || self.duration_ms <= 0 {
            return Vec::new();
        }
        if self.iterations > 0 && now_ms >= self.duration_ms * self.iterations {
            return Vec::new();
        }
        let phase_ms = (now_ms % self.duration_ms).max(0) as f32;
        let t = phase_ms / self.duration_ms as f32;
        let mut hi = 0;
        while hi < self.keyframes.len() && self.keyframes[hi].offset < t {
            hi += 1;
        }
        if hi == 0 {
            return self.keyframes[0].props.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
        if hi >= self.keyframes.len() {
            let last = &self.keyframes[self.keyframes.len() - 1];
            return last.props.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
        let lo = hi - 1;
        let a = &self.keyframes[lo];
        let b = &self.keyframes[hi];
        let span = b.offset - a.offset;
        let local = if span > 0.0 { (t - a.offset) / span } else { 0.0 };
        let mut out = Vec::new();
        for (prop, raw) in &a.props {
            let Some(from) = AnimValue::parse_key(prop, raw) else {
                out.push((prop.clone(), raw.clone()));
                continue;
            };
            let to = b
                .props
                .get(prop)
                .and_then(|r| AnimValue::parse_key(prop, r))
                .unwrap_or_else(|| from.clone());
            out.push((prop.clone(), from.lerp(&to, local).to_prop()));
        }
        out
    }
}

fn parse_duration_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("ms") {
        return v.trim().parse::<f64>().ok().map(|x| x as i64);
    }
    if let Some(v) = s.strip_suffix('s') {
        return v.trim().parse::<f64>().ok().map(|x| (x * 1000.0) as i64);
    }
    s.parse::<f64>().ok().map(|x| (x * 1000.0) as i64)
}

fn parse_animation_timing(toks: &[&str]) -> (i64, i64) {
    let mut duration_ms = 0i64;
    let mut iterations = -1i64;
    for t in toks {
        if *t == "infinite" {
            iterations = -1;
            continue;
        }
        if let Ok(n) = t.parse::<i64>() {
            if n > 0 {
                iterations = n;
                continue;
            }
        }
        if let Some(d) = parse_duration_ms(t) {
            if d > 0 {
                duration_ms = d;
            }
        }
    }
    (duration_ms, iterations)
}

fn parse_animation(s: &str) -> Option<AnimationSpec> {
    let lowered = s.trim().to_ascii_lowercase();
    let toks: Vec<&str> = lowered.split_whitespace().collect();
    if toks.is_empty() || toks[0] != "blink" {
        return None;
    }
    let (duration_ms, iterations) = parse_animation_timing(&toks[1..]);
    if duration_ms > 0 {
        Some(AnimationSpec { duration_ms, iterations, keyframes: Vec::new() })
    } else {
        None
    }
}

fn parse_custom_animation(s: &str) -> Option<AnimationSpec> {
    let lowered = s.trim().to_ascii_lowercase();
    let toks: Vec<&str> = lowered.split_whitespace().collect();
    if toks.is_empty() {
        return None;
    }
    let (duration_ms, iterations) = parse_animation_timing(&toks);
    if duration_ms > 0 {
        Some(AnimationSpec { duration_ms, iterations, keyframes: Vec::new() })
    } else {
        None
    }
}

fn parse_animation_spec(s: &str) -> Option<AnimationSpec> {
    parse_animation(s).or_else(|| parse_custom_animation(s))
}

fn parse_offset(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(pct) = s.strip_suffix('%') {
        return pct.trim().parse::<f32>().ok().map(|v| v / 100.0);
    }
    s.parse::<f32>().ok()
}

fn parse_keyframes(json: &str) -> Vec<Keyframe> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let offset = obj
            .get("offset")
            .and_then(|x| match x {
                serde_json::Value::String(s) => parse_offset(s),
                serde_json::Value::Number(n) => n.as_f64().map(|f| f as f32),
                _ => None,
            })
            .unwrap_or(0.0);
        let mut props = HashMap::new();
        if let Some(p) = obj.get("props").and_then(|x| x.as_object()) {
            for (k, val) in p {
                let s = match val {
                    serde_json::Value::String(x) => x.clone(),
                    serde_json::Value::Number(x) => x.to_string(),
                    serde_json::Value::Bool(x) => x.to_string(),
                    _ => continue,
                };
                props.insert(k.clone(), s);
            }
        }
        out.push(Keyframe { offset, props });
    }
    out.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal));
    out
}

pub fn animation_from_props(n: &SceneNode) -> Option<AnimationSpec> {
    let mut spec = n
        .props
        .get("animation")
        .and_then(|s| parse_animation_spec(s))
        .unwrap_or(AnimationSpec {
            duration_ms: 1000,
            iterations: -1,
            keyframes: Vec::new(),
        });
    if let Some(json) = n.props.get("animation-keyframes") {
        spec.keyframes = parse_keyframes(json);
    }
    if spec.duration_ms <= 0 || (spec.keyframes.is_empty() && !n.props.contains_key("animation")) {
        return None;
    }
    Some(spec)
}

/// 扫描整棵树是否存在活跃的声明式动画（供帧循环决定是否持续重绘）。
pub fn tree_has_animation(n: &SceneNode) -> bool {
    if animation_from_props(n).is_some() {
        return true;
    }
    if !parse_transition(n.props.get("transition").map(|s| s.as_str()).unwrap_or("")).is_empty() {
        return true;
    }
    n.children.iter().any(tree_has_animation)
}

// ---------------- 动画引擎 ----------------

#[derive(Clone, Debug, PartialEq)]
pub struct AnimEvent {
    pub kind: &'static str,
    pub native: &'static str,
    pub node_id: String,
    pub property: String,
    pub name: String,
    pub elapsed: f32,
    pub pseudo: String,
}

#[derive(Clone, Debug)]
struct Anim {
    from: AnimValue,
    to: AnimValue,
    start_ms: u128,
    duration: f32,
    delay: f32,
    easing: Easing,
    spring: Option<SpringMotion>,
    node_id: String,
    property: String,
}

type AnimMap = HashMap<(String, String), Anim>;

/// 动画引擎：渲染时用「目标 props vs 上次目标」检测变化并推进插值，
/// 返回一棵 props 被覆盖成当前插值值的临时场景树供本帧布局/绘制。
pub struct Animator {
    anims: AnimMap,
    targets: HashMap<(String, String), AnimValue>,
    now_ms: u128,
    has_animation: bool,
    events: Vec<AnimEvent>,
    anim_started: std::collections::HashSet<String>,
}

impl Animator {
    pub fn new() -> Self {
        Self {
            anims: AnimMap::new(),
            targets: HashMap::new(),
            now_ms: 0,
            has_animation: false,
            events: Vec::new(),
            anim_started: std::collections::HashSet::new(),
        }
    }

    pub fn take_events(&mut self) -> Vec<AnimEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn set_now(&mut self, now_ms: u128) {
        self.now_ms = now_ms;
    }

    pub fn is_active(&self) -> bool {
        !self.anims.is_empty()
    }

    pub fn has_active_animation(&self) -> bool {
        self.has_animation
    }

    fn event_node_id(n: &SceneNode) -> String {
        if n.id.is_empty() {
            n.nid.to_string()
        } else {
            n.id.clone()
        }
    }

    fn sample(&mut self, key: &(String, String)) -> Option<AnimValue> {
        let now = self.now_ms;
        let a = self.anims.get(key)?.clone();
        if let Some(motion) = a.spring {
            let (t, _, settled) = motion.sample(now as f64 / 1000.0);
            if settled {
                let to = a.to.clone();
                self.anims.remove(key);
                if a.from != a.to {
                    self.events.push(AnimEvent {
                        kind: "transition",
                        native: "onTransitionEnd",
                        node_id: a.node_id.clone(),
                        property: a.property.clone(),
                        name: String::new(),
                        elapsed: (now.saturating_sub(a.start_ms)) as f32 / 1000.0,
                        pseudo: String::new(),
                    });
                }
                return Some(to);
            }
            return Some(a.from.lerp(&a.to, t));
        }
        let elapsed = now.saturating_sub(a.start_ms) as f32;
        let active = elapsed - a.delay;
        if active >= a.duration {
            let to = a.to.clone();
            self.anims.remove(key);
            if a.from != a.to {
                self.events.push(AnimEvent {
                    kind: "transition",
                    native: "onTransitionEnd",
                    node_id: a.node_id.clone(),
                    property: a.property.clone(),
                    name: String::new(),
                    elapsed: (a.duration + a.delay) / 1000.0,
                    pseudo: String::new(),
                });
            }
            Some(to)
        } else if active < 0.0 {
            Some(a.from.clone())
        } else {
            let t = easing_value(a.easing, active / a.duration);
            Some(a.from.lerp(&a.to, t))
        }
    }

    pub fn apply(&mut self, root: &SceneNode) -> SceneNode {
        self.has_animation = false;
        let mut out = root.clone();
        self.apply_node(root, &mut out);
        out
    }

    fn animate_property(
        &mut self,
        src: &SceneNode,
        dst: &mut SceneNode,
        property: &str,
        tr: &TransitionItem,
    ) {
        let Some(target) = AnimValue::parse(property, &src.props) else {
            return;
        };
        let node_key = if src.id.is_empty() {
            format!("\u{0}{}", src.nid)
        } else {
            src.id.clone()
        };
        let key = (node_key, property.to_string());
        let prev = self.targets.get(&key).cloned();
        let had_prev = prev.is_some();
        if prev.as_ref() != Some(&target) {
            let from = self.sample(&key).or(prev).unwrap_or_else(|| target.clone());
            let spring = tr.spring.map(|spec| {
                let now_s = self.now_ms as f64 / 1000.0;
                let v0 = self
                    .anims
                    .get(&key)
                    .and_then(|a| a.spring)
                    .map(|m| m.sample(now_s).1)
                    .unwrap_or(0.0);
                SpringMotion::new(spec, 0.0, 1.0, v0, now_s)
            });
            self.anims.insert(
                key.clone(),
                Anim {
                    from,
                    to: target.clone(),
                    start_ms: self.now_ms,
                    duration: tr.duration,
                    delay: tr.delay,
                    easing: tr.easing,
                    spring,
                    node_id: Self::event_node_id(src),
                    property: property.to_string(),
                },
            );
            if had_prev {
                self.events.push(AnimEvent {
                    kind: "transition",
                    native: "onTransitionStart",
                    node_id: Self::event_node_id(src),
                    property: property.to_string(),
                    name: String::new(),
                    elapsed: tr.delay / 1000.0,
                    pseudo: String::new(),
                });
            }
            self.targets.insert(key.clone(), target);
        }
        if let Some(v) = self.sample(&key) {
            dst.props.insert(property.to_string(), v.to_prop());
        }
    }

    fn apply_node(&mut self, src: &SceneNode, dst: &mut SceneNode) {
        if let Some(spec) = animation_from_props(src) {
            self.has_animation = true;
            let node_id = Self::event_node_id(src);
            let anim_name = src
                .props
                .get("animation")
                .and_then(|s| s.split_whitespace().next())
                .unwrap_or("custom")
                .to_string();
            let track_key = format!("{}\u{0}{}", node_id, anim_name);
            let finished = spec.iterations > 0
                && (self.now_ms as i64) >= spec.duration_ms * spec.iterations;
            if finished {
                if self.anim_started.remove(&track_key) {
                    self.events.push(AnimEvent {
                        kind: "animation",
                        native: "onAnimationEnd",
                        node_id: node_id.clone(),
                        property: String::new(),
                        name: anim_name.clone(),
                        elapsed: spec.duration_ms as f32 * spec.iterations as f32 / 1000.0,
                        pseudo: String::new(),
                    });
                }
            } else {
                if self.anim_started.insert(track_key) {
                    let phase = if spec.duration_ms > 0 {
                        ((self.now_ms as i64) % spec.duration_ms) as f32 / 1000.0
                    } else {
                        0.0
                    };
                    self.events.push(AnimEvent {
                        kind: "animation",
                        native: "onAnimationStart",
                        node_id: node_id.clone(),
                        property: String::new(),
                        name: anim_name.clone(),
                        elapsed: phase,
                        pseudo: String::new(),
                    });
                }
                if !spec.keyframes.is_empty() {
                    for (prop, val) in spec.sample_keyframes(self.now_ms as i64) {
                        dst.props.insert(prop, val);
                    }
                } else if let Some(op) = spec.sample_blink(self.now_ms as i64) {
                    dst.props.insert("opacity".into(), format!("{:.3}", op));
                }
            }
        }
        let trs = parse_transition(
            src.props.get("transition").map(|s| s.as_str()).unwrap_or(""),
        );
        for tr in &trs {
            if tr.property == "all" {
                for &p in ANIMATABLE_PROPS {
                    if src.props.contains_key(p) {
                        self.animate_property(src, dst, p, tr);
                    }
                }
            } else {
                self.animate_property(src, dst, &tr.property, tr);
            }
        }
        for (i, c) in src.children.iter().enumerate() {
            self.apply_node(c, &mut dst.children[i]);
        }
    }
}

// ---------------- 组透明度 ----------------

/// CSS opacity 组语义：祖先累积 alpha × 自身 opacity，写回临时树。
/// 供本后端整棵子树按组透明绘制（对齐 rust 后端 apply_group_opacity）。
pub fn apply_group_opacity(root: &mut SceneNode) {
    fn walk(n: &mut SceneNode, parent_alpha: f32) {
        let self_opacity = n
            .props
            .get("opacity")
            .and_then(|v| parse_px(v))
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(1.0);
        let effective = (parent_alpha * self_opacity).clamp(0.0, 1.0);
        n.props.insert("opacity".to_string(), format!("{:.4}", effective));
        for c in &mut n.children {
            walk(c, effective);
        }
    }
    walk(root, 1.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binprotocol::NodeType;

    fn node(props: &[(&str, &str)]) -> SceneNode {
        let mut p = HashMap::new();
        for (k, v) in props {
            p.insert(k.to_string(), v.to_string());
        }
        SceneNode {
            typ: NodeType::Div,
            kind: "div".into(),
            id: "n1".into(),
            nid: 1010,
            text: String::new(),
            props: p,
            events: vec![],
            children: vec![],
        }
    }

    #[test]
    fn parse_transition_basic_and_spring() {
        let trs = parse_transition("bg 160ms ease, transform spring(snappy)");
        assert_eq!(trs.len(), 2);
        assert_eq!(trs[0].property, "bg");
        assert!((trs[0].duration - 160.0).abs() < 0.001);
        assert_eq!(trs[1].property, "transform");
        assert!(trs[1].spring.is_some(), "spring(snappy) 应解析为物理弹簧");
    }

    #[test]
    fn easing_matches_css() {
        assert!((easing_value(Easing::Linear, 0.5) - 0.5).abs() < 1e-5);
        assert!(easing_value(Easing::EaseIn, 0.5) < 0.5);
        assert!(easing_value(Easing::EaseOut, 0.5) > 0.5);
        assert!((easing_value(Easing::Ease, 0.0)).abs() < 1e-5);
    }

    #[test]
    fn transition_samples_and_emits_end_event() {
        let mut a = Animator::new();
        let mut n = node(&[("bg", "#ff0000"), ("transition", "bg 100ms linear")]);
        // 首帧：建立目标（无事件）
        a.set_now(0);
        let t1 = a.apply(&n);
        assert!(a.take_events().is_empty());
        // 目标变蓝 → start
        n.props.insert("bg".into(), "#0000ff".into());
        a.set_now(10);
        let t2 = a.apply(&n);
        let evs = a.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].native, "onTransitionStart");
        assert_eq!(evs[0].property, "bg");
        // 中点：颜色在红蓝之间
        a.set_now(60);
        let t3 = a.apply(&n);
        assert!(t3.props["bg"] != "#ff0000" && t3.props["bg"] != "#0000ff");
        // 跑完 → end
        a.set_now(200);
        let t4 = a.apply(&n);
        let evs = a.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].native, "onTransitionEnd");
        assert_eq!(t4.props["bg"], "#0000ffff"); // 8 位 hex（含 alpha）
        let _ = (t1, t2);
    }

    #[test]
    fn blink_samples_opacity_square_wave() {
        let spec = AnimationSpec { duration_ms: 1000, iterations: -1, keyframes: vec![] };
        assert_eq!(spec.sample_blink(100), Some(1.0));
        assert_eq!(spec.sample_blink(600), Some(0.0));
        let finite = AnimationSpec { duration_ms: 1000, iterations: 1, keyframes: vec![] };
        assert_eq!(finite.sample_blink(1500), None);
    }

    /// spring 过渡：bouncy 预设应出现过冲（值越过终点再回落），且最终收敛到终点。
    #[test]
    fn spring_transition_overshoots_then_settles() {
        let mut a = Animator::new();
        let mut n = node(&[("opacity", "0"), ("transition", "opacity spring(bouncy)")]);
        a.set_now(0);
        let _ = a.apply(&n); // 建立目标
        n.props.insert("opacity".into(), "1".into());
        a.set_now(10);
        let _ = a.apply(&n); // 启动 spring
        let mut peak = 0.0f32;
        let mut settled_val = 0.0f32;
        for ms in (10..=3000).step_by(16) {
            a.set_now(ms);
            let t = a.apply(&n);
            if let Some(v) = t.props.get("opacity").and_then(|s| parse_px(s)) {
                peak = peak.max(v);
                settled_val = v;
            }
        }
        assert!(peak > 1.0, "bouncy 应过冲 > 1.0, peak={}", peak);
        assert!((settled_val - 1.0).abs() < 0.01, "最终应收敛到 1.0, got {}", settled_val);
    }

    /// 自定义 keyframes：opacity 0→1、bg 红→蓝，中点应各插到中间值。
    #[test]
    fn keyframes_interpolate_per_property() {
        let json = r##"[
            {"offset":0,"props":{"opacity":"0","bg":"#ff0000"}},
            {"offset":1,"props":{"opacity":"1","bg":"#0000ff"}}
        ]"##;
        let spec = AnimationSpec {
            duration_ms: 1000,
            iterations: 1,
            keyframes: parse_keyframes(json),
        };
        assert_eq!(spec.keyframes.len(), 2);
        // 中点 500ms → opacity≈0.5，bg 应为中间色（非红非蓝）。
        let sampled = spec.sample_keyframes(500);
        let map: HashMap<_, _> = sampled.into_iter().collect();
        let op: f32 = map["opacity"].parse().unwrap();
        assert!((op - 0.5).abs() < 0.02, "opacity 中点≈0.5, got {}", op);
        assert!(map["bg"] != "#ff0000ff" && map["bg"] != "#0000ffff");
    }

    #[test]
    fn group_opacity_propagates() {
        let mut root = node(&[("opacity", "0.5")]);
        let child = node(&[]);
        root.children.push(child);
        apply_group_opacity(&mut root);
        let a: f32 = root.children[0].props["opacity"].parse().unwrap();
        assert!((a - 0.5).abs() < 0.001);
    }
}
