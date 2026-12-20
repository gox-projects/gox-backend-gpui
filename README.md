# gox-backend-gpui

用 [GPUI](https://gpui.rs/)（Zed 官方开源、crates.io `gpui` 0.3.0）实现的三种
GoX GPU 后端之一，与 gox-backend（wgpu）、skia 并列。

> **依赖来源**：本后端使用 **Zed 官方** 的 [`zed-industries/gpui`](https://github.com/zed-industries/gpui)，
> 全部走 crates.io，不再 vendor 社区版 GPUI-CE、也不打布局补丁。官方 gpui 0.3.0
> 用到 `str::trim_prefix` / `std::mem::DropGuard`（Rust 1.100 起稳定），故需
> **stable Rust ≥ 1.100**（见 `rust-toolchain.toml`）。

## 为什么增量模式很适合 GPUI

GoX 的后端协议：Go Host 维护权威场景树，向宿主进程投递 **GRX 二进制帧**
（全量 GRX1/GRX3，增量 delta），后端持有**镜像树**做 patch。这与 GPUI 的
保留模式天然对齐：

| GoX 侧 | GPUI 侧 |
|---|---|
| Host 场景树（权威） | Mirror Entity（镜像） |
| GRX delta 帧 patch 镜像树 | `apply_frame` 更新 Entity |
| 触发重绘 | `cx.notify()` |
| 逐帧全量重建布局/文本（wgpu 后端） | GPUI 自己 diff 元素树，只重算脏部分 |
| 自研 taffy 布局 + glyphon 文本 + gx_gpu 批渲染 | GPUI 内置 Taffy 布局 + cosmic-text 整形 + GPU 批渲染 |
| 自研 hit 测试 | `div().id(nid).on_click(...)`，命中交给 GPUI |

Go Host 侧**协议零改动**（C ABI + GRX 帧 + InputEvent JSON 回传）。

## 集成模型

GPUI 拥有事件循环（`Application::run`），不能像 wgpu 后端那样被动等 Host
驱动。因此：

```
Go Host ── gxgpui_window_draw(bytes) ──▶ futures channel
   ──▶ GPUI App 内 spawn 的 async 任务消费
   ──▶ Mirror Entity patch（apply_frame）
   ──▶ cx.notify() ──▶ GPUI diff 元素树并重绘脏部分
```

事件反向：GPUI 元素 `on_click` → C 回调（InputEvent JSON，字段与
gox-backend/rust 一致：kind / node_id / event / text / x / y / mods）。

## C ABI（`gxgpui_*`，与 gox-backend/rust 的 `gx_window_*` 平行）

| 函数 | 说明 |
|---|---|
| `gxgpui_available()` | 1/0（真实窗口需要显示器；离屏暂不支持） |
| `gxgpui_window_create(title, w, h, cb, ctx)` | 创建窗口并启动 GPUI 应用线程 |
| `gxgpui_window_draw(handle, buf, len)` | 投递一帧（拷贝进 channel） |
| `gxgpui_window_close(handle)` | 投递 Shutdown 并释放句柄 |

## v1 边界（诚实声明）

- **增量 delta 已支持（M2 完成）**：GRX2（字符串池 id）/ GRX3D（u64 直传）
  增量帧 patch 镜像树，动作语义与 gox-backend/rust 完全同源：SetAttr /
  SetText / SetHandle / InsertBefore / RemoveChild / MoveChild /
  ReplaceChildren；目标缺失的动作丢弃（Host 全量重发兜底），无基线时 delta
  报错回落全量。
- 渲染子集（已支持）：div 布局（flex 方向/宽高/背景/圆角/内边距/gap/
  对齐）+ 文本（字号/颜色/字重/行高）+ click 事件 + box-shadow（GPUI 原生
  高斯阴影，苹果主题卡片/浮层对齐 Web/Rust）+ border/border-color/
  border-width + opacity + position:absolute/inset（checkbox 勾、Switch 滑块）
  + **canvas 全协议对齐**（v1 `canvas-ops` 矢量绘制图标/SVG path + **v1 `clear`
    局部擦除** + **v2 `canvas-cmds` 位图命令流**：同源移植 tiny-skia 0.11 持久
    Pixmap 执行器，支持 clearRect/变换矩阵/globalAlpha/混合模式/增量游标，
    BGRA→RenderImage 渲染；含 clear 的 v1 自动转位图流真擦除）+ overflow
  （hidden/clip/scroll/visible）+ z-index（子元素按值稳定排序绘制，对齐
  rust 后端 paint.rs）+ **linear-gradient 背景**（官方 2 色标；多色标降级首尾）
  + **img 原语**（data URI 位图自解码，按 src 缓存，object-fit 对齐 rust）
  + **line-clamp / text-overflow:ellipsis**（官方原生，对齐 rust 截断语义）
  + **animation / transition 全引擎**（从 rust 后端 Animator 同源移植：cubic-bezier
    缓动 + 物理 spring 过冲 + animation-keyframes 逐属性插值 + blink 方波；
    每帧采样写回临时树，onTransitionStart/End、onAnimationStart/End 生命周期事件
    经 C ABI 回投 Go；ticker 仅在有动画时持续重绘，静止零开销）
  + **position:sticky**（滚动容器挂 ScrollHandle 追踪偏移，sticky 节点按滚动量
    施加 relative top 补偿实现吸附，对齐 rust clamp 算法；content_y=0 近似表头场景）
  + **滚动惯性 + 橡皮筋回弹**（从 rust 后端同源移植 `scroll_physics.rs`：FlingMotion
    指数衰减解析积分 + RubberBand 双曲线饱和 + ScrollFling 状态机，可打断、帧率无关；
    窗口级捕获滚轮 delta 注入物理引擎，ticker 每帧 tick 写回 ScrollHandle::set_offset，
    与 rust 后端逐值对拍）
  + **长按 / 轻扫手势**（同源移植 `gesture.rs`：驻留 ≥500ms 发 onLongPress、
    位移 ≥24px 按主轴发 onSwipe，含方向+位移，与 drag 互斥；元素级 down 记命中节点、
    ticker tick 判长按、up 发轻扫，经 C ABI 回投 Go）
  + **苹果风格滚动条**（同源移植 rust 后端 `scrollbar_geometry` + `scrollbar_target_alpha`：
    track 宽 8px、thumb 最小 32px、圆角半透明灰、贴容器右内侧 overlay 不占布局；
    用官方 `canvas` 从 ScrollHandle 读容器稳定坐标绘制，thumb 不随内容滚动；
    滚动后 1.2s 保持、1.2~1.7s 线性淡出、之后隐藏；Xvfb 真机像素 E2E 验证滚动前后
    灰像素 0→420。`scrollbar.rs` 4 个单测与 rust 逐值对齐）
- 平台限制（官方 gpui 0.3.0 API 硬约束，非本后端取舍）：
  - `transform`（scale/rotate/translate）：官方无元素级 transform API（仅 svg/path
    绘制带变换矩阵），普通 div 无法无损映射，暂不渲染；showcase 未依赖。
  - `letter-spacing`：官方 0.3.0 完全移除字间距字段，继承链照常解析但渲染层不应用。
  - `gradient-text` / `background-clip:text`：官方无文字渐变裁剪 API。
  - `sticky` 自然位置精确值：保留模式布局下无法读取元素未吸附的自然坐标，
    按 content_y=0（表头/工具栏位于滚动内容顶部）近似；中部 sticky 元素吸附
    时机可能提前，常见吸顶场景正确。
  - 橡皮筋越界**视觉**：GPUI 在 prepaint 阶段把 ScrollHandle offset 硬 clamp 到
    `[-scroll_max, 0]`，越界拉伸的显示位移被吃掉；物理引擎的 rubber-band 压缩与
    弹簧回弹计算逐值对齐 rust（数值回放/单测覆盖），但越界"拉伸形变"这一视觉
    细节无法在保留模式下呈现，界内惯性滑行与回弹到界内完全正常。
  - 多窗口：官方支持但需独立工程，暂未接。
- **文本/IME 输入（已支持）**：预制 Input 的点击聚焦 + 键盘/IME 文本输入
  经 GPUI 原生 `InputHandler`（根 view 常驻 focus_handle，paint 期注册
  `handle_input`）回传——ASCII 走 key 事件字符透传，中文等 IME 上屏走
  `ime_commit`（UTF-8 原文），组合中文本走 `ime_preedit`。Go 侧 dispatcher
  按 focusToken 写入焦点输入框，`TestInputCharCJK` + Xvfb 真机验证中文按
  rune 正确拼接显示。
- **窗口事件（M2）**：resize（kind=resize/event=onResize，width/height 承载
  新视口）、pointer_move、key（key 名 winit Debug 风格 + mods
  ctrl+shift+alt+super，phase down/repeat）、ime_commit/ime_preedit（text 为
  UTF-8 文本）——事件 JSON 协议与 gox-backend/rust 完全一致，Go 翻译层零
  改动。hover 伪状态由 GPUI 内部处理，不回传。
- 单窗口。多窗口是后续任务。

## 构建

```bash
cargo test        # 纯逻辑单测（GRX 解析/镜像树/事件 JSON 协议）
cargo build       # cdylib（target/release/libgox_backend_gpui.so）
```

## Go 侧接入（同仓 `go/` 模块）

Go 封装（FFI + `app.Backend` 完整实现）在本仓 `go/` 目录，独立 Go module
`github.com/gox-projects/gox-backend-gpui/go`——与 gox-backend 的
`rust/go`（`github.com/gox-projects/gox-backend/rust/go`）完全对称。**示例仓库
不需要自带任何 FFI 代码，直接 use 本后端即可**：

```go
import gpb "github.com/gox-projects/gox-backend-gpui/go"

app := app.Use(gpb.NewBackend())
app.Render(func() any { return ui.App() }, app.WindowConfig{...})
app.Run()
```

go.mod 里 replace 到本仓 `go/` 目录即可（见 gox-sample-gpui）。构建顺序：

```bash
scripts/build-cdylib.sh                          # 先构建 Rust cdylib
cd go && LD_LIBRARY_PATH=../target/release go test ./...   # go/ 模块单测（Present 契约等，cgo 链接 cdylib）
```

运行宿主程序时：`LD_LIBRARY_PATH=<本仓>/target/release ./your-app`。


Linux 平台特性：`x11` + `wayland` + `font-kit`（见 Cargo.toml）。
