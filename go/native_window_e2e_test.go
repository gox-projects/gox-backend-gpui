//go:build e2e

package gpubackend

// native_window_e2e_test.go：真实 X11 窗口像素回读 E2E。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags e2e -run TestNativeWindowReadbackE2E -v ./...
//
// 验证的是**真实像素**（XGetImage 抓 GPUI 窗口 → PNG → 解码查颜色），
// 不是伪造 PNG、不是节点数投影。窗口未映射/DISPLAY 不可用会明确失败。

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
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

func TestNativeWindowReadbackE2E(t *testing.T) {
	// 单一大面积红色矩形：若回读是真实像素，PNG 中必有大量红色像素。
	scene := gxscene.Render(gxscene.Template{Ops: []gxscene.Op{
		{Code: gxscene.OpElem, Arg: "div"},
		{Code: gxscene.OpAttr, Key: "width", Arg: "400"},
		{Code: gxscene.OpAttr, Key: "height", Arg: "300"},
		{Code: gxscene.OpAttr, Key: "bg", Arg: "#ff0000"},
		{Code: gxscene.OpClose},
	}})
	bp := &probe.AppBlueprint{
		Name: "gpui-readback-e2e", Title: "GXGPUI-READBACK-E2E",
		Width: 400, Height: 300, Kind: "gx", Build: func() any { return scene },
	}
	cfg := probe.OffscreenConfig{Mode: probe.RenderModeNativeWindow, Width: 400, Height: 300}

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
}

