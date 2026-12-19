//! img 原语：把 GoX 场景常见的 data URI（base64 PNG/JPEG/WebP/GIF…）解码为
//! 官方 gpui 的 `RenderImage`，供 `gpui::img(ImageSource::Render(...))` 渲染。
//!
//! 语义对齐 rust 后端 image.rs：src 支持 data URI / 本地路径；按 src 缓存，
//! 失败也缓存（值为 None）避免每帧重试坏图。HTTP 远程图由 Go adapter 预转 data URI。
//!
//! 与官方 gpui 自身的 img 加载不同：官方 `Resource::Uri` 走 HTTP fetch，不支持
//! data URI；GoX 的图片几乎都是 data URI，故走 `ImageSource::Render` 直接喂解码结果。

use gpui::RenderImage;
use smallvec::SmallVec;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

/// 按 src 取解码图。None 表示解码失败或空 src（调用方安全跳过绘制）。
pub fn load(src: &str) -> Option<std::sync::Arc<RenderImage>> {
    let src = src.trim();
    if src.is_empty() || src.starts_with("http://") || src.starts_with("https://") {
        // 远程图由 Go adapter 预转 data URI；此处不发起 HTTP。
        return None;
    }
    static CACHE: OnceLock<Mutex<HashMap<String, Option<std::sync::Arc<RenderImage>>>>> =
        OnceLock::new();
    let mut guard = CACHE.get_or_init(Default::default).lock().ok()?;
    if let Some(hit) = guard.get(src) {
        return hit.clone();
    }
    let decoded = decode(src).map(|frames| std::sync::Arc::new(RenderImage::new(frames)));
    guard.insert(src.to_string(), decoded.clone());
    decoded
}

/// 解码 src → 官方 RenderImage 所需的 BGRA Frame 序列。
fn decode(src: &str) -> Option<SmallVec<[image::Frame; 1]>> {
    let bytes: Vec<u8> = if let Some(payload) = src.strip_prefix("data:") {
        let comma = payload.find(',')?;
        let meta = &payload[..comma];
        let body = &payload[comma + 1..];
        if meta.to_ascii_lowercase().contains("base64") {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(body.trim())
                .ok()?
        } else {
            percent_decode(body)
        }
    } else {
        std::fs::read(src).ok()?
    };

    use image::ImageDecoder;
    let format = image::guess_format(&bytes).ok()?;
    let mut decoder = image::ImageReader::with_format(Cursor::new(&bytes), format)
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    let mut rgba = img.into_rgba8();
    // 官方 RenderImage 约定 BGRA：交换 R/B 通道（与 gpui platform.rs 同算法）。
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(SmallVec::from_elem(image::Frame::new(rgba), 1))
}

/// 非 base64 的 data URI（如 data:image/svg+xml,<svg...>）做最小百分号解码。
fn percent_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1x1 红色 PNG（标准 base64，与 rust 后端测试同图）。
    const RED_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEUlEQVR4nGP4z8DwH4QZYAwAR8oH+WdZbrcAAAAASUVORK5CYII=";

    #[test]
    fn decodes_data_uri_png() {
        let img = load(RED_PNG).expect("应解码出图片");
        let sz = img.size(0);
        assert_eq!(u32::from(sz.width), 2);
        assert_eq!(u32::from(sz.height), 2);
        let bytes = img.as_bytes(0).expect("应有像素数据");
        assert_eq!(bytes.len(), 2 * 2 * 4, "BGRA 四通道");
    }

    #[test]
    fn caches_and_rejects_bad_src() {
        let a = load(RED_PNG);
        let b = load(RED_PNG);
        assert!(a.is_some() && b.is_some());
        assert!(load("").is_none());
        assert!(load("http://example.com/x.png").is_none());
        assert!(load("data:image/png;base64,bm90LWFuLWltYWdl").is_none());
    }

    #[test]
    fn percent_decode_basic() {
        assert_eq!(percent_decode("a%20b%2Bc"), b"a b+c");
    }
}
