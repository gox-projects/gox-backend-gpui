package gpubackend

// readback.go：GPUI 真实窗口像素回读（native-window readback）。
//
// 诚实边界：本文件抓的是 X11 已合成到屏幕的**真实窗口像素**（XGetImage），
// 可用于 Golden Diff / 视觉断言；但它不是从 wgpu framebuffer 直接 copy，
// 因此能力声明为 Screenshot=true / Readback=true / RenderMode=native-window，
// 绝不冒充 gpu-offscreen 的 framebuffer readback。无 DISPLAY 或窗口未映射时
// 返回明确错误，上层标 UNSUPPORTED/SKIP，不伪造 PNG。

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"image"
	"image/png"
	"os"
	"path/filepath"
	"time"
)

// ReadbackCapture 是一次真实窗口抓取的可观测结果。
type ReadbackCapture struct {
	W      int
	H      int
	XID    uint64
	PNG    []byte
	SHA256 string
}

// ReadbackPNG 抓当前窗口像素并编码为 PNG，返回 PNG 字节与 sha256。
func (w *Window) ReadbackPNG() (*ReadbackCapture, error) {
	w.mu.Lock()
	handle, title := w.handle, w.cfg.Title
	w.mu.Unlock()
	if handle == nil {
		return nil, fmt.Errorf("gpubackend: 窗口未打开，无法回读像素")
	}

	rgba, cw, ch, xid, err := cWindowReadback(handle)
	if err != nil {
		return nil, fmt.Errorf("gpubackend: 窗口 %q 回读失败: %w", title, err)
	}
	if cw <= 0 || ch <= 0 || len(rgba) != cw*ch*4 {
		return nil, fmt.Errorf("gpubackend: 回读像素尺寸不匹配: %dx%d, %d bytes", cw, ch, len(rgba))
	}

	img := image.NewRGBA(image.Rect(0, 0, cw, ch))
	copy(img.Pix, rgba)
	var buf bytes.Buffer
	if err := png.Encode(&buf, img); err != nil {
		return nil, fmt.Errorf("gpubackend: PNG 编码失败: %w", err)
	}
	sum := sha256.Sum256(buf.Bytes())
	return &ReadbackCapture{
		W: cw, H: ch, XID: xid,
		PNG: buf.Bytes(), SHA256: hex.EncodeToString(sum[:]),
	}, nil
}

// ReadbackPNGToFile 抓真实窗口像素，写 PNG 到 path 并返回 sha256。
// path 为空时只回读不落盘（用于纯哈希断言）。
func (w *Window) ReadbackPNGToFile(path string) (sha string, cap *ReadbackCapture, err error) {
	cap, err = w.ReadbackPNG()
	if err != nil {
		return "", nil, err
	}
	sha = cap.SHA256
	if path == "" {
		return sha, cap, nil
	}
	if dir := filepath.Dir(path); dir != "" && dir != "." {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return "", nil, fmt.Errorf("gpubackend: 创建截图目录失败: %w", err)
		}
	}
	if err := os.WriteFile(path, cap.PNG, 0o644); err != nil {
		return "", nil, fmt.Errorf("gpubackend: 写截图失败: %w", err)
	}
	return sha, cap, nil
}

// WaitWindowReadable 轮询窗口直到能抓到真实像素（GPUI app 线程异步创建窗口）。
// 超时返回最后一次错误；不伪造像素。
func (w *Window) WaitWindowReadable(timeout time.Duration) (*ReadbackCapture, error) {
	if timeout <= 0 {
		timeout = 5 * time.Second
	}
	deadline := time.Now().Add(timeout)
	var lastErr error
	for {
		cap, err := w.ReadbackPNG()
		if err == nil {
			return cap, nil
		}
		lastErr = err
		if time.Now().After(deadline) {
			return nil, fmt.Errorf("gpubackend: 等待窗口可回读超时(%s): %w", timeout, lastErr)
		}
		time.Sleep(80 * time.Millisecond)
	}
}
