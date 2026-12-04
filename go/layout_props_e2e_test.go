//go:build e2e && layout

package gpubackend

// layout_props_e2e_test.go：真实 X11 窗口像素回读，验证 P0+P1 布局类属性修复。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags 'e2e layout' -run TestLayoutPropsE2E -v ./...
//
// 独立 build tag（e2e && layout）的原因：GPUI 事件循环是进程级单例，Shutdown
// 后不能再开窗，多个真实窗口测试无法同进程连跑。默认 `-tags e2e` 不含本文件，
// 单独 `-tags 'e2e layout'` 只跑本测试，规避冲突。
//
// 验证（修复前会失败，非 mock）：
//  ① padding 多值简写："0 20"（上下0/左右20）→ 红色子块左侧留 20px 蓝底。
//     修复前 px("padding") 用 parse::<f32>()，"0 20" 解析失败 → 红块贴左边(x=0)。
//  ② margin 多值简写："0 30" → 绿色子块从 x=30 起。
//     修复前 GPUI 完全未读 margin → 绿块贴左边(x=0)。

import (
	"bytes"
	"image/png"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/robertpanvip/gox-core/runtime/probe"
	scene "github.com/robertpanvip/gox-core/runtime/scene"
)

func TestLayoutPropsE2E(t *testing.T) {
	const W, H = 300, 240
	// 主容器 column，两个 120 高的蓝底子容器上下分层。
	// 上层验证 padding 多值；下层验证 margin 多值。
	root := scene.Render(scene.Template{Ops: []scene.Op{
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "300"},
		{Code: scene.OpAttr, Key: "height", Arg: "240"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#000000"},
		// 上层：padding="0 20" 蓝底容器 + 红色子块（width=260 填满内容区）。
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "300"},
		{Code: scene.OpAttr, Key: "height", Arg: "120"},
		{Code: scene.OpAttr, Key: "flex-direction", Arg: "row"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#0000ff"},
		{Code: scene.OpAttr, Key: "padding", Arg: "0 20"},
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "260"},
		{Code: scene.OpAttr, Key: "height", Arg: "120"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#ff0000"},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
		// 下层：蓝底容器 + 绿块 margin="0 30"。
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "300"},
		{Code: scene.OpAttr, Key: "height", Arg: "120"},
		{Code: scene.OpAttr, Key: "flex-direction", Arg: "row"},
		{Code: scene.OpAttr, Key: "align-items", Arg: "flex-start"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#0000ff"},
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "100"},
		{Code: scene.OpAttr, Key: "height", Arg: "120"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#00ff00"},
		{Code: scene.OpAttr, Key: "margin", Arg: "0 30"},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
	}})
	bp := &probe.AppBlueprint{
		Name: "gpui-layout-e2e", Title: "GXGPUI-LAYOUT-E2E",
		Width: W, Height: H, Kind: "gx", Build: func() any { return root },
	}
	cfg := probe.OffscreenConfig{Mode: probe.RenderModeNativeWindow, Width: W, Height: H}

	p := NewNativeWindowProbeDriver()
	defer p.Close()

	caps := p.Capabilities()
	if !caps.Screenshot || !caps.Readback || !caps.PixelReadback || !caps.NativeWindow {
		t.Fatalf("能力声明缺失: %+v", caps)
	}
	if err := p.LoadApp(bp, cfg); err != nil {
		t.Fatalf("LoadApp: %v", err)
	}
	if p.WindowID() == 0 {
		t.Fatal("未定位到真实 X11 窗口 ID")
	}
	if err := p.WaitRendered(5 * time.Second); err != nil {
		t.Fatalf("WaitRendered: %v", err)
	}

	pngPath := filepath.Join(t.TempDir(), "gpui-layout.png")
	if _, err := p.Snapshot(probe.SnapshotOpts{Screenshot: true, PNGPath: pngPath, WithTree: true}); err != nil {
		t.Fatalf("Snapshot: %v", err)
	}
	data, err := os.ReadFile(pngPath)
	if err != nil {
		t.Fatalf("读取 PNG: %v", err)
	}
	_ = os.WriteFile("/tmp/gpui-layout-debug.png", data, 0o644)

	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		t.Fatalf("PNG 解码: %v", err)
	}
	bounds := img.Bounds()
	if bounds.Dx() < W/2 || bounds.Dy() < H/2 {
		t.Fatalf("PNG 尺寸异常: %v", bounds)
	}

	// 采样辅助：判断像素是否为指定主色。
	isColor := func(x, y int, want string) bool {
		r, g, b, _ := img.At(x, y).RGBA()
		rr, gg, bb := int(r>>8), int(g>>8), int(b>>8)
		switch want {
		case "red":
			return rr > 180 && gg < 80 && bb < 80
		case "green":
			return gg > 180 && rr < 80 && bb < 80
		case "blue":
			return bb > 180 && rr < 80 && gg < 80
		}
		return false
	}
	span := func(y int, color string) (int, int) {
		min, max := -1, -1
		for x := bounds.Min.X; x < bounds.Max.X; x++ {
			if isColor(x, y, color) {
				if min < 0 {
					min = x
				}
				max = x
			}
		}
		return min, max
	}

	// ① padding 多值：上层中线，红块起点应≈20（左边界留蓝边）。
	upperY := bounds.Min.Y + bounds.Dy()/4
	rMin, rMax := span(upperY, "red")
	t.Logf("padding 验证 y=%d：红块 [%d,%d]", upperY, rMin, rMax)
	if rMin < 0 {
		t.Fatalf("上层未找到红色块（渲染异常）")
	}
	if rMin < 12 {
		t.Fatalf("padding=\"0 20\" 应让红块左移≈20px，实际起点 x=%d（修复前多值解析失败贴左边 x=0）", rMin)
	}
	// 红块左侧应有蓝底留白（padding 区域）。
	leftBlue := 0
	for x := bounds.Min.X; x < rMin; x++ {
		if isColor(x, upperY, "blue") {
			leftBlue++
		}
	}
	if leftBlue < 12 {
		t.Fatalf("padding 区域蓝底仅 %d px（应≈20，说明 padding 多值未生效）", leftBlue)
	}

	// ② margin 多值：下层中线，绿块起点应≈30。
	lowerY := bounds.Min.Y + bounds.Dy()*3/4
	gMin, gMax := span(lowerY, "green")
	t.Logf("margin 验证 y=%d：绿块 [%d,%d]", lowerY, gMin, gMax)
	if gMin < 0 {
		t.Fatalf("下层未找到绿色块（渲染异常）")
	}
	if gMin < 20 {
		t.Fatalf("margin=\"0 30\" 应让绿块左移≈30px，实际起点 x=%d（修复前 GPUI 未读 margin 贴左边 x=0）", gMin)
	}
	_ = gMax
}
