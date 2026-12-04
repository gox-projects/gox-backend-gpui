//go:build e2e && textattr

package gpubackend

// text_attrs_e2e_test.go：真实 X11 窗口像素回读，验证 P1 文本继承属性修复。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags 'e2e textattr' -run TestTextAttrsE2E -v ./...
//
// 独立 build tag（e2e && textattr）的原因：GPUI 事件循环是进程级单例，
// Shutdown 后不能再开窗，多个真实窗口测试无法同进程连跑。默认 `-tags e2e`
// 不含本文件，单独 `-tags 'e2e textattr'` 只跑本测试，规避冲突。
//
// 验证（修复前 GPUI 完全未映射这些属性，失败；非 mock）：
//  ① text-align：三行同宽容器 + 短文本 "AB"，白色字形起点应 left < center < right。
//     修复前 GPUI 忽略 text-align，三行字形均靠左（起点相同）。
//  ② letter-spacing：两行同文本 "AB"，一行 0、一行 40，字间跨度后者明显更宽。
//     修复前 GPUI 忽略 letter-spacing，两行字形跨度相同。
//
// 属性设在父 div 上，经 inherit_from 继承给文本子节点（CSS 继承语义，对齐 rust 后端）。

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

func TestTextAttrsE2E(t *testing.T) {
	const W, H = 300, 500

	// 每行一条：parent div 带 color=#ffffff / bg=#0000ff / font-size=32，
	// 文本 "AB" 作为子节点继承这些语义。text-align / letter-spacing 设在父节点。
	row := func(y int, align string, ls string) []scene.Op {
		ops := []scene.Op{
			{Code: scene.OpElem, Arg: "div"},
			{Code: scene.OpAttr, Key: "width", Arg: "300"},
			{Code: scene.OpAttr, Key: "height", Arg: "100"},
			{Code: scene.OpAttr, Key: "bg", Arg: "#0000ff"},
			{Code: scene.OpAttr, Key: "color", Arg: "#ffffff"},
			{Code: scene.OpAttr, Key: "font-size", Arg: "32"},
		}
		if align != "" {
			ops = append(ops, scene.Op{Code: scene.OpAttr, Key: "text-align", Arg: align})
		}
		if ls != "" {
			ops = append(ops, scene.Op{Code: scene.OpAttr, Key: "letter-spacing", Arg: ls})
		}
		_ = y
		return append(ops,
			scene.Op{Code: scene.OpElem, Arg: "span"},
			scene.Op{Code: scene.OpChildText, Arg: "AB"},
			scene.Op{Code: scene.OpClose},
			scene.Op{Code: scene.OpClose},
		)
	}

	ops := []scene.Op{
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "300"},
		{Code: scene.OpAttr, Key: "height", Arg: "500"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#000000"},
	}
	ops = append(ops, row(0, "left", "")...)
	ops = append(ops, row(1, "center", "")...)
	ops = append(ops, row(2, "right", "")...)
	ops = append(ops, row(3, "left", "0")...)
	ops = append(ops, row(4, "left", "40")...)
	ops = append(ops, scene.Op{Code: scene.OpClose})

	root := scene.Render(scene.Template{Ops: ops})
	bp := &probe.AppBlueprint{
		Name: "gpui-textattr-e2e", Title: "GXGPUI-TEXTATTR-E2E",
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

	pngPath := filepath.Join(t.TempDir(), "gpui-textattrs.png")
	if _, err := p.Snapshot(probe.SnapshotOpts{Screenshot: true, PNGPath: pngPath, WithTree: true}); err != nil {
		t.Fatalf("Snapshot: %v", err)
	}
	data, err := os.ReadFile(pngPath)
	if err != nil {
		t.Fatalf("读取 PNG: %v", err)
	}
	_ = os.WriteFile("/tmp/gpui-textattrs-debug.png", data, 0o644)

	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		t.Fatalf("PNG 解码: %v", err)
	}
	bounds := img.Bounds()
	if bounds.Dx() < W/2 || bounds.Dy() < H/2 {
		t.Fatalf("PNG 尺寸异常: %v", bounds)
	}

	// 白色字形像素（文本），蓝底/黑底不算。
	isWhite := func(x, y int) bool {
		r, g, b, _ := img.At(x, y).RGBA()
		return int(r>>8) > 180 && int(g>>8) > 180 && int(b>>8) > 180
	}
	// 扫描某行区间内白色字形的水平跨度 [min,max]（-1,-1 表示无字形）。
	span := func(rowIdx int) (int, int) {
		y0 := bounds.Min.Y + rowIdx*100
		y1 := y0 + 100
		if y1 > bounds.Max.Y {
			y1 = bounds.Max.Y
		}
		min, max := -1, -1
		for y := y0; y < y1; y++ {
			for x := bounds.Min.X; x < bounds.Max.X; x++ {
				if isWhite(x, y) {
					if min < 0 || x < min {
						min = x
					}
					if x > max {
						max = x
					}
				}
			}
		}
		return min, max
	}

	lMin, lMax := span(0)
	cMin, cMax := span(1)
	rMin, rMax := span(2)
	t.Logf("text-align: left=[%d,%d] center=[%d,%d] right=[%d,%d]", lMin, lMax, cMin, cMax, rMin, rMax)
	if lMin < 0 || cMin < 0 || rMin < 0 {
		t.Fatalf("未找到白色字形（渲染异常）：left=%d center=%d right=%d", lMin, cMin, rMin)
	}
	// 三行字形起点应依次右移。text-align 未生效时三者起点相同（均靠左）。
	if cMin <= lMin+20 {
		t.Fatalf("text-align=center 未生效：center 起点 x=%d，未明显右移于 left x=%d", cMin, lMin)
	}
	if rMin <= cMin+20 {
		t.Fatalf("text-align=right 未生效：right 起点 x=%d，未明显右移于 center x=%d", rMin, cMin)
	}

	ls0Min, ls0Max := span(3)
	ls40Min, ls40Max := span(4)
	t.Logf("letter-spacing: 0=[%d,%d] 40=[%d,%d]", ls0Min, ls0Max, ls40Min, ls40Max)
	if ls0Min < 0 || ls40Min < 0 {
		t.Fatalf("未找到白色字形：ls0=%d ls40=%d", ls0Min, ls40Min)
	}
	w0 := ls0Max - ls0Min
	w40 := ls40Max - ls40Min
	// letter-spacing=40 应让 "AB" 字形跨度至少宽 20px（1 个间隙 × 40px）。
	if w40 <= w0+20 {
		t.Fatalf("letter-spacing=40 未生效：跨度 %dpx，未明显宽于 0 的 %dpx", w40, w0)
	}
}
