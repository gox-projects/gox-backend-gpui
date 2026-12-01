//! GoX 场景树镜像：GRX 帧解析出的 SceneNode 树（与 gox-backend/rust 的
//! scene.rs 同源精简——只保留 GPUI 后端需要的部分）。
//!
//! 增量模式契合点（为什么 GPUI 适合）：Host 维护权威场景树，后端持有镜像树；
//! delta 帧 patch 镜像树后只需 `cx.notify()`，GPUI 的保留模式自己 diff 元素树
//! 并把脏部分重新布局/重绘——后端不做逐帧全量重建。

use crate::binprotocol::{FrameView, NodeType};
use std::collections::HashMap;

#[derive(Clone)]
pub struct SceneNode {
    pub typ: NodeType,
    pub kind: String,
    pub id: String,
    /// GRX3 直传整数身份；GRX1 从 id 字符串 parse 补齐（失败=0）。
    pub nid: u64,
    pub text: String,
    pub props: HashMap<String, String>,
    pub events: Vec<String>,
    pub children: Vec<SceneNode>,
}

impl SceneNode {
    pub fn from_frame(view: &FrameView<'_>) -> Option<Self> {
        if view.node_count == 0 {
            return None;
        }
        Some(Self::from_view(view, 0))
    }

    fn from_view(view: &FrameView<'_>, idx: usize) -> Self {
        let nv = view.node(idx);
        let mut props = HashMap::new();
        for p in nv.prop_start..nv.prop_start + nv.prop_count {
            let pv = view.prop(p);
            props.insert(pv.key.to_string(), pv.val.to_string());
        }
        let mut events = Vec::new();
        for e in 0..view.event_count {
            let ev = view.event(e);
            if ev.node_index == idx {
                events.push(ev.name.to_string());
            }
        }
        // 直接子节点：parent == idx（DFS 前序保证顺序）。
        let mut children = Vec::new();
        for ci in 0..view.node_count {
            if view.node(ci).parent as usize == idx {
                children.push(SceneNode::from_view(view, ci));
            }
        }
        SceneNode {
            typ: nv.typ,
            kind: nv.kind.to_string(),
            id: nv.id.to_string(),
            nid: nv.node_id,
            text: nv.text.to_string(),
            props,
            events,
            children,
        }
    }

    /// 便捷属性读取。
    pub fn prop(&self, k: &str) -> Option<&str> {
        self.props.get(k).map(|s| s.as_str())
    }

    /// 按 nid 深度优先查找可变引用（nid=0 =「无」，直接 None）。
    pub fn find_mut(&mut self, nid: u64) -> Option<&mut SceneNode> {
        if nid == 0 {
            return None;
        }
        if self.nid == nid {
            return Some(self);
        }
        for c in &mut self.children {
            if let Some(found) = c.find_mut(nid) {
                return Some(found);
            }
        }
        None
    }

    /// 直接子节点中 nid 的位置（0 = 末尾锚点/无目标，返回 None）。
    pub(crate) fn child_index_nid(&self, nid: u64) -> Option<usize> {
        if nid == 0 {
            return None;
        }
        self.children.iter().position(|c| c.nid == nid)
    }

    /// 在 nid 之前插入子树；nid=0（NoNode）追加末尾。返回是否成功。
    pub(crate) fn insert_child_before(&mut self, child: SceneNode, before: u64) -> bool {
        if before == 0 {
            self.children.push(child);
            return true;
        }
        if let Some(pos) = self.child_index_nid(before) {
            self.children.insert(pos, child);
            return true;
        }
        false
    }

    /// px 值解析（"16"/"16px"）。
    pub fn px(&self, k: &str) -> Option<f32> {
        self.prop(k)
            .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
    }
}

/// "#rrggbb" / "#rgb" → u32 RGB。非法输入返回灰色兜底（与 Skia 端容错一致）。
pub fn parse_hex_color(s: &str) -> u32 {
    let t = s.trim();
    let hex = t.strip_prefix('#').unwrap_or(t);
    let ok = hex.chars().all(|c| c.is_ascii_hexdigit());
    if !ok {
        return 0x888888;
    }
    match hex.len() {
        6 => u32::from_str_radix(hex, 16).unwrap_or(0x888888),
        3 => {
            let (r, g, b) = (
                &hex[0..1],
                &hex[1..2],
                &hex[2..3],
            );
            u32::from_str_radix(&format!("{r}{r}{g}{g}{b}{b}"), 16).unwrap_or(0x888888)
        }
        _ => 0x888888,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_color_variants() {
        assert_eq!(parse_hex_color("#ff0000"), 0xff0000);
        assert_eq!(parse_hex_color("#f00"), 0xff0000);
        assert_eq!(parse_hex_color(" f00 "), 0xff0000);
        assert_eq!(parse_hex_color(""), 0x888888, "非法输入兜底灰色");
        assert_eq!(parse_hex_color("#zzzzzz"), 0x888888);
    }

    #[test]
    fn px_parses_suffix_and_plain() {
        let mut n = SceneNode {
            typ: NodeType::Div,
            kind: "div".into(),
            id: String::new(),
            nid: 0,
            text: String::new(),
            props: [
                ("width".to_string(), "120".to_string()),
                ("height".to_string(), "40px".to_string()),
            ]
            .into_iter()
            .collect(),
            events: vec![],
            children: vec![],
        };
        assert_eq!(n.px("width"), Some(120.0));
        assert_eq!(n.px("height"), Some(40.0));
        assert_eq!(n.px("missing"), None);
        n.props.insert("bad".into(), "auto".into());
        assert_eq!(n.px("bad"), None);
    }
}
