#include <stddef.h>

/*
 * GPUI 后端的事件回调签名是 (ctx, json)，Go 的 //export goGpuiEventBridge
 * 生成符号签名兼容，但 //export 文件 preamble 不能含函数定义/取址，这里放
 * 一个 C 跳板做纯转发（与 rust 后端 bridge.c 同手法）。
 */
typedef void (*gpui_event_cb)(void* ctx, const char* json);

extern void goGpuiEventBridge(void* ctx, char* json);

void gpui_event_trampoline(void* ctx, const char* json) {
    goGpuiEventBridge(ctx, (char*)json);
}
