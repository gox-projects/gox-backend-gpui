//! 位图命令流（v2）的 GPUI 侧执行器——同源移植自 gox-backend/rust/rust/src/canvas_bitmap.rs。
//!
//! 与 canvas.rs 的 v1「全量矢量重放」不同，v2 命令流带完整状态快照
//! （变换矩阵 / globalAlpha / 混合模式），支持 Web Canvas 的就地语义：
//! 局部 clearRect、混合、变换、路径读写。
//!
//! 设计：每个 canvas 节点持有一块**持久 Pixmap**（位图缓冲），按命令游标
//! 增量执行——只画新增的命令，旧像素保留。这与 Web Canvas 的位图模型一致。
//! 导出的 RGBA 像素经 BGRA 转换后由 gpui 的 RenderImage/img 元素渲染。
//!
//! 安全降级：任何反序列化失败 / 未知命令都安全跳过，不 panic；v2 路径失败
//! 时 render_node 回退到 v1（canvas-ops），保证不黑屏。

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// 仿射变换 [a,b,c,d,e,f]：x'=a*x+c*y+e, y'=b*x+d*y+f。
/// Go runtime/canvas.Matrix 字段导出为 A..F（无 json tag），序列化键是大写；
/// 用 alias 同时识别大写（Go 权威）与小写（手写/历史）。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Matrix {
    #[serde(default, alias = "A")]
    pub a: f32,
    #[serde(default, alias = "B")]
    pub b: f32,
    #[serde(default, alias = "C")]
    pub c: f32,
    #[serde(default, alias = "D")]
    pub d: f32,
    #[serde(default, alias = "E")]
    pub e: f32,
    #[serde(default, alias = "F")]
    pub f: f32,
}

impl Matrix {
    fn identity() -> Self {
        Self { a: 1.0, d: 1.0, ..Default::default() }
    }
    fn is_identity(&self) -> bool {
        self.a == 1.0 && self.b == 0.0 && self.c == 0.0
            && self.d == 1.0 && self.e == 0.0 && self.f == 0.0
    }
    fn to_tiny(&self) -> tiny_skia::Transform {
        tiny_skia::Transform {
            sx: self.a,
            kx: self.c,
            tx: self.e,
            ky: self.b,
            sy: self.d,
            ty: self.f,
        }
    }
}

/// 一条位图命令。字段与 Go runtime/canvas.BitmapCmd 一一对应。
#[derive(Debug, Clone, Deserialize)]
pub struct BitmapCmd {
    pub op: String,
    #[serde(default)]
    pub m: Matrix,
    #[serde(default = "one")]
    pub alpha: f32,
    #[serde(default)]
    pub composite: String,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub w: f32,
    #[serde(default)]
    pub h: f32,
    #[serde(default)]
    pub radius: f32,
    #[serde(default)]
    pub d: String,
    #[serde(default)]
    pub fill: String,
    #[serde(default)]
    pub stroke: String,
    #[serde(default, rename = "line-width")]
    pub line_width: f32,
}

fn one() -> f32 { 1.0 }

/// 解析位图命令流；非法/空输入返回空列表（安全降级）。
pub fn decode(s: &str) -> Vec<BitmapCmd> {
    if s.is_empty() {
        return Vec::new();
    }
    serde_json::from_str(s).unwrap_or_default()
}

/// 一块 canvas 的持久位图状态：像素 + 已执行的命令数游标。
struct BitmapSurface {
    pixmap: tiny_skia::Pixmap,
    cursor: usize,
    /// 命令流前缀指纹（用于检测画布被重置/尺寸变化——此时清空重画）。
    signature: u64,
    /// 位图代数：仅在真正执行了新命令（cursor 前进）或重置时自增。
    /// 作为纹理内容 key 的成分——静止帧代数不变 ⇒ 复用同一纹理，零上传。
    revision: u64,
    /// 上次导出的像素 Arc 缓存：cursor 未前进时直接复用，避免每帧 O(W×H) 拷贝。
    cached_px: Option<Arc<Vec<u8>>>,
}

/// 所有 canvas 节点的持久位图，按 node_id 索引。
/// GPUI 后端单 Renderer（MultiWindow=false），无需 rust 的 store_id 隔离，
/// 但保留 node_id 键与 Mutex 保护（ref 句柄可能在其他线程写命令）。
static BITMAPS: OnceLock<Mutex<HashMap<String, BitmapSurface>>> = OnceLock::new();

fn bitmaps() -> &'static Mutex<HashMap<String, BitmapSurface>> {
    BITMAPS.get_or_init(Default::default)
}

/// 释放单个节点的持久位图（canvas 节点 unmount 时调用）。
pub fn release(node_id: &str) -> bool {
    bitmaps().lock().map(|mut m| m.remove(node_id).is_some()).unwrap_or(false)
}

/// 淘汰本帧不再引用的位图，避免已销毁/切走节点常驻内存。
pub fn retain_active(active: &std::collections::HashSet<String>) {
    if let Ok(mut map) = bitmaps().lock() {
        map.retain(|id, _| active.contains(id));
    }
}

/// 计算命令流的前置签名：取前几条命令的 op+几何，用于检测画布重置。
fn stream_signature(cmds: &[BitmapCmd]) -> u64 {
    let mut h: u64 = 14695981039346656037;
    for c in cmds.iter().take(4) {
        for b in c.op.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(1099511628211);
        }
        for v in [c.x, c.y, c.w, c.h, c.m.a, c.m.e, c.m.f] {
            h ^= v.to_bits() as u64;
            h = h.wrapping_mul(1099511628211);
        }
    }
    h
}

/// 确保指定节点有一块 w×h 的位图；尺寸变化或签名变化时重置。
fn ensure_surface(id: &str, w: u32, h: u32, sig: u64) -> Option<()> {
    let mut map = bitmaps().lock().ok()?;
    let (need_reset, old_revision) = match map.get(id) {
        None => (true, 0),
        Some(s) => (
            s.pixmap.width() != w || s.pixmap.height() != h || s.signature != sig,
            s.revision,
        ),
    };
    if need_reset {
        let pixmap = tiny_skia::Pixmap::new(w, h)?;
        // revision 跨重置单调递增：签名变化导致全量重画时 content key 必须变化，
        // 否则纹理去重会误判"内容未变"而跳过上传。
        map.insert(id.to_string(), BitmapSurface {
            pixmap, cursor: 0, signature: sig, revision: old_revision, cached_px: None,
        });
    }
    Some(())
}

/// 按颜色串 + alpha + 混合模式构造 Paint。
/// 空色串按 Canvas 规范兜底为纯黑（Web fillStyle/strokeStyle 默认黑）。
fn make_paint(color: &str, alpha: f32, composite: &str) -> Option<tiny_skia::Paint<'static>> {
    let (r, g, b, a) = if color.is_empty() {
        (0u8, 0u8, 0u8, 255u8)
    } else {
        crate::canvas::color_rgba(color).map(|u| {
            ((u >> 24) as u8, ((u >> 16) & 0xFF) as u8, ((u >> 8) & 0xFF) as u8, (u & 0xFF) as u8)
        })?
    };
    let a = ((a as f32 / 255.0) * alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut p = tiny_skia::Paint::default();
    p.set_color(tiny_skia::Color::from_rgba8(r, g, b, a));
    p.blend_mode = parse_blend(composite);
    p.anti_alias = true;
    Some(p)
}

/// Web globalCompositeOperation → tiny-skia BlendMode（与 rust 后端逐项一致）。
fn parse_blend(mode: &str) -> tiny_skia::BlendMode {
    use tiny_skia::BlendMode::*;
    match mode {
        "multiply" => Multiply,
        "screen" => Screen,
        "overlay" => Overlay,
        "darken" => Darken,
        "lighten" => Lighten,
        "color-dodge" => ColorDodge,
        "color-burn" => ColorBurn,
        "hard-light" => HardLight,
        "soft-light" => SoftLight,
        "difference" => Difference,
        "exclusion" => Exclusion,
        "source-in" => SourceIn,
        "source-out" => SourceOut,
        "source-atop" => SourceAtop,
        "destination-over" => DestinationOver,
        "destination-in" => DestinationIn,
        "destination-out" => DestinationOut,
        "xor" => Xor,
        "plus-lighter" | "lighter" => Plus,
        "copy" => Source,
        _ => SourceOver,
    }
}

/// 画一个（可能带圆角）的矩形到 path。
fn rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let mut pb = tiny_skia::PathBuilder::new();
    let r = r.min(w / 2.0).min(h / 2.0);
    if r > 0.0 {
        pb.move_to(x + r, y);
        pb.line_to(x + w - r, y);
        pb.quad_to(x + w, y, x + w, y + r);
        pb.line_to(x + w, y + h - r);
        pb.quad_to(x + w, y + h, x + w - r, y + h);
        pb.line_to(x + r, y + h);
        pb.quad_to(x, y + h, x, y + h - r);
        pb.line_to(x, y + r);
        pb.quad_to(x, y, x + r, y);
    } else {
        pb.move_to(x, y);
        pb.line_to(x + w, y);
        pb.line_to(x + w, y + h);
        pb.line_to(x, y + h);
    }
    pb.close();
    pb.finish()
}

/// 解析 SVG path 子集 M/L/H/V/C/Q/Z（相对命令 m/l/h/v/c/q/z 也支持）。
/// 与 core 层 CanvasContext 产出的 path 串对齐。
fn parse_path(d: &str) -> Option<tiny_skia::Path> {
    let mut pb = tiny_skia::PathBuilder::new();
    let mut spaced = String::with_capacity(d.len() * 2);
    for ch in d.chars() {
        if matches!(ch, 'M'|'L'|'H'|'V'|'C'|'Q'|'Z'|'m'|'l'|'h'|'v'|'c'|'q'|'z') {
            spaced.push(' ');
            spaced.push(ch);
            spaced.push(' ');
        } else {
            spaced.push(ch);
        }
    }
    let toks: Vec<&str> = spaced
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    let num = |s: &str| -> f32 { s.parse().unwrap_or(0.0) };
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let mut i = 0;
    while i < toks.len() {
        let raw = toks[i];
        let cmd = raw.as_bytes()[0];
        let rel = cmd.is_ascii_lowercase();
        i += 1;
        match cmd {
            b'M' | b'm' | b'L' | b'l' => {
                if i + 1 >= toks.len() { return None; }
                let (x, y) = (num(toks[i]), num(toks[i + 1]));
                i += 2;
                let (ax, ay) = if rel { (cx + x, cy + y) } else { (x, y) };
                if cmd == b'M' || cmd == b'm' { pb.move_to(ax, ay); } else { pb.line_to(ax, ay); }
                cx = ax; cy = ay;
            }
            b'H' | b'h' => {
                if i >= toks.len() { return None; }
                cx = if rel { cx + num(toks[i]) } else { num(toks[i]) }; i += 1; pb.line_to(cx, cy);
            }
            b'V' | b'v' => {
                if i >= toks.len() { return None; }
                cy = if rel { cy + num(toks[i]) } else { num(toks[i]) }; i += 1; pb.line_to(cx, cy);
            }
            b'Q' | b'q' => {
                if i + 3 >= toks.len() { return None; }
                let (x1, y1, x2, y2) = (num(toks[i]), num(toks[i+1]), num(toks[i+2]), num(toks[i+3]));
                i += 4;
                let (ax1, ay1, ax2, ay2) = if rel {
                    (cx + x1, cy + y1, cx + x2, cy + y2)
                } else { (x1, y1, x2, y2) };
                pb.quad_to(ax1, ay1, ax2, ay2); cx = ax2; cy = ay2;
            }
            b'C' | b'c' => {
                if i + 5 >= toks.len() { return None; }
                let (x1, y1, x2, y2, x3, y3) = (
                    num(toks[i]), num(toks[i+1]), num(toks[i+2]),
                    num(toks[i+3]), num(toks[i+4]), num(toks[i+5]),
                );
                i += 6;
                let (ax1, ay1, ax2, ay2, ax3, ay3) = if rel {
                    (cx + x1, cy + y1, cx + x2, cy + y2, cx + x3, cy + y3)
                } else { (x1, y1, x2, y2, x3, y3) };
                pb.cubic_to(ax1, ay1, ax2, ay2, ax3, ay3); cx = ax3; cy = ay3;
            }
            b'Z' | b'z' => pb.close(),
            _ => return None,
        }
    }
    pb.finish()
}

/// 执行单条命令到 pixmap（与 rust exec_cmd 逐分支一致）。
fn exec_cmd(pm: &mut tiny_skia::Pixmap, c: &BitmapCmd) {
    let tr = if c.m.is_identity() { tiny_skia::Transform::identity() } else { c.m.to_tiny() };
    match c.op.as_str() {
        "clearRect" => {
            // 局部擦除：用 BlendMode::Clear 填充矩形（变换后）为透明。
            if let Some(path) = rect_path(c.x, c.y, c.w, c.h, 0.0) {
                let mut p = tiny_skia::Paint::default();
                p.blend_mode = tiny_skia::BlendMode::Clear;
                pm.fill_path(&path, &p, tiny_skia::FillRule::Winding, tr, None);
            }
        }
        "fillRect" => {
            if let Some(path) = rect_path(c.x, c.y, c.w, c.h, c.radius) {
                if let Some(p) = make_paint(&c.fill, c.alpha, &c.composite) {
                    pm.fill_path(&path, &p, tiny_skia::FillRule::Winding, tr, None);
                }
            }
        }
        "strokeRect" => {
            if let Some(path) = rect_path(c.x, c.y, c.w, c.h, c.radius) {
                if let Some(p) = make_paint(&c.stroke, c.alpha, &c.composite) {
                    pm.stroke_path(
                        &path, &p,
                        &tiny_skia::Stroke { width: c.line_width.max(1.0), ..Default::default() },
                        tr, None,
                    );
                }
            }
        }
        "fill" | "stroke" => {
            if c.d.is_empty() { return; }
            let Some(path) = parse_path(&c.d) else { return; };
            if c.op == "fill" {
                if let Some(p) = make_paint(&c.fill, c.alpha, &c.composite) {
                    pm.fill_path(&path, &p, tiny_skia::FillRule::Winding, tr, None);
                }
            } else if let Some(p) = make_paint(&c.stroke, c.alpha, &c.composite) {
                pm.stroke_path(
                    &path, &p,
                    &tiny_skia::Stroke { width: c.line_width.max(1.0), ..Default::default() },
                    tr, None,
                );
            }
        }
        _ => {} // drawImage 等后续扩展；未知命令安全跳过。
    }
}

/// 增量执行指定节点的命令流，返回可直接喂给 RenderImage 的 **BGRA** 像素。
/// 返回 (宽, 高, Arc<BGRA bytes>, 位图代数 revision)。失败返回 None（回退 v1）。
///
/// 命令游标未前进时直接复用缓存 Arc，revision 不变 ⇒ 纹理 content key 稳定、零上传。
/// 只有真正画了新像素（新命令 / 画布重置）才 revision+=1 并刷新缓存。
pub fn surface_bgra(
    node_id: &str,
    cmds: &[BitmapCmd],
    w: u32,
    h: u32,
) -> Option<(u32, u32, Arc<Vec<u8>>, u64)> {
    if cmds.is_empty() || w == 0 || h == 0 {
        return None;
    }
    let sig = stream_signature(cmds);
    ensure_surface(node_id, w, h, sig)?;

    let mut map = bitmaps().lock().ok()?;
    let surf = map.get_mut(node_id)?;
    let start = if cmds.len() >= surf.cursor { surf.cursor } else { 0 };
    let has_new = start < cmds.len() || surf.cached_px.is_none();
    if has_new {
        for c in &cmds[start..] {
            exec_cmd(&mut surf.pixmap, c);
        }
        surf.cursor = cmds.len();
        surf.revision = surf.revision.wrapping_add(1);
        // tiny-skia 输出 RGBA；官方 RenderImage 约定 BGRA，交换 R/B 通道。
        let mut bgra = surf.pixmap.data().to_vec();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        surf.cached_px = Some(Arc::new(bgra));
    }
    let px = surf.cached_px.clone()?;
    Some((w, h, px, surf.revision))
}

/// 按 node_id 缓存 (revision → RenderImage)。静止帧 revision 不变 ⇒ 复用同一
/// RenderImage（同一 ImageId）⇒ 官方 img 元素纹理缓存命中，零重传；只有真正
/// 画了新像素才重建。key 用 nid 字符串，与 surface_bgra 的 node_id 一致。
static RENDER_CACHE: OnceLock<Mutex<HashMap<String, (u64, Arc<gpui::RenderImage>)>>> = OnceLock::new();

/// 执行 v2 命令流并产出可直接喂给 `gpui::img(ImageSource::Render(..))` 的 RenderImage。
/// 与 image.rs 的 BGRA 约定一致（surface_bgra 已转 BGRA）。
pub fn render_image(node_id: &str, cmds: &[BitmapCmd], w: u32, h: u32) -> Option<Arc<gpui::RenderImage>> {
    let (bw, bh, bgra, rev) = surface_bgra(node_id, cmds, w, h)?;
    let mut cache = RENDER_CACHE.get_or_init(Default::default).lock().ok()?;
    if let Some((cached_rev, img)) = cache.get(node_id) {
        if *cached_rev == rev && img.size(0).width.0 as u32 == bw && img.size(0).height.0 as u32 == bh {
            return Some(img.clone());
        }
    }
    // image::Frame 内部 buffer 约定 BGRA（与 image.rs decode 同）；surface_bgra 已转好。
    let frame = image::Frame::new(image::RgbaImage::from_raw(bw, bh, (*bgra).clone())?);
    let mut frames = smallvec::SmallVec::new();
    frames.push(frame);
    let img = Arc::new(gpui::RenderImage::new(frames));
    cache.insert(node_id.to_string(), (rev, img.clone()));
    Some(img)
}

/// 节点 unmount 时同时清 pixel 与 RenderImage 缓存。
pub fn release_all(node_id: &str) -> bool {
    let a = release(node_id);
    if let Ok(mut c) = RENDER_CACHE.get_or_init(Default::default).lock() {
        c.remove(node_id);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        // 测试串行锁：避免并行测试互相淘汰全局位图表。
        static L: Mutex<()> = Mutex::new(());
        L.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn decode_cmds_and_uppercase_matrix() {
        let s = r##"[{"op":"fillRect","m":{"A":1,"B":0,"C":0,"D":1,"E":0,"F":0},"alpha":1,"x":0,"y":0,"w":3,"h":4,"fill":"#f00"}]"##;
        let cmds = decode(s);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].m.is_identity(), "Go 大写矩阵应识别为单位矩阵");
        assert_eq!(cmds[0].w, 3.0);
    }

    #[test]
    fn fill_then_clear_local() {
        let mut pm = tiny_skia::Pixmap::new(20, 20).unwrap();
        let fill = decode(r##"[{"op":"fillRect","m":{"a":1,"d":1},"alpha":1,"x":0,"y":0,"w":20,"h":20,"fill":"#f00"}]"##);
        exec_cmd(&mut pm, &fill[0]);
        let clear = decode(r##"[{"op":"clearRect","m":{"a":1,"d":1},"alpha":1,"x":0,"y":0,"w":10,"h":10}]"##);
        exec_cmd(&mut pm, &clear[0]);
        assert_eq!(pm.pixel(2, 2).unwrap().alpha(), 0, "clearRect 区域应清空");
        assert!(pm.pixel(15, 15).unwrap().alpha() > 0, "clearRect 之外应保留");
    }

    #[test]
    fn transform_applies() {
        let mut pm = tiny_skia::Pixmap::new(30, 30).unwrap();
        let c = decode(r##"[{"op":"fillRect","m":{"a":1,"d":1,"e":10,"f":10},"alpha":1,"x":0,"y":0,"w":5,"h":5,"fill":"#0f0"}]"##);
        exec_cmd(&mut pm, &c[0]);
        assert!(pm.pixel(12, 12).unwrap().alpha() > 0, "变换后像素应在 (12,12)");
        assert_eq!(pm.pixel(2, 2).unwrap().alpha(), 0, "未变换位置应为空");
    }

    #[test]
    fn relative_path_commands() {
        // 相对路径 m/l：M2 2 → l4 0 → l0 4 → Z，应覆盖 (4,4)。
        let c = decode(r##"[{"op":"fill","m":{"a":1,"d":1},"alpha":1,"d":"M2 2 l4 0 l0 4 l-4 0 Z","fill":"#00f"}]"##);
        let mut pm = tiny_skia::Pixmap::new(10, 10).unwrap();
        exec_cmd(&mut pm, &c[0]);
        assert!(pm.pixel(3, 3).unwrap().alpha() > 0, "相对路径应画出三角形");
    }

    #[test]
    fn incremental_frames_and_bgra() {
        let _g = lock();
        let id = "test_v2_incremental_unique";
        let fill = |x: f32, color: &str| -> BitmapCmd {
            decode(&format!(
                r##"[{{"op":"fillRect","m":{{"a":1,"d":1}},"alpha":1,"x":{},"y":0,"w":5,"h":5,"fill":"{}"}}]"##,
                x, color
            ))[0].clone()
        };
        // 帧1：红块（RGBA #f00 = 255,0,0,255 → BGRA 应为 0,0,255,255）。
        let f1 = vec![fill(0.0, "#f00")];
        let (_, _, p1, r1) = surface_bgra(id, &f1, 20, 10).unwrap();
        assert_eq!(&p1[(2 * 20 + 2) * 4..(2 * 20 + 2) * 4 + 4], &[0, 0, 255, 255], "红块 BGRA");

        // 帧2：追加绿块，红块保留；静止帧 revision 不变且 Arc 复用。
        let mut f2 = f1.clone();
        f2.push(fill(10.0, "#0f0"));
        let (_, _, p2, r2) = surface_bgra(id, &f2, 20, 10).unwrap();
        assert_eq!(r2, r1 + 1, "新增命令 revision 应 +1");
        assert_eq!(&p2[(2 * 20 + 2) * 4 + 3], &255, "红块应保留");
        assert!(p2[(2 * 20 + 12) * 4 + 3] > 0, "绿块应出现");

        let (_, _, p_idle, r_idle) = surface_bgra(id, &f2, 20, 10).unwrap();
        assert_eq!(r_idle, r2, "静止帧 revision 不变");
        assert!(Arc::ptr_eq(&p_idle, &p2), "静止帧应复用同一 Arc");

        assert!(release(id));
    }

    /// v1 clear 走位图流：fill 全屏 → clear 左半 → 右半保留（逐值对齐 rust paint_clear）。
    #[test]
    fn v1_clear_via_bitmap_stream() {
        let _g = lock();
        let id = "test_v1_clear_unique";
        let cmds = decode(
            r##"[
                {"op":"fillRect","m":{"a":1,"d":1},"alpha":1,"x":0,"y":0,"w":20,"h":10,"fill":"#c0392b"},
                {"op":"clearRect","m":{"a":1,"d":1},"alpha":1,"x":0,"y":0,"w":10,"h":10}
            ]"##
        );
        let (_, _, px, _) = surface_bgra(id, &cmds, 20, 10).unwrap();
        assert_eq!(px[(2 * 20 + 2) * 4 + 3], 0, "clear 区域 alpha=0（BGRA 第4字节）");
        assert!(px[(2 * 20 + 15) * 4 + 3] > 0, "clear 之外应保留红色");
        assert!(release(id));
    }
}
