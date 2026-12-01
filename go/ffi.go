package gpubackend

/*
#cgo CFLAGS: -I${SRCDIR}/../target/release
// 链接本仓 Rust 侧的 cdylib（cargo build --release 产出 libgox_backend_gpui.so）。
// 路径约定：本包位于 gox-backend-gpui/go/，cdylib 在仓库根 target/release/。
#cgo linux LDFLAGS: -L${SRCDIR}/../target/release -lgox_backend_gpui -lpthread -ldl -lm
#cgo darwin LDFLAGS: -L${SRCDIR}/../target/release -lgox_backend_gpui -lpthread -lm
#include <stdlib.h>
#include <stdint.h>

// GPUI 后端的回调签名：(ctx, json)——与 rust 后端的 (json, ctx) 相反，
// 见 gox-backend-gpui/src/lib.rs gxgpui_window_create。
typedef void (*gpui_event_cb)(void* ctx, const char* json);

extern void*       gxgpui_window_create(const char* title, int w, int h, gpui_event_cb cb, void* ctx);
extern int         gxgpui_window_draw(void* handle, const uint8_t* buf, int len);
extern void        gxgpui_window_close(void* handle);
extern int         gxgpui_available(void);

// 定义在 bridge.c：C 跳板转发到 Go 导出的 goGpuiEventBridge。
extern void gpui_event_trampoline(void* ctx, const char* json);
*/
import "C"

import (
	"encoding/json"
	"unsafe"

	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
)

//export goGpuiEventBridge
func goGpuiEventBridge(ctx unsafe.Pointer, jsonPtr *C.char) {
	s := C.GoString(jsonPtr)
	var ev inputEvent
	if err := json.Unmarshal([]byte(s), &ev); err != nil {
		return
	}
	// 布局回流事件：不进业务 events 通道，直接发布到 scene 回流总线。
	if ev.Kind == "measured" {
		publishMeasuredWire(ev.Text)
		return
	}
	windowsMu.Lock()
	w := windows[uintptr(ctx)]
	windowsMu.Unlock()
	if w != nil {
		// 分级投递（评审 P1 同款）：可靠事件不丢、可合并事件保留最新，全部非阻塞。
		w.postEvent(ev)
	}
}

// publishMeasuredWire 解析 [[id, w, h], ...] 并发布到 scene 回流总线
// （GPUI 后端 v1 不回传 measured，保留以对齐协议消费口径）。
func publishMeasuredWire(text string) {
	var rows [][3]any
	if err := json.Unmarshal([]byte(text), &rows); err != nil {
		return
	}
	ms := make([]gxscene.Measured, 0, len(rows))
	for _, r := range rows {
		id, ok := r[0].(string)
		if !ok || id == "" {
			continue
		}
		w, wok := r[1].(float64)
		h, hok := r[2].(float64)
		if !wok || !hok {
			continue
		}
		ms = append(ms, gxscene.Measured{
			ID: gxscene.ParseNodeID(id),
			W:  w,
			H:  h,
		})
	}
	gxscene.PublishMeasured(ms)
}

// ---- C 调用的 Go 封装（window.go 只用这些，不直接 import "C"）----

func cAvailable() int {
	return int(C.gxgpui_available())
}

// cWindowCreate 创建 GPUI 窗口并注册事件回调（GPUI 事件循环在 crate 内部线程）。
func cWindowCreate(width, height int, title string, ctx uintptr) unsafe.Pointer {
	ct := C.CString(title)
	defer C.free(unsafe.Pointer(ct))
	return C.gxgpui_window_create(ct, C.int(width), C.int(height), C.gpui_event_cb(C.gpui_event_trampoline), unsafe.Pointer(ctx))
}

func cWindowDraw(handle unsafe.Pointer, buf []byte) int {
	if len(buf) == 0 {
		return 0
	}
	return int(C.gxgpui_window_draw(handle, (*C.uint8_t)(unsafe.Pointer(&buf[0])), C.int(len(buf))))
}

// cWindowClose 投递 Shutdown 并释放 crate 侧句柄引用。
func cWindowClose(handle unsafe.Pointer) {
	C.gxgpui_window_close(handle)
}
