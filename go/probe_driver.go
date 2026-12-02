package gpubackend

// probe_driver.go：GPUI 后端对统一探针协议（gox-core/runtime/probe）的接入。
//
// 架构整改阶段 2（P0-3）：此前 GPUI 后端完全没有实现 probe.Driver/AppDriver，
// 导致 gox-sample-gpui 名为"一致性验证仓"却只能跑 Rust/Skia/Web，GPUI 从未
// 参与对比。本适配器让 GPUI 能接入统一协议，参与跨后端 L1（行为）/L2（结构）
// 一致性验证。
//
// 能力现实（诚实声明，不伪造）：
//   - GPUI Rust 侧 C ABI 当前仅 available/window_create/draw/close，未导出
//     节点几何或像素回读，因此 Screenshot=false、PixelReadback=false；
//   - 场景树布局尺寸取 gxscene.MeasuredSize（Taffy 实测回流），与 rust 结构
//     probe 同口径；绝对坐标 X/Y 无回流时置 0；
//   - Apply 在 Go 侧按场景树派发合成事件（synthetic-tree），验证事件 handler
//     逻辑跨后端一致，不伪装成原生输入；
//   - 不支持的能力在 Unsupported 明确列出，绝不作为 Pass。
//
// 这样 GPUI 与 Rust 可在相同 App/场景/操作序列下做 L1/L2 对比；L3 视觉对比
// 因无像素回读标为 Unsupported（需后续扩展 GPUI Rust 侧 readback C ABI）。

import (
	"fmt"
	"strings"

	"github.com/robertpanvip/gox-core/runtime/probe"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

// ProbeDriver 实现 probe.Driver（GPUI 结构观测模式）。
type ProbeDriver struct {
	root      *gxscene.Node
	width     int
	height    int
	loaded    bool
	nodeCount int
}

func NewProbeDriver() *ProbeDriver { return &ProbeDriver{} }

func (p *ProbeDriver) Name() string { return "gpui" }

func (p *ProbeDriver) Capabilities() probe.Capabilities {
	return probe.Capabilities{
		Backend:    "gpui",
		Screenshot: false, Tree: true, Layout: true,
		Click: true, Input: true, Scroll: true, Key: true, Focus: false,
		// 本 adapter 走合成事件（synthetic-tree），非原生输入链路——见 Notes/Unsupported。
		Headless: true, Offscreen: false, AppLoading: false, Readback: false,
		Notes: "GPUI 结构观测：场景树+布局来自 gxscene(Taffy)；无 C ABI 像素回读；事件按 synthetic-tree 派发验证 L1 一致性",
		Unsupported: []string{
			"screenshot: GPUI Rust 侧未导出像素回读 C ABI",
			"pixel_readback: 同上，L3 视觉对比暂不支持",
			"native-input: Apply 走 synthetic-tree，未经过 GPUI 原生输入转换",
			"native-window: 结构 probe 无窗口",
			"touch: 未接入；ime: 后端已走原生 InputHandler 回传，probe Apply 仍走 synthetic-tree 不经此路",
		},
	}
}

func (p *ProbeDriver) Load(root *gxscene.Node, width, height int) error {
	if root == nil {
		return fmt.Errorf("gpui probe: root 为空")
	}
	if width <= 0 {
		width = 800
	}
	if height <= 0 {
		height = 600
	}
	// 用真实 GRX3 序列化路径编码场景树——验证 GPUI 协议栈能正确接收该树，
	// 与生产 Present(serializeFrameBinV3) 同口径（不另造假数据）。
	if _, err := serializeFrameBinV3(root, uint32(width), uint32(height)); err != nil {
		return fmt.Errorf("gpui probe 序列化失败: %w", err)
	}
	p.root, p.width, p.height = root, width, height
	p.nodeCount = countNodes(root)
	p.loaded = true
	return nil
}

// gpuiBoxProvider 从 gxscene.MeasuredSize 取 Taffy 实测尺寸（布局可观测面）。
func gpuiBoxProvider(id gxscene.NodeID) (probe.Rect, probe.Rect, bool, bool) {
	if m, ok := gxscene.MeasuredSize(id); ok {
		return probe.Rect{W: m.W, H: m.H}, probe.Rect{}, false, true
	}
	return probe.Rect{}, probe.Rect{}, false, false
}

func (p *ProbeDriver) Snapshot(opts probe.SnapshotOpts) (*probe.Snapshot, error) {
	if !p.loaded {
		return nil, fmt.Errorf("gpui probe 未 Load")
	}
	snap := &probe.Snapshot{
		Backend:  "gpui",
		Mode:     probe.RenderModeNativeWindow, // 结构观测，未离屏呈现
		Viewport: probe.Rect{W: float64(p.width), H: float64(p.height)},
	}
	if opts.WithTree {
		snap.Tree = probe.BuildTree(p.root, gpuiBoxProvider, opts.PropsLimit)
	}
	// 无截图能力：显式置错而不是伪造 PNG（能力声明 Screenshot=false）。
	if opts.Screenshot {
		snap.Error = "GPUI probe 不支持截图（无像素回读 C ABI）"
	}
	return snap, nil
}

func (p *ProbeDriver) Apply(a probe.Action) error {
	if !p.loaded {
		return fmt.Errorf("gpui probe 未 Load")
	}
	if a.Kind == "wait_idle" {
		return nil
	}
	node := findNodeBySelector(p.root, a.NodeID)
	if node == nil && (a.X != 0 || a.Y != 0) {
		node = findNodeAtPoint(p.root, a.X, a.Y)
	}
	if node == nil {
		return fmt.Errorf("gpui probe 动作 %q 未定位节点", a.Kind)
	}
	native := nativeName(a.Kind)
	se := gxscene.NewSyntheticEvent(native, node, nil)
	se.X, se.Y = a.X, a.Y
	se.SetData(gxscene.EventFieldValue, a.Value)
	// 与 rust 后端 probe_driver.go 同口径：scroll 带 Top/Left，wheel 带 DeltaX/DeltaY。
	if a.Kind == "scroll" {
		se.SetData(gxscene.EventFieldScrollTop, a.Top)
		se.SetData(gxscene.EventFieldScrollLeft, a.Left)
	}
	if a.Kind == "wheel" {
		se.SetData(gxscene.EventFieldDeltaX, a.DeltaX)
		se.SetData(gxscene.EventFieldDeltaY, a.DeltaY)
	}
	if !node.DispatchBubble(native, gxscene.EventContext{Synthetic: se}) {
		return fmt.Errorf("gpui probe 事件 %q 未命中 handler", native)
	}
	return nil
}

func (p *ProbeDriver) Close() error {
	p.loaded = false
	return nil
}

// 辅助：稳定选择器 / 坐标命中 / 事件名映射。
// 与 rust probe_driver.go 保持完全一致的实现，确保跨后端 L1 行为可比。
func findNodeBySelector(root *gxscene.Node, selector string) *gxscene.Node {
	// 与 rust 后端 probe_driver.go 完全一致：按 node_id / gx-name 深度优先查找。
	// core 的 probe 包不再导出 FindSceneNode，选择器逻辑下沉到各后端，保持同构。
	if selector == "" || root == nil {
		return nil
	}
	var found *gxscene.Node
	var walk func(*gxscene.Node)
	walk = func(n *gxscene.Node) {
		if found != nil || n == nil {
			return
		}
		if n.ID.String() == selector {
			found = n
			return
		}
		if name, ok := n.Props["gx-name"].(string); ok && name == selector {
			found = n
			return
		}
		for _, c := range n.Children {
			walk(c)
		}
	}
	walk(root)
	return found
}

func findNodeAtPoint(root *gxscene.Node, x, y float64) *gxscene.Node {
	var found *gxscene.Node
	var walk func(*gxscene.Node, float64, float64)
	walk = func(n *gxscene.Node, ox, oy float64) {
		if found != nil || n == nil {
			return
		}
		m, ok := gxscene.MeasuredSize(n.ID)
		if ok && m.W > 0 && m.H > 0 {
			if x >= ox && x <= ox+m.W && y >= oy && y <= oy+m.H && len(n.Children) == 0 {
				found = n
				return
			}
		}
		for _, c := range n.Children {
			walk(c, ox, oy)
		}
	}
	walk(root, 0, 0)
	return found
}

func nativeName(kind string) string {
	switch kind {
	case "hover", "mousemove":
		return "onMouseMove"
	case "key", "keydown":
		return "onKeyDown"
	case "keyup":
		return "onKeyUp"
	case "longpress":
		return "onLongPress"
	case "drag":
		return "onDrag"
	case "dblclick":
		return "onDblClick"
	default:
		if len(kind) > 0 && kind[0] >= 'a' && kind[0] <= 'z' {
			return "on" + strings.ToUpper(kind[:1]) + kind[1:]
		}
		return kind
	}
}

func countNodes(root *gxscene.Node) int {
	if root == nil {
		return 0
	}
	n := 0
	var walk func(*gxscene.Node)
	walk = func(x *gxscene.Node) {
		if x == nil {
			return
		}
		n++
		for _, c := range x.Children {
			walk(c)
		}
	}
	walk(root)
	return n
}

var _ probe.Driver = (*ProbeDriver)(nil)
