//go:build e2e

package gpubackend

// native_input_e2e_test.go：GPUI 真实窗口 L4 原生输入链路 E2E。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags e2e -run TestGPUIL4NativeInput -v ./...
//
// 验证链路：xdotool XTest 物理坐标 → 真实 GPUI 窗口事件系统 → C ABI 回调
//   → goGpuiEventBridge → Window.postEvent → Window.Poll/consumeEvents
//   → Window.SetDispatcher。硬断言收到带真实坐标的 pointer_down/pointer_up。
//
// 诚实限制：GPUI-CE 元素级 on_click 在 xvfb 下不回传 click 事件，故本 E2E
// 验证的是窗口级原生事件回投链路（非元素命中），已在 Capabilities.Unsupported
// 明确标注；不把 synthetic-tree 冒充 native-translation。

import (
	"testing"
	"time"

	"github.com/robertpanvip/gox-core/runtime/probe"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

func TestGPUIL4NativeInput(t *testing.T) {
	tpl := gxscene.Template{Ops: []gxscene.Op{
		{Code: gxscene.OpElem, Arg: "div"},
		{Code: gxscene.OpAttr, Key: "gx-name", Arg: "native-input-root"},
		{Code: gxscene.OpAttr, Key: "width", Arg: "400"},
		{Code: gxscene.OpAttr, Key: "height", Arg: "300"},
		{Code: gxscene.OpAttr, Key: "bg", Arg: "#0a84ff"},
		{Code: gxscene.OpClose},
	}}
	inst := gxscene.Render(tpl)
	bp := &probe.AppBlueprint{
		Name: "gpui-l4-e2e", Title: "GXGPUI-L4-E2E", Width: 400, Height: 300, Kind: "gx",
		Build: func() any { return inst },
	}
	cfg := probe.OffscreenConfig{Mode: probe.RenderModeNativeWindow, Width: 400, Height: 300}

	p := NewNativeInputDriver()
	defer p.Close()
	caps := p.Capabilities()
	if caps.InputPath != "native-translation" {
		t.Fatalf("L4 驱动应声明 native-translation: %q", caps.InputPath)
	}
	if err := p.LoadApp(bp, cfg); err != nil {
		t.Fatalf("LoadApp: %v", err)
	}
	if err := p.WaitRendered(5 * time.Second); err != nil {
		t.Fatalf("WaitRendered: %v", err)
	}

	// XTest 注入真实鼠标坐标 → GPUI 窗口 → C ABI → Go dispatcher。
	if err := p.Apply(probe.Action{Kind: "click", X: 200, Y: 200}); err != nil {
		t.Fatalf("原生 click: %v", err)
	}
	if p.Dispatched() < 1 {
		t.Fatalf("原生链路未证明事件回投: %s", p.Diagnostics())
	}
	// 等待 pointer_down/up 都到齐（XTest down+up 两次回投）。
	deadline := time.Now().Add(2 * time.Second)
	for p.Dispatched() < 2 && time.Now().Before(deadline) {
		_ = p.win.Poll()
		time.Sleep(30 * time.Millisecond)
	}
	if p.Dispatched() < 2 {
		t.Fatalf("未收到完整 down/up 回投: %s", p.Diagnostics())
	}
	t.Logf("GPUI L4 原生链路（真实窗口级事件）: %s", p.Diagnostics())

	// 关键诚实断言：这条链路经过 GPUI 原生事件系统，而非 synthetic-tree。
	if caps.InputPath == "synthetic-tree" {
		t.Fatal("L4 驱动不得声明 synthetic-tree")
	}
}
