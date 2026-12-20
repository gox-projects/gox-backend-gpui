//! canvas 矢量指令绘制（对齐 gox-backend/rust 的 canvas.rs 语义）。
//!
//! Host 侧把 SVG 图标/画布解析成 JSON Op 列表放进 Props["canvas-ops"]，
//! 坐标系相对 canvas 节点左上角。这里在 GPUI 的 paint 阶段用 PathBuilder /
//! paint_quad 逐条绘制：rect（fill+stroke）、circle（四点贝塞尔圆）、line、
//! path（SVG path 子集 M/L/H/V/C/Q/Z + 相对命令）。

use gpui::{point, px, rgba, BoxShadow, PathBuilder, Pixels, Point, Window};

/// 解析几何包围盒（f32 像素坐标）。官方 gpui 0.3.0 的 Path 移除了公开 bounds，
/// 故在解析期自行记录控制点/端点范围，供几何回归测试断言（业务绘制忽略）。
#[derive(Debug, Default, Clone, Copy)]
struct BBox {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

#[allow(dead_code)] // new/width/height 仅供几何回归测试使用；pt 供业务记录
impl BBox {
    fn new() -> Self {
        Self {
            min_x: f32::MAX,
            min_y: f32::MAX,
            max_x: f32::MIN,
            max_y: f32::MIN,
        }
    }
    fn pt(&mut self, p: Point<Pixels>) {
        let x = f32::from(p.x);
        let y = f32::from(p.y);
        self.min_x = self.min_x.min(x);
        self.min_y = self.min_y.min(y);
        self.max_x = self.max_x.max(x);
        self.max_y = self.max_y.max(y);
    }
    fn width(&self) -> f32 {
        self.max_x - self.min_x
    }
    fn height(&self) -> f32 {
        self.max_y - self.min_y
    }
}

/// 一条矢量指令（字段与 Go 端 canvas.Op 的 JSON tag 一致）。
#[derive(Debug, Default, Clone)]
pub struct CanvasOp {
    pub op: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub radius: f32,
    pub d: String,
    pub fill: String,
    pub stroke: String,
    pub stroke_width: f32,
}

impl CanvasOp {
    /// 从 serde_json::Value 解析（手动取字段，不引 serde derive）。
    fn from_value(v: &serde_json::Value) -> Option<Self> {
        let f = |k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        Some(CanvasOp {
            op: s("op"),
            x: f("x"),
            y: f("y"),
            w: f("w"),
            h: f("h"),
            cx: f("cx"),
            cy: f("cy"),
            r: f("r"),
            x1: f("x1"),
            y1: f("y1"),
            x2: f("x2"),
            y2: f("y2"),
            radius: f("radius"),
            d: s("d"),
            fill: s("fill"),
            stroke: s("stroke"),
            stroke_width: f("stroke-width"),
        })
    }
}

/// 解析 Props["canvas-ops"]。空/非法输入返回空列表（安全降级）。
pub fn decode(s: &str) -> Vec<CanvasOp> {
    let v: serde_json::Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    match v.as_array() {
        Some(arr) => arr.iter().filter_map(CanvasOp::from_value).collect(),
        None => Vec::new(),
    }
}

/// "#rgb"/"#rrggbb"/"#rrggbbaa"/"rgb(..)"/"rgba(..)"/命名色 → 0xRRGGBBAA。
/// 与 rust 后端 parse_color_rgba 同语义；无法解析返回 None（不画）。
pub fn color_rgba(s: &str) -> Option<u32> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(h) = s.strip_prefix('#') {
        let h = if h.len() == 3 {
            h.chars().flat_map(|c| [c, c]).collect::<String>()
        } else {
            h.to_string()
        };
        if h.len() == 6 {
            // 0xRRGGBB → 0xRRGGBBAA（左移 8 位再补不透明 alpha）。
            return u32::from_str_radix(&h, 16).ok().map(|v| (v << 8) | 0xff);
        }
        if h.len() == 8 {
            return u32::from_str_radix(&h, 16).ok();
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix("rgba(").and_then(|s| s.strip_suffix(')')) {
        let p: Vec<&str> = inner.split(',').collect();
        if p.len() == 4 {
            let r: u32 = p[0].trim().parse().ok()?;
            let g: u32 = p[1].trim().parse().ok()?;
            let b: u32 = p[2].trim().parse().ok()?;
            let a: f32 = p[3].trim().parse().ok()?;
            let av = if a > 1.0 { a as u32 } else { (a * 255.0) as u32 };
            return Some((r << 24) | (g << 16) | (b << 8) | av);
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let p: Vec<&str> = inner.split(',').collect();
        if p.len() == 3 {
            let r: u32 = p[0].trim().parse().ok()?;
            let g: u32 = p[1].trim().parse().ok()?;
            let b: u32 = p[2].trim().parse().ok()?;
            return Some((r << 24) | (g << 16) | (b << 8) | 0xff);
        }
        return None;
    }
    Some(match s.as_str() {
        "white" => 0xffffffff,
        "black" => 0x000000ff,
        "red" => 0xdc2828ff,
        "green" => 0x28b43cff,
        "blue" => 0x285adcff,
        "gray" | "grey" => 0x808080ff,
        "yellow" => 0xe6c828ff,
        _ => return None,
    })
}

/// 解析 CSS `linear-gradient(...)` 为官方 gpui 0.3.0 的 `Background`（线性渐变）。
///
/// 官方 `Background` 仅支持 2 个色标（`colors: [LinearColorStop; 2]`），故多色标
/// 渐变取首尾两色（诚实降级，与 rust 后端多色标全精度有细微视觉差异）。角度语义
/// 与 CSS 一致：0deg=向上、顺时针；`to right/bottom/...` 亦支持。
///
/// 返回 None 表示非渐变 / 无法解析（调用方回退纯色 bg）。
pub fn parse_gradient_background(s: &str) -> Option<gpui::Background> {
    let s = s.trim();
    let low = s.to_ascii_lowercase();
    let prefix = "linear-gradient(";
    if !low.starts_with(prefix) || !s.ends_with(')') {
        return None;
    }
    let inner = &s[prefix.len()..s.len() - 1];
    // 顶层逗号切分（忽略 rgba(...) 内的逗号）。
    let parts = split_top_level(inner, ',');
    if parts.len() < 2 {
        return None;
    }

    // 首段若为角度（deg/turn/to X），取作角度并移除；否则用 CSS 默认 180（向下）。
    let mut angle = 180.0f32;
    let mut color_parts = parts.as_slice();
    if let Some(a) = parse_css_angle(parts[0].trim()) {
        angle = a;
        color_parts = &parts[1..];
    }

    // 每段取首个 token 作为颜色（其后是位置，如 0% / 45% / 1ch，官方只取首尾色标故忽略位置）。
    let mut colors: Vec<gpui::LinearColorStop> = Vec::new();
    for part in color_parts {
        let token = part.trim().split_whitespace().next().unwrap_or("");
        if let Some(c) = color_rgba(token) {
            colors.push(gpui::linear_color_stop(gpui::rgba(c), colors.len() as f32));
        }
    }
    if colors.len() < 2 {
        return None;
    }
    let first = colors[0];
    let last = colors[colors.len() - 1];
    Some(gpui::linear_gradient(angle, first, last))
}

/// 按顶层分隔符切分（忽略括号内的分隔符，如 rgba(...)）。
fn split_top_level(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if c == sep && depth == 0 => {
                out.push(s[start..i].to_string());
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(s[start..].to_string());
    out
}

/// 解析 CSS 角度：180deg / 0.25turn / to right 等 → 度（0=向上，顺时针）。
fn parse_css_angle(s: &str) -> Option<f32> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(v) = s.strip_suffix("deg") {
        return v.trim().parse::<f32>().ok();
    }
    if let Some(v) = s.strip_suffix("turn") {
        return v.trim().parse::<f32>().ok().map(|x| x * 360.0);
    }
    if let Some(rest) = s.strip_prefix("to ") {
        let mut angle = 0.0f32;
        for d in rest.split_whitespace() {
            angle = match d {
                "top" => 0.0,
                "right" => 90.0,
                "bottom" => 180.0,
                "left" => 270.0,
                _ => angle,
            };
        }
        return Some(angle);
    }
    None
}

/// 解析 CSS/GX `box-shadow` token 为 GPUI 原生 BoxShadow。
///
/// 输入形如 `"0 2px 8px 0 #00000033"`（offsetX offsetY blur spread color），
/// 与 gox-core 苹果主题 token、Rust/Web 后端 `parse_box_shadow` 同语义：
///   - 前 4 个数值（可带 px 后缀）：offset-x / offset-y / blur / spread；
///   - 颜色用 `color_rgba` 解析（#rrggbbaa / rgba() / 命名色），缺省 alpha<=0 时
///     对齐 Rust/Web 取 90；
///   - 数值不足 2 个（缺 offset）或颜色无法解析时返回 None（不画阴影）。
///
/// GPUI 原生 BoxShadow 走真实高斯模糊（`paint_drop_shadows`），比 Skia/Rust 的
/// 24 层矩形近似更贴近 Apple HIG 的真实柔和阴影，视觉口径与 Web/Rust 一致。
pub fn parse_box_shadow(s: &str) -> Option<BoxShadow> {
    let mut nums: Vec<f32> = Vec::new();
    let mut color: Option<u32> = None;
    for f in s.split_whitespace() {
        if let Some(c) = color_rgba(f) {
            color = Some(c);
            continue;
        }
        // 数值（可带 px 后缀）；颜色 token 已在上面消费，剩余非数值项直接放弃。
        match f.trim().trim_end_matches("px").parse::<f32>() {
            Ok(v) => nums.push(v),
            Err(_) => break,
        }
    }
    if nums.len() < 2 {
        return None;
    }
    let c = color.unwrap_or(0x0000005a); // 默认黑 alpha=90（对齐 rust parse_box_shadow）
    let ox = nums[0];
    let oy = nums[1];
    let blur = *nums.get(2).unwrap_or(&0.0);
    let spread = *nums.get(3).unwrap_or(&0.0);
    Some(
        // 官方 gpui 0.3.0 BoxShadow::new 收 Hsla（CE 版收 Rgba），需 .into() 转换。
        BoxShadow::new(px(ox), px(oy), rgba(c).into())
            .blur_radius(px(blur))
            .spread_radius(px(spread)),
    )
}

/// 把指令列表画到窗口（坐标加 origin 偏移）。在 gpui::canvas 的 paint 回调调用。
pub fn paint_ops(window: &mut Window, origin: Point<Pixels>, ops: &[CanvasOp]) {
    for op in ops {
        match op.op.as_str() {
            "rect" => paint_rect(window, origin, op),
            "circle" => paint_circle(window, origin, op),
            "line" => paint_line(window, origin, op),
            "path" => paint_path(window, origin, op),
            _ => {}
        }
    }
}

/// 圆角矩形路径（四段 quad 近似角，与 rust 端 round_rect 同几何）。
/// builder_style 指定 Fill 或 Stroke（stroke 路径必须用 Stroke 风格构建，
/// 否则 GPUI 会按填充语义画出实心块）。
fn round_rect_path(origin: Point<Pixels>, op: &CanvasOp, pb: &mut PathBuilder, bbox: Option<&mut BBox>) -> bool {
    if op.w <= 0.0 || op.h <= 0.0 {
        return false;
    }
    let x = origin.x + px(op.x);
    let y = origin.y + px(op.y);
    let w = px(op.w);
    let h = px(op.h);
    let r = px(op.radius.min(op.w / 2.0).min(op.h / 2.0));
    if let Some(b) = bbox {
        // 记录矩形的四个角（含圆角控制点，范围一致）。
        for p in [point(x, y), point(x + w, y), point(x + w, y + h), point(x, y + h)] {
            b.pt(p);
        }
    }
    if r > px(0.0) {
        pb.move_to(point(x + r, y));
        pb.line_to(point(x + w - r, y));
        pb.curve_to(point(x + w, y + r), point(x + w, y));
        pb.line_to(point(x + w, y + h - r));
        pb.curve_to(point(x + w - r, y + h), point(x + w, y + h));
        pb.line_to(point(x + r, y + h));
        pb.curve_to(point(x, y + h - r), point(x, y + h));
        pb.line_to(point(x, y + r));
        pb.curve_to(point(x + r, y), point(x, y));
    } else {
        pb.move_to(point(x, y));
        pb.line_to(point(x + w, y));
        pb.line_to(point(x + w, y + h));
        pb.line_to(point(x, y + h));
    }
    pb.close();
    true
}

/// 圆路径（四点三次贝塞尔，k=0.5522847498，与 rust 端 paint_circle 同几何）。
fn circle_path(origin: Point<Pixels>, op: &CanvasOp, pb: &mut PathBuilder, bbox: Option<&mut BBox>) -> bool {
    if op.r <= 0.0 {
        return false;
    }
    let cx = origin.x + px(op.cx);
    let cy = origin.y + px(op.cy);
    let r = px(op.r);
    let k = r * 0.5522847498;
    if let Some(b) = bbox {
        // 圆的控制点都在 [cx-r, cx+r] × [cy-r, cy+r] 内，记录水平/垂直极点。
        for p in [point(cx - r, cy), point(cx + r, cy), point(cx, cy - r), point(cx, cy + r)] {
            b.pt(p);
        }
    }
    pb.move_to(point(cx + r, cy));
    pb.cubic_bezier_to(point(cx, cy + r), point(cx + r, cy + k), point(cx + k, cy + r));
    pb.cubic_bezier_to(point(cx - r, cy), point(cx - k, cy + r), point(cx - r, cy + k));
    pb.cubic_bezier_to(point(cx, cy - r), point(cx - r, cy - k), point(cx - k, cy - r));
    pb.cubic_bezier_to(point(cx + r, cy), point(cx + k, cy - r), point(cx + r, cy - k));
    pb.close();
    true
}

fn paint_rect(window: &mut Window, origin: Point<Pixels>, op: &CanvasOp) {
    // fill 且无 stroke → paint_quad 走 GPU 原生矩形（带圆角），更快更脆。
    let has_stroke = op.stroke_width > 0.0 && color_rgba(&op.stroke).is_some();
    if !has_stroke {
        if let Some(c) = color_rgba(&op.fill) {
            let rad = op.radius.min(op.w / 2.0).min(op.h / 2.0);
            // 官方 gpui 0.3.0 无 PaintQuad::new，改用 gpui::fill + 链式 corner_radii。
            window.paint_quad(
                gpui::fill(
                    gpui::Bounds {
                        origin: point(origin.x + px(op.x), origin.y + px(op.y)),
                        size: gpui::Size::new(px(op.w), px(op.h)),
                    },
                    rgba(c),
                )
                .corner_radii(rad),
            );
            return;
        }
    }
    if let Some(c) = color_rgba(&op.fill) {
        let mut pb = PathBuilder::fill();
        if round_rect_path(origin, op, &mut pb, None) {
            if let Ok(path) = pb.build() {
                window.paint_path(path, rgba(c));
            }
        }
    }
    stroke_op(window, origin, op, |pb| round_rect_path(origin, op, pb, None));
}

fn paint_circle(window: &mut Window, origin: Point<Pixels>, op: &CanvasOp) {
    if let Some(c) = color_rgba(&op.fill) {
        let mut pb = PathBuilder::fill();
        if circle_path(origin, op, &mut pb, None) {
            if let Ok(path) = pb.build() {
                window.paint_path(path, rgba(c));
            }
        }
    }
    stroke_op(window, origin, op, |pb| circle_path(origin, op, pb, None));
}

/// 通用 stroke 绘制：用 Stroke 风格 builder 重建路径再上色。
/// fill 与 stroke 的 Path 风格不同，不能复用同一构建结果。
fn stroke_op(
    window: &mut Window,
    _origin: Point<Pixels>,
    op: &CanvasOp,
    build: impl FnOnce(&mut PathBuilder) -> bool,
) {
    if op.stroke_width <= 0.0 {
        return;
    }
    let Some(c) = color_rgba(&op.stroke) else {
        return;
    };
    let mut pb = PathBuilder::stroke(px(op.stroke_width));
    if build(&mut pb) {
        if let Ok(path) = pb.build() {
            window.paint_path(path, rgba(c));
        }
    }
}

fn paint_line(window: &mut Window, origin: Point<Pixels>, op: &CanvasOp) {
    let Some(c) = color_rgba(&op.stroke) else {
        return;
    };
    let width = if op.stroke_width > 0.0 {
        op.stroke_width
    } else {
        1.0
    };
    let mut pb = PathBuilder::stroke(px(width));
    pb.move_to(point(origin.x + px(op.x1), origin.y + px(op.y1)));
    pb.line_to(point(origin.x + px(op.x2), origin.y + px(op.y2)));
    if let Ok(path) = pb.build() {
        window.paint_path(path, rgba(c));
    }
}

fn paint_path(window: &mut Window, origin: Point<Pixels>, op: &CanvasOp) {
    if op.d.is_empty() {
        return;
    }
    if let Some(c) = color_rgba(&op.fill) {
        let mut pb = PathBuilder::fill();
        if parse_svg_path(&op.d, origin, &mut pb, None) {
            if let Ok(path) = pb.build() {
                window.paint_path(path, rgba(c));
            }
        }
    }
    stroke_op(window, origin, op, |pb| parse_svg_path(&op.d, origin, pb, None));
}

/// SVG path 子集解析：M/L/H/V/C/Q/Z + 相对 m/l/h/v/c/q/z（"M0 0" 紧凑写法
/// 允许；同一命令后跟多组参数按隐式重复处理，与 SVG 规范一致）。
/// 坐标相对 origin（canvas 节点左上角）加偏移。
fn parse_svg_path(d: &str, origin: Point<Pixels>, pb: &mut PathBuilder, bbox: Option<&mut BBox>) -> bool {
    use std::cell::RefCell;
    let to_px = |v: f32| px(v);
    // pt 闭包被多次调用且需可变写 bbox，用 RefCell  Interior 可变借用。
    let bbox = RefCell::new(bbox);
    let pt = |x: f32, y: f32| {
        let p = point(origin.x + to_px(x), origin.y + to_px(y));
        if let Some(b) = bbox.borrow_mut().as_deref_mut() {
            b.pt(p);
        }
        p
    };
    let mut cur = (0.0f32, 0.0f32);
    let mut start = (0.0f32, 0.0f32);
    // pen_down 只表示"当前有开放子路径"；drew_any 记录整条 path 是否画过
    // 内容（Z 闭合后 pen_down 复位，但 path 本身有效）。
    let mut pen_down = false;
    let mut drew_any = false;
    let bytes: Vec<char> = d.chars().collect();
    let mut i = 0;

    while i < bytes.len() {
        // 找命令字母；跳过非法字符。
        if !bytes[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let mut cmd = bytes[i];
        i += 1;
        if !matches!(
            cmd,
            'M' | 'm' | 'L' | 'l' | 'H' | 'h' | 'V' | 'v' | 'C' | 'c' | 'Q' | 'q' | 'Z' | 'z'
        ) {
            continue;
        }
        let rel = cmd.is_ascii_lowercase();
        cmd = cmd.to_ascii_uppercase();
        // Z/z：闭合当前子路径（无参数）。
        if cmd == 'Z' {
            if pen_down {
                pb.close();
                cur = start;
                pen_down = false;
            }
            continue;
        }
        // 其余命令循环读参数组（隐式重复；M 后续组按 L，SVG 规范）。
        loop {
            if !num_started(&bytes, i) {
                break;
            }
            let (n1, j1) = read_num(&bytes, i);
            match cmd {
                'M' => {
                    let (n2, j2) = read_num(&bytes, j1);
                    let p = if rel { (cur.0 + n1, cur.1 + n2) } else { (n1, n2) };
                    pb.move_to(pt(p.0, p.1));
                    cur = p;
                    start = p;
                    pen_down = true;
                    drew_any = true;
                    // M 后续隐式组按 L 处理（相对性沿用原命令）。
                    cmd = 'L';
                    i = j2;
                }
                'L' => {
                    let (n2, j2) = read_num(&bytes, j1);
                    let p = if rel { (cur.0 + n1, cur.1 + n2) } else { (n1, n2) };
                    pb.line_to(pt(p.0, p.1));
                    cur = p;
                    i = j2;
                }
                'H' => {
                    let p = if rel { (cur.0 + n1, cur.1) } else { (n1, cur.1) };
                    pb.line_to(pt(p.0, p.1));
                    cur = p;
                    i = j1;
                }
                'V' => {
                    let p = if rel { (cur.0, cur.1 + n1) } else { (cur.0, n1) };
                    pb.line_to(pt(p.0, p.1));
                    cur = p;
                    i = j1;
                }
                'C' => {
                    let (n2, j2) = read_num(&bytes, j1);
                    let (n3, j3) = read_num(&bytes, j2);
                    let (n4, j4) = read_num(&bytes, j3);
                    let (n5, j5) = read_num(&bytes, j4);
                    let (n6, j6) = read_num(&bytes, j5);
                    let (c1, c2, c3, c4, ex, ey) = if rel {
                        (
                            cur.0 + n1,
                            cur.1 + n2,
                            cur.0 + n3,
                            cur.1 + n4,
                            cur.0 + n5,
                            cur.1 + n6,
                        )
                    } else {
                        (n1, n2, n3, n4, n5, n6)
                    };
                    pb.cubic_bezier_to(pt(ex, ey), pt(c1, c2), pt(c3, c4));
                    cur = (ex, ey);
                    i = j6;
                }
                'Q' => {
                    let (n2, j2) = read_num(&bytes, j1);
                    let (n3, j3) = read_num(&bytes, j2);
                    let (n4, j4) = read_num(&bytes, j3);
                    let (qx, qy, ex, ey) = if rel {
                        (cur.0 + n1, cur.1 + n2, cur.0 + n3, cur.1 + n4)
                    } else {
                        (n1, n2, n3, n4)
                    };
                    // 二次曲线升阶为三次：c1' = p + 2/3 (q - p)，c2' = e + 2/3 (q - e)。
                    let c1 = (
                        cur.0 + (qx - cur.0) * 2.0 / 3.0,
                        cur.1 + (qy - cur.1) * 2.0 / 3.0,
                    );
                    let c2 = (ex + (qx - ex) * 2.0 / 3.0, ey + (qy - ey) * 2.0 / 3.0);
                    pb.cubic_bezier_to(pt(ex, ey), pt(c1.0, c1.1), pt(c2.0, c2.1));
                    cur = (ex, ey);
                    i = j4;
                }
                _ => {
                    i = j1;
                    break;
                }
            }
        }
    }
    if !drew_any {
        return false;
    }
    true
}

/// 位置 i 是否以数字开头（用于判断参数组结束）。
fn num_started(cs: &[char], i: usize) -> bool {
    let mut k = i;
    while k < cs.len() && matches!(cs[k], ' ' | ',' | '\t' | '\n') {
        k += 1;
    }
    k < cs.len()
        && (cs[k].is_ascii_digit() || ((cs[k] == '-' || cs[k] == '+' || cs[k] == '.') && {
            // 符号/小数点后必须跟数字才算数字开头。
            let mut m = k + 1;
            if m < cs.len() && cs[m] == '.' {
                m += 1;
            }
            m < cs.len() && cs[m].is_ascii_digit()
        }))
}

/// 从下标 start 起读一个数字（支持正负号、小数点；跳过前导分隔符）。
/// 返回 (值, 下一个下标)。读不到返回 (0.0, start+1) 推进一位防死循环。
fn read_num(cs: &[char], start: usize) -> (f32, usize) {
    let mut i = start;
    while i < cs.len() && (cs[i] == ' ' || cs[i] == ',' || cs[i] == '\t' || cs[i] == '\n') {
        i += 1;
    }
    let mut j = i;
    if j < cs.len() && (cs[j] == '-' || cs[j] == '+') {
        j += 1;
    }
    let mut seen_digit = false;
    let mut seen_dot = false;
    while j < cs.len() {
        let c = cs[j];
        if c.is_ascii_digit() {
            seen_digit = true;
            j += 1;
        } else if c == '.' && !seen_dot {
            seen_dot = true;
            j += 1;
        } else {
            break;
        }
    }
    if !seen_digit {
        return (0.0, start + 1);
    }
    let s: String = cs[i..j].iter().collect();
    (s.parse::<f32>().unwrap_or(0.0), j)
}

/// v1 ops 是否含局部擦除 `clear`。GPUI 矢量重放无 BlendMode::Clear quad，
/// 含 clear 的 canvas 必须改走 v2 位图流（tiny-skia Clear）才能真擦除，
/// 与 rust 后端 paint_clear 语义逐值对齐。
pub fn has_clear_op(ops: &[CanvasOp]) -> bool {
    ops.iter().any(|op| op.op == "clear")
}

/// 把 v1 ops 转成 v2 位图命令流的 JSON 串（供 canvas_bitmap::decode 解析）。
/// 这样含 clear 的 v1 canvas 能复用 tiny-skia 的 BlendMode::Clear 真擦除，
/// 而非矢量重放的无操作降级。
///
/// 几何映射（与 rust 后端同源）：
/// - rect(fill/stroke) → fillRect/strokeRect（含圆角 radius）
/// - circle → 四点贝塞尔 SVG path（k=0.5522847498）→ fill/stroke
/// - line → "M x1 y1 L x2 y2" path → stroke
/// - path → 原样 d → fill/stroke
/// - clear → clearRect
fn v1_op_to_cmds(op: &CanvasOp) -> Vec<serde_json::Value> {
    let ident = serde_json::json!({"a": 1.0, "d": 1.0});
    let base = |kind: &str| serde_json::json!({
        "op": kind, "m": ident, "alpha": 1.0, "composite": "source-over"
    });
    let mut out = Vec::new();
    match op.op.as_str() {
        "rect" => {
            if op.w <= 0.0 || op.h <= 0.0 {
                return out;
            }
            if color_rgba(&op.fill).is_some() {
                let mut c = base("fillRect");
                c["x"] = serde_json::json!(op.x);
                c["y"] = serde_json::json!(op.y);
                c["w"] = serde_json::json!(op.w);
                c["h"] = serde_json::json!(op.h);
                c["radius"] = serde_json::json!(op.radius);
                c["fill"] = serde_json::json!(op.fill);
                out.push(c);
            }
            if op.stroke_width > 0.0 && color_rgba(&op.stroke).is_some() {
                let mut c = base("strokeRect");
                c["x"] = serde_json::json!(op.x);
                c["y"] = serde_json::json!(op.y);
                c["w"] = serde_json::json!(op.w);
                c["h"] = serde_json::json!(op.h);
                c["radius"] = serde_json::json!(op.radius);
                c["stroke"] = serde_json::json!(op.stroke);
                c["line-width"] = serde_json::json!(op.stroke_width);
                out.push(c);
            }
        }
        "circle" => {
            if op.r <= 0.0 {
                return out;
            }
            let k = 0.5522847498f32 * op.r;
            let (cx, cy, r) = (op.cx, op.cy, op.r);
            // 四点贝塞尔圆（与 circle_path 同几何），绝对坐标。
            let d = format!(
                "M {cx_p} {cy} C {cx} {cy_pr} {cx_pk} {cy_pr} {cx_pr} {cy} \
                 C {cx_mk} {cy_pr} {cx_mr} {cy_pk} {cx_mr} {cy} \
                 C {cx_mr} {cy_mk} {cx_mk} {cy_mr} {cx} {cy_mr} \
                 C {cx_pk} {cy_mr} {cx} {cy_mk} {cx_p} {cy} Z",
                cx_p = cx + r, cy = cy, cx = cx, cy_pr = cy + r,
                cx_pk = cx + k, cx_pr = cx + r, cx_mk = cx - k,
                cx_mr = cx - r, cy_pk = cy + k, cy_mk = cy - k, cy_mr = cy - r,
            );
            if color_rgba(&op.fill).is_some() {
                let mut c = base("fill");
                c["d"] = serde_json::json!(d);
                c["fill"] = serde_json::json!(op.fill);
                out.push(c);
            }
            if op.stroke_width > 0.0 && color_rgba(&op.stroke).is_some() {
                let mut c = base("stroke");
                c["d"] = serde_json::json!(d);
                c["stroke"] = serde_json::json!(op.stroke);
                c["line-width"] = serde_json::json!(op.stroke_width);
                out.push(c);
            }
        }
        "line" => {
            if op.stroke_width > 0.0 && color_rgba(&op.stroke).is_some() {
                let mut c = base("stroke");
                c["d"] = serde_json::json!(format!(
                    "M {} {} L {} {}", op.x1, op.y1, op.x2, op.y2
                ));
                c["stroke"] = serde_json::json!(op.stroke);
                c["line-width"] = serde_json::json!(op.stroke_width);
                out.push(c);
            }
        }
        "path" => {
            if op.d.is_empty() {
                return out;
            }
            if color_rgba(&op.fill).is_some() {
                let mut c = base("fill");
                c["d"] = serde_json::json!(op.d);
                c["fill"] = serde_json::json!(op.fill);
                out.push(c);
            }
            if op.stroke_width > 0.0 && color_rgba(&op.stroke).is_some() {
                let mut c = base("stroke");
                c["d"] = serde_json::json!(op.d);
                c["stroke"] = serde_json::json!(op.stroke);
                c["line-width"] = serde_json::json!(op.stroke_width);
                out.push(c);
            }
        }
        "clear" => {
            if op.w > 0.0 && op.h > 0.0 {
                let mut c = base("clearRect");
                c["x"] = serde_json::json!(op.x);
                c["y"] = serde_json::json!(op.y);
                c["w"] = serde_json::json!(op.w);
                c["h"] = serde_json::json!(op.h);
                out.push(c);
            }
        }
        _ => {}
    }
    out
}

/// 把 v1 ops 整体转成 v2 位图命令流 JSON（仅供含 clear 的 canvas 走位图流）。
pub fn v1_ops_to_cmds_json(ops: &[CanvasOp]) -> String {
    let arr: Vec<serde_json::Value> = ops.iter().flat_map(v1_op_to_cmds).collect();
    serde_json::Value::Array(arr).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_clear_detection_and_conversion() {
        let ops = decode(
            r##"[{"op":"rect","x":0,"y":0,"w":20,"h":10,"fill":"#c0392b"},{"op":"clear","x":0,"y":0,"w":10,"h":10}]"##,
        );
        assert!(has_clear_op(&ops), "应检测到 v1 clear");
        let json = v1_ops_to_cmds_json(&ops);
        let cmds = crate::canvas_bitmap::decode(&json);
        assert_eq!(cmds.len(), 2, "rect→fillRect + clear→clearRect");
        assert_eq!(cmds[0].op, "fillRect");
        assert_eq!(cmds[1].op, "clearRect");
        // 真跑位图流：左半擦除、右半保留。
        let (_, _, px, _) = crate::canvas_bitmap::surface_bgra("test_v1_convert", &cmds, 20, 10).unwrap();
        assert_eq!(px[(2 * 20 + 2) * 4 + 3], 0, "clear 区域应擦为透明");
        assert!(px[(2 * 20 + 15) * 4 + 3] > 0, "clear 之外应保留");
        crate::canvas_bitmap::release("test_v1_convert");
    }

    #[test]
    fn no_clear_not_detected() {
        let ops = decode(r##"[{"op":"rect","x":0,"y":0,"w":20,"h":10,"fill":"#c0392b"}]"##);
        assert!(!has_clear_op(&ops), "无 clear 的矢量图标不应误判");
    }

    #[test]
    fn gear_multi_subpath_stroke_bounds() {
        let d = "M11 1.8333334 L11 4.5833335 M11 17.416668 L11 20.166668 M3.85 3.85 L5.866667 5.866667 M16.133333 16.133333 L18.15 18.15 M1.8333334 11 L4.5833335 11 M17.416668 11 L20.166668 11 M3.85 18.15 L5.866667 16.133333 M16.133333 5.866667 L18.15 3.85";
        let o = Point::new(px(0.0), px(0.0));
        let mut pb = PathBuilder::stroke(px(1.65));
        let mut bb = BBox::new();
        assert!(parse_svg_path(d, o, &mut pb, Some(&mut bb)));
        println!("gear stroke bounds: {:?}", bb);
        assert!(bb.width() > 17.0, "stroke 宽度应约 19.8, got {}", bb.width());
    }

    #[test]
    fn bell_multi_subpath_stroke_bounds() {
        let d = "M16.5 7.3333335 C16.5 4.2957673 14.037566 1.8333334 11 1.8333334 C7.9624343 1.8333334 5.5 4.2957673 5.5 7.3333335 C5.5 13.75 2.75 15.583334 2.75 15.583334 L19.25 15.583334 C19.25 15.583334 16.5 13.75 16.5 7.3333335 Z M9.166667 18.333334 C9.166667 19.345856 9.987478 20.166668 11 20.166668 C12.012523 20.166668 12.833334 19.345856 12.833334 18.333334";
        let o = Point::new(px(0.0), px(0.0));
        let mut pb = PathBuilder::stroke(px(1.65));
        let mut bb = BBox::new();
        assert!(parse_svg_path(d, o, &mut pb, Some(&mut bb)));
        println!("bell stroke bounds: {:?}", bb);
        assert!(bb.height() > 17.0, "bell stroke 高度应约 19.8, got {}", bb.height());
    }

    #[test]
    fn house_bounds() {
        let d = "M2.75 9.625 L11 2.75 L19.25 9.625 M5.041667 8.25 L5.041667 18.333334 L16.958334 18.333334 L16.958334 8.25 M9.166667 18.333334 L9.166667 12.833334 L12.833334 12.833334 L12.833334 18.333334";
        let o = Point::new(px(0.0), px(0.0));
        let mut pb = PathBuilder::fill();
        let mut bb = BBox::new();
        assert!(parse_svg_path(d, o, &mut pb, Some(&mut bb)));
        println!("house fill bounds: {:?}", bb);
    }

    #[test]
    fn bell_curve_bounds() {
        let d = "M16.5 7.3333335 C16.5 4.2957673 14.037566 1.8333334 11 1.8333334 C7.9624343 1.8333334 5.5 4.2957673 5.5 7.3333335 C5.5 13.75 2.75 15.583334 2.75 15.583334 L19.25 15.583334 C19.25 15.583334 16.5 13.75 16.5 7.3333335 Z M9.166667 18.333334 C9.166667 19.345856 9.987478 20.166668 11 20.166668 C12.012523 20.166668 12.833334 19.345856 12.833334 18.333334";
        let o = Point::new(px(0.0), px(0.0));
        let mut pb = PathBuilder::fill();
        let mut bb = BBox::new();
        assert!(parse_svg_path(d, o, &mut pb, Some(&mut bb)));
        println!("bell fill bounds: {:?}", bb);
    }

    #[test]
    fn circle_stroke_bounds() {
        let o = Point::new(px(0.0), px(0.0));
        let op = CanvasOp { op: "circle".into(), cx: 11.0, cy: 11.0, r: 8.25, stroke: "#0a84ff".into(), stroke_width: 1.65, ..Default::default() };
        let mut pb = PathBuilder::stroke(px(1.65));
        let mut bb = BBox::new();
        assert!(circle_path(o, &op, &mut pb, Some(&mut bb)));
        println!("circle stroke bounds: {:?}", bb);
        assert!((bb.width() - 16.5).abs() < 0.3,
            "圆直径（控制点跨度，2r=16.5）应约 16.5, got {}", bb.width());
    }

    #[test]
    fn color_parse() {
        assert_eq!(color_rgba("#0a84ff"), Some(0x0a84ffff));
        assert_eq!(color_rgba("#fff"), Some(0xffffffff));
        assert_eq!(color_rgba("rgba(255,0,0,0.5)"), Some(0xff00007fu32)); // 与 rust 端 (a*255.0) as u8 截断一致
        assert_eq!(color_rgba(""), None);
    }

    #[test]
    fn decode_json() {
        let ops = decode(r##"[{"op":"circle","cx":9.6,"cy":9.6,"r":5.9,"stroke":"#0a84ff","stroke-width":1.65},{"op":"path","d":"M1 1 L2 2","stroke":"#f00","stroke-width":1}]"##);
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].op, "circle");
        assert!((ops[0].r - 5.9).abs() < 1e-5);
        assert_eq!(ops[0].stroke_width, 1.65);
        assert_eq!(ops[1].d, "M1 1 L2 2");
    }

    #[test]
    fn gradient_background_parses_css_linear_gradient() {
        // 两色标：角度 + 首尾色都应解析为官方 LinearGradient Background。
        let g = parse_gradient_background("linear-gradient(90deg, #ff0000 0%, #0000ff 100%)")
            .expect("应解析出渐变");
        assert!(g.as_solid().is_none(), "渐变不是纯色");
        let dbg = format!("{:?}", g);
        assert!(dbg.contains("LinearGradient"), "{}", dbg);
        assert!(dbg.contains("90"), "角度应保留 90: {}", dbg);

        // to right 方向关键字、rgba 内逗号（顶层切分不误伤）。
        let g2 = parse_gradient_background(
            "linear-gradient(to right, rgba(255,0,0,0.5), rgba(0,0,255,1))",
        )
        .expect("to right 渐变");
        assert!(format!("{:?}", g2).contains("90"));

        // 默认角度（无角度段）：CSS 默认 180deg。
        let g3 = parse_gradient_background("linear-gradient(#fff, #000)").expect("默认角度渐变");
        assert!(format!("{:?}", g3).contains("180"));

        // 非渐变 / 单色标 / 坏颜色回退 None（调用方走纯色）。
        assert!(parse_gradient_background("#ff0000").is_none());
        assert!(parse_gradient_background("linear-gradient(#ff0000)").is_none());
        assert!(parse_gradient_background("linear-gradient(nope, bad)").is_none());
    }

    #[test]
    fn box_shadow_apple_tokens() {
        // 苹果主题三档阴影 token：offset/blur/spread/颜色都应被正确解析。
        let card = parse_box_shadow("0 2px 8px 0 #00000033").expect("card shadow");
        assert_eq!(f32::from(card.offset.x), 0.0);
        assert_eq!(f32::from(card.offset.y), 2.0);
        assert_eq!(f32::from(card.blur_radius), 8.0);
        assert_eq!(f32::from(card.spread_radius), 0.0);
        assert!(!card.inset);

        let modal = parse_box_shadow("0 20px 56px 0 #00000066").expect("modal shadow");
        assert_eq!(f32::from(modal.offset.y), 20.0);
        assert_eq!(f32::from(modal.blur_radius), 56.0);

        // 带 spread 与 rgba() 颜色的通用写法。
        let spread = parse_box_shadow("1.5 1px 12px 2px rgba(0,0,0,0.35)").expect("spread shadow");
        assert_eq!(f32::from(spread.offset.x), 1.5);
        assert_eq!(f32::from(spread.blur_radius), 12.0);
        assert_eq!(f32::from(spread.spread_radius), 2.0);

        // 缺 offset（只有一个数值）/ 非法输入返回 None（不画阴影，容错）。
        assert!(parse_box_shadow("8px #00000033").is_none());
        assert!(parse_box_shadow("").is_none());
    }
}
