//go:build e2e && canvas

package gpubackend

// canvas_e2e_test.go：canvas v1 clear + v2 位图命令流真实像素 E2E。
//
// 独立 tag `canvas`：GPUI 事件循环是进程级单例，Shutdown 后不能再开窗，
// 故本测试须单独进程运行（与其他 e2e 同跑会因无法二次开窗而失败）。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags 'e2e canvas' -run TestCanvasE2E -v ./...
//
// 验证链路：投递 canvas 节点（Props canvas-cmds / canvas-ops）→ GPUI 后端
// v2 位图流（tiny-skia 持久 Pixmap + clearRect + 变换）→ BGRA → RenderImage
// → img 元素 → XGetImage 真机回读像素，确认命令流真的画出来了（不是空图）。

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

// TestCanvasE2E 在同一场景里放两个 canvas，一次开窗验证两条路径：
//   - 上半：v2 位图命令流（红底 → 左半 clearRect → 变换绿块）
//   - 下半：v1 canvas-ops（红矩形 + clear 左半）——验证含 clear 的 v1 走位图流真擦除
// 像素回读确认局部擦除/变换/增量都生效。
func TestCanvasE2E(t *testing.T) {
	const W, H = 120, 120
	// v2 命令流：
	//   1) fillRect 全屏红 (x0 y0 w120 h60)
	//   2) clearRect 左半 (x0 y0 w60 h60) → 擦成透明，露出黑底
	//   3) fillRect 绿块带平移 m.E=70 (x0 y0 w30 h30) → 出现在右侧 x≈70
	cmds := `[` +
		`{"op":"fillRect","m":{"A":1,"D":1},"alpha":1,"x":0,"y":0,"w":120,"h":60,"fill":"#ff0000"},` +
		`{"op":"clearRect","m":{"A":1,"D":1},"alpha":1,"x":0,"y":0,"w":60,"h":60},` +
		`{"op":"fillRect","m":{"A":1,"D":1,"E":70,"F":10},"alpha":1,"x":0,"y":0,"w":30,"h":30,"fill":"#00ff00"}` +
		`]`

	// v1 canvas-ops：红矩形全屏 + clear 左半（含 clear → 后端走位图流真擦除）。
	ops := `[` +
		`{"op":"rect","x":0,"y":0,"w":120,"h":60,"fill":"#c0392b"},` +
		`{"op":"clear","x":0,"y":0,"w":60,"h":60}` +
		`]`

	canScene := scene.Render(scene.Template{Ops: []scene.Op{
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "120"},
		{Code: scene.OpAttr, Key: "height", Arg: "120"},
		{Code: scene.OpAttr, Key: "flex-direction", Arg: "column"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#000000"},
		{Code: scene.OpElem, Arg: "canvas"}, // 上半：v2
		{Code: scene.OpAttr, Key: "width", Arg: "120"},
		{Code: scene.OpAttr, Key: "height", Arg: "60"},
		{Code: scene.OpAttr, Key: "canvas-cmds", Arg: cmds},
		{Code: scene.OpClose},
		{Code: scene.OpElem, Arg: "canvas"}, // 下半：v1 含 clear
		{Code: scene.OpAttr, Key: "width", Arg: "120"},
		{Code: scene.OpAttr, Key: "height", Arg: "60"},
		{Code: scene.OpAttr, Key: "canvas-ops", Arg: ops},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
	}})
	bp := &probe.AppBlueprint{
		Name: "gpui-canvas-e2e", Title: "GXGPUI-CANVAS-E2E",
		Width: W, Height: H, Kind: "gx", Build: func() any { return canScene },
	}
	cfg := probe.OffscreenConfig{Mode: probe.RenderModeNativeWindow, Width: W, Height: H}

	p := NewNativeWindowProbeDriver()
	defer p.Close()
	if err := p.LoadApp(bp, cfg); err != nil {
		t.Fatalf("LoadApp: %v", err)
	}
	if p.WindowID() == 0 {
		t.Fatal("未定位到真实 X11 窗口 ID")
	}
	if err := p.WaitRendered(5 * time.Second); err != nil {
		t.Fatalf("WaitRendered: %v", err)
	}
	time.Sleep(200 * time.Millisecond)

	dir := "/tmp/gox-canvas-e2e"
	_ = mkdirAll(dir)
	pngPath := filepath.Join(dir, "v2.png")
	if _, err := p.Snapshot(probe.SnapshotOpts{Screenshot: true, PNGPath: pngPath}); err != nil {
		t.Fatalf("Snapshot: %v", err)
	}
	pixels := decodePNG(t, pngPath)

	// 采样点（canvas 在窗口左上，scale=1）：
	//   左半 (10,10) 应被 clearRect 擦成透明 → 露出黑底 (~0,0,0)
	//   右半 (90,40) 应保留红 (~255,0,0)
	//   绿块 (80,20) 应出现绿 (~0,255,0)
	left := pixelAt(pixels, 10, 10)
	right := pixelAt(pixels, 90, 40)
	green := pixelAt(pixels, 80, 20)
	t.Logf("v2 像素：左半(清)=%v 右半(红)=%v 绿块=%v", left, right, green)

	if left[0] > 80 || left[1] > 80 || left[2] > 80 {
		t.Fatalf("左半应被 clearRect 擦成透明（露出黑底），实得 %v", left)
	}
	if right[0] < 150 || right[1] > 80 || right[2] > 80 {
		t.Fatalf("右半应保留红色，实得 %v", right)
	}
	if green[1] < 120 || green[0] > 100 || green[2] > 100 {
		t.Fatalf("变换后的绿块应出现（x≈70,y≈10..40），实得 %v", green)
	}

	// v1 含 clear：下半 canvas（y=60..120）——左半 (10,90) 应擦除露黑，右半 (90,90) 保留红。
	v1Left := pixelAt(pixels, 10, 90)
	v1Right := pixelAt(pixels, 90, 90)
	t.Logf("v1 clear 像素：左半(清)=%v 右半(红)=%v", v1Left, v1Right)
	if v1Left[0] > 80 || v1Left[1] > 80 || v1Left[2] > 80 {
		t.Fatalf("v1 clear 左半应擦除露黑，实得 %v", v1Left)
	}
	if v1Right[0] < 120 || v1Right[1] > 80 || v1Right[2] > 80 {
		t.Fatalf("v1 clear 右半应保留红，实得 %v", v1Right)
	}
}

// ---------- 小工具（避免与别的 e2e 文件重名）----------

func mkdirAll(dir string) error {
	return os.MkdirAll(dir, 0o755)
}

func decodePNG(t *testing.T, path string) [][4]uint8 {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 PNG: %v", err)
	}
	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		t.Fatalf("解 PNG: %v", err)
	}
	b := img.Bounds()
	px := make([][4]uint8, b.Dx()*b.Dy())
	for y := 0; y < b.Dy(); y++ {
		for x := 0; x < b.Dx(); x++ {
			r, g, bl, a := img.At(b.Min.X+x, b.Min.Y+y).RGBA()
			px[y*b.Dx()+x] = [4]uint8{uint8(r >> 8), uint8(g >> 8), uint8(bl >> 8), uint8(a >> 8)}
		}
	}
	canvasDims = [2]int{b.Dx(), b.Dy()}
	return px
}

var canvasDims [2]int

func pixelAt(px [][4]uint8, x, y int) [4]uint8 {
	if x < 0 || y < 0 || x >= canvasDims[0] || y >= canvasDims[1] {
		return [4]uint8{}
	}
	return px[y*canvasDims[0]+x]
}
