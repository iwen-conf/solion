// Package solion provides zero-CGO purego bindings to the Solion embedded display,
// diff-present compositor, 60 Hz pacer, and Linux evdev input engine for Mygo and Go apps.
package solion

import (
	"encoding/binary"
	"errors"
	"fmt"
	"image"
	"os"
	"path/filepath"
	"runtime"
	"sync"
	"time"
	"unsafe"

	"github.com/ebitengine/purego"
)

// Backend selects the physical or headless display surface.
type Backend uint32

const (
	// BackendAuto probes Disp2 -> DRM/KMS -> fbdev automatically.
	BackendAuto Backend = 0
	// BackendDisp2 uses Allwinner Sunxi Disp2 (/dev/disp) + ION / dma-heap.
	BackendDisp2 Backend = 1
	// BackendDRM uses Linux 5.x DRM/KMS dumb buffers.
	BackendDRM Backend = 2
	// BackendFBDev uses /dev/fb0 fallback (disabled when /dev/disp exists).
	BackendFBDev Backend = 3
	// BackendHeadless renders into an in-memory double buffer for tests/CI.
	BackendHeadless Backend = 4
)

// PresentMode selects zero-copy DMA-BUF delta sync or shadow diff uploads.
type PresentMode uint32

const (
	// PresentDirectDmaBuf writes directly into double-buffered DMA-BUF with delta sync.
	PresentDirectDmaBuf PresentMode = 0
	// PresentShadowDirty diffs a shadow buffer before writing only changed spans.
	PresentShadowDirty PresentMode = 1
)

// EventKind identifies a Solion input event emitted from evdev.
type EventKind uint8

const (
	// EventPointerMoved reports cursor or finger movement.
	EventPointerMoved EventKind = 1
	// EventPointerPressed reports button or finger press.
	EventPointerPressed EventKind = 2
	// EventPointerReleased reports button or finger release.
	EventPointerReleased EventKind = 3
	// EventPointerExited reports finger lift or disconnect exit.
	EventPointerExited EventKind = 4
	// EventPointerScrolled reports mouse wheel or two-finger pan scroll.
	EventPointerScrolled EventKind = 5
	// EventKeyPressed reports key down.
	EventKeyPressed EventKind = 6
	// EventKeyRepeated reports key repeat.
	EventKeyRepeated EventKind = 7
	// EventKeyReleased reports key up.
	EventKeyReleased EventKind = 8
)

// EventSource identifies the physical input device class.
type EventSource uint8

const (
	// SourceTouch comes from MT-B, MT-A (gt9xx), or single-touch evdev screens.
	SourceTouch EventSource = 0
	// SourceMouse comes from relative pointer devices.
	SourceMouse EventSource = 1
	// SourceKeyboard comes from GPIO/USB keypad or keyboard devices.
	SourceKeyboard EventSource = 2
)

// TouchPhase encodes synthetic test touch packets.
type TouchPhase uint8

const (
	// TouchDown presses slot 0 at (x, y).
	TouchDown TouchPhase = 1
	// TouchMove drags slot 0 to (x, y).
	TouchMove TouchPhase = 2
	// TouchUp lifts slot 0.
	TouchUp TouchPhase = 3
)

// VsyncMode selects hardware VSync synchronization behavior.
type VsyncMode uint8

const (
	// VsyncAuto enables hardware VSync only during active motion/animation.
	VsyncAuto VsyncMode = 0
	// VsyncOn keeps hardware VSync enabled whenever supported.
	VsyncOn VsyncMode = 1
	// VsyncOff disables hardware VSync waiting.
	VsyncOff VsyncMode = 2
)

// Config configures a Solion Engine instance.
type Config struct {
	Backend       Backend
	PresentMode   PresentMode
	VsyncMode     VsyncMode
	RotationDeg   uint32
	TargetFPS     uint32
	Width         uint32
	Height        uint32
	ShowCursor    bool
	SwapXY        bool
	InvertX       bool
	InvertY       bool
	RequireNative bool
}

// InputEvent matches the Rust #[repr(C)] SolionCInputEvent layout.
type InputEvent struct {
	Kind     EventKind
	Button   uint8
	Source   EventSource
	Reserved uint8
	Code     uint32
	X        float32
	Y        float32
	DX       float32
	DY       float32
}

// Telemetry matches the Rust #[repr(C)] SolionCTelemetry layout (ABI v2).
type Telemetry struct {
	FrameIndex    uint64
	RenderUs      uint64
	PresentUs     uint64
	DirtyBytes    uint64
	VsyncWaitUs   uint64
	DmaSyncErrors uint64
	DirtyRects    uint32
	Presented     uint8
	Mode          uint8
	Reserved      uint16
}

// cConfig matches the Rust #[repr(C)] SolionCConfig layout (ABI v2).
type cConfig struct {
	Backend     uint32
	PresentMode uint32
	RotationDeg uint32
	TargetFPS   uint32
	Width       uint32
	Height      uint32
	ShowCursor  uint8
	SwapXY      uint8
	InvertX     uint8
	InvertY     uint8
	VsyncMode   uint8
	Reserved    [3]uint8
}

// cRect matches the Rust #[repr(C)] SolionCRect layout.
type cRect struct {
	X, Y, Width, Height uint32
}

type nativeSyms struct {
	abiVersion           func() uint32
	open                 func(cfg uintptr) uintptr
	close                func(h uintptr)
	dimensions           func(h, outW, outH, outStride uintptr) int32
	backendName          func(h uintptr) *byte
	wake                 func(h uintptr) int32
	requestQuit          func(h uintptr) int32
	pollEvents           func(h, outEvents uintptr, cap uintptr) int32
	waitAndPoll          func(h uintptr, nextTimerNs int64, outEvents uintptr, cap uintptr) int32
	presentRGBA          func(h, rgba uintptr, rgbaLen, stride uintptr, w, ht uint32, dmg uintptr, dmgLen uintptr, outTel uintptr) int32
	presentBGRA          func(h, bgra uintptr, bgraLen, stride uintptr, w, ht uint32, dmg uintptr, dmgLen uintptr, outTel uintptr) int32
	frontCopy            func(h, outARGB uintptr, capPx uintptr) int32
	flipCount            func(h uintptr) uint64
	writeStatsJSON       func(h, pathPtr, pathLen uintptr) int32
	captureFrontPPM      func(h, pathPtr, pathLen uintptr) int32
	pipeCreate           func(h uintptr) uintptr
	pipeDestroy          func(p uintptr)
	pipePublish          func(p, dataPtr, dataLen uintptr, dedup uint8) int32
	pipePublishDebounced func(p, dataPtr, dataLen uintptr, minIntervalMs uint32) int32
	pipeSetActive        func(p uintptr, active uint8)
	pipePoll             func(p, outPtr, cap uintptr) int32
	injectTouch          func(h uintptr, phase uint8, rawX, rawY int32) int32
	lastError            func(outBuf uintptr, cap uintptr) uintptr
}

var (
	loadOnce   sync.Once
	loadedSyms *nativeSyms
	loadErr    error
)

// libFileName 返回当前平台动态库文件名
// 请求体
// 无
// 响应体
// 动态库文件名
func libFileName() string {
	switch runtime.GOOS {
	case "darwin":
		return "libsolion.dylib"
	case "windows":
		return "solion.dll"
	default:
		return "libsolion.so"
	}
}

// candidateLibPaths 按优先级列出 libsolion 搜索路径
// 请求体
// 无
// 响应体
// 候选绝对或相对路径切片
func candidateLibPaths() []string {
	var out []string
	for _, env := range []string{"MYGO_NATIVE_SOLION", "SOLION_LIB_PATH"} {
		if p := os.Getenv(env); p != "" {
			out = append(out, p)
		}
	}
	name := libFileName()
	if exe, err := os.Executable(); err == nil {
		dir := filepath.Dir(exe)
		out = append(out, filepath.Join(dir, name))
		if runtime.GOOS == "darwin" {
			out = append(out, filepath.Join(dir, "..", "Resources", name))
			out = append(out, filepath.Join(dir, "..", "Frameworks", name))
		}
	}
	plat := runtime.GOOS + "-" + runtime.GOARCH
	if wd, err := os.Getwd(); err == nil {
		for d := wd; ; {
			out = append(out,
				filepath.Join(d, ".mygo", "native", plat, name),
				filepath.Join(d, "target", "release", name),
				filepath.Join(d, "target", "debug", name),
			)
			parent := filepath.Dir(d)
			if parent == d {
				break
			}
			d = parent
		}
	}
	return out
}

// symAddr 查找动态库符号地址
// 请求体
// handle 动态库句柄，name C 符号名
// 响应体
// 符号地址与错误
func symAddr(handle uintptr, name string) (uintptr, error) {
	addr, err := purego.Dlsym(handle, name)
	if err != nil {
		return 0, fmt.Errorf("solion: missing symbol %s: %w", name, err)
	}
	return addr, nil
}

// loadNative 惰性加载 libsolion 并绑定所有 C-ABI 函数
// 请求体
// 无
// 响应体
// 绑定符号表与加载错误
func loadNative() (*nativeSyms, error) {
	loadOnce.Do(func() {
		var opened uintptr
		var lastErr error
		for _, p := range candidateLibPaths() {
			info, err := os.Stat(p)
			if err != nil || !info.Mode().IsRegular() {
				continue
			}
			h, err := purego.Dlopen(p, purego.RTLD_NOW|purego.RTLD_LOCAL)
			if err == nil {
				opened = h
				break
			}
			lastErr = err
		}
		if opened == 0 {
			if lastErr != nil {
				loadErr = fmt.Errorf("solion: failed to dlopen %s: %w", libFileName(), lastErr)
			} else {
				loadErr = fmt.Errorf("solion: %s not found", libFileName())
			}
			return
		}
		s := &nativeSyms{}
		lookup := func(name string) (uintptr, error) {
			return symAddr(opened, name)
		}
		var err error
		var addr uintptr
		if addr, err = lookup("solion_abi_version"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.abiVersion, addr)
		if addr, err = lookup("solion_open"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.open, addr)
		if addr, err = lookup("solion_close"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.close, addr)
		if addr, err = lookup("solion_dimensions"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.dimensions, addr)
		if addr, err = lookup("solion_backend_name"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.backendName, addr)
		if addr, err = lookup("solion_wake"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.wake, addr)
		if addr, err = lookup("solion_request_quit"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.requestQuit, addr)
		if addr, err = lookup("solion_poll_events"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.pollEvents, addr)
		if addr, err = lookup("solion_wait_and_poll"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.waitAndPoll, addr)
		if addr, err = lookup("solion_present_rgba"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.presentRGBA, addr)
		if addr, err = lookup("solion_present_bgra"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.presentBGRA, addr)
		if addr, err = lookup("solion_front_pixels_copy"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.frontCopy, addr)
		if addr, err = lookup("solion_flip_count"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.flipCount, addr)
		if addr, err = lookup("solion_write_stats_json"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.writeStatsJSON, addr)
		if addr, err = lookup("solion_capture_front_ppm"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.captureFrontPPM, addr)
		if addr, err = lookup("solion_pipe_create"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.pipeCreate, addr)
		if addr, err = lookup("solion_pipe_destroy"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.pipeDestroy, addr)
		if addr, err = lookup("solion_pipe_publish"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.pipePublish, addr)
		if addr, err = lookup("solion_pipe_publish_debounced"); err == nil {
			purego.RegisterFunc(&s.pipePublishDebounced, addr)
		}
		if addr, err = lookup("solion_pipe_set_active"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.pipeSetActive, addr)
		if addr, err = lookup("solion_pipe_poll"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.pipePoll, addr)
		if addr, err = lookup("solion_inject_touch_test"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.injectTouch, addr)
		if addr, err = lookup("solion_last_error"); err != nil {
			loadErr = err
			return
		}
		purego.RegisterFunc(&s.lastError, addr)
		if v := s.abiVersion(); v != 2 {
			loadErr = fmt.Errorf("solion: ABI version mismatch got=%d want=2", v)
			return
		}
		loadedSyms = s
	})
	return loadedSyms, loadErr
}

// readCString 复制 NUL 结尾的 C 字符串
// 请求体
// p C 字符串首字节指针
// 响应体
// Go 字符串
func readCString(p *byte) string {
	if p == nil {
		return ""
	}
	base := unsafe.Pointer(p)
	n := 0
	for *(*byte)(unsafe.Add(base, n)) != 0 && n < 256 {
		n++
	}
	return string(unsafe.Slice((*byte)(base), n))
}

// lastNativeError 读取 Rust 线程局部错误文本
// 请求体
// syms 原生符号表
// 响应体
// 错误描述
func lastNativeError(syms *nativeSyms) string {
	var buf [512]byte
	n := syms.lastError(uintptr(unsafe.Pointer(&buf[0])), uintptr(len(buf)))
	if n == 0 {
		return "unknown solion error"
	}
	return string(buf[:n])
}

// boolU8 将 bool 转为 C uint8_t
// 请求体
// v 布尔值
// 响应体
// 1 或 0
func boolU8(v bool) uint8 {
	if v {
		return 1
	}
	return 0
}

type softHeadless struct {
	w, h   int
	front  []uint32
	flips  uint64
	frames uint64
	quit   bool
	mu     sync.Mutex
	evs    []InputEvent
	wakeCh chan struct{}
	down   bool
	rotDeg uint32
}

// Engine wraps either the zero-CGO native Solion library or a pure-Go headless fallback
// (when BackendHeadless is requested on hosts without a prebuilt libsolion binary).
type Engine struct {
	syms    *nativeSyms
	handle  uintptr
	w, h    int
	stride  int
	backend string
	soft    *softHeadless
}

// Open 创建并打开 Solion 显示与输入引擎
// 请求体
// cfg 显示、旋转、刷新率与输入配置
// 响应体
// 打开的引擎实例或错误
func Open(cfg Config) (*Engine, error) {
	if cfg.TargetFPS == 0 {
		cfg.TargetFPS = 60
	}
	requireNative := cfg.RequireNative || os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	syms, err := loadNative()
	if err == nil {
		cc := cConfig{
			Backend:     uint32(cfg.Backend),
			PresentMode: uint32(cfg.PresentMode),
			RotationDeg: cfg.RotationDeg,
			TargetFPS:   cfg.TargetFPS,
			Width:       cfg.Width,
			Height:      cfg.Height,
			ShowCursor:  boolU8(cfg.ShowCursor),
			SwapXY:      boolU8(cfg.SwapXY),
			InvertX:     boolU8(cfg.InvertX),
			InvertY:     boolU8(cfg.InvertY),
			VsyncMode:   uint8(cfg.VsyncMode),
		}
		h := syms.open(uintptr(unsafe.Pointer(&cc)))
		if h == 0 {
			return nil, fmt.Errorf("solion: open failed: %s", lastNativeError(syms))
		}
		var w, ht, st uint32
		syms.dimensions(h, uintptr(unsafe.Pointer(&w)), uintptr(unsafe.Pointer(&ht)), uintptr(unsafe.Pointer(&st)))
		return &Engine{
			syms:    syms,
			handle:  h,
			w:       int(w),
			h:       int(ht),
			stride:  int(st),
			backend: readCString(syms.backendName(h)),
		}, nil
	}
	if cfg.Backend != BackendHeadless || requireNative {
		return nil, err
	}
	w, h := int(cfg.Width), int(cfg.Height)
	if w <= 0 {
		w = 1024
	}
	if h <= 0 {
		h = 600
	}
	return &Engine{
		w:       w,
		h:       h,
		stride:  w,
		backend: "headless-go",
		soft: &softHeadless{
			w:      w,
			h:      h,
			front:  make([]uint32, w*h),
			wakeCh: make(chan struct{}, 1),
			rotDeg: cfg.RotationDeg,
		},
	}, nil
}

// Close 释放引擎及其底层显示/输入句柄
// 请求体
// 无
// 响应体
// 关闭错误，成功为 nil
func (e *Engine) Close() error {
	if e == nil {
		return nil
	}
	if e.handle != 0 && e.syms != nil {
		e.syms.close(e.handle)
		e.handle = 0
	}
	return nil
}

// Size 返回当前显示表面的宽高与行步长（像素）
// 请求体
// 无
// 响应体
// 宽、高与 stride 像素数
func (e *Engine) Size() (w, h, stride int) {
	return e.w, e.h, e.stride
}

// BackendName 返回当前激活的后端名称
// 请求体
// 无
// 响应体
// 后端字符串（disp2/drm/fbdev/headless/headless-go）
func (e *Engine) BackendName() string {
	return e.backend
}

// UsingNative 报告是否走 Rust 原生 libsolion 动态库
// 请求体
// 无
// 响应体
// true 表示原生库，false 表示纯 Go 无头回退
func (e *Engine) UsingNative() bool {
	return e.handle != 0
}

// Wake 唤醒阻塞在 WaitAndPoll 中的事件循环
// 请求体
// 无
// 响应体
// 错误信息，成功为 nil
func (e *Engine) Wake() error {
	if e.soft != nil {
		select {
		case e.soft.wakeCh <- struct{}{}:
		default:
		}
		return nil
	}
	if e.syms.wake(e.handle) != 0 {
		return errors.New(lastNativeError(e.syms))
	}
	return nil
}

// RequestQuit 请求退出并唤醒事件循环
// 请求体
// 无
// 响应体
// 错误信息，成功为 nil
func (e *Engine) RequestQuit() error {
	if e.soft != nil {
		e.soft.mu.Lock()
		e.soft.quit = true
		e.soft.mu.Unlock()
		return e.Wake()
	}
	if e.syms.requestQuit(e.handle) != 0 {
		return errors.New(lastNativeError(e.syms))
	}
	return nil
}

// PollEvents 非阻塞读取待处理输入事件
// 请求体
// buf 调用方复用的事件切片
// 响应体
// 填充后的事件切片与错误
func (e *Engine) PollEvents(buf []InputEvent) ([]InputEvent, error) {
	if len(buf) == 0 {
		buf = make([]InputEvent, 32)
	}
	if e.soft != nil {
		e.soft.mu.Lock()
		n := copy(buf, e.soft.evs)
		e.soft.evs = e.soft.evs[:0]
		e.soft.mu.Unlock()
		return buf[:n], nil
	}
	n := e.syms.pollEvents(e.handle, uintptr(unsafe.Pointer(&buf[0])), uintptr(len(buf)))
	if n < 0 {
		return nil, errors.New(lastNativeError(e.syms))
	}
	return buf[:n], nil
}

// WaitAndPoll 休眠等待输入、唤醒或定时器到期后读取事件
// 请求体
// nextTimer 距下次定时器的时长，hasTimer 是否启用超时，buf 复用事件缓冲
// 响应体
// 填充后的事件切片与错误
func (e *Engine) WaitAndPoll(nextTimer time.Duration, hasTimer bool, buf []InputEvent) ([]InputEvent, error) {
	if len(buf) == 0 {
		buf = make([]InputEvent, 32)
	}
	if e.soft != nil {
		if hasTimer {
			if nextTimer <= 0 {
				return e.PollEvents(buf)
			}
			t := time.NewTimer(nextTimer)
			defer t.Stop()
			select {
			case <-e.soft.wakeCh:
			case <-t.C:
			}
		} else {
			<-e.soft.wakeCh
		}
		return e.PollEvents(buf)
	}
	var ns int64 = -1
	if hasTimer {
		if nextTimer < 0 {
			ns = 0
		} else {
			ns = nextTimer.Nanoseconds()
		}
	}
	n := e.syms.waitAndPoll(e.handle, ns, uintptr(unsafe.Pointer(&buf[0])), uintptr(len(buf)))
	if n < 0 {
		return nil, errors.New(lastNativeError(e.syms))
	}
	return buf[:n], nil
}

// buildCRects 将 Go image.Rectangle 切片转为 C 矩形切片
// 请求体
// damage 脏矩形切片
// 响应体
// 转换后的 cRect 切片
func buildCRects(damage []image.Rectangle) []cRect {
	if len(damage) == 0 {
		return nil
	}
	out := make([]cRect, 0, len(damage))
	for _, r := range damage {
		if r.Dx() <= 0 || r.Dy() <= 0 || r.Min.X < 0 || r.Min.Y < 0 {
			continue
		}
		out = append(out, cRect{
			X:      uint32(r.Min.X),
			Y:      uint32(r.Min.Y),
			Width:  uint32(r.Dx()),
			Height: uint32(r.Dy()),
		})
	}
	return out
}

// presentPacked 统一提交 RGBA 或 BGRA 像素帧
// 请求体
// pix 像素字节，stride 行字节数，w/h 尺寸，damage 可选脏区，isRGBA 格式标志
// 响应体
// 帧遥测数据与错误
func (e *Engine) presentPacked(pix []byte, stride, w, h int, damage []image.Rectangle, isRGBA bool) (Telemetry, error) {
	if len(pix) == 0 || w <= 0 || h <= 0 || stride < w*4 {
		return Telemetry{}, errors.New("solion: invalid pixel buffer dimensions")
	}
	if e.soft != nil {
		return e.softPresent(pix, stride, w, h, damage, isRGBA), nil
	}
	rects := buildCRects(damage)
	var dmgPtr uintptr
	if len(rects) > 0 {
		dmgPtr = uintptr(unsafe.Pointer(&rects[0]))
	}
	var tel Telemetry
	var rc int32
	if isRGBA {
		rc = e.syms.presentRGBA(
			e.handle,
			uintptr(unsafe.Pointer(&pix[0])), uintptr(len(pix)),
			uintptr(stride), uint32(w), uint32(h),
			dmgPtr, uintptr(len(rects)),
			uintptr(unsafe.Pointer(&tel)),
		)
	} else {
		rc = e.syms.presentBGRA(
			e.handle,
			uintptr(unsafe.Pointer(&pix[0])), uintptr(len(pix)),
			uintptr(stride), uint32(w), uint32(h),
			dmgPtr, uintptr(len(rects)),
			uintptr(unsafe.Pointer(&tel)),
		)
	}
	if rc != 0 {
		return Telemetry{}, errors.New(lastNativeError(e.syms))
	}
	return tel, nil
}

// softPresent 在无预编译动态库时提供纯 Go 差分提交（仅限无头测试回退）
// 请求体
// pix 像素字节，stride 行字节数，w/h 尺寸，damage 脏区，isRGBA 格式标志
// 响应体
// 帧遥测数据
func (e *Engine) softPresent(pix []byte, stride, w, h int, damage []image.Rectangle, isRGBA bool) Telemetry {
	start := time.Now()
	s := e.soft
	s.frames++
	cw, ch := min(w, s.w), min(h, s.h)
	rects := damage
	if len(rects) == 0 {
		rects = []image.Rectangle{image.Rect(0, 0, cw, ch)}
	}
	dirtyBytes := uint64(0)
	dirtyRects := uint32(0)
	for _, r := range rects {
		x0, y0 := max(0, r.Min.X), max(0, r.Min.Y)
		x1, y1 := min(cw, r.Max.X), min(ch, r.Max.Y)
		if x0 >= x1 || y0 >= y1 {
			continue
		}
		changed := false
		for y := y0; y < y1; y++ {
			so := y*stride + x0*4
			do := y*s.w + x0
			rowLen := (x1 - x0) * 4
			if so+rowLen > len(pix) || do+(x1-x0) > len(s.front) {
				continue
			}
			for x := 0; x < x1-x0; x++ {
				off := so + x*4
				raw := binary.LittleEndian.Uint32(pix[off : off+4])
				var argb uint32
				if isRGBA {
					argb = 0xff000000 | (raw & 0x0000ff00) | ((raw & 0x00ff0000) >> 16) | ((raw & 0x000000ff) << 16)
				} else {
					argb = raw | 0xff000000
				}
				if s.front[do+x] != argb {
					s.front[do+x] = argb
					dirtyBytes += 4
					changed = true
				}
			}
		}
		if changed {
			dirtyRects++
		}
	}
	presented := uint8(0)
	if dirtyBytes > 0 {
		s.flips++
		presented = 1
	}
	return Telemetry{
		FrameIndex: s.frames,
		PresentUs:  uint64(time.Since(start).Microseconds()),
		DirtyBytes: dirtyBytes,
		DirtyRects: dirtyRects,
		Presented:  presented,
		Mode:       1,
	}
}

// PresentRGBA 差分提交 RGBA 像素帧（匹配 Mygo *image.RGBA）
// 请求体
// pix RGBA 字节数组，stride 行字节数，w/h 尺寸，damage 可选脏区
// 响应体
// 帧遥测数据与错误
func (e *Engine) PresentRGBA(pix []byte, stride, w, h int, damage []image.Rectangle) (Telemetry, error) {
	return e.presentPacked(pix, stride, w, h, damage, true)
}

// PresentBGRA 差分提交预乘 BGRA 像素帧（匹配 Mygo raster.Image / DamageSurface）
// 请求体
// pix BGRA 字节数组，stride 行字节数，w/h 尺寸，damage 可选脏区
// 响应体
// 帧遥测数据与错误
func (e *Engine) PresentBGRA(pix []byte, stride, w, h int, damage []image.Rectangle) (Telemetry, error) {
	return e.presentPacked(pix, stride, w, h, damage, false)
}

// PresentImage 差分提交 Go *image.RGBA 帧
// 请求体
// img RGBA 图像指针
// 响应体
// 帧遥测数据与错误
func (e *Engine) PresentImage(img *image.RGBA) (Telemetry, error) {
	if img == nil {
		return Telemetry{}, nil
	}
	return e.PresentRGBA(img.Pix, img.Stride, img.Rect.Dx(), img.Rect.Dy(), nil)
}

// PresentImageDamage 仅在指定脏矩形内差分提交 Go *image.RGBA 帧
// 请求体
// img RGBA 图像指针，damage 脏区切片
// 响应体
// 帧遥测数据与错误
func (e *Engine) PresentImageDamage(img *image.RGBA, damage []image.Rectangle) (Telemetry, error) {
	if img == nil {
		return Telemetry{}, nil
	}
	return e.PresentRGBA(img.Pix, img.Stride, img.Rect.Dx(), img.Rect.Dy(), damage)
}

// PresentPixels 实现 Mygo platform.Surface 接口的整帧 BGRA 提交
// 请求体
// pix BGRA 像素切片，stride 行字节数，width/height 尺寸
// 响应体
// 无
func (e *Engine) PresentPixels(pix []byte, stride, width, height int) {
	_, _ = e.PresentBGRA(pix, stride, width, height, nil)
}

// PresentDamage 实现 Mygo platform.DamageSurface 接口的脏区 BGRA 提交
// 请求体
// pix BGRA 像素切片，stride 行字节数，width/height 尺寸，damage 脏矩形切片
// 响应体
// 无
func (e *Engine) PresentDamage(pix []byte, stride, width, height int, damage []image.Rectangle) {
	_, _ = e.PresentBGRA(pix, stride, width, height, damage)
}

// FrontPixels 读取当前前缓冲 ARGB8888 像素拷贝
// 请求体
// 无
// 响应体
// ARGB8888 像素切片与错误
func (e *Engine) FrontPixels() ([]uint32, error) {
	out := make([]uint32, e.w*e.h)
	if e.soft != nil {
		copy(out, e.soft.front)
		return out, nil
	}
	n := e.syms.frontCopy(e.handle, uintptr(unsafe.Pointer(&out[0])), uintptr(len(out)))
	if n < 0 {
		return nil, errors.New(lastNativeError(e.syms))
	}
	return out[:n], nil
}

// FlipCount 返回累计翻页次数
// 请求体
// 无
// 响应体
// 翻页计数
func (e *Engine) FlipCount() uint64 {
	if e.soft != nil {
		return e.soft.flips
	}
	return e.syms.flipCount(e.handle)
}

// WriteStatsJSON 原子写出遥测统计 JSON 文件
// 请求体
// path 目标文件路径
// 响应体
// 错误信息，成功为 nil
func (e *Engine) WriteStatsJSON(path string) error {
	if path == "" {
		return errors.New("solion: empty stats path")
	}
	if e.soft != nil {
		data := fmt.Sprintf(
			"{\"backend\":%q,\"width\":%d,\"height\":%d,\"flips\":%d,\"dma_sync_errors\":0}\n",
			e.backend, e.w, e.h, e.soft.flips,
		)
		tmp := path + ".tmp"
		if err := os.WriteFile(tmp, []byte(data), 0644); err != nil {
			return err
		}
		return os.Rename(tmp, path)
	}
	pb := []byte(path)
	if e.syms.writeStatsJSON(e.handle, uintptr(unsafe.Pointer(&pb[0])), uintptr(len(pb))) != 0 {
		return errors.New(lastNativeError(e.syms))
	}
	return nil
}

// CaptureFrontPPM 将当前前缓冲导出为二进制 PPM 文件
// 请求体
// path 目标 PPM 文件路径
// 响应体
// 错误信息，成功为 nil
func (e *Engine) CaptureFrontPPM(path string) error {
	if path == "" {
		return errors.New("solion: empty capture path")
	}
	if e.soft != nil {
		px, err := e.FrontPixels()
		if err != nil {
			return err
		}
		hdr := fmt.Sprintf("P6\n%d %d\n255\n", e.w, e.h)
		buf := make([]byte, 0, len(hdr)+len(px)*3)
		buf = append(buf, hdr...)
		for _, argb := range px {
			buf = append(buf, byte(argb>>16), byte(argb>>8), byte(argb))
		}
		tmp := path + ".tmp"
		if err := os.WriteFile(tmp, buf, 0644); err != nil {
			return err
		}
		return os.Rename(tmp, path)
	}
	pb := []byte(path)
	if e.syms.captureFrontPPM(e.handle, uintptr(unsafe.Pointer(&pb[0])), uintptr(len(pb))) != 0 {
		return errors.New(lastNativeError(e.syms))
	}
	return nil
}

// InjectTouchTest 注入模拟多点触摸事件用于无头测试
// 请求体
// phase 触摸阶段（Down/Move/Up），x/y 原始坐标
// 响应体
// 错误信息，成功为 nil
func (e *Engine) InjectTouchTest(phase TouchPhase, x, y int32) error {
	if e.soft != nil {
		e.soft.mu.Lock()
		defer e.soft.mu.Unlock()
		px, py := float32(x), float32(y)
		if e.soft.rotDeg == 90 {
			px, py = float32(y), float32(e.w-1-int(x))
		}
		switch phase {
		case TouchDown:
			e.soft.down = true
			e.soft.evs = append(e.soft.evs,
				InputEvent{Kind: EventPointerMoved, Source: SourceTouch, X: px, Y: py},
				InputEvent{Kind: EventPointerPressed, Source: SourceTouch, X: px, Y: py},
			)
		case TouchMove:
			e.soft.evs = append(e.soft.evs,
				InputEvent{Kind: EventPointerMoved, Source: SourceTouch, X: px, Y: py},
			)
		case TouchUp:
			e.soft.down = false
			e.soft.evs = append(e.soft.evs,
				InputEvent{Kind: EventPointerReleased, Source: SourceTouch, X: px, Y: py},
				InputEvent{Kind: EventPointerExited, Source: SourceTouch},
			)
		default:
			return errors.New("solion: invalid touch phase")
		}
		select {
		case e.soft.wakeCh <- struct{}{}:
		default:
		}
		return nil
	}
	if e.syms.injectTouch(e.handle, uint8(phase), x, y) != 0 {
		return errors.New(lastNativeError(e.syms))
	}
	return nil
}

// BytePipe wraps an optional native C-ABI triple-buffer byte pipe wired to an Engine waker.
type BytePipe struct {
	syms   *nativeSyms
	handle uintptr
}

// NewBytePipe 创建绑定至引擎唤醒器的原生字节三重缓冲管道
// 请求体
// 无
// 响应体
// BytePipe 指针与错误
func (e *Engine) NewBytePipe() (*BytePipe, error) {
	if e.soft != nil || e.syms == nil {
		return nil, errors.New("solion: native byte pipe requires libsolion")
	}
	p := e.syms.pipeCreate(e.handle)
	if p == 0 {
		return nil, errors.New("solion: solion_pipe_create returned nil")
	}
	return &BytePipe{syms: e.syms, handle: p}, nil
}

// Publish 向原生字节管道推送数据并可选去重
// 请求体
// data 字节切片，dedup 是否跳过重复内容
// 响应体
// 是否实际发布与错误
func (p *BytePipe) Publish(data []byte, dedup bool) (bool, error) {
	if p == nil || p.handle == 0 {
		return false, errors.New("solion: closed byte pipe")
	}
	var ptr uintptr
	if len(data) > 0 {
		ptr = uintptr(unsafe.Pointer(&data[0]))
	}
	rc := p.syms.pipePublish(p.handle, ptr, uintptr(len(data)), boolU8(dedup))
	if rc < 0 {
		return false, errors.New(lastNativeError(p.syms))
	}
	return rc == 1, nil
}

// PublishDebounced 向原生字节管道执行首尾防抖发布（若旧库无此符号则回退普通发布）
// 请求体
// data 字节切片，minInterval 最小推送间隔
// 响应体
// true 表示立即发布，false 表示已暂存尾随槽位
func (p *BytePipe) PublishDebounced(data []byte, minInterval time.Duration) (bool, error) {
	if p == nil || p.handle == 0 {
		return false, errors.New("solion: closed byte pipe")
	}
	if p.syms.pipePublishDebounced == nil {
		return p.Publish(data, false)
	}
	var ptr uintptr
	if len(data) > 0 {
		ptr = uintptr(unsafe.Pointer(&data[0]))
	}
	ms := uint32(0)
	if minInterval > 0 {
		ms = uint32(minInterval / time.Millisecond)
		if ms == 0 {
			ms = 1
		}
	}
	rc := p.syms.pipePublishDebounced(p.handle, ptr, uintptr(len(data)), ms)
	if rc < 0 {
		return false, errors.New(lastNativeError(p.syms))
	}
	return rc == 1, nil
}

// SetActive 控制原生字节管道的离屏唤醒门控
// 请求体
// active true 启用唤醒，false 抑制唤醒
// 响应体
// 无
func (p *BytePipe) SetActive(active bool) {
	if p != nil && p.handle != 0 {
		p.syms.pipeSetActive(p.handle, boolU8(active))
	}
}

// Poll 无阻塞读取原生字节管道最新载荷
// 请求体
// dst 复用的输出缓冲
// 响应体
// 读取到的载荷切片、是否存在更新及错误
func (p *BytePipe) Poll(dst []byte) ([]byte, bool, error) {
	if p == nil || p.handle == 0 {
		return nil, false, errors.New("solion: closed byte pipe")
	}
	var ptr uintptr
	if len(dst) > 0 {
		ptr = uintptr(unsafe.Pointer(&dst[0]))
	}
	n := p.syms.pipePoll(p.handle, ptr, uintptr(len(dst)))
	if n < 0 {
		return nil, false, errors.New(lastNativeError(p.syms))
	}
	if n == 0 {
		return nil, false, nil
	}
	return dst[:n], true, nil
}

// Close 释放原生字节管道资源
// 请求体
// 无
// 响应体
// 无
func (p *BytePipe) Close() {
	if p != nil && p.handle != 0 {
		p.syms.pipeDestroy(p.handle)
		p.handle = 0
	}
}
