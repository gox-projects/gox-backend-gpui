//! GRX2/GRX3D 增量帧解析与镜像树 patch（纯逻辑，无 GPUI 类型）。
//!
//! 协议（与 gox-backend/rust scene.rs、go serialize_delta.go 三方同源）：
//! - GRX2：magic 0x3258_5247，动作 24 字节，id 走字符串池（parse 成 u64）。
//!   Insert/Replace 的 child/val 槽是 blob 偏移/长度直放。
//! - GRX3D：magic 0x3358_5248（独立于全量帧 0x3358_5247，防 apply 先试全量
//!   解析把增量帧误判为快照——rust 后端曾因此 pool 越界 panic），动作 48 字节，
//!   id 全部 u64 直传。
//! - Header 16 字节：magic(4) width(4) count(4) pool_len(4)；动作区后跟
//!   字符串池，再跟内嵌子树 blob 区。
//!
//! 动作语义：id=0 表示「无」，找不到目标节点时动作被丢弃（Host 有全量重发兜底）。

use crate::binprotocol::FrameView;
use crate::mirror::SceneNode;

const DELTA_MAGIC: u32 = 0x3258_5247; // "GRX2"
const DELTA_MAGIC_V3: u32 = 0x3358_5248; // "GRX3D"
const DELTA_HEADER: usize = 16;
const ACTION_SZ: usize = 24;
const ACTION_SZ_V3: usize = 48;

const ACT_SET_ATTR: u8 = 0;
const ACT_SET_TEXT: u8 = 1;
const ACT_SET_HANDLE: u8 = 2;
const ACT_INSERT_BEFORE: u8 = 3;
const ACT_REMOVE_CHILD: u8 = 4;
const ACT_MOVE_CHILD: u8 = 5;
const ACT_REPLACE_CHILDREN: u8 = 6;

// 解析越界绝不 panic（与 binprotocol 同口径）。
fn u32at(b: &[u8], o: usize) -> u32 {
    match b.get(o..o + 4) {
        Some(s) => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        None => 0,
    }
}
fn u16at(b: &[u8], o: usize) -> u16 {
    match b.get(o..o + 2) {
        Some(s) => u16::from_le_bytes([s[0], s[1]]),
        None => 0,
    }
}
fn u64at(b: &[u8], o: usize) -> u64 {
    match b.get(o..o + 8) {
        Some(s) => u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
        None => 0,
    }
}

/// 解码后的统一动作意图（GRX2 字符串 id → u64；GRX3D 直读 u64）。
struct ActionIntent {
    kind: u8,
    node_id: u64,
    child_id: u64,
    before_id: u64,
    key: String,
    val: String,
    blob_off: u32,
    blob_len: u32,
}

pub struct DeltaView<'a> {
    buf: &'a [u8],
    count: usize,
    pool_off: usize,
    blob_off: usize,
    action_sz: usize,
}

impl<'a> DeltaView<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < DELTA_HEADER {
            return None;
        }
        let action_sz = match u32at(buf, 0) {
            DELTA_MAGIC => ACTION_SZ,
            DELTA_MAGIC_V3 => ACTION_SZ_V3,
            _ => return None,
        };
        let count = u32at(buf, 8) as usize;
        let pool_len = u32at(buf, 12) as usize;
        let pool_off = DELTA_HEADER + count.checked_mul(action_sz)?;
        let blob_off = pool_off + pool_len;
        if blob_off > buf.len() {
            return None;
        }
        Some(DeltaView {
            buf,
            count,
            pool_off,
            blob_off,
            action_sz,
        })
    }

    fn pool_str(&self, off: u32) -> &'a str {
        let o = self.pool_off + off as usize;
        let len = u16at(self.buf, o) as usize;
        match self.buf.get(o + 2..o + 2 + len) {
            Some(s) => std::str::from_utf8(s).unwrap_or(""),
            None => "",
        }
    }

    /// 从 blob 区解析一棵内嵌子树（GRX1/GRX3 迷你帧）。
    fn subtree(&self, off: u32, len: u32) -> Option<SceneNode> {
        let start = self.blob_off + off as usize;
        let end = start + len as usize;
        if end > self.buf.len() {
            return None;
        }
        let view = FrameView::parse(&self.buf[start..end])?;
        SceneNode::from_frame(&view)
    }

    fn action(&self, i: usize) -> Option<ActionIntent> {
        let o = DELTA_HEADER + i * self.action_sz;
        let kind = *self.buf.get(o)?;
        if self.action_sz == ACTION_SZ_V3 {
            let key = if matches!(kind, ACT_SET_ATTR | ACT_SET_HANDLE) {
                self.pool_str(u32at(self.buf, o + 32)).to_string()
            } else {
                String::new()
            };
            let val = if matches!(kind, ACT_SET_ATTR | ACT_SET_TEXT) {
                self.pool_str(u32at(self.buf, o + 40)).to_string()
            } else {
                String::new()
            };
            return Some(ActionIntent {
                kind,
                node_id: u64at(self.buf, o + 8),
                child_id: u64at(self.buf, o + 16),
                before_id: u64at(self.buf, o + 24),
                key,
                val,
                blob_off: u32at(self.buf, o + 36),
                blob_len: u32at(self.buf, o + 44),
            });
        }
        // GRX2（serialize_delta.go 语义）。
        let structural = matches!(kind, ACT_INSERT_BEFORE | ACT_REPLACE_CHILDREN);
        let (child_id, blob_off_v) = if structural {
            (0u64, u32at(self.buf, o + 8))
        } else {
            (
                self.pool_str(u32at(self.buf, o + 8))
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(0),
                0,
            )
        };
        let (val_v, blob_len_v) = if structural {
            (String::new(), u32at(self.buf, o + 20))
        } else {
            (self.pool_str(u32at(self.buf, o + 20)).to_string(), 0u32)
        };
        Some(ActionIntent {
            kind,
            node_id: self
                .pool_str(u32at(self.buf, o + 4))
                .trim()
                .parse::<u64>()
                .unwrap_or(0),
            child_id,
            before_id: self
                .pool_str(u32at(self.buf, o + 12))
                .trim()
                .parse::<u64>()
                .unwrap_or(0),
            key: if matches!(kind, ACT_SET_ATTR | ACT_SET_HANDLE) {
                self.pool_str(u32at(self.buf, o + 16)).to_string()
            } else {
                String::new()
            },
            val: val_v,
            blob_off: blob_off_v,
            blob_len: blob_len_v,
        })
    }

    /// 把动作应用到镜像树。返回成功应用的动作数。
    ///
    /// 两阶段：① 属性/文本/事件动作就地修改；② 结构动作先解码为意图再执行。
    pub fn apply(&self, root: &mut SceneNode) -> usize {
        let mut applied = 0;

        // 阶段①：非结构动作。
        for i in 0..self.count {
            let Some(a) = self.action(i) else { continue };
            if matches!(
                a.kind,
                ACT_INSERT_BEFORE | ACT_REMOVE_CHILD | ACT_MOVE_CHILD | ACT_REPLACE_CHILDREN
            ) {
                continue;
            }
            if let Some(n) = root.find_mut(a.node_id) {
                match a.kind {
                    ACT_SET_ATTR => {
                        n.props.insert(a.key, a.val);
                    }
                    ACT_SET_TEXT => {
                        n.text = a.val;
                    }
                    ACT_SET_HANDLE => {
                        if !n.events.iter().any(|e| e == &a.key) {
                            n.events.push(a.key);
                        }
                    }
                    _ => {}
                }
                applied += 1;
            }
        }

        // 阶段②：结构动作。
        enum StructOp {
            Insert {
                parent: u64,
                child: SceneNode,
                before: u64,
            },
            Remove {
                parent: u64,
                child_id: u64,
            },
            Move {
                parent: u64,
                child_id: u64,
                before: u64,
            },
            Replace {
                parent: u64,
                sub: SceneNode,
            },
        }
        let mut ops: Vec<StructOp> = Vec::new();
        for i in 0..self.count {
            let Some(a) = self.action(i) else { continue };
            match a.kind {
                ACT_INSERT_BEFORE => {
                    if let Some(child) = self.subtree(a.blob_off, a.blob_len) {
                        ops.push(StructOp::Insert {
                            parent: a.node_id,
                            child,
                            before: a.before_id,
                        });
                    }
                }
                ACT_REMOVE_CHILD => {
                    ops.push(StructOp::Remove {
                        parent: a.node_id,
                        child_id: a.child_id,
                    });
                }
                ACT_MOVE_CHILD => {
                    ops.push(StructOp::Move {
                        parent: a.node_id,
                        child_id: a.child_id,
                        before: a.before_id,
                    });
                }
                ACT_REPLACE_CHILDREN => {
                    if let Some(sub) = self.subtree(a.blob_off, a.blob_len) {
                        ops.push(StructOp::Replace {
                            parent: a.node_id,
                            sub,
                        });
                    }
                }
                _ => {}
            }
        }
        for op in ops {
            let ok = match op {
                StructOp::Insert {
                    parent,
                    child,
                    before,
                } => root
                    .find_mut(parent)
                    .map(|p| p.insert_child_before(child, before))
                    .unwrap_or(false),
                StructOp::Remove { parent, child_id } => {
                    if let Some(p) = root.find_mut(parent) {
                        if let Some(pos) = p.child_index_nid(child_id) {
                            p.children.remove(pos);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                StructOp::Move {
                    parent,
                    child_id,
                    before,
                } => {
                    if let Some(p) = root.find_mut(parent) {
                        if let Some(pos) = p.child_index_nid(child_id) {
                            let node = p.children.remove(pos);
                            // before=0 → 追加末尾；锚点缺失退回末尾，保证不丢节点。
                            if before == 0 {
                                p.children.push(node);
                                true
                            } else if let Some(ins) = p.child_index_nid(before) {
                                p.children.insert(ins, node);
                                true
                            } else {
                                p.children.push(node);
                                true
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                StructOp::Replace { parent, sub } => root
                    .find_mut(parent)
                    .map(|p| {
                        p.children = sub.children;
                        true
                    })
                    .unwrap_or(false),
            };
            if ok {
                applied += 1;
            }
        }
        applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binprotocol::NodeType;

    // ---- 编码器（对齐 go serialize_delta.go / binprotocol tests 同手法）----

    fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put64(b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn pool_str(buf: &mut Vec<u8>, s: &str) -> u32 {
        let off = buf.len() as u32;
        buf.extend_from_slice(&(s.len() as u16).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
        off
    }

    /// 最小 GRX1 迷你帧：root Div(nid=parent_nid 作 id) + 若干 Text 子节点。
    /// 返回字节，供 delta blob 用。
    fn encode_mini_frame(root_id: &str, kids: &[(&str, &str)]) -> Vec<u8> {
        const HEADER: usize = 24;
        const NODE_SZ: usize = 32;
        const PROP_SZ: usize = 12;
        let mut pool = Vec::new();
        let kind_div = pool_str(&mut pool, "div");
        let root_off = pool_str(&mut pool, root_id);
        let empty = pool_str(&mut pool, "");
        let kind_text = pool_str(&mut pool, "#text");
        let kid_offs: Vec<u32> = kids.iter().map(|(id, _)| pool_str(&mut pool, id)).collect();
        let text_offs: Vec<u32> = kids.iter().map(|(_, t)| pool_str(&mut pool, t)).collect();

        let n_nodes = 1 + kids.len();
        let mut root = vec![0u8; NODE_SZ];
        root[0] = 1; // Div
        put32(&mut root, 4, kind_div);
        put32(&mut root, 8, root_off);
        put32(&mut root, 12, empty);
        put32(&mut root, 24, 0xFFFF_FFFF);
        let mut nodes = vec![root];
        for (i, kid_off) in kid_offs.iter().enumerate() {
            let mut n = vec![0u8; NODE_SZ];
            n[0] = 2; // Text
            put32(&mut n, 4, kind_text);
            put32(&mut n, 8, *kid_off);
            put32(&mut n, 12, text_offs[i]);
            put32(&mut n, 24, 0); // parent = node 0
            nodes.push(n);
        }
        let total = HEADER + n_nodes * NODE_SZ + pool.len();
        let mut buf = vec![0u8; total];
        put32(&mut buf, 0, 0x3158_5247);
        put32(&mut buf, 4, 100);
        put32(&mut buf, 8, 50);
        put32(&mut buf, 12, n_nodes as u32);
        put32(&mut buf, 16, 0); // prop_count
        put32(&mut buf, 20, pool.len() as u32);
        let mut o = HEADER;
        for seg in &nodes {
            buf[o..o + NODE_SZ].copy_from_slice(seg);
            o += NODE_SZ;
        }
        buf[o..].copy_from_slice(&pool);
        buf
    }

    /// GRX2 delta 编码器：动作列表 + 字符串池 + blob 区。
    /// 每条动作传 (kind, node, child, before, key, val)；structural 动作由
    /// 调用方把 (blob_off, blob_len) 直接放 child/val 槽。
    struct Act2 {
        kind: u8,
        node: u32,
        child: u32,
        before: u32,
        key: u32,
        val: u32,
    }

    fn encode_delta2(acts: Vec<Act2>, mut pool: Vec<u8>, blobs: &[u8]) -> Vec<u8> {
        const HEADER: usize = 16;
        let total = HEADER + acts.len() * ACTION_SZ + pool.len() + blobs.len();
        let mut buf = vec![0u8; total];
        put32(&mut buf, 0, DELTA_MAGIC);
        put32(&mut buf, 4, 400);
        put32(&mut buf, 8, acts.len() as u32);
        put32(&mut buf, 12, pool.len() as u32);
        let mut o = HEADER;
        for a in &acts {
            buf[o] = a.kind;
            put32(&mut buf, o + 4, a.node);
            put32(&mut buf, o + 8, a.child);
            put32(&mut buf, o + 12, a.before);
            put32(&mut buf, o + 16, a.key);
            put32(&mut buf, o + 20, a.val);
            o += ACTION_SZ;
        }
        buf[o..o + pool.len()].copy_from_slice(&pool);
        o += pool.len();
        buf[o..].copy_from_slice(blobs);
        pool.clear();
        buf
    }

    /// GRX3D delta 编码器：id u64 直传。
    struct Act3 {
        kind: u8,
        node: u64,
        child: u64,
        before: u64,
        key: u32,
        blob: u32,
        val: u32,
        blob_len: u32,
    }

    fn encode_delta3(acts: Vec<Act3>, mut pool: Vec<u8>, blobs: &[u8]) -> Vec<u8> {
        const HEADER: usize = 16;
        let total = HEADER + acts.len() * ACTION_SZ_V3 + pool.len() + blobs.len();
        let mut buf = vec![0u8; total];
        put32(&mut buf, 0, DELTA_MAGIC_V3);
        put32(&mut buf, 4, 400);
        put32(&mut buf, 8, acts.len() as u32);
        put32(&mut buf, 12, pool.len() as u32);
        let mut o = HEADER;
        for a in &acts {
            buf[o] = a.kind;
            put64(&mut buf, o + 8, a.node);
            put64(&mut buf, o + 16, a.child);
            put64(&mut buf, o + 24, a.before);
            put32(&mut buf, o + 32, a.key);
            put32(&mut buf, o + 36, a.blob);
            put32(&mut buf, o + 40, a.val);
            put32(&mut buf, o + 44, a.blob_len);
            o += ACTION_SZ_V3;
        }
        buf[o..o + pool.len()].copy_from_slice(&pool);
        o += pool.len();
        buf[o..].copy_from_slice(blobs);
        pool.clear();
        buf
    }

    /// 基线树：root(nid=1) → [a(nid=2,"AAA"), b(nid=3,"BBB")]。
    fn baseline() -> SceneNode {
        let mk = |nid: u64, text: &str| SceneNode {
            typ: NodeType::Text,
            kind: "#text".into(),
            id: String::new(),
            nid,
            text: text.into(),
            props: Default::default(),
            events: vec![],
            children: vec![],
        };
        SceneNode {
            typ: NodeType::Div,
            kind: "div".into(),
            id: String::new(),
            nid: 1,
            text: String::new(),
            props: Default::default(),
            events: vec![],
            children: vec![mk(2, "AAA"), mk(3, "BBB")],
        }
    }

    // ---- 红→绿用例 ----

    /// GRX2 SetAttr/SetText/SetHandle：按序就地修改。
    #[test]
    fn grx2_set_actions_patch_in_place() {
        let mut pool = Vec::new();
        let n1 = pool_str(&mut pool, "1");
        let n2 = pool_str(&mut pool, "2");
        let k_bg = pool_str(&mut pool, "bg");
        let v_bg = pool_str(&mut pool, "#00ff00");
        let k_on = pool_str(&mut pool, "click");
        let buf = encode_delta2(
            vec![
                Act2 {
                    kind: ACT_SET_ATTR,
                    node: n2,
                    child: 0,
                    before: 0,
                    key: k_bg,
                    val: v_bg,
                },
                Act2 {
                    kind: ACT_SET_TEXT,
                    node: n1,
                    child: 0,
                    before: 0,
                    key: 0,
                    val: pool_str(&mut pool, "ROOT"),
                },
                Act2 {
                    kind: ACT_SET_HANDLE,
                    node: n2,
                    child: 0,
                    before: 0,
                    key: k_on,
                    val: 0,
                },
            ],
            pool,
            &[],
        );
        let mut root = baseline();
        let dv = DeltaView::parse(&buf).expect("GRX2 应可解析");
        assert_eq!(dv.apply(&mut root), 3, "三个动作都应命中");
        assert_eq!(root.text, "ROOT");
        {
            let a = &root.children[0];
            assert_eq!(a.prop("bg"), Some("#00ff00"), "nid=2 的 bg 应被 patch");
            assert!(a.events.iter().any(|e| e == "click"), "click 事件应挂上");
        }
        // 重复 SET_HANDLE 不重复挂。
        let dv2 = DeltaView::parse(&buf).unwrap();
        assert_eq!(dv2.apply(&mut root), 3);
        assert_eq!(
            root.children[0]
                .events
                .iter()
                .filter(|e| **e == "click")
                .count(),
            1,
            "SET_HANDLE 不得重复注册"
        );
    }

    /// GRX2 结构动作：Insert/Remove/Move（blob 内嵌子树）。
    #[test]
    fn grx2_structural_actions() {
        let blob = encode_mini_frame("5", &[("6", "NEW")]);
        let mut pool = Vec::new();
        let n1 = pool_str(&mut pool, "1");
        let n3 = pool_str(&mut pool, "3");
        let n0 = pool_str(&mut pool, "0");
        // Insert：parent=1，blob 在偏移 0，before=3（插在 b 前）。
        let buf = encode_delta2(
            vec![Act2 {
                kind: ACT_INSERT_BEFORE,
                node: n1,
                child: 0,
                before: n3,
                key: 0,
                val: blob.len() as u32,
            }],
            pool,
            &blob,
        );
        let mut root = baseline();
        let dv = DeltaView::parse(&buf).expect("应可解析");
        assert_eq!(dv.apply(&mut root), 1);
        assert_eq!(root.children.len(), 3);
        assert_eq!(root.children[1].nid, 5, "新子树 nid=5 应插在 b(3) 前");
        assert_eq!(root.children[2].nid, 3);

        // Remove：parent=1，child=2。
        let mut pool2 = Vec::new();
        let p1 = pool_str(&mut pool2, "1");
        let c2 = pool_str(&mut pool2, "2");
        let buf2 = encode_delta2(
            vec![Act2 {
                kind: ACT_REMOVE_CHILD,
                node: p1,
                child: c2,
                before: 0,
                key: 0,
                val: 0,
            }],
            pool2,
            &[],
        );
        let dv2 = DeltaView::parse(&buf2).unwrap();
        assert_eq!(dv2.apply(&mut root), 1);
        assert_eq!(root.children.len(), 2, "a(nid=2) 应被移除");
        assert_eq!(root.children[0].nid, 5);

        // Move：把 nid=3 移到 nid=5 前。
        let mut pool3 = Vec::new();
        let p1 = pool_str(&mut pool3, "1");
        let c3 = pool_str(&mut pool3, "3");
        let b5 = pool_str(&mut pool3, "5");
        let buf3 = encode_delta2(
            vec![Act2 {
                kind: ACT_MOVE_CHILD,
                node: p1,
                child: c3,
                before: b5,
                key: 0,
                val: 0,
            }],
            pool3,
            &[],
        );
        let dv3 = DeltaView::parse(&buf3).unwrap();
        assert_eq!(dv3.apply(&mut root), 1);
        assert_eq!(root.children[0].nid, 3, "b(3) 应移到最前");
    }

    /// GRX2 ReplaceChildren：用 blob 子树的 children 整体替换。
    #[test]
    fn grx2_replace_children() {
        let blob = encode_mini_frame("5", &[("6", "X"), ("7", "Y")]);
        let mut pool = Vec::new();
        let n1 = pool_str(&mut pool, "1");
        let buf = encode_delta2(
            vec![Act2 {
                kind: ACT_REPLACE_CHILDREN,
                node: n1,
                child: 0,
                before: 0,
                key: 0,
                val: blob.len() as u32,
            }],
            pool,
            &blob,
        );
        let mut root = baseline();
        let dv = DeltaView::parse(&buf).unwrap();
        assert_eq!(dv.apply(&mut root), 1);
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[0].nid, 6, "替换后应为 blob 子树的 children");
        assert_eq!(root.children[0].text, "X");
    }

    /// GRX3D：u64 直传同语义（含 SET_TEXT + REMOVE_CHILD）。
    #[test]
    fn grx3d_actions_u64_ids() {
        let mut pool = Vec::new();
        let k = pool_str(&mut pool, "bg");
        let v = pool_str(&mut pool, "#0000ff");
        let buf = encode_delta3(
            vec![
                Act3 {
                    kind: ACT_SET_ATTR,
                    node: 3,
                    child: 0,
                    before: 0,
                    key: k,
                    blob: 0,
                    val: v,
                    blob_len: 0,
                },
                Act3 {
                    kind: ACT_REMOVE_CHILD,
                    node: 1,
                    child: 2,
                    before: 0,
                    key: 0,
                    blob: 0,
                    val: 0,
                    blob_len: 0,
                },
            ],
            pool,
            &[],
        );
        let mut root = baseline();
        let dv = DeltaView::parse(&buf).expect("GRX3D 应可解析");
        assert_eq!(dv.apply(&mut root), 2);
        assert_eq!(root.children.len(), 1);
        assert_eq!(root.children[0].prop("bg"), Some("#0000ff"));
    }

    /// 目标缺失的动作被丢弃、返回计数=命中数（Host 全量重发兜底语义）。
    #[test]
    fn missing_targets_are_dropped() {
        let mut pool = Vec::new();
        let n999 = pool_str(&mut pool, "999");
        let k = pool_str(&mut pool, "bg");
        let v = pool_str(&mut pool, "#ffffff");
        let buf = encode_delta2(
            vec![Act2 {
                kind: ACT_SET_ATTR,
                node: n999,
                child: 0,
                before: 0,
                key: k,
                val: v,
            }],
            pool,
            &[],
        );
        let mut root = baseline();
        let dv = DeltaView::parse(&buf).unwrap();
        assert_eq!(dv.apply(&mut root), 0, "目标不存在 → 0 条命中");
    }

    /// 坏帧拒绝：空 buffer / 短 header / 错 magic / count 溢出。
    #[test]
    fn malformed_delta_rejected() {
        assert!(DeltaView::parse(&[]).is_none());
        assert!(DeltaView::parse(&[0u8; 15]).is_none());
        let mut bad = vec![0u8; 16];
        put32(&mut bad, 0, 0xDEAD_BEEF);
        assert!(DeltaView::parse(&bad).is_none(), "非法 magic 应拒绝");
        let mut huge = vec![0u8; 16];
        put32(&mut huge, 0, DELTA_MAGIC);
        put32(&mut huge, 8, u32::MAX);
        assert!(DeltaView::parse(&huge).is_none(), "巨大 count 应拒绝");
        let mut truncated = vec![0u8; 20];
        put32(&mut truncated, 0, DELTA_MAGIC);
        put32(&mut truncated, 8, 1);
        put32(&mut truncated, 12, 100);
        assert!(DeltaView::parse(&truncated).is_none(), "截断 buffer 应拒绝");
    }

    /// Mirror::apply_frame 全链路：先 delta patch 再全量，镜像树连续演化。
    #[test]
    fn mirror_applies_delta_then_full() {
        let mut m = crate::frame::Mirror::default();
        // 基线全量帧（复用 frame.rs 测试同手法：nid=7 的 Div）。
        let full = crate::frame::tests::encode_frame();
        m.apply_frame(&full).expect("全量基线应成功");
        let before = m.applied;
        // delta：给 nid=7 设 bg。
        let mut pool = Vec::new();
        let n7 = pool_str(&mut pool, "7");
        let k = pool_str(&mut pool, "bg");
        let v = pool_str(&mut pool, "#123456");
        let d = encode_delta2(
            vec![Act2 {
                kind: ACT_SET_ATTR,
                node: n7,
                child: 0,
                before: 0,
                key: k,
                val: v,
            }],
            pool,
            &[],
        );
        m.apply_frame(&d).expect("delta 应成功");
        assert_eq!(m.applied, before + 1);
        let root = m.root.as_ref().unwrap();
        assert_eq!(root.prop("bg"), Some("#123456"), "delta 应 patch 进镜像树");
    }
}
