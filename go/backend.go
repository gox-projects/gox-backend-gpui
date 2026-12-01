package gpubackend

import (
	"errors"
	"sync"

	gxapp "github.com/robertpanvip/gox-core/runtime/app"
)

// Backend 实现 gxapp.Backend 接口：GPUI（Zed 社区版 gpui-ce）渲染后端。
//
// 装配形态与 rustbackend 完全一致：
//
//	app := gxapp.Use(gpubackend.NewBackend())
//	app.Render(func() any { return ui.App() }, gxapp.WindowConfig{...})
//	app.Run()
//
// errBackendWindowNil：NewWindow 不会被拒的情况，防御性兜底。
var errBackendWindowNil = errors.New("gpubackend: 创建窗口失败")

type Backend struct{}

// 确保满足接入接口（gxapp.Backend）。
var _ gxapp.Backend = Backend{}

// Name 返回后端标识。
func (Backend) Name() string { return "gpui" }

// initOnce：进程级 Init 幂等保护。
var initOnce sync.Once

// InitBackend 实现可选生命周期钩子：预探测 C ABI。
func (Backend) InitBackend() error {
	var err error
	initOnce.Do(func() {
		if Version() == "" {
			err = errors.New("gpubackend: C ABI 探测失败（libgox_backend_gpui 缺失或符号不符）")
		}
	})
	return err
}

// ShutdownBackend 实现可选生命周期钩子：无进程级全局资源需显式释放。
func (Backend) ShutdownBackend() {}

// Describe 实现可选描述接口。
func (Backend) Describe() gxapp.BackendInfo {
	return gxapp.BackendInfo{
		Name:     "gpui",
		Version:  Version(),
		Protocol: "GRX3",
		Renderer: "gpui-ce 0.3 (Taffy + cosmic-text + wgpu)",
	}
}

// Capabilities 实现可选能力声明。Incremental=true（GRX3 全量 + GRX3D delta）。
// Transparent=false：GPUI v1 未接透明窗口；VSyncControl=false：GPUI 自管 present。
func (Backend) Capabilities() gxapp.Capabilities {
	return gxapp.Capabilities{
		Incremental: true,
	}
}

// NewWindow 为一扇窗口创建独立 Window 实例。
func (Backend) NewWindow(cfg gxapp.WindowConfig) (gxapp.Window, error) {
	w := NewWindow()
	if w == nil {
		return nil, errBackendWindowNil
	}
	return w, nil
}

// NewBackend 返回 gpubackend 的接入接口值（gx.use(Backend) 的注入点）。
func NewBackend() gxapp.Backend { return Backend{} }
