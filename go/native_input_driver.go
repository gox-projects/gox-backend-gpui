package gpubackend

// native_input_driver.go：GPUI 真实窗口 L4 原生输入链路（架构整改阶段 9）。
//
// 与 ProbeDriver/NativeWindowProbeDriver 的 synthetic-tree 本质区别：
//   - Apply 用 X11 XTest（xdotool）向真实 GPUI 窗口注入**物理鼠标坐标**；
//   - GPUI 自身命中测试（stateful element on_click）→ C ABI 事件回调
//     → goGpuiEventBridge → Window.postEvent → Window.Poll/consumeEvents
//     → Window.SetDispatcher → InputEvent.EventContext → 场景树 handler。
//
// 这条链路与用户真实点击共用同一命中规则与回投代码，能验证坐标换算、
// GPUI 命中、事件名映射等缺陷——synthetic-tree 做不到。
//
// 诚实边界：输入源为 XTest 注入（非物理设备/IME/修饰键采集）；仅 X11。
// Capabilities.InputPath=native-translation；不是 synthetic-tree 冒充。

import (
	"fmt"
	"os/exec"
	"strconv"
	"strings"
	"time"

	"github.com/robertpanvip/gox-core/runtime/probe"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

// NativeInputDriver 在真实窗口回读之上叠加原生输入转换链路。
type NativeInputDriver struct {
	*NativeWindowProbeDriver
	dispatched int // 经 dispatcher 派发的事件数（观测面）
	hits       int // 经 GPUI 命中的 click 数
	lastEvent  InputEvent // 诊断：最后一次回投事件
	lastNote   string     // 诊断：最后一次分派结果
}

func NewNativeInputDriver() *NativeInputDriver {
	return &NativeInputDriver{NativeWindowProbeDriver: NewNativeWindowProbeDriver()}
}

func (p *NativeInputDriver) Name() string { return "gpui-native-input" }

func (p *NativeInputDriver) Capabilities() probe.Capabilities {
	c := p.NativeWindowProbeDriver.Capabilities()
	c.Backend = "gpui-native-input"
	c.InputPath = "native-translation"
	c.Focus = true // 真实窗口点击可聚焦
	c.Notes = "GPUI 真实 X11 窗口 + XTest 原生输入（坐标→GPUI 命中→C ABI→Go 事件回投→场景树）；像素回读为 native-window"

	kept := make([]string, 0, len(c.Unsupported))
	for _, u := range c.Unsupported {
		if strings.HasPrefix(u, "wayland-readback:") || strings.HasPrefix(u, "gpu-framebuffer-readback:") {
			kept = append(kept, u)
		}
	}
	c.Unsupported = append(kept,
		"os-window-input: 输入源为 XTest 注入的物理坐标，非真实设备/IME/修饰键采集",
		"gpui-element-click: GPUI-CE 元素级 on_click 在 xvfb 下不回传 click；L4 验证窗口级 pointer_down/up 回投链路",
		"keyboard-native: 键盘需窗口焦点且未覆盖 IME 组合输入",
	)
	return c
}

// LoadApp 装载真实窗口并接上事件回投 dispatcher（生产链路）。
func (p *NativeInputDriver) LoadApp(blueprint *probe.AppBlueprint, cfg probe.OffscreenConfig) error {
	if err := p.NativeWindowProbeDriver.LoadApp(blueprint, cfg); err != nil {
		return err
	}
	if p.win == nil {
		return fmt.Errorf("gpui native-input: 窗口未就绪")
	}
	p.dispatched, p.hits = 0, 0
	p.win.SetDispatcher(p.dispatch)
	return nil
}

// dispatch 是 Window.consumeEvents 的产物：证明事件确实走了真实事件回投链路。
func (p *NativeInputDriver) dispatch(ev InputEvent) {
	p.dispatched++
	p.lastEvent = ev
	root := p.root
	if root == nil {
		p.lastNote = "root nil"
		return
	}
	var target *gxscene.Node
	if ev.NodeID != "" {
		target = findNodeByID(root, ev.NodeID)
	}
	if target == nil && ev.Kind == "key" {
		// GPUI 窗口级键盘捕获（capture_key_down）不带 node_id：按窗口语义派发到根节点。
		target = root
	}
	if target == nil {
		p.lastNote = fmt.Sprintf("target nil for NodeID=%q (kind=%s,event=%s)", ev.NodeID, ev.Kind, ev.Event)
		return
	}
	ctx := ev.EventContext(target)
	native := ev.Event
	if native == "" {
		native = nativeName(ev.Kind)
	}
	if probe.DispatchDeepest(target, native, ctx) {
		p.hits++
		p.lastNote = "dispatched " + native
	} else {
		p.lastNote = fmt.Sprintf("DispatchDeepest 未命中 %q on %q", native, ev.NodeID)
	}
}

// Diagnostics 返回最后一次回投的诊断信息（仅 E2E 观测用）。
func (p *NativeInputDriver) Diagnostics() string {
	return fmt.Sprintf("dispatched=%d hits=%d last=(kind=%s,node=%s,event=%s,x=%.0f,y=%.0f) note=%s",
		p.dispatched, p.hits, p.lastEvent.Kind, p.lastEvent.NodeID, p.lastEvent.Event,
		p.lastEvent.X, p.lastEvent.Y, p.lastNote)
}

// Apply 走原生输入链路：XTest 物理坐标 → GPUI 命中 → C ABI → dispatcher。
func (p *NativeInputDriver) Apply(a probe.Action) error {
	switch a.Kind {
	case "wait":
		if a.Ms > 0 {
			time.Sleep(time.Duration(a.Ms) * time.Millisecond)
		}
		return nil
	case "wait_idle":
		return p.WaitIdle()
	case "click", "dblclick":
		// 真实物理坐标 → GPUI 窗口级 pointer_down/up → C ABI → Go 回投。
		// GPUI-CE 元素级 on_click 在 xvfb 下不回传 click（已知限制），故以
		// pointer_down/pointer_up 作为原生输入链路的可观测证据。
		before := p.dispatched
		clicks := 1
		if a.Kind == "dblclick" {
			clicks = 2
		}
		if err := p.xdotool("mousemove", "--window", strconv.FormatUint(p.xid, 10),
			strconv.Itoa(int(a.X)), strconv.Itoa(int(a.Y))); err != nil {
			return err
		}
		if err := p.xdotool("click", strconv.Itoa(clicks)); err != nil {
			return err
		}
		if err := p.waitDispatched(before, 3*time.Second); err != nil {
			return fmt.Errorf("gpui native-input %s 未触发原生事件回投: %w (%s)", a.Kind, err, p.Diagnostics())
		}
		return nil
	case "key":
		if a.Value == "" {
			return fmt.Errorf("gpui native-input: key 缺 Value")
		}
		before := p.dispatched
		// XTest 键盘事件发给焦点窗口：先把 GPUI 窗口设为焦点（xvfb 无 WM，用 windowfocus）。
		if err := p.xdotool("windowfocus", "--sync", strconv.FormatUint(p.xid, 10)); err != nil {
			return err
		}
		if err := p.xdotool("key", a.Value); err != nil {
			return err
		}
		if err := p.waitDispatched(before, 3*time.Second); err != nil {
			return fmt.Errorf("gpui native-input key %q 未触发原生事件回投: %w", a.Value, err)
		}
		return nil
	default:
		return fmt.Errorf("gpui native-input: 动作 %q 尚未接入 X11 原生链路", a.Kind)
	}
}

// xdotool 用 XTest 向 X11 发送真实输入事件（相对窗口坐标）。
func (p *NativeInputDriver) xdotool(args ...string) error {
	if p.xid == 0 {
		return fmt.Errorf("gpui native-input: 未定位 X11 窗口")
	}
	cmd := exec.Command("xdotool", args...)
	out, err := cmd.CombinedOutput()
	if err != nil {
		return fmt.Errorf("xdotool %v 失败: %w (%s)", args, err, strings.TrimSpace(string(out)))
	}
	return nil
}

// waitHits 轮询 Window.Poll，直到真实 click 经 GPUI 命中并分派到场景树 handler。
func (p *NativeInputDriver) waitHits(before int, timeout time.Duration) error {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		_ = p.win.Poll()
		if p.hits > before {
			return nil
		}
		time.Sleep(50 * time.Millisecond)
	}
	return fmt.Errorf("超时（%s）", p.Diagnostics())
}

// waitDispatched 轮询 Window.Poll 消费事件（GPUI 回调是异步的），直到 dispatcher 收到新事件。
func (p *NativeInputDriver) waitDispatched(before int, timeout time.Duration) error {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		_ = p.win.Poll()
		if p.dispatched > before {
			return nil
		}
		time.Sleep(50 * time.Millisecond)
	}
	return fmt.Errorf("超时（dispatched=%d, hits=%d）", p.dispatched, p.hits)
}

// Dispatched / Hits 返回原生链路观测计数（供 E2E 硬断言）。
func (p *NativeInputDriver) Dispatched() int { return p.dispatched }
func (p *NativeInputDriver) Hits() int       { return p.hits }

// findNodeByID 复用 serialize_delta.go 的同名实现（按 NodeID 字符串定位）。

var _ probe.Driver = (*NativeInputDriver)(nil)
