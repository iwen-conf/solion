package solion

import (
	"context"
	"encoding/json"
	"image"
	"image/color"
	"math"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"
)

type mockLegacyTester struct {
	img     *image.RGBA
	presses int
	moves   int
	rels    int
	scrolls int
	frames  int
	pending bool
}

// Press 记录旧版按下事件
// 请求体
// x/y 逻辑坐标
// 响应体
// 无
func (m *mockLegacyTester) Press(x, y float32) { m.presses++ }

// Move 记录旧版移动事件
// 请求体
// x/y 逻辑坐标
// 响应体
// 无
func (m *mockLegacyTester) Move(x, y float32) { m.moves++ }

// Release 记录旧版抬起事件
// 请求体
// x/y 逻辑坐标
// 响应体
// 无
func (m *mockLegacyTester) Release(x, y float32) { m.rels++ }

// Scroll 记录旧版滚动事件
// 请求体
// x/y 坐标与 dx/dy 增量
// 响应体
// 无
func (m *mockLegacyTester) Scroll(x, y, dx, dy float32) { m.scrolls++ }

// Type 记录旧版文本输入
// 请求体
// s 文本内容
// 响应体
// 无
func (m *mockLegacyTester) Type(s string) {}

// Advance 推进模拟时钟
// 请求体
// d 时间增量
// 响应体
// 无
func (m *mockLegacyTester) Advance(d time.Duration) {}

// Frame 记录渲染帧计数
// 请求体
// 无
// 响应体
// 无
func (m *mockLegacyTester) Frame() { m.frames++ }

// FramePending 报告是否有待绘帧
// 请求体
// 无
// 响应体
// 是否待绘
func (m *mockLegacyTester) FramePending() bool { return m.pending }

// Image 返回当前 RGBA 缓冲
// 请求体
// 无
// 响应体
// RGBA 图像指针
func (m *mockLegacyTester) Image() *image.RGBA { return m.img }

type mockMygoPoint struct{ X, Y float32 }

type mockPointTester struct {
	img    *image.RGBA
	downs  int
	moves  int
	ups    int
	frames int
}

// FingerDown 记录新版手指按下事件
// 请求体
// p 触控点坐标
// 响应体
// 无
func (m *mockPointTester) FingerDown(p mockMygoPoint) { m.downs++ }

// FingerMove 记录新版手指移动事件
// 请求体
// p 触控点坐标
// 响应体
// 无
func (m *mockPointTester) FingerMove(p mockMygoPoint) { m.moves++ }

// FingerUp 记录新版手指抬起事件
// 请求体
// p 触控点坐标
// 响应体
// 无
func (m *mockPointTester) FingerUp(p mockMygoPoint) { m.ups++ }

// MoveTo 记录鼠标移动事件
// 请求体
// p 指针坐标
// 响应体
// 无
func (m *mockPointTester) MoveTo(p mockMygoPoint) {}

// PressButton 记录鼠标按下事件
// 请求体
// p 坐标，button 键位，clicks 连击数
// 响应体
// 无
func (m *mockPointTester) PressButton(p mockMygoPoint, button, clicks int) {}

// ReleaseButton 记录鼠标抬起事件
// 请求体
// p 坐标，button 键位
// 响应体
// 无
func (m *mockPointTester) ReleaseButton(p mockMygoPoint, button int) {}

// Scroll 记录滚动事件
// 请求体
// p 坐标与 dx/dy 增量
// 响应体
// 无
func (m *mockPointTester) Scroll(p mockMygoPoint, dx, dy float32) {}

// Type 记录文本输入
// 请求体
// s 文本内容
// 响应体
// 无
func (m *mockPointTester) Type(s string) {}

// Advance 推进模拟时钟
// 请求体
// d 时间增量
// 响应体
// 无
func (m *mockPointTester) Advance(d time.Duration) {}

// Frame 记录渲染帧计数
// 请求体
// 无
// 响应体
// 无
func (m *mockPointTester) Frame() { m.frames++ }

// FingersMoving 报告是否处于惯性滚动
// 请求体
// 无
// 响应体
// 惯性标志
func (m *mockPointTester) FingersMoving() bool { return false }

// NextTimer 返回下次定时器等待时长
// 请求体
// 无
// 响应体
// 时长与是否有效
func (m *mockPointTester) NextTimer() (time.Duration, bool) { return 0, false }

// Image 返回当前 RGBA 缓冲
// 请求体
// 无
// 响应体
// RGBA 图像指针
func (m *mockPointTester) Image() *image.RGBA { return m.img }

// TestPluginManifestLocalPath 校验 mygo-plugin.json 符合 Mygo 本地路径约束
func TestPluginManifestLocalPath(t *testing.T) {
	raw, err := os.ReadFile("mygo-plugin.json")
	if err != nil {
		t.Fatalf("read mygo-plugin.json: %v", err)
	}
	var m struct {
		Libraries []struct {
			Name  string `json:"name"`
			Build struct {
				Cargo string `json:"cargo"`
			} `json:"build"`
		} `json:"libraries"`
	}
	if err := json.Unmarshal(raw, &m); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if len(m.Libraries) != 1 || m.Libraries[0].Name != "solion" {
		t.Fatalf("unexpected manifest: %+v", m)
	}
	cargoDir := m.Libraries[0].Build.Cargo
	if !filepath.IsLocal(filepath.FromSlash(cargoDir)) {
		t.Fatalf("cargo build dir %q must be local for Mygo nativelib", cargoDir)
	}
}

// TestPresentRGBABGRAZeroRedundantFlip 校验 RGBA/BGRA 通道映射与重复帧零翻页
func TestPresentRGBABGRAZeroRedundantFlip(t *testing.T) {
	reqNative := os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	eng, err := Open(Config{
		Backend:       BackendHeadless,
		PresentMode:   PresentDirectDmaBuf,
		Width:         64,
		Height:        32,
		RequireNative: reqNative,
	})
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() { _ = eng.Close() }()
	if reqNative && !eng.UsingNative() {
		t.Fatalf("expected native libsolion.so when SOLION_REQUIRE_NATIVE=1")
	}

	img := image.NewRGBA(image.Rect(0, 0, 64, 32))
	img.SetRGBA(5, 7, color.RGBA{R: 0x11, G: 0x22, B: 0x33, A: 0x80})
	t1, err := eng.PresentImage(img)
	if err != nil {
		t.Fatalf("PresentImage 1: %v", err)
	}
	if t1.Presented != 1 || eng.FlipCount() != 1 {
		t.Fatalf("expected first flip, got %+v flips=%d", t1, eng.FlipCount())
	}
	t2, err := eng.PresentImage(img)
	if err != nil {
		t.Fatalf("PresentImage 2: %v", err)
	}
	if t2.Presented != 0 || t2.DirtyBytes != 0 || eng.FlipCount() != 1 {
		t.Fatalf("expected skip on identical frame, got %+v flips=%d", t2, eng.FlipCount())
	}

	px, err := eng.FrontPixels()
	if err != nil {
		t.Fatalf("FrontPixels: %v", err)
	}
	if got := px[7*64+5]; got != 0xff112233 {
		t.Fatalf("RGBA->ARGB mismatch: got %#08x want 0xff112233", got)
	}

	// Modify one pixel inside a narrow dirty rect and upload via BGRA DamageSurface layout.
	bgra := make([]byte, 64*32*4)
	for i := range px {
		bgra[i*4] = byte(px[i])
		bgra[i*4+1] = byte(px[i] >> 8)
		bgra[i*4+2] = byte(px[i] >> 16)
		bgra[i*4+3] = 0xff
	}
	off := (10*64 + 12) * 4
	bgra[off], bgra[off+1], bgra[off+2], bgra[off+3] = 0x99, 0x77, 0x55, 0xaa
	t3, err := eng.PresentBGRA(bgra, 64*4, 64, 32, []image.Rectangle{image.Rect(12, 10, 14, 12)})
	if err != nil {
		t.Fatalf("PresentBGRA: %v", err)
	}
	if t3.Presented != 1 || t3.DirtyBytes != 4 || eng.FlipCount() != 2 {
		t.Fatalf("expected 4-byte dirty BGRA flip, got %+v flips=%d", t3, eng.FlipCount())
	}
	px2, err := eng.FrontPixels()
	if err != nil {
		t.Fatalf("FrontPixels 2: %v", err)
	}
	if got := px2[10*64+12]; got != 0xff557799 {
		t.Fatalf("BGRA->ARGB mismatch: got %#08x want 0xff557799", got)
	}
}

// TestLegacyAndPointAdaptersWithTouchInjection 验证新旧两代 Mygo Tester 适配与触摸注入
func TestLegacyAndPointAdaptersWithTouchInjection(t *testing.T) {
	reqNative := os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	eng, err := Open(Config{
		Backend:       BackendHeadless,
		Width:         120,
		Height:        80,
		RequireNative: reqNative,
	})
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() { _ = eng.Close() }()

	// Legacy tap (< TouchSlop) vs drag scroll (> TouchSlop).
	img := image.NewRGBA(image.Rect(0, 0, 120, 80))
	leg := &mockLegacyTester{img: img}
	ctx1, cancel1 := context.WithTimeout(context.Background(), 60*time.Millisecond)
	defer cancel1()
	go func() {
		time.Sleep(10 * time.Millisecond)
		_ = eng.InjectTouchTest(TouchDown, 20, 20)
		_ = eng.InjectTouchTest(TouchUp, 20, 20)
		_ = eng.InjectTouchTest(TouchDown, 40, 20)
		_ = eng.InjectTouchTest(TouchMove, 40, 50)
		_ = eng.InjectTouchTest(TouchUp, 40, 50)
	}()
	if err := RunLegacyTester(ctx1, eng, leg, LoopOptions{}); err != nil {
		t.Fatalf("RunLegacyTester: %v", err)
	}
	if leg.presses != 1 || leg.rels != 1 || leg.scrolls < 1 {
		t.Fatalf("unexpected legacy gesture counts: press=%d rel=%d scroll=%d", leg.presses, leg.rels, leg.scrolls)
	}

	// Latest Mygo ui.Point adapter.
	ptTester := &mockPointTester{img: img}
	ctx2, cancel2 := context.WithTimeout(context.Background(), 60*time.Millisecond)
	defer cancel2()
	go func() {
		time.Sleep(10 * time.Millisecond)
		_ = eng.InjectTouchTest(TouchDown, 30, 30)
		_ = eng.InjectTouchTest(TouchMove, 50, 35)
		_ = eng.InjectTouchTest(TouchUp, 50, 35)
	}()
	if err := RunPointTester[mockMygoPoint](ctx2, eng, ptTester, LoopOptions{}); err != nil {
		t.Fatalf("RunPointTester: %v", err)
	}
	if ptTester.downs != 1 || ptTester.moves < 1 || ptTester.ups != 1 {
		t.Fatalf("unexpected point tester counts: down=%d move=%d up=%d", ptTester.downs, ptTester.moves, ptTester.ups)
	}
}

// TestAsyncDataPipeFetcherStatsAndCapture 验证异步数据管道、去重、门控、作废旧请求与现场快照导出
func TestAsyncDataPipeFetcherStatsAndCapture(t *testing.T) {
	var wakes int
	pipe := NewDataPipe[int](0, func() { wakes++ }, func(a, b int) bool { return a == b })
	for i := 1; i <= 50; i++ {
		pipe.Publish(i)
	}
	if v, ok := pipe.Poll(); !ok || v != 50 {
		t.Fatalf("expected coalesced 50, got v=%d ok=%v", v, ok)
	}
	before := wakes
	if pipe.PublishIfChanged(50) {
		t.Fatalf("expected equal value dedup")
	}
	if wakes != before {
		t.Fatalf("dedup must not wake: before=%d after=%d", before, wakes)
	}
	pipe.SetActive(false)
	pipe.PublishIfChanged(77)
	if wakes != before {
		t.Fatalf("hidden page must not wake")
	}
	pipe.SetActive(true)
	if wakes != before+1 {
		t.Fatalf("reactivating unseen page must wake once")
	}

	gate := make(chan struct{})
	fetcher := NewAsyncFetcher[int, int](nil, func(page int) int {
		if page == 1 {
			<-gate
		}
		return page * 10
	})
	defer fetcher.Close()
	fetcher.Request(1)
	time.Sleep(10 * time.Millisecond)
	fetcher.Request(2)
	id3 := fetcher.Request(3)
	close(gate)
	deadline := time.Now().Add(time.Second)
	var last AsyncResult[int]
	for time.Now().Before(deadline) {
		if res, ok := fetcher.Results.Poll(); ok {
			last = res
			if res.RequestID == id3 {
				break
			}
		}
		time.Sleep(2 * time.Millisecond)
	}
	if !last.Valid || last.RequestID != id3 || last.Payload != 30 {
		t.Fatalf("expected latest request %d=>30, got %+v", id3, last)
	}

	reqNative := os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	eng, err := Open(Config{
		Backend:       BackendHeadless,
		Width:         32,
		Height:        16,
		RequireNative: reqNative,
	})
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() { _ = eng.Close() }()
	img := image.NewRGBA(image.Rect(0, 0, 32, 16))
	img.SetRGBA(1, 2, color.RGBA{R: 0xaa, G: 0x55, B: 0x11, A: 0xff})
	if _, err := eng.PresentImage(img); err != nil {
		t.Fatalf("PresentImage: %v", err)
	}
	tmpDir := t.TempDir()
	statsPath := filepath.Join(tmpDir, "stats.json")
	ppmPath := filepath.Join(tmpDir, "front.ppm")
	if err := eng.WriteStatsJSON(statsPath); err != nil {
		t.Fatalf("WriteStatsJSON: %v", err)
	}
	if err := eng.CaptureFrontPPM(ppmPath); err != nil {
		t.Fatalf("CaptureFrontPPM: %v", err)
	}
	if info, err := os.Stat(statsPath); err != nil || info.Size() == 0 {
		t.Fatalf("invalid stats.json: err=%v", err)
	}
	ppm, err := os.ReadFile(ppmPath)
	if err != nil || len(ppm) < 32*16*3 {
		t.Fatalf("invalid front.ppm: len=%d err=%v", len(ppm), err)
	}
}

// TestMultiLayerDebounceDeadbandAndContactBounce 验证触控防抖、数据死区滞回、首尾防抖管道与静默期请求合并
func TestMultiLayerDebounceDeadbandAndContactBounce(t *testing.T) {
	// 1. Touch contact-bounce at same spot within 5ms produces 1 click; distinct tap passes immediately.
	reqNative := os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	eng, err := Open(Config{
		Backend:       BackendHeadless,
		Width:         160,
		Height:        100,
		RequireNative: reqNative,
	})
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() { _ = eng.Close() }()

	img := image.NewRGBA(image.Rect(0, 0, 160, 100))
	leg := &mockLegacyTester{img: img}
	ctx, cancel := context.WithTimeout(context.Background(), 120*time.Millisecond)
	defer cancel()
	go func() {
		time.Sleep(10 * time.Millisecond)
		_ = eng.InjectTouchTest(TouchDown, 25, 25)
		_ = eng.InjectTouchTest(TouchUp, 25, 25)
		time.Sleep(5 * time.Millisecond)
		// Same-spot contact bounce should be absorbed.
		_ = eng.InjectTouchTest(TouchDown, 26, 24)
		_ = eng.InjectTouchTest(TouchUp, 26, 24)
		time.Sleep(5 * time.Millisecond)
		// Distinct-spot tap (> TouchSlop) should pass immediately.
		_ = eng.InjectTouchTest(TouchDown, 60, 25)
		_ = eng.InjectTouchTest(TouchUp, 60, 25)
	}()
	if err := RunLegacyTester(ctx, eng, leg, LoopOptions{TapDebounce: 35 * time.Millisecond}); err != nil {
		t.Fatalf("RunLegacyTester: %v", err)
	}
	if leg.presses != 2 || leg.rels != 2 {
		t.Fatalf("expected 2 presses/releases (bounce suppressed, distinct kept), got press=%d rel=%d", leg.presses, leg.rels)
	}

	// 2. DataPipe baseline-anchored deadband filters micro-noise and publishes cumulative drift.
	var dbWakes int
	dbPipe := NewDataPipe[float64](52.000, func() { dbWakes++ }, nil)
	sig := func(base, cand float64) bool { return math.Abs(base-cand) >= 0.010 }
	if !dbPipe.PublishWithDeadband(52.000, sig) {
		t.Fatalf("expected initial anchor publish")
	}
	if dbPipe.PublishWithDeadband(52.004, sig) || dbPipe.PublishWithDeadband(51.996, sig) {
		t.Fatalf("expected micro-noise suppression")
	}
	if !dbPipe.PublishWithDeadband(52.011, sig) {
		t.Fatalf("expected cumulative drift publish")
	}
	if dbWakes != 2 {
		t.Fatalf("expected 2 wakes, got %d", dbWakes)
	}

	// 3. DataPipe leading+trailing debounce delivers first immediately, suppresses burst, flushes final.
	var thWakes atomic.Int32
	thPipe := NewDataPipe[int](0, func() { thWakes.Add(1) }, nil)
	defer thPipe.Close()
	if !thPipe.PublishDebounced(1, 35*time.Millisecond) {
		t.Fatalf("expected leading edge publish")
	}
	for i := 2; i <= 25; i++ {
		if thPipe.PublishDebounced(i, 35*time.Millisecond) {
			t.Fatalf("expected mid-burst value %d to be throttled", i)
		}
	}
	if v, ok := thPipe.Poll(); !ok || v != 1 {
		t.Fatalf("expected leading 1, got v=%d ok=%v", v, ok)
	}
	if thWakes.Load() != 1 {
		t.Fatalf("expected 1 leading wake, got %d", thWakes.Load())
	}
	deadline := time.Now().Add(500 * time.Millisecond)
	var gotTrail int
	var okTrail bool
	for time.Now().Before(deadline) {
		if v, ok := thPipe.Poll(); ok {
			gotTrail, okTrail = v, true
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if !okTrail || gotTrail != 25 || thWakes.Load() != 2 {
		t.Fatalf("expected trailing flush 25 with 2 total wakes, got v=%d ok=%v wakes=%d", gotTrail, okTrail, thWakes.Load())
	}

	// 4. Native C-ABI BytePipe debounced publish (when native libsolion is loaded).
	if eng.UsingNative() {
		bp, err := eng.NewBytePipe()
		if err != nil {
			t.Fatalf("NewBytePipe: %v", err)
		}
		defer bp.Close()
		if sent, err := bp.PublishDebounced([]byte("lead"), 30*time.Millisecond); err != nil || !sent {
			t.Fatalf("BytePipe lead: sent=%v err=%v", sent, err)
		}
		if sent, err := bp.PublishDebounced([]byte("tail"), 30*time.Millisecond); err != nil || sent {
			t.Fatalf("BytePipe tail should defer: sent=%v err=%v", sent, err)
		}
		buf := make([]byte, 32)
		if got, ok, err := bp.Poll(buf); err != nil || !ok || string(got) != "lead" {
			t.Fatalf("BytePipe poll lead: got=%q ok=%v err=%v", got, ok, err)
		}
		time.Sleep(38 * time.Millisecond)
		if got, ok, err := bp.Poll(buf); err != nil || !ok || string(got) != "tail" {
			t.Fatalf("BytePipe poll tail: got=%q ok=%v err=%v", got, ok, err)
		}
	}

	// 5. NewDebouncedAsyncFetcher collapses a 10-request burst into 1 settled backend call.
	var calls atomic.Int32
	fetcher := NewDebouncedAsyncFetcher[int, int](30*time.Millisecond, nil, func(q int) int {
		calls.Add(1)
		return q * 100
	})
	defer fetcher.Close()
	var lastID uint64
	for q := 1; q <= 10; q++ {
		lastID = fetcher.Request(q)
		time.Sleep(3 * time.Millisecond)
	}
	dl := time.Now().Add(time.Second)
	var res AsyncResult[int]
	for time.Now().Before(dl) {
		if r, ok := fetcher.Results.Poll(); ok {
			res = r
			break
		}
		time.Sleep(2 * time.Millisecond)
	}
	if !res.Valid || res.RequestID != lastID || res.Payload != 1000 || calls.Load() != 1 {
		t.Fatalf("expected 1 settled call %d=>1000, got res=%+v calls=%d", lastID, res, calls.Load())
	}
}

// TestMygoLoopCoalescesHighRateTouchBurstTo60Hz 验证高频触控拖拽合并为 60Hz 帧率且不丢滚动位移
func TestMygoLoopCoalescesHighRateTouchBurstTo60Hz(t *testing.T) {
	reqNative := os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	eng, err := Open(Config{
		Backend:       BackendHeadless,
		Width:         200,
		Height:        200,
		RequireNative: reqNative,
	})
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() { _ = eng.Close() }()

	img := image.NewRGBA(image.Rect(0, 0, 200, 200))
	leg := &mockLegacyTester{img: img}
	ctx, cancel := context.WithTimeout(context.Background(), 55*time.Millisecond)
	defer cancel()
	done := make(chan struct{})
	go func() {
		defer close(done)
		time.Sleep(18 * time.Millisecond)
		_ = eng.InjectTouchTest(TouchDown, 100, 20)
		for i := 1; i <= 20; i++ {
			_ = eng.InjectTouchTest(TouchMove, 100, int32(20+i*5))
		}
		_ = eng.InjectTouchTest(TouchUp, 100, 120)
	}()
	if err := RunLegacyTester(ctx, eng, leg, LoopOptions{TargetFPS: 60}); err != nil {
		<-done
		t.Fatalf("RunLegacyTester: %v", err)
	}
	<-done
	if leg.scrolls < 1 {
		t.Fatalf("expected scroll events dispatched, got %d", leg.scrolls)
	}
	// Initial frame + 1 paced frame (plus at most 1 flush frame) instead of 20 unpaced redraws.
	if leg.frames > 3 {
		t.Fatalf("expected high-rate burst coalesced to <= 3 frames, got %d", leg.frames)
	}
}

// TestTelemetrySnapshotAndDoctorJSON 验证实时内存遥测 JSON 解析与环境自检 Doctor 报告
func TestTelemetrySnapshotAndDoctorJSON(t *testing.T) {
	doc, err := RunDoctor()
	if err != nil {
		t.Fatalf("RunDoctor: %v", err)
	}
	if !doc.Passed || doc.ABIVersion != 2 || len(doc.SelfCheckItems) == 0 {
		t.Fatalf("unexpected doctor report: %+v", doc)
	}

	reqNative := os.Getenv("SOLION_REQUIRE_NATIVE") == "1"
	eng, err := Open(Config{
		Backend:       BackendHeadless,
		Width:         64,
		Height:        32,
		RequireNative: reqNative,
	})
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer func() { _ = eng.Close() }()

	img := image.NewRGBA(image.Rect(0, 0, 64, 32))
	img.SetRGBA(2, 3, color.RGBA{R: 0x33, G: 0x66, B: 0x99, A: 0xff})
	if _, err := eng.PresentImage(img); err != nil {
		t.Fatalf("PresentImage 1: %v", err)
	}
	if _, err := eng.PresentImage(img); err != nil {
		t.Fatalf("PresentImage 2: %v", err)
	}
	snap, err := eng.TelemetrySnapshot()
	if err != nil {
		t.Fatalf("TelemetrySnapshot: %v", err)
	}
	if snap.Backend == "" || snap.Version == "" || snap.Health != "healthy" {
		t.Fatalf("unexpected telemetry metadata: %+v", snap)
	}
	if snap.TotalFrames != 2 || snap.PresentedFrames != 1 || snap.SkippedFrames != 1 || snap.Flips != 1 {
		t.Fatalf("unexpected frame counters: %+v", snap)
	}
	if err := WriteLog(3, "go-test", "flight log roundtrip"); err != nil {
		t.Fatalf("WriteLog: %v", err)
	}
	logs, err := RecentLogs(16)
	if err != nil {
		t.Fatalf("RecentLogs: %v", err)
	}
	if logs.Count == 0 || logs.Capacity != 256 {
		t.Fatalf("unexpected flight log snapshot: %+v", logs)
	}
	found := false
	for _, entry := range logs.Entries {
		if entry.Subsystem == "go-test" && entry.Message == "flight log roundtrip" {
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("missing written log entry in %+v", logs.Entries)
	}
	if eng.UsingNative() && (snap.SIMDTier == "" || snap.WorkerThreads < 1) {
		t.Fatalf("expected native SIMD/worker telemetry fields, got %+v", snap)
	}
}
