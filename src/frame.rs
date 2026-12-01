//! 镜像树状态 + GRX 帧应用（纯逻辑，无 GPUI 类型，便于单测）。
//!
//! 帧分派：先试增量（GRX2/GRX3D magic）→ DeltaView patch 现有镜像树；
//! 再试全量（GRX1/GRX3）→ 重建镜像树。增量失败（无基线/解析错）→ 记录错误
//! 返回 Err，由 Host 侧全量重发兜底（协议既定语义）。

use crate::binprotocol::FrameView;
use crate::delta::DeltaView;
use crate::mirror::SceneNode;
use std::sync::Arc;

#[derive(Default)]
pub struct Mirror {
    pub root: Option<Arc<SceneNode>>,
    pub frame_w: u32,
    pub frame_h: u32,
    pub applied: u64,
    pub last_error: Option<String>,
}

impl Mirror {
    /// 应用一帧（全量 GRX1/GRX3 或增量 GRX2/GRX3D）。成功返回 Ok。
    pub fn apply_frame(&mut self, bytes: &[u8]) -> Result<(), String> {
        // 增量优先：GRX2/GRX3D magic 与全量帧不同，先于全量解析。
        if let Some(dv) = DeltaView::parse(bytes) {
            let Some(root) = self.root.as_mut() else {
                return Err("delta without baseline".to_string());
            };
            // Arc::make_mut：引用计数>1 时克隆一次，patch 不会影响旧共享。
            let tree = Arc::make_mut(root);
            dv.apply(tree);
            self.applied += 1;
            self.last_error = None;
            return Ok(());
        }
        match Self::parse_full_frame(bytes) {
            Ok((w, h, root)) => {
                self.frame_w = w;
                self.frame_h = h;
                self.root = Some(root);
                self.applied += 1;
                self.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.last_error = Some(e.clone());
                Err(e)
            }
        }
    }

    fn parse_full_frame(bytes: &[u8]) -> Result<(u32, u32, Arc<SceneNode>), String> {
        let view = FrameView::parse(bytes)
            .ok_or_else(|| "invalid frame (bad magic/length)".to_string())?;
        let (w, h) = (view.width, view.height);
        let root = SceneNode::from_frame(&view).ok_or("empty frame")?;
        Ok((w, h, Arc::new(root)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::binprotocol::{FrameView as FV, NodeType};
    const MAGIC: u32 = 0x3158_5247; // "GRX1"（与 binprotocol 内部一致）

    // 与 binprotocol::tests::valid_frame 同手法的最小 GRX1 编码器。
    fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn pool_str(buf: &mut Vec<u8>, s: &str) -> u32 {
        let off = buf.len() as u32;
        buf.extend_from_slice(&(s.len() as u16).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
        off
    }

    pub(crate) fn encode_frame() -> Vec<u8> {
        const HEADER: usize = 24;
        const NODE_SZ: usize = 32;
        const PROP_SZ: usize = 12;
        let mut pool = Vec::new();
        let kind = pool_str(&mut pool, "div");
        let id = pool_str(&mut pool, "7");
        let k_bg = pool_str(&mut pool, "bg");
        let v_bg = pool_str(&mut pool, "#ff0000");
        let mut node = vec![0u8; NODE_SZ];
        node[0] = 1; // Div
        put32(&mut node, 4, kind);
        put32(&mut node, 8, id);
        put32(&mut node, 16, 0); // prop_start
        node[20..22].copy_from_slice(&1u16.to_le_bytes()); // prop_count
        put32(&mut node, 24, 0xFFFF_FFFF);
        let mut prop = vec![0u8; PROP_SZ];
        put32(&mut prop, 0, k_bg);
        put32(&mut prop, 4, v_bg);
        let total = HEADER + NODE_SZ + PROP_SZ + pool.len();
        let mut buf = vec![0u8; total];
        put32(&mut buf, 0, MAGIC);
        put32(&mut buf, 4, 400);
        put32(&mut buf, 8, 300);
        put32(&mut buf, 12, 1);
        put32(&mut buf, 16, 1);
        put32(&mut buf, 20, pool.len() as u32);
        let mut o = HEADER;
        for seg in [&node, &prop] {
            buf[o..o + seg.len()].copy_from_slice(seg);
            o += seg.len();
        }
        buf[o..].copy_from_slice(&pool);
        buf
    }

    #[test]
    fn apply_full_frame_builds_mirror_tree() {
        let mut m = Mirror::default();
        let bytes = encode_frame();
        let fv = FV::parse(&bytes).unwrap();
        let _ = fv; // parse 合法性已被 binprotocol 自身测试覆盖
        m.apply_frame(&bytes).expect("全量帧应成功");
        let root = m.root.as_ref().expect("应构建镜像树");
        assert_eq!(root.typ, NodeType::Div);
        assert_eq!(root.nid, 7, "GRX1 从 id 字符串补齐 nid");
        assert_eq!(root.prop("bg"), Some("#ff0000"));
        assert_eq!(m.frame_w, 400);
        assert_eq!(m.frame_h, 300);
        assert_eq!(m.applied, 1);
    }

    #[test]
    fn apply_bad_frame_records_error_keeps_last_good() {
        let mut m = Mirror::default();
        let bytes = encode_frame();
        m.apply_frame(&bytes).unwrap();
        // 坏帧（magic 错）：保留上一帧镜像树，记录错误。
        assert!(m.apply_frame(&[0u8; 8]).is_err());
        assert!(m.last_error.is_some());
        assert!(m.root.is_some(), "坏帧不得清空上一帧镜像");
        assert_eq!(m.applied, 1, "失败帧不计入 applied");
    }
}
