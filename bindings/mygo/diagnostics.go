package solion

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"runtime"
	"sync"
	"time"
	"unsafe"
)

// LatencyMetrics holds rolling min/p50/p95/max microseconds from telemetry JSON.
type LatencyMetrics struct {
	Min uint64 `json:"min"`
	P50 uint64 `json:"p50"`
	P95 uint64 `json:"p95"`
	Max uint64 `json:"max"`
}

// InputMetrics holds cumulative evdev and anti-bounce counters from telemetry JSON.
type InputMetrics struct {
	Devices        int    `json:"devices"`
	RawEvents      uint64 `json:"raw_events"`
	EmittedEvents  uint64 `json:"emitted_events"`
	TouchBounces   uint64 `json:"touch_bounces"`
	TouchJitter    uint64 `json:"touch_jitter"`
	KeyBounces     uint64 `json:"key_bounces"`
	PredictedMoves uint64 `json:"predicted_moves"`
	HotplugRescans uint64 `json:"hotplug_rescans"`
}

// TelemetryStats mirrors the enriched JSON produced by Engine.TelemetryJSON.
type TelemetryStats struct {
	Version            string         `json:"version"`
	Health             string         `json:"health"`
	Backend            string         `json:"backend"`
	Mode               string         `json:"mode"`
	Width              uint32         `json:"width"`
	Height             uint32         `json:"height"`
	UptimeMs           uint64         `json:"uptime_ms"`
	TotalFrames        uint64         `json:"total_frames"`
	PresentedFrames    uint64         `json:"presented_frames"`
	SkippedFrames      uint64         `json:"skipped_frames"`
	SkipRatioPermille  uint32         `json:"skip_ratio_permille"`
	SlowFramesOver16ms uint64         `json:"slow_frames_over_16ms"`
	Flips              uint64         `json:"flips"`
	DmaSyncErrors      uint64         `json:"dma_sync_errors"`
	VsyncWaits         uint64         `json:"vsync_waits"`
	VsyncActive        bool           `json:"vsync_active"`
	VsyncTransitions   uint64         `json:"vsync_transitions"`
	PanelHz            float64        `json:"panel_hz"`
	DeliveredFPS       float64        `json:"delivered_fps"`
	DirtyBytesTotal    uint64         `json:"dirty_bytes_total"`
	AvgDirtyBytes      uint64         `json:"avg_dirty_bytes"`
	Samples            int            `json:"samples"`
	RenderUs           LatencyMetrics `json:"render_us"`
	PresentUs          LatencyMetrics `json:"present_us"`
	VsyncWaitUs        LatencyMetrics `json:"vsync_wait_us"`
	JitterUs           LatencyMetrics `json:"jitter_us"`
	Input              InputMetrics   `json:"input"`
	SIMDTier           string         `json:"simd_tier"`
	WorkerThreads      int            `json:"worker_threads"`
	ParallelJobs       uint64         `json:"parallel_jobs"`
	G2DAvailable       bool           `json:"g2d_available"`
	G2DOps             uint64         `json:"g2d_ops"`
	G2DFallbacks       uint64         `json:"g2d_fallbacks"`
	LogSeq             uint64         `json:"log_seq"`
}

// FlightLogEntry represents a single structured flight-recorder log entry.
type FlightLogEntry struct {
	Seq       uint64 `json:"seq"`
	UptimeMs  uint64 `json:"uptime_ms"`
	Level     string `json:"level"`
	Subsystem string `json:"subsystem"`
	Message   string `json:"message"`
}

// FlightLogSnapshot holds recent flight-recorder entries returned by LogsJSON / RecentLogs.
type FlightLogSnapshot struct {
	Seq      uint64           `json:"seq"`
	Capacity int              `json:"capacity"`
	Count    int              `json:"count"`
	Entries  []FlightLogEntry `json:"entries"`
}

// DiagnosticItem represents a single environment probe or self-check entry.
type DiagnosticItem struct {
	Name   string `json:"name"`
	Status string `json:"status"`
	Detail string `json:"detail"`
}

// DoctorSummary mirrors the JSON produced by DoctorJSON / RunDoctor.
type DoctorSummary struct {
	Passed         bool             `json:"passed"`
	Version        string           `json:"version"`
	ABIVersion     uint32           `json:"abi_version"`
	OS             string           `json:"os"`
	Arch           string           `json:"arch"`
	SIMDTier       string           `json:"simd_tier"`
	WarnCount      int              `json:"warn_count"`
	FailCount      int              `json:"fail_count"`
	SelfCheckUs    uint64           `json:"self_check_us"`
	EnvItems       []DiagnosticItem `json:"env_items"`
	SelfCheckItems []DiagnosticItem `json:"self_check_items"`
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

// TelemetryJSON 读取内存中的实时遥测 JSON 快照（免落盘）
// 请求体
// 无
// 响应体
// UTF-8 JSON 字节切片与错误
func (e *Engine) TelemetryJSON() ([]byte, error) {
	if e.soft != nil || e.syms == nil || e.syms.telemetryJSON == nil {
		s := TelemetryStats{
			Version: "0.7.0",
			Health:  "healthy",
			Backend: e.backend,
			Mode:    "headless-go",
			Width:   uint32(e.w),
			Height:  uint32(e.h),
		}
		if e.soft != nil {
			s.TotalFrames = e.soft.frames
			s.PresentedFrames = e.soft.flips
			s.SkippedFrames = e.soft.frames - e.soft.flips
			s.Flips = e.soft.flips
		}
		return json.Marshal(s)
	}
	need := e.syms.telemetryJSON(e.handle, 0, 0)
	if need < 0 {
		return nil, errors.New(lastNativeError(e.syms))
	}
	buf := make([]byte, int(need)+1)
	n := e.syms.telemetryJSON(e.handle, uintptr(unsafe.Pointer(&buf[0])), uintptr(len(buf)))
	if n < 0 {
		return nil, errors.New(lastNativeError(e.syms))
	}
	return buf[:n], nil
}

// TelemetrySnapshot 读取并解析结构化实时遥测快照
// 请求体
// 无
// 响应体
// TelemetryStats 结构体与错误
func (e *Engine) TelemetrySnapshot() (TelemetryStats, error) {
	raw, err := e.TelemetryJSON()
	if err != nil {
		return TelemetryStats{}, err
	}
	var out TelemetryStats
	if err := json.Unmarshal(raw, &out); err != nil {
		return TelemetryStats{}, err
	}
	return out, nil
}

// DoctorJSON 运行环境探测与内存自检并返回 JSON 报告
// 请求体
// 无
// 响应体
// UTF-8 JSON 字节切片与错误
func DoctorJSON() ([]byte, error) {
	syms, err := loadNative()
	if err == nil && syms.doctorJSON != nil {
		need := syms.doctorJSON(0, 0)
		if need < 0 {
			return nil, errors.New(lastNativeError(syms))
		}
		buf := make([]byte, int(need)+1)
		n := syms.doctorJSON(uintptr(unsafe.Pointer(&buf[0])), uintptr(len(buf)))
		if n < 0 {
			return nil, errors.New(lastNativeError(syms))
		}
		return buf[:n], nil
	}
	d := DoctorSummary{
		Passed:     true,
		Version:    "0.7.0",
		ABIVersion: 2,
		OS:         runtime.GOOS,
		Arch:       runtime.GOARCH,
		SIMDTier:   "go-fallback",
		SelfCheckItems: []DiagnosticItem{
			{Name: "go_fallback_ready", Status: "pass", Detail: "pure-Go headless fallback available"},
		},
	}
	return json.Marshal(d)
}

// RunDoctor 运行环境探测与内存自检并返回结构化 DoctorSummary
// 请求体
// 无
// 响应体
// DoctorSummary 结构体与错误
func RunDoctor() (DoctorSummary, error) {
	raw, err := DoctorJSON()
	if err != nil {
		return DoctorSummary{}, err
	}
	var out DoctorSummary
	if err := json.Unmarshal(raw, &out); err != nil {
		return DoctorSummary{}, err
	}
	return out, nil
}

const fallbackLogCap = 256

var (
	fallbackLogMu    sync.Mutex
	fallbackLogSeq   uint64
	fallbackLogStart = time.Now()
	fallbackLogs     []FlightLogEntry
)

// levelName 将日志级别编号转为字符串
// 请求体
// level 级别编号（1=debug,2=info,3=warn,4=error）
// 响应体
// 级别字符串
func levelName(level uint8) string {
	switch level {
	case 1:
		return "debug"
	case 3:
		return "warn"
	case 4:
		return "error"
	default:
		return "info"
	}
}

// WriteLog 向飞行记录仪环形日志写入一条结构化事件（无原生库时写入纯 Go 环形缓冲）
// 请求体
// level 级别（1=debug,2=info,3=warn,4=error），subsystem 子系统标签，msg 日志内容
// 响应体
// 错误信息，成功为 nil
func WriteLog(level uint8, subsystem, msg string) error {
	syms, err := loadNative()
	if err == nil && syms.logWrite != nil {
		tb := []byte(subsystem)
		mb := []byte(msg)
		var tp, mp uintptr
		if len(tb) > 0 {
			tp = uintptr(unsafe.Pointer(&tb[0]))
		}
		if len(mb) > 0 {
			mp = uintptr(unsafe.Pointer(&mb[0]))
		}
		if syms.logWrite(level, tp, uintptr(len(tb)), mp, uintptr(len(mb))) != 0 {
			return errors.New(lastNativeError(syms))
		}
		return nil
	}
	fallbackLogMu.Lock()
	defer fallbackLogMu.Unlock()
	fallbackLogSeq++
	if len(fallbackLogs) >= fallbackLogCap {
		fallbackLogs = append(fallbackLogs[:0], fallbackLogs[1:]...)
	}
	fallbackLogs = append(fallbackLogs, FlightLogEntry{
		Seq:       fallbackLogSeq,
		UptimeMs:  uint64(time.Since(fallbackLogStart).Milliseconds()),
		Level:     levelName(level),
		Subsystem: subsystem,
		Message:   msg,
	})
	return nil
}

// LogsJSON 读取飞行记录仪最近 maxEntries 条日志的 JSON（0 表示全部）
// 请求体
// maxEntries 最大返回条数
// 响应体
// UTF-8 JSON 字节切片与错误
func LogsJSON(maxEntries uint32) ([]byte, error) {
	syms, err := loadNative()
	if err == nil && syms.logsJSON != nil {
		need := syms.logsJSON(0, 0, maxEntries)
		if need < 0 {
			return nil, errors.New(lastNativeError(syms))
		}
		buf := make([]byte, int(need)+1)
		n := syms.logsJSON(uintptr(unsafe.Pointer(&buf[0])), uintptr(len(buf)), maxEntries)
		if n < 0 {
			return nil, errors.New(lastNativeError(syms))
		}
		return buf[:n], nil
	}
	fallbackLogMu.Lock()
	defer fallbackLogMu.Unlock()
	limit := int(maxEntries)
	if limit == 0 || limit > len(fallbackLogs) {
		limit = len(fallbackLogs)
	}
	start := len(fallbackLogs) - limit
	entries := make([]FlightLogEntry, limit)
	copy(entries, fallbackLogs[start:])
	return json.Marshal(FlightLogSnapshot{
		Seq:      fallbackLogSeq,
		Capacity: fallbackLogCap,
		Count:    len(entries),
		Entries:  entries,
	})
}

// RecentLogs 读取并解析飞行记录仪最近 maxEntries 条日志快照
// 请求体
// maxEntries 最大返回条数（0 表示全部）
// 响应体
// FlightLogSnapshot 结构体与错误
func RecentLogs(maxEntries uint32) (FlightLogSnapshot, error) {
	raw, err := LogsJSON(maxEntries)
	if err != nil {
		return FlightLogSnapshot{}, err
	}
	var out FlightLogSnapshot
	if err := json.Unmarshal(raw, &out); err != nil {
		return FlightLogSnapshot{}, err
	}
	return out, nil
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
