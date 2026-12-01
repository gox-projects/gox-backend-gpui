package gpubackend

import (
	"testing"
	"unsafe"

	gxapp "github.com/robertpanvip/gox-core/runtime/app"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

// 冒烟测试（纯逻辑，不链接 GPUI cdylib）：drawFn 注入验证 Present 契约——
// 与 rustbackend 的 window 测试同款手法（drawFn 是 Rust→Go 迁移保留的测试钩子）。

func testNode() *gxscene.Node {
	return &gxscene.Node{Type: gxscene.NodeDiv, ID: 1, Kind: "div"}
}

// 首帧必须全量（GRX3），有基线后无变化零发送。
func TestPresentFirstFrameFullThenSkip(t *testing.T) {
	w := NewWindow()
	w.cfg = gxapp.WindowConfig{Width: 800, Height: 600}
	w.handle = unsafe.Pointer(&struct{}{}) // 非 nil 即可，drawFn 已接管真实 cgo 调用
	var sent [][]byte
	w.drawFn = func(data []byte) int {
		cp := make([]byte, len(data))
		copy(cp, data)
		sent = append(sent, cp)
		return 0
	}
	if err := w.Present(&gxapp.Frame{Root: testNode(), Version: 1}); err != nil {
		t.Fatalf("首帧 Present 失败: %v", err)
	}
	if len(sent) != 1 {
		t.Fatalf("首帧应发送 1 次全量, got %d", len(sent))
	}
	if len(sent[0]) < 24 || sent[0][0] != 'G' || sent[0][1] != 'R' || sent[0][2] != 'X' || sent[0][3] != '3' {
		t.Fatalf("首帧应为 GRX3 全量帧, magic=%q", sent[0][:4])
	}
	// 无变化 + 基线完好 → 不发送。
	if err := w.Present(&gxapp.Frame{Root: testNode(), Version: 2}); err != nil {
		t.Fatalf("无变化 Present 失败: %v", err)
	}
	if len(sent) != 1 {
		t.Fatalf("无变化帧不应发送数据, sent=%d", len(sent))
	}
}

// Version 跳号强制全量重建（镜像失步兜底）。
func TestPresentVersionGapForcesFullSync(t *testing.T) {
	w := NewWindow()
	w.cfg = gxapp.WindowConfig{Width: 800, Height: 600}
	w.handle = unsafe.Pointer(&struct{}{})
	var sent []byte
	w.drawFn = func(data []byte) int {
		cp := make([]byte, len(data))
		copy(cp, data)
		sent = cp
		return 0
	}
	if err := w.Present(&gxapp.Frame{Root: testNode(), Version: 1}); err != nil {
		t.Fatalf("首帧失败: %v", err)
	}
	// 跳号：Version 直接 +5 → 强制全量。
	if err := w.Present(&gxapp.Frame{Root: testNode(), Version: 6}); err != nil {
		t.Fatalf("跳号帧失败: %v", err)
	}
	if len(sent) < 4 || sent[3] != '3' {
		t.Fatalf("跳号后应重发全量 GRX3, magic=%q", sent[:min(4, len(sent))])
	}
}

func min(a, b int) int {
	if a < b {
		return a
	}
	return b
}
