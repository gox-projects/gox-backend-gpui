package gpubackend

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"sync"
	"time"
	"unsafe"

	gxapp "github.com/robertpanvip/gox-core/runtime/app"
	gxscene "github.com/robertpanvip/gox-core/runtime/scene"
	"github.com/robertpanvip/gox-core/runtime/scheduler"
)

// Window 实现 gxapp.Window / FramePresenter / HostedWindow / UIExecutor /
// Focuser / IdleWaker：GPUI 后端窗口。与 rustbackend.Window 同构，差异点：
//   - GPUI 拥有事件循环（crate 内线程），Go Host 只经 Poll 消费回调投递的事件，
//     无 gx_window_pump 式被动泵；
//   - 无 vsync/passthrough/debug_info/offscreen 能力（crate v1 未实现）；
//   - take_fullsync 不存在，镜像失步只能靠 Version 跳号检测 + 全量重发兜底。
type Window struct {
	dumpSeq int
	handle  unsafe.Pointer
	cfg     gxapp.WindowConfig

	regKey      uintptr // 全局注册表 key，Close 时注销
	hasBase     bool    // 是否已成功建立基线镜像树
	lastVersion uint64  // 最近一次成功 Present 的 Frame.Version（丢帧检测）
	grx3        bool    // GRX3 协议（NodeID u64 直传编码）
	events      chan inputEvent
	dispatcher  func(ev InputEvent)
	mu          sync.Mutex
	closed      bool

	// 事件分级（评审 P1 同款）：events 可靠通道；overflow 无界溢出缓冲；
	// mergeSlot 只保留最新可合并事件。
	overflow  []inputEvent
	mergeSlot *inputEvent

	// 生命周期：GPUI crate 侧 Shutdown 由 Close 投递。
	closeRequested bool

	// 统一帧时钟：Signal 更新合并成一帧，Host 主循环每轮 Poll 派发绘制。
	frameClock *scheduler.LoopClock
	wakeHook   func()

	// UIExecutor：Post 投递任务由 Poll 排空（GPUI 事件循环不可从 Go 侧驱动，
	// Poll 是唯一 UI 线程串行点）。
	postQ  []func()
	postCh chan struct{}

	// drawFn 仅供测试注入。
	drawFn func(data []byte) int
}

// reliable 报告事件是否必须可靠、有序交付（评审 P1）。
func (e inputEvent) reliable() bool {
	switch e.Kind {
	case "click", "focus", "ime_enabled", "ime_commit", "ime_preedit", "backspace",
		"keydown", "keyup", "key", "pointer_down", "pointer_up", "wheel":
		return true
	default:
		return false
	}
}

// postEvent 是 GPUI 回调线程与 Focus 之外的统一事件投递口。
func (w *Window) postEvent(ev inputEvent) {
	if ev.reliable() {
		select {
		case w.events <- ev:
		default:
			w.mu.Lock()
			w.overflow = append(w.overflow, ev)
			w.mu.Unlock()
		}
	} else {
		w.mu.Lock()
		cp := ev
		w.mergeSlot = &cp
		w.mu.Unlock()
	}
}

// drainPending 把 overflow 与 mergeSlot 搬运到 events 通道供 Poll 消费（非阻塞）。
func (w *Window) drainPending() {
	w.mu.Lock()
	ov := w.overflow
	w.overflow = nil
	var merged *inputEvent
	if w.mergeSlot != nil {
		merged = w.mergeSlot
		w.mergeSlot = nil
	}
	w.mu.Unlock()

	keep := -1
	for i := range ov {
		select {
		case w.events <- ov[i]:
		default:
			keep = i
		}
		if keep >= 0 {
			break
		}
	}
	mergedKept := false
	if merged != nil {
		select {
		case w.events <- *merged:
		default:
			mergedKept = true
		}
	}
	w.mu.Lock()
	if keep >= 0 {
		w.overflow = append(ov[keep:], w.overflow...)
	}
	if mergedKept && w.mergeSlot == nil {
		w.mergeSlot = merged
	}
	w.mu.Unlock()
}

// consumeEvents 非阻塞消费 events 通道，逐条派发给 dispatcher。
func (w *Window) consumeEvents() {
	for {
		var ev inputEvent
		select {
		case ev = <-w.events:
		default:
			return
		}
		w.mu.Lock()
		fn := w.dispatcher
		w.mu.Unlock()
		if fn != nil {
			fn(ev.toPublic())
		}
	}
}

// 编译期断言：Frame 契约 + 焦点能力 + Host 轮询驱动与唤醒注入。
var (
	_ gxapp.FramePresenter = (*Window)(nil)
	_ gxapp.Focuser        = (*Window)(nil)
	_ gxapp.HostedWindow   = (*Window)(nil)
	_ gxapp.IdleWaker      = (*Window)(nil)
)

// 全局注册表：C 回调的 ctx 是注册表 key（uintptr），避免把 Go 指针长期交给 C。
var (
	windows   = map[uintptr]*Window{}
	windowsMu sync.Mutex
	winSeq    uintptr = 1
)

// NewWindow 创建 GPUI 后端窗口。
func NewWindow() *Window {
	return &Window{
		events: make(chan inputEvent, 64),
		postCh: make(chan struct{}, 1),
		grx3:   true, // GPUI 后端 crate 支持 GRX1/GRX3 全量 + GRX2/GRX3D 增量
	}
}

// Open 实现 gxapp.Window：创建 GPUI 窗口（事件循环随 crate 线程启动）并注册事件回调。
func (w *Window) Open(cfg gxapp.WindowConfig) error {
	w.cfg = cfg
	windowsMu.Lock()
	key := winSeq
	winSeq++
	windows[key] = w
	windowsMu.Unlock()
	w.mu.Lock()
	w.regKey = key
	w.handle = cWindowCreate(cfg.Width, cfg.Height, cfg.Title, key)
	handle := w.handle
	w.mu.Unlock()
	if handle == nil {
		windowsMu.Lock()
		delete(windows, key)
		windowsMu.Unlock()
		return fmt.Errorf("gpubackend: gxgpui_window_create 失败（GPUI 初始化/显示器不可用）")
	}
	return nil
}

// BindApp 启用增量动作流（Render 之后调用）。
func (w *Window) BindApp(app *gxapp.App) {
	w.mu.Lock()
	w.hasBase = false
	w.lastVersion = 0
	w.mu.Unlock()
	if app != nil {
		app.EnableChanges()
	}
}

// Present 实现 gxapp.FramePresenter：首帧全量快照，后续 frame.Changes 发增量
// （GRX3D delta → GPUI 镜像 Entity patch → cx.notify）。镜像一致性契约与
// rustbackend 相同：draw 成功才推进基线；Version 跳号强制全量。
func (w *Window) Present(frame *gxapp.Frame) error {
	if w.handle == nil || frame == nil || frame.Root == nil {
		return nil
	}
	root := frame.Root
	w.mu.Lock()
	defer w.mu.Unlock()

	needFull := false
	if w.hasBase && frame.Version > 0 && frame.Version != w.lastVersion+1 {
		needFull = true
	}
	fullSync := frame.FullSync || needFull || !w.hasBase

	if w.hasBase && !fullSync && len(frame.Changes) == 0 {
		w.lastVersion = frame.Version
		return nil
	}

	var data []byte
	var err error
	if !fullSync && len(frame.Changes) > 0 {
		// GRX3D 优先（id u64 直传）；无法编码回退全量快照。
		var delta []byte
		var ok bool
		if w.grx3 {
			delta, ok = serializeDeltaV3(frame.Changes, root, uint32(w.cfg.Width), uint32(w.cfg.Height))
		} else {
			delta, ok = serializeDelta(frame.Changes, root, uint32(w.cfg.Width), uint32(w.cfg.Height))
		}
		if ok {
			data = delta
		}
	}
	if data == nil {
		if w.grx3 {
			data, err = serializeFrameBinV3(root, uint32(w.cfg.Width), uint32(w.cfg.Height))
		} else {
			data, err = serializeFrameBin(root, uint32(w.cfg.Width), uint32(w.cfg.Height))
		}
		if err != nil {
			return fmt.Errorf("gpubackend: serialize frame: %w", err)
		}
	}

	if p := os.Getenv("GX_DUMP_FRAME"); p != "" {
		w.dumpSeq++
		_ = os.WriteFile(fmt.Sprintf("%s-%04d.bin", p, w.dumpSeq), data, 0o644)
	}

	if rc := w.draw(data); rc != 0 {
		w.hasBase = false
		return fmt.Errorf("gpubackend: gxgpui_window_draw rc=%d", rc)
	}
	w.hasBase = true
	w.lastVersion = frame.Version
	return nil
}

// draw 是 cWindowDraw 的窄封装，为测试注入留钩子。
func (w *Window) draw(data []byte) int {
	if w.drawFn != nil {
		return w.drawFn(data)
	}
	return cWindowDraw(w.handle, data)
}

// Draw 实现 gxapp.Window 兼容路径：未走 Frame 契约时每帧全量快照。
func (w *Window) Draw(root *gxscene.Node) error {
	return w.Present(&gxapp.Frame{Root: root, FullSync: true})
}

// Run 实现 gxapp.Window：no-op——GPUI 事件循环自驱，Host 主循环经 Poll 驱动。
func (w *Window) Run() error { return nil }

// Poll 实现 gxapp.HostedWindow：GPUI 事件由 crate 线程回调投递，这里消费
// 已投递事件并派发。窗口被关闭（用户点关闭按钮 → GPUI Shutdown → 后续
// Host 调 Close）时 Host 通过 ShouldClose 判定退出。
func (w *Window) Poll() error {
	w.mu.Lock()
	handle := w.handle
	closed := w.closed
	w.mu.Unlock()
	if closed {
		return nil
	}
	if handle == nil {
		return fmt.Errorf("gpubackend: window not opened")
	}
	w.consumeEvents()
	w.drainPending()
	w.consumeEvents()
	// postQ 只能在这里排空（Poll 是唯一 UI 线程串行点）。
	w.drainPosts()
	w.pollFrameClock()
	return nil
}

// ShouldClose 实现 gxapp.HostedWindow：RequestClose/Close 后为 true。
func (w *Window) ShouldClose() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.closeRequested || w.closed
}

// SetDispatcher 注册事件分派器：把 GPUI 回传事件映射到场景树节点。
func (w *Window) SetDispatcher(fn func(ev InputEvent)) {
	w.mu.Lock()
	w.dispatcher = fn
	w.mu.Unlock()
}

// Post 实现 gxapp.UIExecutor：任务投递到 Poll 排空（GPUI 后端无自驱 Run 泵，
// Poll 是唯一 UI 串行点）。postCh 仅做非阻塞唤醒信号，postQ 无界不丢。
func (w *Window) Post(fn func()) error {
	if fn == nil {
		return fmt.Errorf("gpubackend: Post 回调不能为 nil")
	}
	w.mu.Lock()
	if w.postCh == nil {
		w.mu.Unlock()
		return fmt.Errorf("gpubackend: 窗口未初始化（须经 NewWindow 构造）")
	}
	if w.closed {
		w.mu.Unlock()
		return fmt.Errorf("gpubackend: 窗口已关闭，拒绝新任务")
	}
	w.postQ = append(w.postQ, fn)
	w.mu.Unlock()
	select {
	case w.postCh <- struct{}{}:
	default:
	}
	return nil
}

// drainPosts 执行当前排队的全部 Post 任务（FIFO），只在 Poll 调用。
func (w *Window) drainPosts() {
	for {
		w.mu.Lock()
		if len(w.postQ) == 0 {
			w.mu.Unlock()
			return
		}
		fns := w.postQ
		w.postQ = nil
		w.mu.Unlock()
		for _, fn := range fns {
			fn()
		}
	}
}

// Focus 实现 gxapp.Focuser：聚焦意图注入事件通道，走 focus 事件闭环。
func (w *Window) Focus(id gxscene.NodeID) {
	if w.events == nil {
		return
	}
	w.postEvent(inputEvent{Kind: "focus", NodeID: id.String()})
}

// InputEvent 是导出给业务的事件类型。
type InputEvent struct {
	Kind       string // "click" / "pointer_down" / "pointer_up" / "pointer_move" / "wheel" / "key" / "ime_preedit" / "ime_commit" / "focus" / "backspace" / "ime_enabled" / "scroll" / "submit" / "input" / "resize"
	NodeID     string
	Event      string  // click: 事件名；pointer: "left"；key: "down"/"repeat"
	Text       string  // ime 文本 / key: 键名（"Left"/"Home"/"a"…）
	X          float32 // 点击/指针坐标；wheel: 行增量
	Y          float32
	Mods       string  // 修饰键（key/pointer）：空串或 "ctrl+shift+alt+super" 的子串
	Value      string  // onInput/onChange 控件值
	ScrollTop  float32 // onScroll 垂直偏移
	ScrollLeft float32 // onScroll 水平偏移
	Width      float32 // onResize 视口宽
	Height     float32 // onResize 视口高

	DeltaX        float32 // onWheel 水平滚动量
	DeltaY        float32 // onWheel 垂直滚动量
	DeltaMode     int     // onWheel 单位：0=像素 1=行 2=页
	Code          string  // 键盘物理键码
	Repeat        bool    // 键盘长按重复
	Detail        int     // 鼠标连击计数
	Buttons       int     // 鼠标按键位掩码
	RelatedTarget string  // 焦点/移入移出相关目标 ID
	PointerID     int     // 指针 ID
	PointerType   string  // "mouse"/"pen"/"touch"
	Pressure      float32 // 指针压力 0..1
	IsPrimary     bool    // 是否主指针
	InputType     string  // beforeInput 输入类型
	Data          string  // beforeInput 插入文本
	Checked       bool    // change 选中态
	// TouchesJSON / ChangedTouchesJSON 为触点 JSON 数组，EventContext 解析成 []gxscene.TouchPoint。
	TouchesJSON        string
	ChangedTouchesJSON string

	// 全量事件扩展字段（对齐 gxscene.EventField*）。
	DataTransfer    string  // drag/drop 序列化数据
	AnimationName   string  // animation* 动画名
	PropertyName    string  // transition* 过渡属性名
	ElapsedTime     float32 // animation*/transition* 已运行秒数
	PseudoElement   string  // animation*/transition* 伪元素
	VisibilityState string  // visibilityChange 可见性状态
	Persisted       bool    // pageShow/pageHide bfcache 标记
	CurrentTime     float32 // 媒体当前时间
	Duration        float32 // 媒体总时长
	Volume          float32 // 媒体音量
	Muted           bool    // 媒体静音
	ClipboardData   string  // copy/cut/paste 剪贴板文本
	CompositionData string  // composition* 组合文本
}

// EventContext 把 Rust 回投的 InputEvent 转成统一合成事件上下文，供业务一行派发到
// 场景树（node.DispatchBubble(ev.Event, ctx)）。字段按 gxscene.EventField* 约定填入，
// 与 Skia/Web 端口径一致，业务 handler 只读 SyntheticEvent 即可跨后端复用。
func (ev InputEvent) EventContext(target *gxscene.Node) gxscene.EventContext {
	native := ev.Event
	if native == "" {
		// 兜底：click → onClick（首字母大写，NormalizeEventName 才会去 on 前缀）。
		k := ev.Kind
		if k == "" {
			k = "click"
		}
		native = "on" + strings.ToUpper(k[:1]) + k[1:]
	}
	se := gxscene.NewSyntheticEvent(native, target, ev)
	se.X, se.Y = float64(ev.X), float64(ev.Y)
	if ev.Kind == "key" {
		se.Key = ev.Text // key 类事件：Text 存键名；IME 类事件 Text 是输入文本，不填 Key
	}
	if ev.Value != "" {
		se.SetData(gxscene.EventFieldValue, ev.Value)
	}
	if ev.Kind == "scroll" || ev.Kind == "wheel" {
		se.SetData(gxscene.EventFieldScrollTop, float64(ev.ScrollTop))
		se.SetData(gxscene.EventFieldScrollLeft, float64(ev.ScrollLeft))
	}
	if ev.Kind == "resize" {
		se.SetData(gxscene.EventFieldWidth, float64(ev.Width))
		se.SetData(gxscene.EventFieldHeight, float64(ev.Height))
	}
	// 核心交互事件扩展字段（与 Skia/Web 同口径）。
	if ev.DeltaX != 0 || ev.DeltaY != 0 || ev.DeltaMode != 0 {
		se.SetData(gxscene.EventFieldDeltaX, float64(ev.DeltaX))
		se.SetData(gxscene.EventFieldDeltaY, float64(ev.DeltaY))
		se.SetData(gxscene.EventFieldDeltaMode, float64(ev.DeltaMode))
	}
	if ev.Code != "" {
		se.SetData(gxscene.EventFieldCode, ev.Code)
	}
	if ev.Repeat {
		se.SetData(gxscene.EventFieldRepeat, true)
	}
	if ev.Detail != 0 || ev.Buttons != 0 {
		se.SetData(gxscene.EventFieldDetail, float64(ev.Detail))
		se.SetData(gxscene.EventFieldButtons, float64(ev.Buttons))
	}
	if ev.RelatedTarget != "" {
		se.SetData(gxscene.EventFieldRelatedTarget, ev.RelatedTarget)
	}
	if ev.PointerID != 0 || ev.PointerType != "" || ev.Pressure != 0 || ev.IsPrimary {
		se.SetData(gxscene.EventFieldPointerID, float64(ev.PointerID))
		se.SetData(gxscene.EventFieldPointerType, ev.PointerType)
		se.SetData(gxscene.EventFieldPressure, float64(ev.Pressure))
		se.SetData(gxscene.EventFieldIsPrimary, ev.IsPrimary)
	}
	if ev.InputType != "" || ev.Data != "" {
		se.SetData(gxscene.EventFieldInputType, ev.InputType)
		se.SetData(gxscene.EventFieldInputData, ev.Data)
	}
	if gxscene.NormalizeEventName(native).Is(gxscene.EvChange) {
		se.SetData(gxscene.EventFieldChecked, ev.Checked)
	}
	if ev.TouchesJSON != "" || ev.ChangedTouchesJSON != "" {
		se.SetData(gxscene.EventFieldTouches, parseTouchPoints(ev.TouchesJSON))
		se.SetData(gxscene.EventFieldChangedTouches, parseTouchPoints(ev.ChangedTouchesJSON))
	}
	// 全量事件扩展字段（与 Skia/Web 同口径，只写有值的字段）。
	if ev.DataTransfer != "" {
		se.SetData(gxscene.EventFieldDataTransfer, ev.DataTransfer)
	}
	if ev.AnimationName != "" {
		se.SetData(gxscene.EventFieldAnimationName, ev.AnimationName)
	}
	if ev.PropertyName != "" {
		se.SetData(gxscene.EventFieldPropertyName, ev.PropertyName)
	}
	if ev.ElapsedTime != 0 {
		se.SetData(gxscene.EventFieldElapsedTime, float64(ev.ElapsedTime))
	}
	if ev.PseudoElement != "" {
		se.SetData(gxscene.EventFieldPseudoElement, ev.PseudoElement)
	}
	if ev.VisibilityState != "" {
		se.SetData(gxscene.EventFieldVisibilityState, ev.VisibilityState)
	}
	if ev.Persisted {
		se.SetData(gxscene.EventFieldPersisted, true)
	}
	if ev.CurrentTime != 0 {
		se.SetData(gxscene.EventFieldCurrentTime, float64(ev.CurrentTime))
	}
	if ev.Duration != 0 {
		se.SetData(gxscene.EventFieldDuration, float64(ev.Duration))
	}
	if ev.Volume != 0 {
		se.SetData(gxscene.EventFieldVolume, float64(ev.Volume))
	}
	if ev.Muted {
		se.SetData(gxscene.EventFieldMuted, true)
	}
	if ev.ClipboardData != "" {
		se.SetData(gxscene.EventFieldClipboardData, ev.ClipboardData)
	}
	if ev.CompositionData != "" {
		se.SetData(gxscene.EventFieldCompositionData, ev.CompositionData)
	}
	return gxscene.EventContext{Raw: ev, Synthetic: se}
}

type touchWire struct {
	ID       float64 `json:"id"`
	X        float64 `json:"x"`
	Y        float64 `json:"y"`
	PageX    float64 `json:"pageX"`
	PageY    float64 `json:"pageY"`
	RadiusX  float64 `json:"radiusX"`
	RadiusY  float64 `json:"radiusY"`
	Force    float64 `json:"force"`
	TargetID string  `json:"targetId"`
}

// parseTouchPoints 把触点 JSON 数组解析成统一结构；空串/坏 JSON 返回 nil（可选字段）。
func parseTouchPoints(s string) []gxscene.TouchPoint {
	if s == "" {
		return nil
	}
	var wire []touchWire
	if err := json.Unmarshal([]byte(s), &wire); err != nil {
		return nil
	}
	out := make([]gxscene.TouchPoint, 0, len(wire))
	for _, t := range wire {
		out = append(out, gxscene.TouchPoint{
			ID: t.ID, X: t.X, Y: t.Y, PageX: t.PageX, PageY: t.PageY,
			RadiusX: t.RadiusX, RadiusY: t.RadiusY, Force: t.Force, TargetID: t.TargetID,
		})
	}
	return out
}

// FrameClock 返回统一帧时钟（惰性创建）。
func (w *Window) FrameClock() scheduler.FrameClock {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.frameClock == nil {
		w.frameClock = scheduler.NewLoopClock(
			w.wakeHost,
			func() time.Duration { return time.Duration(time.Now().UnixNano()) },
		)
	}
	return w.frameClock
}

// SetWakeHook 实现 gxapp.IdleWaker：Host 注入主循环空闲打断函数。
func (w *Window) SetWakeHook(fn func()) {
	w.mu.Lock()
	w.wakeHook = fn
	w.mu.Unlock()
}

// wakeHost 优先走 Host 注入的 wakeHook；未注入时非阻塞提示（不等待）。
func (w *Window) wakeHost() {
	w.mu.Lock()
	hook := w.wakeHook
	w.mu.Unlock()
	if hook != nil {
		hook()
	}
}

// pollFrameClock 在 Poll 每轮调用：帧时钟 pending 则派发一次 OnFrame。
func (w *Window) pollFrameClock() {
	w.mu.Lock()
	clock := w.frameClock
	w.mu.Unlock()
	if clock != nil {
		clock.Poll()
	}
}

// DebugWindowSize 返回窗口创建配置尺寸（GPUI v1 无 debug_info 探针，
// resize 后的实际尺寸经 resize 事件由 Host 自行更新）。
func (w *Window) DebugWindowSize() (int, int) {
	cfg := w.Config()
	return cfg.Width, cfg.Height
}

// RequestClose 请求关闭窗口（下一次 Close 实际投递 Shutdown）。
func (w *Window) RequestClose() {
	w.mu.Lock()
	handle := w.handle
	closed := w.closed
	w.closeRequested = true
	w.mu.Unlock()
	if handle == nil || closed {
		return
	}
	cWindowClose(handle)
}

// Close 实现 gxapp.Window：投递 Shutdown 并注销回调注册表。
func (w *Window) Close() error {
	w.mu.Lock()
	if w.closed {
		w.mu.Unlock()
		return nil
	}
	w.closed = true
	handle := w.handle
	w.handle = nil
	key := w.regKey
	w.mu.Unlock()
	if handle != nil {
		cWindowClose(handle)
	}
	if key != 0 {
		windowsMu.Lock()
		delete(windows, key)
		windowsMu.Unlock()
	}
	return nil
}

// Config 返回窗口创建配置。
func (w *Window) Config() gxapp.WindowConfig { return w.cfg }

// Version 返回 C ABI 版本探测文本（gpui backend 无版本串，可用性即返回值）。
func Version() string {
	if cAvailable() == 1 {
		return "gxbackend-gpui 0.1.0 (binary protocol)"
	}
	return ""
}
