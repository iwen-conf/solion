package solion

import (
	"context"
	"image"
	"time"
)

// LegacyTester structurally matches Mygo v0.7.x *ui.Tester (e.g. A133BMS/mygo-ui)
// without importing Mygo into this package.
type LegacyTester interface {
	Press(x, y float32)
	Move(x, y float32)
	Release(x, y float32)
	Scroll(x, y, dx, dy float32)
	Type(s string)
	Advance(d time.Duration)
	Frame()
	FramePending() bool
	Image() *image.RGBA
}

// PointTester structurally matches latest Mygo *ui.Tester (using ui.Point)
// without importing Mygo into this package.
type PointTester[P ~struct{ X, Y float32 }] interface {
	FingerDown(p P)
	FingerMove(p P)
	FingerUp(p P)
	MoveTo(p P)
	PressButton(p P, button, clicks int)
	ReleaseButton(p P, button int)
	Scroll(p P, dx, dy float32)
	Type(s string)
	Advance(d time.Duration)
	Frame()
	FingersMoving() bool
	NextTimer() (time.Duration, bool)
	Image() *image.RGBA
}

// LoopOptions configures the Mygo-on-Solion 60 Hz event/present loop.
type LoopOptions struct {
	TargetFPS   int
	TouchSlop   float32
	TapDebounce time.Duration
	DirectDrag  bool
	MaxIdleTick time.Duration
	DrainPipes  func() bool
	OnTelemetry func(Telemetry)
}

// normalizeLoopOpts 补全事件循环默认参数
// 请求体
// opts 调用方传入配置
// 响应体
// 规范化后的配置
func normalizeLoopOpts(opts LoopOptions) LoopOptions {
	if opts.TargetFPS <= 0 {
		opts.TargetFPS = 60
	}
	if opts.TouchSlop <= 0 {
		opts.TouchSlop = 8
	}
	if opts.TapDebounce == 0 {
		opts.TapDebounce = 35 * time.Millisecond
	}
	return opts
}

// touchPanState 维护轻点、防抖抑制与拖拽滚动的手势判定状态
type touchPanState struct {
	held       bool
	isTap      bool
	suppressed bool
	x, y       float32
	startX     float32
	startY     float32
	hasLastUp  bool
	lastUpAt   time.Time
	lastUpX    float32
	lastUpY    float32
}

// isBouncePress 判断按下事件是否落在抬起后的同点触点回弹防抖窗口内
// 请求体
// pan 手势状态，x/y 当前触点坐标，opts 循环选项，now 当前时刻
// 响应体
// true 表示判定为回弹抖动需抑制
func isBouncePress(pan *touchPanState, x, y float32, opts LoopOptions, now time.Time) bool {
	if opts.TapDebounce <= 0 || !pan.hasLastUp {
		return false
	}
	if now.Sub(pan.lastUpAt) >= opts.TapDebounce {
		return false
	}
	dx, dy := x-pan.lastUpX, y-pan.lastUpY
	return dx*dx+dy*dy <= opts.TouchSlop*opts.TouchSlop
}

// handleLegacyTouch 将 Solion 触摸事件分派给旧版 Mygo Tester
// 请求体
// ev 输入事件，t 旧版 Tester，pan 手势状态，opts 循环选项
// 响应体
// 是否产生了需重绘的 UI 交互
func handleLegacyTouch(ev InputEvent, t LegacyTester, pan *touchPanState, opts LoopOptions) bool {
	now := time.Now()
	if opts.DirectDrag {
		switch ev.Kind {
		case EventPointerPressed:
			if isBouncePress(pan, ev.X, ev.Y, opts, now) {
				pan.suppressed = true
				return false
			}
			pan.suppressed = false
			pan.x, pan.y = ev.X, ev.Y
			t.Press(ev.X, ev.Y)
			return true
		case EventPointerMoved:
			if pan.suppressed {
				return false
			}
			pan.x, pan.y = ev.X, ev.Y
			t.Move(ev.X, ev.Y)
			return true
		case EventPointerReleased:
			if pan.suppressed {
				pan.suppressed = false
				return false
			}
			pan.hasLastUp, pan.lastUpAt, pan.lastUpX, pan.lastUpY = true, now, ev.X, ev.Y
			t.Release(ev.X, ev.Y)
			return true
		case EventPointerScrolled:
			t.Scroll(ev.X, ev.Y, ev.DX, ev.DY)
			return true
		}
		return false
	}
	switch ev.Kind {
	case EventPointerPressed:
		if isBouncePress(pan, ev.X, ev.Y, opts, now) {
			pan.suppressed = true
			return false
		}
		pan.suppressed = false
		pan.held, pan.isTap = true, true
		pan.x, pan.y, pan.startX, pan.startY = ev.X, ev.Y, ev.X, ev.Y
		return false
	case EventPointerMoved:
		if pan.suppressed || !pan.held {
			return false
		}
		if pan.isTap {
			dx, dy := ev.X-pan.startX, ev.Y-pan.startY
			if dx*dx+dy*dy < opts.TouchSlop*opts.TouchSlop {
				pan.x, pan.y = ev.X, ev.Y
				return false
			}
			pan.isTap = false
		}
		dx, dy := pan.x-ev.X, pan.y-ev.Y
		pan.x, pan.y = ev.X, ev.Y
		if dx == 0 && dy == 0 {
			return false
		}
		t.Scroll(ev.X, ev.Y, dx, dy)
		return true
	case EventPointerReleased:
		if pan.suppressed {
			pan.suppressed = false
			return false
		}
		if !pan.held {
			return false
		}
		pan.held = false
		pan.hasLastUp, pan.lastUpAt, pan.lastUpX, pan.lastUpY = true, now, ev.X, ev.Y
		if pan.isTap {
			pan.isTap = false
			t.Press(pan.startX, pan.startY)
			t.Release(pan.startX, pan.startY)
			return true
		}
		return false
	case EventPointerScrolled:
		t.Scroll(ev.X, ev.Y, ev.DX, ev.DY)
		return true
	}
	return false
}

// RunLegacyTester 以 60Hz 帧率合并与按需差分提交驱动 Mygo v0.7.x Tester
// 请求体
// ctx 取消上下文，eng Solion 引擎，tester 旧版 Mygo Tester，opts 循环选项
// 响应体
// 退出错误，正常取消为 nil
func RunLegacyTester(ctx context.Context, eng *Engine, tester LegacyTester, opts LoopOptions) error {
	opts = normalizeLoopOpts(opts)
	framePeriod := time.Second / time.Duration(opts.TargetFPS)
	evBuf := make([]InputEvent, 32)
	var pan touchPanState

	tester.Frame()
	if tel, err := eng.PresentImage(tester.Image()); err == nil && opts.OnTelemetry != nil {
		opts.OnTelemetry(tel)
	}
	last := time.Now()
	lastPresent := last
	pendingFrame := false
	if ctx.Err() != nil {
		return nil
	}

	stop := context.AfterFunc(ctx, func() { _ = eng.Wake() })
	defer stop()

	for ctx.Err() == nil {
		hasTimer := false
		var wait time.Duration
		if pendingFrame {
			rem := framePeriod - time.Since(lastPresent)
			if rem < 0 {
				rem = 0
			}
			hasTimer, wait = true, rem
		} else if tester.FramePending() {
			hasTimer, wait = true, framePeriod
		} else if opts.MaxIdleTick > 0 {
			hasTimer, wait = true, opts.MaxIdleTick
		}
		evs, err := eng.WaitAndPoll(wait, hasTimer, evBuf)
		if err != nil {
			return err
		}
		if ctx.Err() != nil {
			break
		}
		dirty := pendingFrame
		if opts.DrainPipes != nil && opts.DrainPipes() {
			dirty = true
		}
		for _, ev := range evs {
			if ev.Source == SourceTouch || ev.Kind == EventPointerScrolled {
				if handleLegacyTouch(ev, tester, &pan, opts) {
					dirty = true
				}
			} else if ev.Source == SourceMouse {
				switch ev.Kind {
				case EventPointerMoved:
					tester.Move(ev.X, ev.Y)
				case EventPointerPressed:
					tester.Press(ev.X, ev.Y)
					dirty = true
				case EventPointerReleased:
					tester.Release(ev.X, ev.Y)
					dirty = true
				}
			} else if ev.Kind == EventKeyPressed || ev.Kind == EventKeyRepeated {
				if ev.Code > 0 && ev.Code < 0x1000 {
					tester.Type(string(rune(ev.Code)))
					dirty = true
				}
			}
		}
		now := time.Now()
		if tester.FramePending() || (opts.MaxIdleTick > 0 && now.Sub(last) >= opts.MaxIdleTick) {
			tester.Advance(now.Sub(last))
			last = now
			dirty = true
		}
		if dirty {
			elapsed := now.Sub(lastPresent)
			if elapsed >= framePeriod {
				tester.Frame()
				tel, err := eng.PresentImage(tester.Image())
				if err != nil {
					return err
				}
				if opts.OnTelemetry != nil {
					opts.OnTelemetry(tel)
				}
				lastPresent = time.Now()
				pendingFrame = false
			} else {
				pendingFrame = true
			}
		}
	}
	if pendingFrame {
		tester.Frame()
		if tel, err := eng.PresentImage(tester.Image()); err == nil && opts.OnTelemetry != nil {
			opts.OnTelemetry(tel)
		}
	}
	return nil
}

// RunPointTester 以 60Hz 帧率合并与按需差分提交驱动最新版 Mygo PointTester
// 请求体
// ctx 取消上下文，eng Solion 引擎，tester 新版 Mygo Tester，opts 循环选项
// 响应体
// 退出错误，正常取消为 nil
func RunPointTester[P ~struct{ X, Y float32 }](ctx context.Context, eng *Engine, tester PointTester[P], opts LoopOptions) error {
	opts = normalizeLoopOpts(opts)
	framePeriod := time.Second / time.Duration(opts.TargetFPS)
	evBuf := make([]InputEvent, 32)
	var pan touchPanState

	tester.Frame()
	if tel, err := eng.PresentImage(tester.Image()); err == nil && opts.OnTelemetry != nil {
		opts.OnTelemetry(tel)
	}
	last := time.Now()
	lastPresent := last
	pendingFrame := false
	if ctx.Err() != nil {
		return nil
	}

	stop := context.AfterFunc(ctx, func() { _ = eng.Wake() })
	defer stop()

	for ctx.Err() == nil {
		wait, hasTimer := tester.NextTimer()
		if pendingFrame {
			rem := framePeriod - time.Since(lastPresent)
			if rem < 0 {
				rem = 0
			}
			if !hasTimer || rem < wait {
				wait, hasTimer = rem, true
			}
		} else if tester.FingersMoving() && (!hasTimer || wait > framePeriod) {
			wait, hasTimer = framePeriod, true
		} else if !hasTimer && opts.MaxIdleTick > 0 {
			wait, hasTimer = opts.MaxIdleTick, true
		}
		evs, err := eng.WaitAndPoll(wait, hasTimer, evBuf)
		if err != nil {
			return err
		}
		if ctx.Err() != nil {
			break
		}
		dirty := pendingFrame
		if opts.DrainPipes != nil && opts.DrainPipes() {
			dirty = true
		}
		for _, ev := range evs {
			pt := P{X: ev.X, Y: ev.Y}
			if ev.Source == SourceTouch {
				now := time.Now()
				switch ev.Kind {
				case EventPointerPressed:
					if isBouncePress(&pan, ev.X, ev.Y, opts, now) {
						pan.suppressed = true
						continue
					}
					pan.suppressed = false
					tester.FingerDown(pt)
					dirty = true
				case EventPointerMoved:
					if pan.suppressed {
						continue
					}
					tester.FingerMove(pt)
					dirty = true
				case EventPointerReleased:
					if pan.suppressed {
						pan.suppressed = false
						continue
					}
					pan.hasLastUp, pan.lastUpAt, pan.lastUpX, pan.lastUpY = true, now, ev.X, ev.Y
					tester.FingerUp(pt)
					dirty = true
				case EventPointerScrolled:
					tester.Scroll(pt, ev.DX, ev.DY)
					dirty = true
				}
			} else if ev.Source == SourceMouse {
				switch ev.Kind {
				case EventPointerMoved:
					tester.MoveTo(pt)
				case EventPointerPressed:
					tester.PressButton(pt, int(ev.Button), 1)
					dirty = true
				case EventPointerReleased:
					tester.ReleaseButton(pt, int(ev.Button))
					dirty = true
				case EventPointerScrolled:
					tester.Scroll(pt, ev.DX, ev.DY)
					dirty = true
				}
			} else if ev.Kind == EventKeyPressed || ev.Kind == EventKeyRepeated {
				if ev.Code > 0 && ev.Code < 0x1000 {
					tester.Type(string(rune(ev.Code)))
					dirty = true
				}
			}
		}
		now := time.Now()
		if tester.FingersMoving() || (hasTimer && !pendingFrame && now.Sub(last) >= wait) {
			tester.Advance(now.Sub(last))
			last = now
			dirty = true
		}
		if dirty {
			elapsed := now.Sub(lastPresent)
			if elapsed >= framePeriod {
				tester.Frame()
				tel, err := eng.PresentImage(tester.Image())
				if err != nil {
					return err
				}
				if opts.OnTelemetry != nil {
					opts.OnTelemetry(tel)
				}
				lastPresent = time.Now()
				pendingFrame = false
			} else {
				pendingFrame = true
			}
		}
	}
	if pendingFrame {
		tester.Frame()
		if tel, err := eng.PresentImage(tester.Image()); err == nil && opts.OnTelemetry != nil {
			opts.OnTelemetry(tel)
		}
	}
	return nil
}
