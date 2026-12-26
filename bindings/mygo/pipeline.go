package solion

import (
	"sync"
	"sync/atomic"
)

// DataPipe decouples background data producers from the UI render loop using
// single-edge wake coalescing, optional change deduplication, and hidden-page gating.
type DataPipe[T any] struct {
	mu      sync.Mutex
	latest  T
	hasNew  bool
	hasEq   bool
	eq      func(a, b T) bool
	active  atomic.Bool
	version atomic.Uint64
	seenVer atomic.Uint64
	waker   func()
}

// NewDataPipe 创建带唤醒合并与离屏页面门控的异步数据管道
// 请求体
// initial 初始快照值，waker 唤醒回调（可为 nil），eq 可选相等比较函数
// 响应体
// 数据管道指针
func NewDataPipe[T any](initial T, waker func(), eq func(a, b T) bool) *DataPipe[T] {
	p := &DataPipe[T]{
		latest: initial,
		eq:     eq,
		waker:  waker,
	}
	p.active.Store(true)
	return p
}

// Publish 写入最新快照并在页面激活时触发唤醒
// 请求体
// value 新数据快照
// 响应体
// 更新后的版本号
func (p *DataPipe[T]) Publish(value T) uint64 {
	p.mu.Lock()
	p.latest = value
	p.hasNew = true
	p.hasEq = true
	p.mu.Unlock()
	ver := p.version.Add(1)
	if p.active.Load() && p.waker != nil {
		p.waker()
	}
	return ver
}

// PublishIfChanged 仅在数据变化时发布并唤醒渲染线程
// 请求体
// value 新数据快照
// 响应体
// true 表示发生变更并发布，false 表示重复值已忽略
func (p *DataPipe[T]) PublishIfChanged(value T) bool {
	p.mu.Lock()
	if p.hasEq && p.eq != nil && p.eq(p.latest, value) {
		p.mu.Unlock()
		return false
	}
	p.latest = value
	p.hasNew = true
	p.hasEq = true
	p.mu.Unlock()
	p.version.Add(1)
	if p.active.Load() && p.waker != nil {
		p.waker()
	}
	return true
}

// SetActive 控制离屏页面门控，重新激活且有未读数据时立即补唤醒
// 请求体
// active true 启用唤醒，false 抑制唤醒
// 响应体
// 无
func (p *DataPipe[T]) SetActive(active bool) {
	was := p.active.Swap(active)
	if active && !was && p.version.Load() > p.seenVer.Load() && p.waker != nil {
		p.waker()
	}
}

// Poll 在 UI 线程拉取最新快照（无新数据返回 false）
// 请求体
// 无
// 响应体
// 最新快照值与是否存在更新
func (p *DataPipe[T]) Poll() (T, bool) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if !p.hasNew {
		return p.latest, false
	}
	p.hasNew = false
	p.seenVer.Store(p.version.Load())
	return p.latest, true
}

// Version 返回当前已发布版本号
// 请求体
// 无
// 响应体
// 版本号
func (p *DataPipe[T]) Version() uint64 {
	return p.version.Load()
}

// AsyncResult wraps the response of an AsyncFetcher along with its request ID.
type AsyncResult[Resp any] struct {
	RequestID uint64
	Payload   Resp
	Valid     bool
}

// AsyncFetcher runs background data fetches without blocking the UI thread,
// automatically superseding stale queued requests during rapid page switching.
type AsyncFetcher[Req any, Resp any] struct {
	mu         sync.Mutex
	hasPending bool
	pendingID  uint64
	pendingReq Req
	closed     bool
	notify     chan struct{}
	done       chan struct{}
	nextID     atomic.Uint64
	latestID   atomic.Uint64
	superseded atomic.Uint64
	Results    *DataPipe[AsyncResult[Resp]]
}

// NewAsyncFetcher 启动后台异步拉取协程并绑定结果数据管道
// 请求体
// waker 结果到达时的 UI 唤醒回调，handler 后台业务查询函数
// 响应体
// AsyncFetcher 实例指针
func NewAsyncFetcher[Req any, Resp any](waker func(), handler func(Req) Resp) *AsyncFetcher[Req, Resp] {
	var zero AsyncResult[Resp]
	f := &AsyncFetcher[Req, Resp]{
		notify:  make(chan struct{}, 1),
		done:    make(chan struct{}),
		Results: NewDataPipe[AsyncResult[Resp]](zero, waker, nil),
	}
	go f.run(handler)
	return f
}

// run 持续消费最新请求并丢弃过期响应
// 请求体
// handler 业务查询函数
// 响应体
// 无
func (f *AsyncFetcher[Req, Resp]) run(handler func(Req) Resp) {
	defer close(f.done)
	for {
		<-f.notify
		for {
			f.mu.Lock()
			if f.closed {
				f.mu.Unlock()
				return
			}
			if !f.hasPending {
				f.mu.Unlock()
				break
			}
			id, req := f.pendingID, f.pendingReq
			f.hasPending = false
			f.mu.Unlock()
			resp := handler(req)
			if id < f.latestID.Load() {
				f.superseded.Add(1)
				continue
			}
			f.Results.Publish(AsyncResult[Resp]{
				RequestID: id,
				Payload:   resp,
				Valid:     true,
			})
		}
	}
}

// Request 非阻塞提交最新请求，未消费的旧请求自动作废
// 请求体
// req 请求参数
// 响应体
// 本次请求序号
func (f *AsyncFetcher[Req, Resp]) Request(req Req) uint64 {
	id := f.nextID.Add(1)
	f.latestID.Store(id)
	f.mu.Lock()
	if f.hasPending {
		f.superseded.Add(1)
	}
	f.pendingID = id
	f.pendingReq = req
	f.hasPending = true
	f.mu.Unlock()
	select {
	case f.notify <- struct{}{}:
	default:
	}
	return id
}

// SupersededCount 返回被新请求覆盖或作废的旧请求总数
// 请求体
// 无
// 响应体
// 作废计数
func (f *AsyncFetcher[Req, Resp]) SupersededCount() uint64 {
	return f.superseded.Load()
}

// Close 停止后台异步拉取协程并等待退出
// 请求体
// 无
// 响应体
// 无
func (f *AsyncFetcher[Req, Resp]) Close() {
	f.mu.Lock()
	if f.closed {
		f.mu.Unlock()
		return
	}
	f.closed = true
	f.mu.Unlock()
	select {
	case f.notify <- struct{}{}:
	default:
	}
	<-f.done
}
