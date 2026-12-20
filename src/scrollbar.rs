//! 苹果风格滚动条几何与淡入淡出（同源移植 gox-backend/rust 后端）。
//!
//! - `scrollbar_geometry` 逐行对齐 rust `paint.rs::scrollbar_geometry`：
//!   track 宽 8px、thumb 最小 32px、贴容器右内侧留 2px，overlay 不占布局。
//! - `scrollbar_target_alpha` 逐行对齐 rust `render.rs::scrollbar_target_alpha`：
//!   滚动后 ~1.2s 保持不透明，1.2~1.7s 线性淡出，之后归零。
//!
//! 两者均为纯函数，便于单测锁定与 rust 后端逐值对齐的契约。

/// macOS 滚动条常量（与 rust 后端 SB_TRACK_W / SB_THUMB_MIN 同值）。
pub const SB_TRACK_W: f32 = 8.0;
pub const SB_THUMB_MIN: f32 = 32.0;

/// 滚动条几何（容器坐标，thumb 为绝对坐标，overlay）。未溢出返回 None。
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollBar {
    pub x: f32,
    pub y: f32,
    pub track_h: f32,
    pub thumb_y: f32,
    pub thumb_h: f32,
    pub alpha: f32,
}

/// 由容器几何与内容高度算滚动条。内容未溢出返回 None（不显示）。
/// 纯函数，逐行对齐 rust 后端 paint.rs::scrollbar_geometry。
pub fn geometry(
    cx: f32,
    cy: f32,
    cw: f32,
    ch: f32,
    content_h: f32,
    scroll_top: f32,
    alpha: f32,
) -> Option<ScrollBar> {
    let max_scroll = content_h - ch;
    if max_scroll <= 0.5 || ch <= 0.0 || cw <= 0.0 {
        return None;
    }
    let thumb_h = SB_THUMB_MIN.max(ch * ch / content_h).min(ch);
    let travel = ch - thumb_h;
    let st = scroll_top.max(0.0).min(max_scroll);
    let thumb_y = cy + travel * (st / max_scroll);
    Some(ScrollBar {
        x: cx + cw - SB_TRACK_W - 2.0,
        y: cy,
        track_h: ch,
        thumb_y,
        thumb_h,
        alpha: alpha.max(0.0).min(1.0),
    })
}

/// 滚动条淡出目标 alpha（对齐 rust render.rs::scrollbar_target_alpha）。
/// 滚动后 <1.2s 全不透明，1.2~1.7s 线性淡出，≥1.7s 归零；无滚动条恒 0。
pub fn target_alpha(idle_ms: u128, has_bar: bool) -> f32 {
    if !has_bar {
        0.0
    } else if idle_ms < 1200 {
        1.0
    } else if idle_ms < 1700 {
        1.0 - (idle_ms - 1200) as f32 / 500.0
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_scrollbar_when_content_fits() {
        assert!(geometry(0.0, 0.0, 100.0, 200.0, 180.0, 0.0, 1.0).is_none());
        assert!(geometry(0.0, 0.0, 100.0, 200.0, 200.0, 0.0, 1.0).is_none());
    }

    #[test]
    fn thumb_geometry_matches_rust_backend() {
        // 对齐 rust paint.rs scrollbar_tests：content 600 / viewport 200。
        let top = geometry(0.0, 0.0, 100.0, 200.0, 600.0, 0.0, 1.0).unwrap();
        assert!((top.x - (100.0 - SB_TRACK_W - 2.0)).abs() < 0.01);
        assert!((top.track_h - 200.0).abs() < 0.01);
        // thumb_h = max(32, 200*200/600=66.67) = 66.67
        assert!((top.thumb_h - 66.666_668).abs() < 0.01);
        assert!((top.thumb_y - 0.0).abs() < 0.01);

        let bottom = geometry(0.0, 0.0, 100.0, 200.0, 600.0, 400.0, 1.0).unwrap();
        assert!((bottom.thumb_y - (200.0 - bottom.thumb_h)).abs() < 0.01);

        let mid = geometry(0.0, 0.0, 100.0, 200.0, 600.0, 200.0, 1.0).unwrap();
        assert!(mid.thumb_y > top.thumb_y && mid.thumb_y < bottom.thumb_y);
    }

    #[test]
    fn thumb_min_height_and_clamp() {
        // content 极大 → thumb_h 收敛到最小 32。
        let sb = geometry(0.0, 0.0, 100.0, 200.0, 100000.0, 0.0, 1.0).unwrap();
        assert!((sb.thumb_h - SB_THUMB_MIN).abs() < 0.01);
        // scroll_top 越界被 clamp 到 [0, max_scroll]。
        let over = geometry(0.0, 50.0, 100.0, 200.0, 600.0, 9999.0, 1.0).unwrap();
        let at_max = geometry(0.0, 50.0, 100.0, 200.0, 600.0, 400.0, 1.0).unwrap();
        assert!((over.thumb_y - at_max.thumb_y).abs() < 0.01);
        let under = geometry(0.0, 50.0, 100.0, 200.0, 600.0, -100.0, 1.0).unwrap();
        assert!((under.thumb_y - 50.0).abs() < 0.01);
    }

    #[test]
    fn alpha_fade_schedule_matches_rust_backend() {
        assert_eq!(target_alpha(0, true), 1.0);
        assert_eq!(target_alpha(1199, true), 1.0);
        let mid = target_alpha(1450, true);
        assert!(mid > 0.0 && mid < 1.0);
        let late = target_alpha(1600, true);
        assert!(late < mid, "淡出应单调递减");
        assert_eq!(target_alpha(1700, true), 0.0);
        assert_eq!(target_alpha(5000, true), 0.0);
        assert_eq!(target_alpha(0, false), 0.0);
        assert_eq!(target_alpha(1000, false), 0.0);
    }
}
