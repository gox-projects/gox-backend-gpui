//go:build e2e && scrollbar

package gpubackend

// scrollbar_e2e_test.go：滚动条 thumb 真实像素 E2E。
//
// 独立 tag `scrollbar`：GPUI 事件循环是进程级单例，Shutdown 后不能再开窗，
// 故本测试须单独进程运行（与其他 e2e 同跑会因无法二次开窗而失败）。
//
// 运行：xvfb-run -a env LD_LIBRARY_PATH=../target/release \
//   go test -tags 'e2e scrollbar' -run TestScrollbarE2E -v ./...
//
// 验证链路：投递 overflow:scroll 溢出场景 → XTest 滚轮 → GPUI 窗口物理接管
// → scrollbar alpha 显示 → canvas 画圆角 thumb → XGetImage 抓真实像素 →
// 容器右侧 thumb 区域出现灰色（≈120,120,128），证明滚动条真的画出来了。
// 不滚动时（idle>1.7s）thumb 应淡出消失，作为对照。

import (
	"bytes"
	"image/png"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"testing"
	"time"

	"github.com/robertpanvip/gox-core/runtime/probe"
	scene "github.com/robertpanvip/gox-core/runtime/scene"
)

func TestScrollbarE2E(t *testing.T) {
	const W, H = 260, 200
	// 滚动容器 200x180 overflow:scroll，内含 200x600 高块 → 内容溢出 420px。
	// 右侧 thumb 应出现在 x≈200-8-2=190、宽度 8px、最小高 32px。
	scrollScene := scene.Render(scene.Template{Ops: []scene.Op{
		{Code: scene.OpElem, Arg: "div"},
		{Code: scene.OpAttr, Key: "width", Arg: "260"},
		{Code: scene.OpAttr, Key: "height", Arg: "200"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#101010"},
		{Code: scene.OpElem, Arg: "div"}, // 滚动容器
		{Code: scene.OpAttr, Key: "width", Arg: "200"},
		{Code: scene.OpAttr, Key: "height", Arg: "180"},
		{Code: scene.OpAttr, Key: "flex-direction", Arg: "column"},
		{Code: scene.OpAttr, Key: "overflow", Arg: "scroll"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#202020"},
		{Code: scene.OpElem, Arg: "div"}, // 溢出内容
		{Code: scene.OpAttr, Key: "width", Arg: "190"},
		{Code: scene.OpAttr, Key: "height", Arg: "600"},
		{Code: scene.OpAttr, Key: "flex-shrink", Arg: "0"},
		{Code: scene.OpAttr, Key: "bg", Arg: "#c0392b"},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
		{Code: scene.OpClose},
	}})
	bp := &probe.AppBlueprint{
		Name: "gpui-scrollbar-e2e", Title: "GXGPUI-SCROLLBAR-E2E",
		Width: W, Height: H, Kind: "gx", Build: func() any { return scrollScene },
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

	// 对照：初始无滚动，等 >1.7s 后 thumb 应淡出 → 右侧无灰像素。
	time.Sleep(1900 * time.Millisecond)
	dir := "/tmp/gox-scrollbar-e2e"
	_ = os.MkdirAll(dir, 0o755)
	beforePath := filepath.Join(dir, "before.png")
	if _, err := p.Snapshot(probe.SnapshotOpts{Screenshot: true, PNGPath: beforePath}); err != nil {
		t.Fatalf("Snapshot(before): %v", err)
	}
	greyBefore := countThumbGrey(t, beforePath)

	// XTest 滚轮向下（button 5）注入到滚动容器中心，触发 alpha 显示。
	// 分三条命令 + windowfocus（xvfb 无窗口管理器，须显式设焦点）。
	xid := formatXID(p.WindowID())
	for _, args := range [][]string{
		{"windowfocus", "--sync", xid},
		{"mousemove", "--window", xid, "100", "90"},
		{"click", "5"},
	} {
		cmd := exec.Command("xdotool", args...)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("xdotool %v 失败: %v (%s)", args, err, string(out))
		}
	}
	// 给 GPUI 事件循环一帧处理滚轮 + 绘制 thumb。
	time.Sleep(120 * time.Millisecond)
	afterPath := filepath.Join(dir, "after.png")
	if _, err := p.Snapshot(probe.SnapshotOpts{Screenshot: true, PNGPath: afterPath}); err != nil {
		t.Fatalf("Snapshot(after): %v", err)
	}
	greyAfter := countThumbGrey(t, afterPath)

	t.Logf("滚动条灰像素：滚动前=%d，滚动后=%d", greyBefore, greyAfter)
	if greyAfter < 20 {
		t.Fatalf("滚动后 thumb 灰像素仅 %d（疑似滚动条未画出）", greyAfter)
	}
	if greyAfter <= greyBefore {
		t.Fatalf("滚动后灰像素(%d)未超过滚动前(%d)，滚动条未响应滚动", greyAfter, greyBefore)
	}
}

// formatXID 把 uint64 窗口 ID 格式化为 xdotool 可接受的十进制。
func formatXID(xid uint64) string {
	return strconv.FormatUint(xid, 10)
}

// countThumbGrey 统计右侧滚动条区域（x∈[186,198], y∈[0,180]）近似灰色像素数。
// thumb 色 rgba(120,120,128, α×0.55) 叠在 #202020 背景上，α=1 时约为 (79,79,83)。
func countThumbGrey(t *testing.T, path string) int {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读取 PNG %s: %v", path, err)
	}
	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		t.Fatalf("PNG 解码: %v", err)
	}
	b := img.Bounds()
	count := 0
	for y := b.Min.Y; y < b.Max.Y && y < 185; y++ {
		for x := 184; x <= 199 && x < b.Max.X; x++ {
			r, g, bl, _ := img.At(x, y).RGBA()
			rr, gg, bb := int(r>>8), int(g>>8), int(bl>>8)
			// 灰/偏蓝灰：三通道接近且明显高于 #202020 背景(32)，低于纯白。
			if rr > 45 && rr < 140 && abs(rr-gg) < 12 && abs(gg-bb) < 20 {
				count++
			}
		}
	}
	return count
}

func abs(a int) int {
	if a < 0 {
		return -a
	}
	return a
}
