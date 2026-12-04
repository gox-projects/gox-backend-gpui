//go:build e2e

package gpubackend

// native_window_e2e_test.go：真实 X11 窗口像素回读 E2E。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags e2e -run TestNativeWindowReadbackE2E -v ./...
//
// 验证的是**真实像素**（XGetImage 抓 GPUI 窗口 → PNG → 解码查颜色），
// 不是伪造 PNG、不是节点数投影。窗口未映射/DISPLAY 不可用会明确失败。
//
// 主场景同时承担两项验证（GPUI 事件循环是进程级单例，Shutdown 后不能再
// 开窗，必须一次 LoadApp 完成）：
//  ① 大面积红块 → 回读确为真实像素；
//  ② 红/蓝两子块 width=100、flex-grow=2:1 → 按真实像素断言吃掉剩余空间
//     （红≈233、蓝≈167），证明 flex-grow 生效。修复前两块各 100、右侧留黑。

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"image/png"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/robertpanvip/gox-core/runtime/probe"
	scene "github.com/robertpanvip/gox-core/runtime/scene"
)

func TestNativeWindowReadbackE2E(t *testing.T) {
	const W, H = 400, 300
	// 400x300 行容器黑底，两个 width=100 子块：红 flex-grow=2、蓝 flex-grow=1。
	// 剩余空间 400-200=200 按 2:1 → 红≈233、蓝≈167。修复前（忽略 flex-grow）
	// 两块各 100，右侧 200px 留黑底。红块仍提供大量红色像素验证真实回读。
	redScene := scene.Render(scene.Template{Ops: []scene.Op{
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "400"},
		{Code: scene.OpAttr, Key: "height", Arg: "300"},
		{Code: scene.OpAttr, Key: "flex-direction", Arg: "row"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#000000"},
		{Code: scene.OpElem, Arg: "div"}, // 红：grow=2
		{Code: scene.OpAttr, Key: "width", Arg: "100"},
		{Code: scene.OpAttr, Key: "height", Arg: "300"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#ff0000"},
		{Code: scene.OpAttr, Key: "flex-grow", Arg: "2"},
		{Code: scene.OpClose},
		{Code: scene.OpElem, Arg: "div"}, // 蓝：grow=1
		{Code: scene.OpAttr, Key: "width", Arg: "100"},
		{Code: scene.OpAttr, Key: "height", Arg: "300"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#0000ff"},
		{Code: scene.OpAttr, Key: "flex-grow", Arg: "1"},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
	}})
	bp := &probe.AppBlueprint{
		Name: "gpui-readback-e2e", Title: "GXGPUI-READBACK-E2E",
		Width: W, Height: H, Kind: "gx", Build: func() any { return redScene },
	}
	cfg := probe.OffscreenConfig{Mode: probe.RenderModeNativeWindow, Width: W, Height: H}

	p := NewNativeWindowProbeDriver()
	defer p.Close()

	caps := p.Capabilities()
	if !caps.Screenshot || !caps.Readback || !caps.PixelReadback || !caps.NativeWindow {
		t.Fatalf("能力声明缺失截图/回读/原生窗口: %+v", caps)
	}
	if caps.Headless || caps.Offscreen {
		t.Fatalf("native-window 驱动不应声明 headless/offscreen: %+v", caps)
	}

	if err := p.LoadApp(bp, cfg); err != nil {
		t.Fatalf("LoadApp: %v", err)
	}
	if p.WindowID() == 0 {
		t.Fatal("未定位到真实 X11 窗口 ID")
	}

	// GPUI app 线程异步 apply_frame + notify，等首帧真正绘制到窗口（以真实回读像素稳定为判据）。
	if err := p.WaitRendered(5 * time.Second); err != nil {
		t.Fatalf("WaitRendered: %v", err)
	}

	dir := t.TempDir()
	pngPath := filepath.Join(dir, "gpui-native.png")
	snap, err := p.Snapshot(probe.SnapshotOpts{Screenshot: true, PNGPath: pngPath, WithTree: true})
	if err != nil {
		t.Fatalf("Snapshot(Screenshot): %v", err)
	}
	if snap.PNGPath != pngPath || snap.PNGSha256 == "" {
		t.Fatalf("Snapshot 未填 PNG 路径/sha256: %+v", snap)
	}
	if snap.Mode != probe.RenderModeNativeWindow {
		t.Fatalf("Mode=%q，应为 native-window", snap.Mode)
	}

	data, err := os.ReadFile(pngPath)
	if err != nil {
		t.Fatalf("读取 PNG: %v", err)
	}
	// 调试留存（E2E 诊断用，固定路径便于人工查看）
	_ = os.WriteFile("/tmp/gpui-readback-debug.png", data, 0o644)
	_ = os.WriteFile("/tmp/gpui-flexgrow-debug.png", data, 0o644)
	if len(data) < 1000 {
		t.Fatalf("PNG 过小（疑似空白图）: %d bytes", len(data))
	}
	sum := sha256.Sum256(data)
	if got := hex.EncodeToString(sum[:]); got != snap.PNGSha256 {
		t.Fatalf("sha256 不匹配: snapshot=%s file=%s", snap.PNGSha256, got)
	}

	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		t.Fatalf("PNG 解码: %v", err)
	}
	bounds := img.Bounds()
	if bounds.Dx() <= 0 || bounds.Dy() <= 0 {
		t.Fatalf("PNG 尺寸异常: %v", bounds)
	}
	red := 0
	for y := bounds.Min.Y; y < bounds.Max.Y; y += 4 {
		for x := bounds.Min.X; x < bounds.Max.X; x += 4 {
			r, g, b, _ := img.At(x, y).RGBA()
			if r>>8 > 180 && g>>8 < 80 && b>>8 < 80 {
				red++
			}
		}
	}
	if red < 100 {
		t.Fatalf("真实像素中红色样本仅 %d 个（疑似空白/未渲染）", red)
	}
	t.Logf("真实窗口 %dx%d，PNG %d bytes，sha256=%s，红色样本=%d",
		bounds.Dx(), bounds.Dy(), len(data), snap.PNGSha256[:12], red)

	// flex-grow 验证：扫垂直中线，统计红/蓝块水平跨度与右侧黑底。
	midY := bounds.Min.Y + bounds.Dy()/2
	redMin, redMax, blueMin, blueMax, blackRight := -1, -1, -1, -1, 0
	for x := bounds.Min.X; x < bounds.Max.X; x++ {
		r, g, b, _ := img.At(x, midY).RGBA()
		rr, gg, bb := int(r>>8), int(g>>8), int(b>>8)
		if rr > 180 && gg < 80 && bb < 80 {
			if redMin < 0 {
				redMin = x
			}
			redMax = x
		}
		if bb > 180 && rr < 80 && gg < 80 {
			if blueMin < 0 {
				blueMin = x
			}
			blueMax = x
		}
		if rr < 60 && gg < 60 && bb < 60 && x > W-50 {
			blackRight++
		}
	}
	redW, blueW := redMax-redMin+1, blueMax-blueMin+1
	t.Logf("flex-grow 真实像素：红 [%d,%d] 宽=%d，蓝 [%d,%d] 宽=%d，右侧黑=%d",
		redMin, redMax, redW, blueMin, blueMax, blueW, blackRight)
	// 修复前：红/蓝各 100、右侧 200px 黑。修复后：红≈233、蓝≈167、右侧无大块黑。
	if redW < 200 {
		t.Fatalf("flex-grow=2 红块宽=%d（应≈233，修复前为 100 说明 flex-grow 未生效）", redW)
	}
	if blueW < 150 {
		t.Fatalf("flex-grow=1 蓝块宽=%d（应≈167，修复前为 100）", blueW)
	}
	if redMin > 5 || blueMin <= redMax {
		t.Fatalf("蓝块应紧随红块且红块从左侧起（redMin=%d redMax=%d blueMin=%d）", redMin, redMax, blueMin)
	}
	if blackRight > 40 {
		t.Fatalf("右侧仍有 %d 像素黑底（flex-grow 未吃掉剩余空间）", blackRight)
	}
}
