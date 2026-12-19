//! position:sticky 吸附计算（对齐 gox-backend/rust/rust/src/paint.rs 的
//! sticky_adjust_cb 与 Skia 端 layout.go 的 sticky 逻辑）。
//!
//! GPUI 无原生 sticky（Position 枚举只有 Relative/Absolute）。本模块提供纯函数：
//! 给定滚动容器视口、父包含块、元素自然位置与 sticky inset，算出吸附后的坐标；
//! 渲染层据此给 sticky 节点施加反向补偿（relative inset），视觉上等价于吸附。

/// 吸附计算。
///
/// - `viewport`: 最近 overflow 滚动容器的可视矩形 (x, y, w, h)（逻辑坐标）。
/// - `containing`: 父包含块矩形（随滚动移动的内容盒）；None 表示无约束。
/// - `natural`: 元素未吸附时的自然位置 (x, y)。
/// - `size`: 元素尺寸 (w, h)。
/// - `inset`: [top, right, bottom, left]，NaN 表示该边 auto（不吸附）。
/// 返回吸附后的 (x, y)。
pub fn sticky_adjust(
    viewport: (f32, f32, f32, f32),
    containing: Option<(f32, f32, f32, f32)>,
    natural: (f32, f32),
    size: (f32, f32),
    inset: [f32; 4],
) -> (f32, f32) {
    let (cx, cy, cw, ch) = viewport;
    let (w, h) = size;
    let (mut nx, mut ny) = natural;

    // 垂直：top 吸附到视口顶 + 偏移；bottom 吸附到视口底 - 偏移 - 自身高。
    let mut lo_y = if inset[0].is_nan() { f32::NEG_INFINITY } else { cy + inset[0] };
    let mut hi_y = if inset[2].is_nan() { f32::INFINITY } else { cy + ch - inset[2] - h };
    if let Some((_bx, by, _bw, bh)) = containing {
        if by > lo_y { lo_y = by; }
        if by + bh - h < hi_y { hi_y = by + bh - h; }
    }
    if lo_y > hi_y {
        if let Some((_bx, by, _bw, bh)) = containing {
            lo_y = by;
            hi_y = by + bh - h;
            if lo_y > hi_y { lo_y = hi_y; }
        } else {
            lo_y = hi_y; // 视口装不下时以 bottom 为准，避免来回跳
        }
    }
    ny = ny.max(lo_y).min(hi_y);

    // 水平：left 吸附到视口左 + 偏移；right 吸附到视口右 - 偏移 - 自身宽。
    let mut lo_x = if inset[3].is_nan() { f32::NEG_INFINITY } else { cx + inset[3] };
    let mut hi_x = if inset[1].is_nan() { f32::INFINITY } else { cx + cw - inset[1] - w };
    if let Some((bx, _by, bw, _bh)) = containing {
        if bx > lo_x { lo_x = bx; }
        if bx + bw - w < hi_x { hi_x = bx + bw - w; }
    }
    if lo_x > hi_x {
        if let Some((bx, _by, bw, _bh)) = containing {
            lo_x = bx;
            hi_x = bx + bw - w;
            if lo_x > hi_x { lo_x = hi_x; }
        } else {
            lo_x = hi_x;
        }
    }
    nx = nx.max(lo_x).min(hi_x);

    (nx, ny)
}

/// 从节点 props 解析 sticky inset：[top, right, bottom, left]，未声明 = NaN。
/// 支持 px 与裸数字（与 rust parse_px 同口径）。
pub fn inset_from_props<F>(get: F, sticky: bool) -> Option<[f32; 4]>
where
    F: Fn(&str) -> Option<f32>,
{
    if !sticky {
        return None;
    }
    Some([
        get("top").unwrap_or(f32::NAN),
        get("right").unwrap_or(f32::NAN),
        get("bottom").unwrap_or(f32::NAN),
        get("left").unwrap_or(f32::NAN),
    ])
}

/// 计算 sticky 元素应施加的 relative top 补偿（像素，正值向下）。
///
/// - `scroll_y`: 最近滚动容器的滚动偏移（内容上移量，>=0）。
/// - `content_y`: 元素相对滚动内容顶部的自然位置（沿 flex 列累积）。
/// - `top`: 声明的 sticky top 阈值（吸附到视口顶 + top）；None = 不按 top 吸附。
/// - `bottom`: 声明的 sticky bottom 阈值；None = 不按 bottom 吸附。
/// - `viewport_h`: 滚动容器视口高度；`elem_h`: 元素自身高度。
///
/// 语义：元素视口位置 = content_y - scroll_y。当它即将高于 top 时，
/// 施加 delta 把它推回 top；当它即将低于 viewport_h - bottom - elem_h 时，
/// 施加负 delta 把它拉回。未越界返回 0（元素随内容正常滚动）。
pub fn sticky_top_delta(
    scroll_y: f32,
    content_y: f32,
    top: Option<f32>,
    bottom: Option<f32>,
    viewport_h: f32,
    elem_h: f32,
) -> f32 {
    let viewport_y = content_y - scroll_y;
    let mut delta = 0.0f32;
    if let Some(t) = top {
        if viewport_y < t {
            delta = t - viewport_y;
        }
    }
    if let Some(b) = bottom {
        if viewport_h.is_finite() {
            let low = viewport_h - b - elem_h;
            if viewport_y + delta > low {
                delta = low - viewport_y;
            }
        }
    }
    delta
}

/// sticky_bottom_delta 是 sticky_top_delta 仅按 bottom 吸附的便捷入口。
pub fn sticky_bottom_delta(
    scroll_y: f32,
    content_y: f32,
    bottom: f32,
    viewport_h: f32,
    elem_h: f32,
) -> f32 {
    sticky_top_delta(scroll_y, content_y, None, Some(bottom), viewport_h, elem_h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticky_top_clamps_to_viewport() {
        // 视口 (0,0,100,60)，sticky top=10，自然 y=-20 → 吸附到 10。
        let (x, y) = sticky_adjust(
            (0.0, 0.0, 100.0, 60.0),
            None,
            (5.0, -20.0),
            (50.0, 20.0),
            [10.0, f32::NAN, f32::NAN, f32::NAN],
        );
        assert_eq!(x, 5.0);
        assert!((y - 10.0).abs() < 0.001, "应吸附到视口顶+10, got {}", y);
    }

    #[test]
    fn sticky_no_scroll_keeps_natural() {
        let (_, y) = sticky_adjust(
            (0.0, 0.0, 100.0, 60.0),
            None,
            (5.0, 40.0),
            (50.0, 20.0),
            [10.0, f32::NAN, f32::NAN, f32::NAN],
        );
        assert!((y - 40.0).abs() < 0.001, "未越界保持自然位置, got {}", y);
    }

    #[test]
    fn sticky_bottom_clamps() {
        let (_, y) = sticky_adjust(
            (0.0, 0.0, 100.0, 60.0),
            None,
            (5.0, 100.0),
            (50.0, 20.0),
            [f32::NAN, f32::NAN, 5.0, f32::NAN],
        );
        // 视口底 60 - bottom 5 - 高 20 = 35
        assert!((y - 35.0).abs() < 0.001, "应吸附到视口底-5-20, got {}", y);
    }

    #[test]
    fn sticky_containing_block_is_hard_bound() {
        // 视口顶吸附 0，但父包含块顶=15 → 元素不得高于 15。
        let (_, y) = sticky_adjust(
            (0.0, 0.0, 100.0, 100.0),
            Some((0.0, 15.0, 100.0, 80.0)),
            (5.0, -10.0),
            (50.0, 20.0),
            [0.0, f32::NAN, f32::NAN, f32::NAN],
        );
        assert!((y - 15.0).abs() < 0.001, "父包含块应作为硬边界, got {}", y);
    }

    #[test]
    fn sticky_top_delta_tracks_scroll() {
        // 元素自然位置 content_y=200，容器滚动 scroll_y=0 → 视口位置 200，未越界，delta=0。
        assert_eq!(sticky_top_delta(0.0, 200.0, Some(10.0), None, 300.0, 40.0), 0.0);
        // 滚到 150 → 视口位置 50，仍 > 10 → 0。
        assert_eq!(sticky_top_delta(150.0, 200.0, Some(10.0), None, 300.0, 40.0), 0.0);
        // 滚到 195 → 视口位置 5 < 10 → delta=5（推回 10）。
        let d = sticky_top_delta(195.0, 200.0, Some(10.0), None, 300.0, 40.0);
        assert!((d - 5.0).abs() < 0.001, "got {}", d);
        // 滚到底 250 → 视口位置 -50 → delta=60（保持在 10）。
        let d = sticky_top_delta(250.0, 200.0, Some(10.0), None, 300.0, 40.0);
        assert!((d - 60.0).abs() < 0.001, "got {}", d);
    }

    #[test]
    fn sticky_bottom_delta_clamps() {
        // bottom=5，视口高 300，元素高 40 → 低界 255。自然位置 200、scroll=0 → 视口 200 < 255 → 0。
        assert_eq!(sticky_bottom_delta(0.0, 200.0, 5.0, 300.0, 40.0), 0.0);
        // 自然位置 300 → 视口 300 > 255 → delta = 255-300 = -45。
        let d = sticky_bottom_delta(0.0, 300.0, 5.0, 300.0, 40.0);
        assert!((d + 45.0).abs() < 0.001, "got {}", d);
    }

    #[test]
    fn sticky_left_and_right_axes() {
        let (x, _) = sticky_adjust(
            (0.0, 0.0, 100.0, 60.0),
            None,
            (-30.0, 10.0),
            (20.0, 20.0),
            [f32::NAN, f32::NAN, f32::NAN, 8.0],
        );
        assert!((x - 8.0).abs() < 0.001, "left 吸附, got {}", x);
        let (x, _) = sticky_adjust(
            (0.0, 0.0, 100.0, 60.0),
            None,
            (200.0, 10.0),
            (20.0, 20.0),
            [f32::NAN, 7.0, f32::NAN, f32::NAN],
        );
        // 视口右 100 - right 7 - 宽 20 = 73
        assert!((x - 73.0).abs() < 0.001, "right 吸附, got {}", x);
    }
}
