package gpubackend

// probe_driver_test.go：验证 GPUI 已接入统一 Probe 协议，且能力边界诚实声明。

import (
	"strings"
	"testing"

	"github.com/robertpanvip/gox-core/runtime/probe"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

func gpuiProbeScene() *gxscene.Node {
	return gxscene.Render(gxscene.Template{Ops: []gxscene.Op{
		{Code: gxscene.OpElem, Arg: "div"},
		{Code: gxscene.OpAttr, Key: "gx-name", Arg: "root"},
		{Code: gxscene.OpAttr, Key: "width", Arg: "200"},
		{Code: gxscene.OpAttr, Key: "height", Arg: "100"},
		{Code: gxscene.OpElem, Arg: "span"},
		{Code: gxscene.OpAttr, Key: "gx-name", Arg: "label"},
		{Code: gxscene.OpChildText, Arg: "Hello GPUI"},
		{Code: gxscene.OpClose},
		{Code: gxscene.OpClose},
	}}).Root()
}

func TestGPUIImplementsProbeDriver(t *testing.T) {
	var d probe.Driver = NewProbeDriver()
	if d.Name() != "gpui" {
		t.Fatalf("Name=%q", d.Name())
	}
	cap := d.Capabilities()
	if !cap.Tree || !cap.Layout {
		t.Fatalf("GPUI 应声明 Tree/Layout: %+v", cap)
	}
	// 诚实边界：无截图/回读/原生输入。
	if cap.Screenshot || cap.PixelReadback || cap.NativeWindow {
		t.Fatalf("GPUI 不应声明截图/回读/原生窗口: %+v", cap)
	}
	if cap.InputPath != "synthetic-tree" {
		t.Fatalf("InputPath 应为 synthetic-tree: %q", cap.InputPath)
	}
	joined := strings.Join(cap.Unsupported, "|")
	for _, key := range []string{"screenshot", "pixel_readback", "native-input"} {
		if !strings.Contains(joined, key) {
			t.Errorf("Unsupported 未声明 %s: %v", key, cap.Unsupported)
		}
	}
}

func TestGPUIProbeSnapshotTree(t *testing.T) {
	d := NewProbeDriver()
	if err := d.Load(gpuiProbeScene(), 200, 100); err != nil {
		t.Fatalf("Load: %v", err)
	}
	defer d.Close()
	snap, err := d.Snapshot(probe.SnapshotOpts{WithTree: true})
	if err != nil {
		t.Fatalf("Snapshot: %v", err)
	}
	if len(snap.Tree) == 0 {
		t.Fatal("节点树为空")
	}
	// 稳定身份 root/label 应可观测（L1/L2 跨后端对比的基础）。
	var names []string
	var walk func([]*probe.TreeNode)
	walk = func(nodes []*probe.TreeNode) {
		for _, n := range nodes {
			if n.Name != "" {
				names = append(names, n.Name)
			}
			walk(n.Children)
		}
	}
	walk(snap.Tree)
	joined := strings.Join(names, ",")
	if !strings.Contains(joined, "root") || !strings.Contains(joined, "label") {
		t.Fatalf("稳定身份缺失: names=%v", names)
	}
}

func TestGPUIProbeApplySynthetic(t *testing.T) {
	d := NewProbeDriver()
	if err := d.Load(gpuiProbeScene(), 200, 100); err != nil {
		t.Fatalf("Load: %v", err)
	}
	defer d.Close()
	// wait_idle 是 no-op（结构 probe 无异步），其余走合成事件。
	if err := d.Apply(probe.Action{Kind: "wait_idle"}); err != nil {
		t.Fatalf("wait_idle: %v", err)
	}
	if err := d.Apply(probe.Action{Kind: "click", NodeID: "label"}); err == nil {
		t.Log("click 未被消费（无 handler）属预期，只要不 panic 即可")
	}
}
