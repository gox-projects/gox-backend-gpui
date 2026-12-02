package gpubackend

// native_window_driver.go：GPUI 真实窗口 Probe / AppDriver（架构整改阶段 9，GPUI 像素回读）。
//
// 与 ProbeDriver（结构观测、无窗口、synthetic-tree）的本质区别：
//   - LoadApp 用真实 gpubackend.Window（gxapp.OpenWith 会调 Window.Open →
//     gxgpui_window_create 启动 GPUI 事件循环并开真实 X11 窗口）；
//   - Snapshot(Screenshot=true) 经 gxgpui_window_readback（XGetImage）抓真实
//     窗口像素，编码 PNG + sha256——真实可视觉评判的像素，可参与 Golden Diff；
//   - 能力声明 Screenshot/Readback/PixelReadback/NativeWindow=true，
//     RenderModes=[native-window]，Headless/Offscreen=false。
//
// 诚实边界（不可越界宣称）：
//   - 像素来自 X11 合成后的窗口（native-window），**不是** wgpu framebuffer
//     直接 copy；不冒充 gpu-offscreen readback；
//   - 仅 X11 可用（Wayland 无 XGetImage 路径，明确 UNSUPPORTED）；
//   - Apply 暂时走内嵌 ProbeDriver 的 synthetic-tree（阶段 9 后半段扩 L4
//     原生输入链路时再单独升级，不在此处混写）。

import (
	"fmt"
	"time"

	gxapp "github.com/robertpanvip/gox-core/runtime/app"
	"github.com/robertpanvip/gox-core/runtime/probe"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

// NativeWindowProbeDriver 是带真实窗口与像素回读的 GPUI 探针驱动。
type NativeWindowProbeDriver struct {
	*ProbeDriver
	win       *Window
	app       *gxapp.App
	blueprint *probe.AppBlueprint
	cfg       probe.OffscreenConfig
	xid       uint64
	frames    int
}

func NewNativeWindowProbeDriver() *NativeWindowProbeDriver {
	return &NativeWindowProbeDriver{ProbeDriver: NewProbeDriver()}
}

func (p *NativeWindowProbeDriver) Name() string { return "gpui-native-window" }

func (p *NativeWindowProbeDriver) Capabilities() probe.Capabilities {
	c := p.ProbeDriver.Capabilities()
	c.Backend = "gpui-native-window"
	c.Screenshot = true
	c.Readback = true
	c.PixelReadback = true
	c.NativeWindow = true
	c.GPU = true
	c.Headless = false // 真实窗口需要 X11 DISPLAY
	c.Offscreen = false
	c.RenderModes = []probe.RenderMode{probe.RenderModeNativeWindow}
	c.InputPath = "synthetic-tree" // 本阶段仅升级像素回读，输入仍走合成事件
	c.AppLoading = true

	// 移除已不再是边界的 Unsupported 项，补充真实边界。
	kept := make([]string, 0, len(c.Unsupported))
	for _, u := range c.Unsupported {
		if len(u) >= 11 && (u[:11] == "screenshot:" || u[:14] == "pixel_readback" || u[:13] == "native-window:") {
			continue
		}
		kept = append(kept, u)
	}
	c.Unsupported = append(kept,
		"wayland-readback: 像素回读走 X11 XGetImage，Wayland 会话不支持（明确 UNSUPPORTED）",
		"gpu-framebuffer-readback: 像素来自 X11 合成窗口，非 wgpu framebuffer copy",
		"offscreen: 本驱动开真实窗口，非离屏（需 xvfb-run 提供虚拟显示）",
	)
	c.Notes = "GPUI 真实 X11 窗口 + XGetImage 像素回读（native-window，非 gpu-offscreen framebuffer readback）；可 Golden Diff"
	return c
}

// LoadApp 用真实 GPUI 窗口装载 GX 应用，走完整 gxapp 生命周期与 Present 绘制。
func (p *NativeWindowProbeDriver) LoadApp(blueprint *probe.AppBlueprint, cfg probe.OffscreenConfig) error {
	if blueprint == nil || blueprint.Build == nil {
		return fmt.Errorf("gpui native-window: blueprint/Build 为空")
	}
	if blueprint.Kind == "tui" || blueprint.UnsupportedReason != "" {
		return fmt.Errorf("gpui native-window: 应用 %q 不支持: %s", blueprint.Name, blueprint.UnsupportedReason)
	}
	cfg = cfg.Normalize()
	if cfg.Mode == "" {
		cfg.Mode = probe.RenderModeNativeWindow
	}
	if cfg.Mode != probe.RenderModeNativeWindow {
		return fmt.Errorf("gpui native-window: 仅支持 native-window，收到 %q", cfg.Mode)
	}

	wcfg := gxapp.WindowConfig{
		Title: blueprint.Title, Width: cfg.Width, Height: cfg.Height, Backend: "gpui",
	}
	w := NewWindow()
	app, err := gxapp.OpenWith(wcfg, w)
	if err != nil {
		return fmt.Errorf("gpui native-window OpenWith: %w", err)
	}
	if err := app.Render(blueprint.Build); err != nil {
		_ = app.Close()
		return fmt.Errorf("gpui native-window Render(%q): %w", blueprint.Name, err)
	}
	// 等真实窗口映射完成（GPUI app 线程异步创建窗口），不伪造像素。
	cap, err := w.WaitWindowReadable(5 * time.Second)
	if err != nil {
		_ = app.Close()
		return fmt.Errorf("gpui native-window 等待像素回读: %w", err)
	}

	p.Close() // 释放上一次会话（若存在）
	p.win, p.app, p.blueprint, p.cfg = w, app, blueprint, cfg
	p.xid = cap.XID
	p.frames = 1
	p.ProbeDriver.root = app.Instance().Root()
	p.ProbeDriver.width, p.ProbeDriver.height = cfg.Width, cfg.Height
	p.ProbeDriver.loaded = true
	return nil
}

// Snapshot 复用结构观测，并在请求截图时抓真实窗口像素。
func (p *NativeWindowProbeDriver) Snapshot(opts probe.SnapshotOpts) (*probe.Snapshot, error) {
	if !p.loaded || p.win == nil {
		return nil, fmt.Errorf("gpui native-window 未 LoadApp")
	}
	if p.app != nil {
		if inst := p.app.Instance(); inst != nil {
			p.root = inst.Root()
		}
	}
	snap, err := p.ProbeDriver.Snapshot(opts)
	if err != nil {
		return nil, err
	}
	snap.Mode = probe.RenderModeNativeWindow
	snap.Frames = p.frames
	if opts.Screenshot {
		out := opts.PNGPath
		if out == "" {
			out = fmt.Sprintf("gpui-native-%d.png", time.Now().UnixNano())
		}
		sha, cap, err := p.win.ReadbackPNGToFile(out)
		if err != nil {
			snap.Error = fmt.Sprintf("native-window 像素回读失败: %v", err)
			return snap, err
		}
		p.xid = cap.XID
		snap.PNGPath, snap.PNGSha256 = out, sha
	}
	return snap, nil
}

// Resize 走真实窗口重绘（重新 Render 并 Present 新视口）。
func (p *NativeWindowProbeDriver) Resize(width, height int) error {
	if !p.loaded || p.app == nil || p.win == nil {
		return fmt.Errorf("gpui native-window 未 LoadApp")
	}
	if width <= 0 || height <= 0 {
		return fmt.Errorf("gpui native-window: 非法尺寸 %dx%d", width, height)
	}
	p.cfg.Width, p.cfg.Height = width, height
	p.ProbeDriver.width, p.ProbeDriver.height = width, height
	if err := p.app.DrawNow(); err != nil {
		return err
	}
	p.frames++
	return nil
}

// Reload 走真实 app.Render(build) 全量重建。
func (p *NativeWindowProbeDriver) Reload() error {
	if !p.loaded || p.app == nil || p.blueprint == nil {
		return fmt.Errorf("gpui native-window 未 LoadApp")
	}
	if err := p.app.Render(p.blueprint.Build); err != nil {
		return err
	}
	p.ProbeDriver.root = p.app.Instance().Root()
	p.frames++
	return nil
}

// WaitIdle 用 app.Update + DrawNow 稳态判定（与 GPU/Web 后端同口径）。
func (p *NativeWindowProbeDriver) WaitIdle() error {
	if !p.loaded || p.app == nil {
		return fmt.Errorf("gpui native-window 未 LoadApp")
	}
	seen, round := false, 0
	var prev int
	if err := probe.WaitIdle(func() probe.IdleState {
		round++
		changed := p.app.Update()
		if err := p.app.DrawNow(); err != nil {
			return probe.IdleState{Err: err}
		}
		if lastErr := p.app.LastDrawError(); lastErr != nil {
			return probe.IdleState{Err: lastErr}
		}
		pending, steady := changed, seen && changed == prev
		if round <= 2 {
			pending, steady = 1, false
		}
		prev, seen = changed, true
		return probe.IdleState{Version: uint64(changed), Pending: pending, Steady: steady}
	}, probe.WaitIdleConfig{}); err != nil {
		return fmt.Errorf("gpui native-window WaitIdle: %w", err)
	}
	return nil
}

// Trace 返回结构化绘制轨迹（native-window 无逐条 DrawOp，标记占位）。
func (p *NativeWindowProbeDriver) Trace() (*probe.RenderTrace, error) {
	if !p.loaded {
		return nil, fmt.Errorf("gpui native-window 未 LoadApp")
	}
	return &probe.RenderTrace{
		Backend: "gpui", Mode: probe.RenderModeNativeWindow,
		Frames: []probe.FrameTrace{{Index: p.frames - 1, OpsPlaceholder: true}},
	}, nil
}

// Resources 报告真实窗口帧数（Present 次数）。
func (p *NativeWindowProbeDriver) Resources() (*probe.ResourceStats, error) {
	if !p.loaded {
		return nil, fmt.Errorf("gpui native-window 未 LoadApp")
	}
	return &probe.ResourceStats{
		FramesDrawn: p.frames, FramesPresented: p.frames, TraceComplete: false,
	}, nil
}

// WaitRendered 等 GPUI 首帧真正绘制到窗口后再返回。
//
// GPUI app 线程异步 apply_frame + cx.notify()，窗口映射成功（WaitWindowReadable）
// 不等于内容已绘制。本方法以**真实回读像素的 sha256 稳定性**为判据：
//   - 至少等 minSettle（防把"窗口刚创建的全黑"误判为稳定）；
//   - 之后连续 3 次回读 sha 相同才认为渲染稳定；
//   - 超时返回明确错误，不伪造"已渲染"。
func (p *NativeWindowProbeDriver) WaitRendered(timeout time.Duration) error {
	if !p.loaded || p.win == nil {
		return fmt.Errorf("gpui native-window 未 LoadApp")
	}
	if timeout <= 0 {
		timeout = 5 * time.Second
	}
	deadline := time.Now().Add(timeout)
	settle := time.Now().Add(600 * time.Millisecond)
	var last string
	stable := 0
	for {
		cap, err := p.win.ReadbackPNG()
		if err == nil {
			if !time.Now().Before(settle) {
				if cap.SHA256 == last {
					stable++
				} else {
					stable = 0
					last = cap.SHA256
				}
				if stable >= 2 {
					p.xid = cap.XID
					return nil
				}
			}
		}
		if time.Now().After(deadline) {
			return fmt.Errorf("gpui native-window 等待首帧渲染超时(%s): 最后一次回读 err=%v", timeout, err)
		}
		time.Sleep(150 * time.Millisecond)
	}
}

// WindowID 返回抓图时定位到的 X11 窗口 ID（诊断/原生输入注入用）。
func (p *NativeWindowProbeDriver) WindowID() uint64 { return p.xid }

// Close 释放真实窗口与 app 会话。
func (p *NativeWindowProbeDriver) Close() error {
	var err error
	if p.app != nil {
		err = p.app.Close()
		p.app = nil
	}
	if p.win != nil {
		if e := p.win.Close(); e != nil && err == nil {
			err = e
		}
		p.win = nil
	}
	p.loaded = false
	p.root = (*gxscene.Node)(nil)
	return err
}

var (
	_ probe.Driver    = (*NativeWindowProbeDriver)(nil)
	_ probe.AppDriver = (*NativeWindowProbeDriver)(nil)
)
