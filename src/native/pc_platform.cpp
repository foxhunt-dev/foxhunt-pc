#include "yellowstone_pc_platform.h"

#ifdef _WIN32

#include <algorithm>
#include <atomic>
#include <cctype>
#include <cmath>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <ctime>
#include <deque>
#include <filesystem>
#include <fstream>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
#include <vector>

namespace yellowstone::pc {

namespace {

std::atomic<PlatformLogFn>      g_log_fn{nullptr};
std::atomic<PcPauseMenuPollFn>  g_pause_menu_poll_fn{nullptr};
std::atomic<uint32_t>           g_mouse_sens_x100{0u};
std::atomic<bool>               g_pause_menu_release_mouse{false};
HMODULE                         g_self_module = nullptr;

void plat_logf(const char* fmt, ...) {
    PlatformLogFn fn = g_log_fn.load(std::memory_order_acquire);
    if (!fn) return;
    char buf[512];
    va_list ap;
    va_start(ap, fmt);
    std::vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    fn(buf);
}

bool guid_eq(const GUID& a, const GUID& b) {
    return std::memcmp(&a, &b, sizeof(GUID)) == 0;
}

std::string guid_str(const GUID& g) {
    char buf[64];
    std::snprintf(
        buf, sizeof(buf),
        "%08lx-%04x-%04x-%02x%02x-%02x%02x%02x%02x%02x%02x",
        g.Data1, g.Data2, g.Data3,
        g.Data4[0], g.Data4[1], g.Data4[2], g.Data4[3],
        g.Data4[4], g.Data4[5], g.Data4[6], g.Data4[7]);
    return std::string(buf);
}

constexpr HRESULT kHrNotSupported       = static_cast<HRESULT>(0x80070032u);
constexpr HRESULT kHrNotSufficientBuf   = static_cast<HRESULT>(0x8007007Au);
constexpr HRESULT kHrPending            = static_cast<HRESULT>(0x8000000Au);
constexpr HRESULT kHrUserNotFound       = static_cast<HRESULT>(0x89245104u);

struct PlatObject {
    const void* const* vtable;
    const char*        area;
};

ULONG __stdcall plat_addref_release(const PlatObject*) {
    return 1u;
}

template <size_t Slot>
HRESULT __stdcall plat_missing(const PlatObject* self) {
    plat_logf("[PLAT] Unimplemented method area=%s slot=0x%zX", self ? self->area : "?", Slot * 8u);
    return E_NOTIMPL;
}

HRESULT put_cstr(const char* text, size_t cap, char* buf, size_t* used) {
    const size_t len = std::strlen(text) + 1u;
    if (!buf || cap < len) return kHrNotSufficientBuf;
    std::memcpy(buf, text, len);
    if (used) *used = len;
    return S_OK;
}

uint64_t next_token() {
    static std::atomic<uint64_t> tok{1};
    return tok.fetch_add(1, std::memory_order_relaxed);
}

// ===========================================================================
// 1. Native PC Task Queue & Async Block (`xasync`)
// ===========================================================================
constexpr GUID kGuidAsync = {0x073b7dcb, 0x1fcf, 0x4030, {0x94, 0xbe, 0xe3, 0xc9, 0xeb, 0x62, 0x34, 0x28}};

struct PcAsyncBlock;
using PcTaskCallback       = void(__stdcall*)(void* context, bool canceled);
using PcMonitorCallback    = void(__stdcall*)(void* context, void* queue, uint32_t port);
using PcTerminatedCallback = void(__stdcall*)(void* context);
using PcCompletionRoutine  = void(__stdcall*)(PcAsyncBlock* block);

struct PcAsyncBlock {
    void*               queue;
    void*               context;
    PcCompletionRoutine callback;
    uint8_t             internal[32];
};

struct PcAsyncProviderData {
    PcAsyncBlock* async;
    size_t        buffer_size;
    void*         buffer;
    void*         context;
};
using PcAsyncProvider = HRESULT(__stdcall*)(uint32_t op, const PcAsyncProviderData* data);

struct PcTaskItem {
    void*          context = nullptr;
    PcTaskCallback callback = nullptr;
};

struct PcTaskPort {
    uint32_t                mode = 1; // 0=Manual, 1=ThreadPool, 2=Serialized, 3=Immediate
    std::mutex              mtx;
    std::condition_variable cv;
    std::deque<PcTaskItem>  items;
    bool                    stop = false;
    std::thread             serial_thread;

    explicit PcTaskPort(uint32_t m) : mode(m) {
        if (mode == 2u) {
            serial_thread = std::thread([this]() {
                for (;;) {
                    PcTaskItem item{};
                    {
                        std::unique_lock<std::mutex> lk(mtx);
                        cv.wait(lk, [this]() { return stop || !items.empty(); });
                        if (stop && items.empty()) break;
                        item = items.front();
                        items.pop_front();
                    }
                    if (item.callback) item.callback(item.context, false);
                }
            });
        }
    }

    ~PcTaskPort() {
        if (mode == 2u) {
            {
                std::lock_guard<std::mutex> lk(mtx);
                stop = true;
            }
            cv.notify_all();
            if (serial_thread.joinable()) serial_thread.join();
        }
    }

    void submit(PcTaskItem item) {
        if (!item.callback) return;
        if (mode == 3u) {
            item.callback(item.context, false);
        } else if (mode == 1u) {
            std::thread([item]() { item.callback(item.context, false); }).detach();
        } else {
            {
                std::lock_guard<std::mutex> lk(mtx);
                items.push_back(item);
            }
            cv.notify_one();
        }
    }

    bool dispatch_one(uint32_t timeout_ms) {
        PcTaskItem item{};
        {
            std::unique_lock<std::mutex> lk(mtx);
            if (items.empty() && timeout_ms > 0) {
                if (timeout_ms == INFINITE) {
                    cv.wait(lk, [this]() { return stop || !items.empty(); });
                } else {
                    cv.wait_for(lk, std::chrono::milliseconds(timeout_ms), [this]() { return stop || !items.empty(); });
                }
            }
            if (items.empty()) return false;
            item = items.front();
            items.pop_front();
        }
        if (item.callback) item.callback(item.context, false);
        return true;
    }
};

struct PcTaskMonitor {
    uint64_t          token = 0;
    void*             ctx   = nullptr;
    PcMonitorCallback cb    = nullptr;
};

struct PcTaskQueue {
    std::atomic<uint32_t>       refs{1};
    std::shared_ptr<PcTaskPort> work;
    std::shared_ptr<PcTaskPort> completion;
    std::atomic<bool>           terminated{false};
    std::mutex                  mon_mtx;
    std::vector<PcTaskMonitor>  monitors;

    void deliver(uint32_t port, PcTaskItem item) {
        auto& p = (port == 0u) ? work : completion;
        if (p) p->submit(item);
        std::vector<PcTaskMonitor> snap;
        {
            std::lock_guard<std::mutex> lk(mon_mtx);
            snap = monitors;
        }
        for (const auto& m : snap) {
            if (m.cb) m.cb(m.ctx, this, port);
        }
    }
};

std::mutex   g_proc_queue_mtx;
PcTaskQueue* g_proc_queue = nullptr;

PcTaskQueue* get_or_create_process_queue() {
    std::lock_guard<std::mutex> lk(g_proc_queue_mtx);
    if (!g_proc_queue) {
        g_proc_queue = new PcTaskQueue();
        g_proc_queue->work = std::make_shared<PcTaskPort>(1u);
        g_proc_queue->completion = std::make_shared<PcTaskPort>(1u);
    }
    return g_proc_queue;
}

PcTaskQueue* resolve_queue(void* q) {
    return q ? static_cast<PcTaskQueue*>(q) : get_or_create_process_queue();
}

struct PcAsyncState {
    void*           context = nullptr;
    const void*     identity = nullptr;
    PcAsyncProvider provider = nullptr;
    HRESULT         status = kHrPending;
    size_t          result_size = 0;
    bool            completed = false;
    std::mutex      mtx;
    std::condition_variable cv;
};

std::mutex                                               g_async_mtx;
std::unordered_map<PcAsyncBlock*, std::shared_ptr<PcAsyncState>> g_async_map;

void pc_async_complete_impl(PcAsyncBlock* b, HRESULT hr, size_t result_size);

void __stdcall async_work_trampoline(void* ctx, bool canceled) {
    auto* b = static_cast<PcAsyncBlock*>(ctx);
    std::shared_ptr<PcAsyncState> st;
    {
        std::lock_guard<std::mutex> lk(g_async_mtx);
        auto it = g_async_map.find(b);
        if (it != g_async_map.end()) st = it->second;
    }
    if (!st) return;
    if (canceled) {
        pc_async_complete_impl(b, E_ABORT, 0);
        return;
    }
    if (st->provider) {
        PcAsyncProviderData d{b, 0, nullptr, st->context};
        const HRESULT hr = st->provider(1u /*DoWork*/, &d);
        if (hr != kHrPending) {
            pc_async_complete_impl(b, hr, 0);
        }
    }
}

void __stdcall async_completion_trampoline(void* ctx, bool /*canceled*/) {
    auto* b = static_cast<PcAsyncBlock*>(ctx);
    if (b && b->callback) {
        b->callback(b);
    }
}

void pc_async_complete_impl(PcAsyncBlock* b, HRESULT hr, size_t result_size) {
    if (!b) return;
    std::shared_ptr<PcAsyncState> st;
    {
        std::lock_guard<std::mutex> lk(g_async_mtx);
        auto it = g_async_map.find(b);
        if (it != g_async_map.end()) st = it->second;
    }
    if (st) {
        {
            std::lock_guard<std::mutex> lk(st->mtx);
            if (st->completed) return;
            st->status = hr;
            st->result_size = result_size;
            st->completed = true;
        }
        st->cv.notify_all();
    }
    // Store status + size into block's internal area as well
    std::memcpy(b->internal, &hr, sizeof(hr));
    std::memcpy(b->internal + 8, &result_size, sizeof(result_size));

    if (b->callback) {
        PcTaskQueue* q = resolve_queue(b->queue);
        q->deliver(1u, PcTaskItem{b, &async_completion_trampoline});
    }
}

HRESULT pc_async_begin_impl(
    PcAsyncBlock* b, void* ctx, const void* id, const char* /*name*/, PcAsyncProvider prov) {
    if (!b || !prov) return E_INVALIDARG;
    auto st = std::make_shared<PcAsyncState>();
    st->context = ctx;
    st->identity = id;
    st->provider = prov;
    const HRESULT pending = kHrPending;
    std::memset(b->internal, 0, sizeof(b->internal));
    std::memcpy(b->internal, &pending, sizeof(pending));
    {
        std::lock_guard<std::mutex> lk(g_async_mtx);
        g_async_map[b] = st;
    }
    PcAsyncProviderData d{b, 0, nullptr, ctx};
    return prov(0u /*Begin*/, &d);
}

HRESULT pc_async_get_result_impl(
    PcAsyncBlock* b, const void* /*id*/, size_t buf_sz, void* buf, size_t* used) {
    if (!b) return E_INVALIDARG;
    std::shared_ptr<PcAsyncState> st;
    {
        std::lock_guard<std::mutex> lk(g_async_mtx);
        auto it = g_async_map.find(b);
        if (it != g_async_map.end()) st = it->second;
    }
    if (!st) {
        HRESULT hr = S_OK;
        std::memcpy(&hr, b->internal, sizeof(hr));
        if (SUCCEEDED(hr) && used) *used = 0;
        return hr;
    }
    {
        std::unique_lock<std::mutex> lk(st->mtx);
        if (!st->completed) return kHrPending;
    }
    if (FAILED(st->status)) return st->status;
    if (used) *used = st->result_size;
    if (st->result_size > 0) {
        if (!buf || buf_sz < st->result_size) {
            return static_cast<HRESULT>(0x8007007Au); // E_NOT_SUFFICIENT_BUFFER
        }
        if (st->provider) {
            PcAsyncProviderData d{b, buf_sz, buf, st->context};
            return st->provider(2u /*GetResult*/, &d);
        }
    }
    return st->status;
}

HRESULT __stdcall xasync_get_status(const PlatObject*, PcAsyncBlock* b, uint8_t wait) {
    if (!b) return E_INVALIDARG;
    std::shared_ptr<PcAsyncState> st;
    {
        std::lock_guard<std::mutex> lk(g_async_mtx);
        auto it = g_async_map.find(b);
        if (it != g_async_map.end()) st = it->second;
    }
    if (!st) {
        HRESULT hr = S_OK;
        std::memcpy(&hr, b->internal, sizeof(hr));
        return hr;
    }
    std::unique_lock<std::mutex> lk(st->mtx);
    if (wait != 0) {
        st->cv.wait(lk, [&]() { return st->completed; });
    }
    return st->completed ? st->status : kHrPending;
}

HRESULT __stdcall xasync_get_result_size(const PlatObject*, PcAsyncBlock* b, size_t* out) {
    if (!b || !out) return E_INVALIDARG;
    HRESULT hr = kHrPending;
    size_t sz = 0;
    std::shared_ptr<PcAsyncState> st;
    {
        std::lock_guard<std::mutex> lk(g_async_mtx);
        auto it = g_async_map.find(b);
        if (it != g_async_map.end()) st = it->second;
    }
    if (st) {
        std::lock_guard<std::mutex> lk(st->mtx);
        hr = st->completed ? st->status : kHrPending;
        sz = st->result_size;
    } else {
        std::memcpy(&hr, b->internal, sizeof(hr));
        std::memcpy(&sz, b->internal + 8, sizeof(size_t));
    }
    if (SUCCEEDED(hr)) {
        *out = sz;
    }
    return hr;
}

void __stdcall xasync_cancel(const PlatObject*, PcAsyncBlock* b) {
    pc_async_complete_impl(b, E_ABORT, 0);
}

using PcAsyncWorkFn = HRESULT(__stdcall*)(PcAsyncBlock*);
HRESULT __stdcall xasync_run_provider(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) {
        PcTaskQueue* q = resolve_queue(d->async->queue);
        q->deliver(0u, PcTaskItem{d->async, &async_work_trampoline});
        return S_OK;
    }
    if (op == 1u) {
        auto fn = reinterpret_cast<PcAsyncWorkFn>(d->context);
        return fn ? fn(d->async) : E_INVALIDARG;
    }
    return S_OK;
}

HRESULT __stdcall xasync_run(const PlatObject*, PcAsyncBlock* b, PcAsyncWorkFn work) {
    return pc_async_begin_impl(b, reinterpret_cast<void*>(work), reinterpret_cast<const void*>(&xasync_run), nullptr, &xasync_run_provider);
}

HRESULT __stdcall xasync_begin(const PlatObject*, PcAsyncBlock* b, void* ctx, const void* id, const char* name, PcAsyncProvider prov) {
    return pc_async_begin_impl(b, ctx, id, name, prov);
}

HRESULT __stdcall xasync_schedule(const PlatObject*, PcAsyncBlock* b, uint32_t delay_ms) {
    if (!b) return E_INVALIDARG;
    PcTaskQueue* q = resolve_queue(b->queue);
    if (delay_ms > 0) {
        q->refs.fetch_add(1, std::memory_order_relaxed);
        std::thread([q, b, delay_ms]() {
            Sleep(delay_ms);
            q->deliver(0u, PcTaskItem{b, &async_work_trampoline});
            if (q->refs.fetch_sub(1, std::memory_order_acq_rel) == 1u) delete q;
        }).detach();
    } else {
        q->deliver(0u, PcTaskItem{b, &async_work_trampoline});
    }
    return S_OK;
}

void __stdcall xasync_complete(const PlatObject*, PcAsyncBlock* b, HRESULT hr, size_t sz) {
    pc_async_complete_impl(b, hr, sz);
}

HRESULT __stdcall xasync_get_result(const PlatObject*, PcAsyncBlock* b, const void* id, size_t sz, void* buf, size_t* used) {
    return pc_async_get_result_impl(b, id, sz, buf, used);
}

HRESULT __stdcall xtq_create(const PlatObject*, uint32_t work_mode, uint32_t comp_mode, PcTaskQueue** out) {
    if (!out) return E_INVALIDARG;
    auto* q = new PcTaskQueue();
    q->work = std::make_shared<PcTaskPort>(work_mode);
    q->completion = std::make_shared<PcTaskPort>(comp_mode);
    *out = q;
    return S_OK;
}

HRESULT __stdcall xtq_create_composite(const PlatObject*, void* work_port, void* comp_port, PcTaskQueue** out) {
    if (!out) return E_INVALIDARG;
    auto* q = new PcTaskQueue();
    q->work = work_port ? *static_cast<std::shared_ptr<PcTaskPort>*>(work_port) : std::make_shared<PcTaskPort>(1u);
    q->completion = comp_port ? *static_cast<std::shared_ptr<PcTaskPort>*>(comp_port) : std::make_shared<PcTaskPort>(1u);
    *out = q;
    return S_OK;
}

HRESULT __stdcall xtq_get_port(const PlatObject*, PcTaskQueue* q, uint32_t port, void** out) {
    if (!out) return E_INVALIDARG;
    PcTaskQueue* rq = resolve_queue(q);
    *out = (port == 0u) ? static_cast<void*>(&rq->work) : static_cast<void*>(&rq->completion);
    return S_OK;
}

HRESULT __stdcall xtq_duplicate(const PlatObject*, PcTaskQueue* q, PcTaskQueue** out) {
    if (!out) return E_INVALIDARG;
    PcTaskQueue* rq = resolve_queue(q);
    rq->refs.fetch_add(1, std::memory_order_relaxed);
    *out = rq;
    return S_OK;
}

bool __stdcall xtq_dispatch(const PlatObject*, PcTaskQueue* q, uint32_t port, uint32_t timeout_ms) {
    PcTaskQueue* rq = resolve_queue(q);
    return (port == 0u) ? rq->work->dispatch_one(timeout_ms) : rq->completion->dispatch_one(timeout_ms);
}

void __stdcall xtq_close(const PlatObject*, PcTaskQueue* q) {
    if (!q) return;
    if (q->refs.fetch_sub(1, std::memory_order_acq_rel) == 1u) {
        delete q;
    }
}

HRESULT __stdcall xtq_submit_delayed(
    const PlatObject*, PcTaskQueue* q, uint32_t port, uint32_t delay_ms, void* ctx, PcTaskCallback cb) {
    if (!cb) return E_INVALIDARG;
    PcTaskQueue* rq = resolve_queue(q);
    if (delay_ms > 0) {
        rq->refs.fetch_add(1, std::memory_order_relaxed);
        std::thread([rq, port, delay_ms, ctx, cb]() {
            Sleep(delay_ms);
            rq->deliver(port, PcTaskItem{ctx, cb});
            if (rq->refs.fetch_sub(1, std::memory_order_acq_rel) == 1u) delete rq;
        }).detach();
    } else {
        rq->deliver(port, PcTaskItem{ctx, cb});
    }
    return S_OK;
}

HRESULT __stdcall xtq_submit(const PlatObject* s, PcTaskQueue* q, uint32_t port, void* ctx, PcTaskCallback cb) {
    return xtq_submit_delayed(s, q, port, 0u, ctx, cb);
}

HRESULT __stdcall xtq_terminate(const PlatObject*, PcTaskQueue* q, uint8_t /*wait*/, void* ctx, PcTerminatedCallback cb) {
    if (q) q->terminated.store(true, std::memory_order_release);
    if (cb) cb(ctx);
    return S_OK;
}

HRESULT __stdcall xtq_reg_monitor(const PlatObject*, PcTaskQueue* q, void* ctx, PcMonitorCallback cb, uint64_t* tok) {
    if (!cb || !tok) return E_INVALIDARG;
    PcTaskQueue* rq = resolve_queue(q);
    const uint64_t t = next_token();
    {
        std::lock_guard<std::mutex> lk(rq->mon_mtx);
        rq->monitors.push_back(PcTaskMonitor{t, ctx, cb});
    }
    *tok = t;
    return S_OK;
}

void __stdcall xtq_unreg_monitor(const PlatObject*, PcTaskQueue* q, uint64_t tok) {
    PcTaskQueue* rq = resolve_queue(q);
    std::lock_guard<std::mutex> lk(rq->mon_mtx);
    for (auto it = rq->monitors.begin(); it != rq->monitors.end(); ++it) {
        if (it->token == tok) {
            rq->monitors.erase(it);
            break;
        }
    }
}

bool __stdcall xtq_get_process_queue(const PlatObject*, PcTaskQueue** out) {
    if (!out) return false;
    PcTaskQueue* q = get_or_create_process_queue();
    q->refs.fetch_add(1, std::memory_order_relaxed);
    *out = q;
    return true;
}

void __stdcall xtq_set_process_queue(const PlatObject*, PcTaskQueue* q) {
    std::lock_guard<std::mutex> lk(g_proc_queue_mtx);
    g_proc_queue = q;
}

void __stdcall xtq_check_thread(const PlatObject*) {}

const void* const kAsyncVtable[31] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xasync_get_status),      // 0x18
    reinterpret_cast<const void*>(&xasync_get_result_size), // 0x20
    reinterpret_cast<const void*>(&xasync_cancel),          // 0x28
    reinterpret_cast<const void*>(&xasync_run),             // 0x30
    reinterpret_cast<const void*>(&xasync_begin),           // 0x38
    reinterpret_cast<const void*>(&plat_missing<8>),        // 0x40
    reinterpret_cast<const void*>(&xasync_schedule),        // 0x48
    reinterpret_cast<const void*>(&xasync_complete),        // 0x50
    reinterpret_cast<const void*>(&xasync_get_result),      // 0x58
    reinterpret_cast<const void*>(&xtq_create),             // 0x60
    reinterpret_cast<const void*>(&xtq_create_composite),   // 0x68
    reinterpret_cast<const void*>(&xtq_get_port),           // 0x70
    reinterpret_cast<const void*>(&xtq_duplicate),          // 0x78
    reinterpret_cast<const void*>(&xtq_dispatch),           // 0x80
    reinterpret_cast<const void*>(&xtq_close),              // 0x88
    reinterpret_cast<const void*>(&xtq_submit),             // 0x90
    reinterpret_cast<const void*>(&xtq_submit_delayed),     // 0x98
    reinterpret_cast<const void*>(&plat_missing<20>),       // 0xA0
    reinterpret_cast<const void*>(&plat_missing<21>),       // 0xA8
    reinterpret_cast<const void*>(&xtq_terminate),          // 0xB0
    reinterpret_cast<const void*>(&xtq_reg_monitor),        // 0xB8
    reinterpret_cast<const void*>(&xtq_unreg_monitor),      // 0xC0
    reinterpret_cast<const void*>(&xtq_get_process_queue),  // 0xC8
    reinterpret_cast<const void*>(&xtq_set_process_queue),  // 0xD0
    reinterpret_cast<const void*>(&plat_missing<27>),       // 0xD8
    reinterpret_cast<const void*>(&plat_missing<28>),       // 0xE0
    reinterpret_cast<const void*>(&xtq_check_thread),       // 0xE8
    reinterpret_cast<const void*>(&plat_missing<30>),       // 0xF0
};
const PlatObject kAsyncObj{kAsyncVtable, "task_queue"};

// ===========================================================================
// 2. Native PC System Identity (`xsystem`)
// ===========================================================================
constexpr GUID kGuidSysProv      = {0xe349bd1a, 0xfc20, 0x4e40, {0xb9, 0x9c, 0x41, 0x78, 0xcc, 0x6b, 0x40, 0x9f}};
constexpr GUID kGuidSysIid       = {0x6fd71f09, 0x7513, 0x49f0, {0x89, 0xbc, 0xbf, 0xaf, 0x5d, 0xf6, 0xf8, 0x52}};
constexpr GUID kGuidSysIid2026   = {0x1861cf2e, 0xe18b, 0x4834, {0xa9, 0xf5, 0xb4, 0xa4, 0xe6, 0xef, 0xb4, 0xcf}};
constexpr GUID kGuidAnalytics    = {0xb884675d, 0xb738, 0x4a9c, {0x81, 0x5d, 0x9a, 0x9a, 0x1e, 0x0c, 0x6c, 0x9b}};

HRESULT __stdcall xsys_console_id(const PlatObject*, size_t sz, char* buf, size_t* used) {
    return put_cstr("00000000000000000000000000000000000001", sz, buf, used);
}
HRESULT __stdcall xsys_sandbox_id(const PlatObject*, size_t sz, char* buf, size_t* used) {
    return put_cstr("RETAIL", sz, buf, used);
}
HRESULT __stdcall xsys_device_id(const PlatObject*, size_t sz, char* buf, size_t* used) {
    return put_cstr("WWVsbG93c3RvbmUgTmF0aXZlIFBDIDIwMjYh", sz, buf, used);
}

struct PcAnalyticsInfo {
    uint16_t os_ver[4];
    uint16_t host_ver[4];
    char     family[64];
    char     form[64];
};

static bool want_series_s() {
    char buf[32] = {};
    if (GetEnvironmentVariableA("YS_CONSOLE", buf, sizeof(buf)) > 0) {
        return (_stricmp(buf, "series-s") == 0 || _stricmp(buf, "s") == 0 || _stricmp(buf, "lockhart") == 0);
    }
    return false;
}

PcAnalyticsInfo* __stdcall xsys_analytics_info(const PlatObject*, PcAnalyticsInfo* out) {
    if (out) {
        std::memset(out, 0, sizeof(*out));
        out->os_ver[0] = 10; out->os_ver[2] = 22000;
        out->host_ver[0] = 10; out->host_ver[2] = 22000;
        std::memcpy(out->family, "Xbox", 5);
        if (want_series_s()) {
            std::memcpy(out->form, "Xbox Series S", 14);
        } else {
            std::memcpy(out->form, "Xbox Series X", 14);
        }
    }
    return out;
}

const void* const kSysVtable[6] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xsys_console_id),
    reinterpret_cast<const void*>(&xsys_sandbox_id),
    reinterpret_cast<const void*>(&xsys_device_id),
};
const PlatObject kSysObj{kSysVtable, "system"};

const void* const kAnalyticsVtable[4] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xsys_analytics_info),
};
const PlatObject kAnalyticsObj{kAnalyticsVtable, "analytics"};

// ===========================================================================
// 3. Native PC Title / Features / Events (`xgame`)
// ===========================================================================
constexpr GUID kGuidTitleProv = {0x973a344e, 0x24bf, 0x4d0f, {0x84, 0x57, 0x56, 0xc5, 0x34, 0x89, 0x2b, 0x29}};
constexpr GUID kGuidTitleIid  = {0x2549f142, 0x6419, 0x4a06, {0x97, 0xb5, 0x93, 0x1a, 0xab, 0x7c, 0x2f, 0x34}};
constexpr GUID kGuidFeatures  = {0x8836fe87, 0xedb9, 0x4fe3, {0x8d, 0xad, 0x05, 0xf0, 0xd2, 0xcd, 0x5b, 0x40}};
constexpr GUID kGuidInvites   = {0x0651aae2, 0x4012, 0x4077, {0xbf, 0x84, 0x8b, 0x90, 0x97, 0x09, 0x0e, 0x2c}};
constexpr GUID kGuidEvents    = {0xbbfbdcc7, 0xbfe7, 0x409b, {0xa5, 0xca, 0xed, 0xf0, 0x54, 0x96, 0x0b, 0x4d}};

HRESULT __stdcall xgame_title_id(const PlatObject*, uint32_t* out) {
    if (!out) return E_INVALIDARG;
    *out = 0x59535043u; // "YSPC"
    return S_OK;
}
bool __stdcall xgame_feature_available(const PlatObject*, uint32_t feature) {
    return feature != 17u && feature != 21u && feature <= 21u;
}
HRESULT __stdcall xgame_register(const PlatObject*, void*, void*, void*, uint64_t* tok) {
    if (tok) *tok = next_token();
    return S_OK;
}
bool __stdcall xgame_unregister(const PlatObject*, uint64_t, bool) { return true; }
HRESULT __stdcall xgame_write_event(const PlatObject*, void*, const char*, const char*, const char*, const char*, const char*) {
    return S_OK;
}

const void* const kTitleVtable[5] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xgame_title_id),
    reinterpret_cast<const void*>(&plat_missing<4>),
};
const PlatObject kTitleObj{kTitleVtable, "title"};

const void* const kFeaturesVtable[4] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xgame_feature_available),
};
const PlatObject kFeaturesObj{kFeaturesVtable, "features"};

const void* const kInvitesVtable[5] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xgame_register),
    reinterpret_cast<const void*>(&xgame_unregister),
};
const PlatObject kInvitesObj{kInvitesVtable, "invites"};

const void* const kEventsVtable[4] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xgame_write_event),
};
const PlatObject kEventsObj{kEventsVtable, "events"};

// ===========================================================================
// 4. Native PC Local User (`xuser` — offline standalone PC profile)
// ===========================================================================
constexpr GUID kGuidUserProv     = {0x01acd177, 0x91f9, 0x4763, {0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0}};
constexpr GUID kGuidUserIid      = {0xeb9bf948, 0x18dc, 0x4d82, {0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0}};
constexpr GUID kGuidGamertagIid  = {0xcef4fac0, 0x7676, 0x4a94, {0xa1, 0x19, 0x4c, 0x43, 0xf9, 0xeb, 0x5b, 0x74}};

static uint8_t g_local_user_sentinel = 1;
void* local_user_handle() { return &g_local_user_sentinel; }

HRESULT __stdcall xuser_add_provider(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) {
        pc_async_complete_impl(d->async, S_OK, sizeof(void*));
    } else if (op == 2u && d->buffer && d->buffer_size >= sizeof(void*)) {
        void* h = local_user_handle();
        std::memcpy(d->buffer, &h, sizeof(void*));
    }
    return S_OK;
}

HRESULT __stdcall xuser_duplicate(const PlatObject*, void*, void** out) {
    if (!out) return E_INVALIDARG;
    *out = local_user_handle();
    return S_OK;
}
void __stdcall xuser_close(const PlatObject*, void*) {}
int32_t __stdcall xuser_compare(const PlatObject*, void* a, void* b) { return a == b ? 0 : 1; }
HRESULT __stdcall xuser_add_async(const PlatObject*, uint32_t, PcAsyncBlock* b) {
    return pc_async_begin_impl(b, nullptr, &g_local_user_sentinel, nullptr, &xuser_add_provider);
}
HRESULT __stdcall xuser_add_result(const PlatObject*, PcAsyncBlock* b, void** out) {
    return pc_async_get_result_impl(b, &g_local_user_sentinel, sizeof(void*), out, nullptr);
}
HRESULT __stdcall xuser_get_local_id(const PlatObject*, void*, uint64_t* out) {
    if (!out) return E_INVALIDARG;
    *out = 1ULL;
    return S_OK;
}
HRESULT __stdcall xuser_find_by_local_id(const PlatObject*, uint64_t id, void** out) {
    if (!out) return E_INVALIDARG;
    if (id != 1ULL) return kHrUserNotFound;
    *out = local_user_handle();
    return S_OK;
}
HRESULT __stdcall xuser_get_id(const PlatObject*, void*, uint64_t* out) {
    if (!out) return E_INVALIDARG;
    *out = 0x0009000000000001ULL;
    return S_OK;
}
HRESULT __stdcall xuser_find_by_id(const PlatObject*, uint64_t id, void** out) {
    if (!out) return E_INVALIDARG;
    if (id != 0x0009000000000001ULL) return kHrUserNotFound;
    *out = local_user_handle();
    return S_OK;
}
HRESULT __stdcall xuser_get_is_guest(const PlatObject*, void*, bool* out) {
    if (!out) return E_INVALIDARG;
    *out = false;
    return S_OK;
}
HRESULT __stdcall xuser_get_state(const PlatObject*, void*, uint32_t* out) {
    if (!out) return E_INVALIDARG;
    *out = 0u; // SignedIn
    return S_OK;
}
HRESULT __stdcall xuser_get_gamertag(const PlatObject*, void*, uint32_t comp, size_t sz, char* buf, size_t* used) {
    return put_cstr(comp == 2u ? "" : "Player", sz, buf, used);
}
HRESULT __stdcall xuser_get_age_group(const PlatObject*, void*, uint32_t* out) {
    if (!out) return E_INVALIDARG;
    *out = 3u; // Adult
    return S_OK;
}
HRESULT __stdcall xuser_check_privilege(const PlatObject*, void*, uint32_t, uint32_t, bool* has, uint32_t* reason) {
    if (has) *has = true;
    if (reason) *reason = 0u;
    return S_OK;
}
HRESULT __stdcall xuser_register(const PlatObject*, void*, void*, void*, uint64_t* tok) {
    if (tok) *tok = next_token();
    return S_OK;
}
bool __stdcall xuser_unregister(const PlatObject*, uint64_t, bool) {
    return true;
}

const void* const kUserVtable[35] = {
    reinterpret_cast<const void*>(&plat_missing<0>),      // 0x00 QueryInterface
    reinterpret_cast<const void*>(&plat_addref_release),  // 0x08 AddRef
    reinterpret_cast<const void*>(&plat_addref_release),  // 0x10 Release
    reinterpret_cast<const void*>(&xuser_duplicate),      // 0x18
    reinterpret_cast<const void*>(&xuser_close),          // 0x20
    reinterpret_cast<const void*>(&xuser_compare),        // 0x28
    reinterpret_cast<const void*>(&plat_missing<6>),      // 0x30 max users
    reinterpret_cast<const void*>(&xuser_add_async),      // 0x38
    reinterpret_cast<const void*>(&xuser_add_result),     // 0x40
    reinterpret_cast<const void*>(&xuser_get_local_id),   // 0x48
    reinterpret_cast<const void*>(&xuser_find_by_local_id),// 0x50
    reinterpret_cast<const void*>(&xuser_get_id),         // 0x58
    reinterpret_cast<const void*>(&xuser_find_by_id),     // 0x60
    reinterpret_cast<const void*>(&xuser_get_is_guest),   // 0x68
    reinterpret_cast<const void*>(&xuser_get_state),      // 0x70
    reinterpret_cast<const void*>(&xuser_get_gamertag),   // 0x78
    reinterpret_cast<const void*>(&plat_missing<16>),     // 0x80
    reinterpret_cast<const void*>(&plat_missing<17>),     // 0x88
    reinterpret_cast<const void*>(&plat_missing<18>),     // 0x90
    reinterpret_cast<const void*>(&xuser_get_age_group),  // 0x98
    reinterpret_cast<const void*>(&xuser_check_privilege),// 0xA0
    reinterpret_cast<const void*>(&plat_missing<21>),     // 0xA8
    reinterpret_cast<const void*>(&plat_missing<22>),     // 0xB0
    reinterpret_cast<const void*>(&plat_missing<23>),     // 0xB8
    reinterpret_cast<const void*>(&plat_missing<24>),     // 0xC0
    reinterpret_cast<const void*>(&plat_missing<25>),     // 0xC8
    reinterpret_cast<const void*>(&plat_missing<26>),     // 0xD0
    reinterpret_cast<const void*>(&plat_missing<27>),     // 0xD8
    reinterpret_cast<const void*>(&plat_missing<28>),     // 0xE0
    reinterpret_cast<const void*>(&plat_missing<29>),     // 0xE8
    reinterpret_cast<const void*>(&plat_missing<30>),     // 0xF0
    reinterpret_cast<const void*>(&plat_missing<31>),     // 0xF8
    reinterpret_cast<const void*>(&plat_missing<32>),     // 0x100
    reinterpret_cast<const void*>(&xuser_register),       // 0x108 change event
    reinterpret_cast<const void*>(&xuser_unregister),     // 0x110
};
const PlatObject kUserObj{kUserVtable, "user"};

const void* const kGamertagVtable[4] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xuser_get_gamertag),
};
const PlatObject kGamertagObj{kGamertagVtable, "user_gamertag"};

// ===========================================================================
// 5. Native PC Networking (`xnetworking` — offline initialized PC stack)
// ===========================================================================
constexpr GUID kGuidNetProv    = {0x37e56907, 0x2f10, 0x41e8, {0xb7, 0x2f, 0x36, 0xed, 0xb1, 0x85, 0x33, 0x1a}};
constexpr GUID kGuidNetIid2026 = {0xbf2346b2, 0x39af, 0x4658, {0xb5, 0xea, 0x44, 0x71, 0x3c, 0x7e, 0x83, 0xb3}};
constexpr HRESULT kHrUnreachable = static_cast<HRESULT>(0x800704CFu);

struct PcConnectivityHint {
    uint32_t level;
    uint32_t cost;
    uint32_t iface_type;
    bool     initialized;
    bool     approaching_limit;
    bool     over_limit;
    bool     roaming;
};

static uint8_t g_net_port_id = 1;
static uint8_t g_net_sec_id = 1;

HRESULT __stdcall xnet_udp_port(const PlatObject*, uint16_t* out) {
    if (!out) return E_INVALIDARG;
    *out = 3074u;
    return S_OK;
}
HRESULT __stdcall xnet_port_provider(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) pc_async_complete_impl(d->async, S_OK, sizeof(uint16_t));
    else if (op == 2u && d->buffer && d->buffer_size >= sizeof(uint16_t)) {
        const uint16_t port = 3074u;
        std::memcpy(d->buffer, &port, sizeof(port));
    }
    return S_OK;
}
HRESULT __stdcall xnet_udp_port_async(const PlatObject*, PcAsyncBlock* b) {
    return pc_async_begin_impl(b, nullptr, &g_net_port_id, nullptr, &xnet_port_provider);
}
HRESULT __stdcall xnet_udp_port_result(const PlatObject*, PcAsyncBlock* b, uint16_t* out) {
    return pc_async_get_result_impl(b, &g_net_port_id, sizeof(uint16_t), out, nullptr);
}
HRESULT __stdcall xnet_sec_provider(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) pc_async_complete_impl(d->async, kHrUnreachable, 0);
    return S_OK;
}
HRESULT __stdcall xnet_sec_async(const PlatObject*, const char*, PcAsyncBlock* b) {
    return pc_async_begin_impl(b, nullptr, &g_net_sec_id, nullptr, &xnet_sec_provider);
}
HRESULT __stdcall xnet_sec_size(const PlatObject* s, PcAsyncBlock* b, size_t* out) {
    return xasync_get_result_size(s, b, out);
}
HRESULT __stdcall xnet_sec_result(const PlatObject*, PcAsyncBlock* b, size_t sz, size_t* used, uint8_t* buf, void**) {
    return pc_async_get_result_impl(b, &g_net_sec_id, sz, buf, used);
}
HRESULT __stdcall xnet_verify_cert(const PlatObject*, void*, const void*) { return kHrUnreachable; }
HRESULT __stdcall xnet_conn_hint(const PlatObject*, PcConnectivityHint* out) {
    if (!out) return E_INVALIDARG;
    *out = PcConnectivityHint{1u, 0u, 0u, true, false, false, false};
    return S_OK;
}
HRESULT __stdcall xnet_register(const PlatObject*, void*, void*, void*, uint64_t* tok) {
    if (tok) *tok = next_token();
    return S_OK;
}
bool __stdcall xnet_unregister(const PlatObject*, uint64_t, bool) { return true; }

const void* const kNetVtable[18] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xnet_udp_port),        // 0x18
    reinterpret_cast<const void*>(&xnet_udp_port_async),  // 0x20
    reinterpret_cast<const void*>(&xnet_udp_port_result), // 0x28
    reinterpret_cast<const void*>(&plat_missing<6>),      // 0x30
    reinterpret_cast<const void*>(&plat_missing<7>),      // 0x38
    reinterpret_cast<const void*>(&xnet_sec_async),       // 0x40
    reinterpret_cast<const void*>(&xnet_sec_size),        // 0x48
    reinterpret_cast<const void*>(&xnet_sec_result),      // 0x50
    reinterpret_cast<const void*>(&plat_missing<11>),     // 0x58
    reinterpret_cast<const void*>(&plat_missing<12>),     // 0x60
    reinterpret_cast<const void*>(&plat_missing<13>),     // 0x68
    reinterpret_cast<const void*>(&xnet_verify_cert),     // 0x70
    reinterpret_cast<const void*>(&xnet_conn_hint),       // 0x78
    reinterpret_cast<const void*>(&xnet_register),        // 0x80
    reinterpret_cast<const void*>(&xnet_unregister),      // 0x88
};
const PlatObject kNetObj{kNetVtable, "networking"};

// ===========================================================================
// 6. Native PC Persistent Storage, Package & Display (`storage`, `xpackage`, `display`)
// ===========================================================================
constexpr GUID kGuidStorageProv = {0xf4faf4d4, 0x2d04, 0x4fce, {0xb3, 0xe0, 0x47, 0x4a, 0x71, 0x3a, 0x3e, 0x84}};
constexpr GUID kGuidStorageIid1 = {0xd29411df, 0x0794, 0x4553, {0x8b, 0x27, 0x95, 0xfc, 0x02, 0xd0, 0xf7, 0x5d}};
constexpr GUID kGuidStorageIid2 = {0x41a4e10c, 0x5a7e, 0x41d9, {0x8c, 0x37, 0x37, 0xbd, 0xe6, 0x2a, 0x07, 0xd6}};
constexpr GUID kGuidPkgProv     = {0xaf406016, 0xe850, 0x4aa8, {0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e}};
constexpr GUID kGuidPkgIid2026  = {0x0b9d556e, 0xab70, 0x43f4, {0xba, 0xa0, 0x99, 0x99, 0xac, 0x4c, 0xb0, 0x40}};
constexpr GUID kGuidHdrProv     = {0x03f0fe74, 0xfdd9, 0x4e5c, {0xb6, 0x30, 0xf9, 0x33, 0x9c, 0x47, 0xac, 0xc5}};
constexpr GUID kGuidHdrIid      = {0x35f07670, 0x706e, 0x4bfb, {0x94, 0x76, 0x09, 0x07, 0x98, 0xc5, 0xeb, 0xf3}};
constexpr GUID kGuidShell       = {0x1b339674, 0x328d, 0x4283, {0xa2, 0x00, 0x31, 0x71, 0xf1, 0x8d, 0x36, 0x39}};

const std::string& pc_storage_dir() {
    static const std::string dir = []() -> std::string {
        char env_buf[MAX_PATH] = {};
        const DWORD env_len = GetEnvironmentVariableA("YS_STORAGE_DIR", env_buf, MAX_PATH);
        if (env_len > 0 && env_len < MAX_PATH) {
            std::string s(env_buf, env_len);
            if (!s.empty() && s.back() != '\\' && s.back() != '/') {
                s.push_back('\\');
            }
            CreateDirectoryA(s.c_str(), nullptr);
            return s;
        }
        char mod_path[MAX_PATH] = {};
        HMODULE self_mod = nullptr;
        if (GetModuleHandleExA(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                reinterpret_cast<LPCSTR>(&pc_storage_dir),
                &self_mod) && self_mod) {
            GetModuleFileNameA(self_mod, mod_path, MAX_PATH);
        } else {
            GetModuleFileNameA(nullptr, mod_path, MAX_PATH);
        }
        std::string s(mod_path);
        const size_t slash = s.find_last_of("\\/");
        if (slash != std::string::npos) {
            s.resize(slash + 1);
        } else {
            s.clear();
        }
        s += "pc_storage\\";
        CreateDirectoryA(s.c_str(), nullptr);
        return s;
    }();
    return dir;
}

struct PcSpaceInfo {
    uint64_t avail_free;
    uint64_t total_free;
    uint64_t used;
    uint64_t total;
};

HRESULT __stdcall xstor_path_size(const PlatObject*, size_t* out) {
    if (!out) return E_INVALIDARG;
    *out = pc_storage_dir().size() + 1;
    return S_OK;
}
HRESULT __stdcall xstor_path(const PlatObject*, size_t sz, char* buf, size_t* used) {
    const std::string& dir = pc_storage_dir();
    CreateDirectoryA(dir.c_str(), nullptr);
    return put_cstr(dir.c_str(), sz, buf, used);
}
HRESULT __stdcall xstor_space(const PlatObject*, PcSpaceInfo* out) {
    if (!out) return E_INVALIDARG;
    constexpr uint64_t kQuota = 4ULL * 1024ULL * 1024ULL * 1024ULL;
    *out = PcSpaceInfo{kQuota, kQuota, 0ULL, kQuota};
    return S_OK;
}

const void* const kStorageVtable[8] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xstor_path_size),
    reinterpret_cast<const void*>(&xstor_path),
    reinterpret_cast<const void*>(&xstor_space),
    reinterpret_cast<const void*>(&plat_missing<6>),
    reinterpret_cast<const void*>(&plat_missing<7>),
};
const PlatObject kStorageObj{kStorageVtable, "storage"};

static uint8_t g_pkg_monitor_sentinel = 1;
struct PcPkgProgress {
    uint64_t total;
    uint64_t installed;
    uint64_t launch;
    bool     launchable;
    bool     completed;
};

HRESULT __stdcall xpkg_cur_id(const PlatObject*, size_t sz, char* buf) {
    return put_cstr("59535043", sz, buf, nullptr);
}
bool __stdcall xpkg_is_packaged(const PlatObject*) { return true; }
HRESULT __stdcall xpkg_create_mon(const PlatObject*, const char*, uint32_t, const void*, uint32_t, const void*, void** out) {
    if (!out) return E_INVALIDARG;
    *out = &g_pkg_monitor_sentinel;
    return S_OK;
}
void __stdcall xpkg_close_mon(const PlatObject*, const void*) {}
void __stdcall xpkg_progress(const PlatObject*, const void*, PcPkgProgress* out) {
    if (out) *out = PcPkgProgress{1ULL << 30, 1ULL << 30, 1ULL << 30, true, true};
}
HRESULT __stdcall xpkg_reg_prog(const PlatObject*, const void*, void*, void*, uint64_t* tok) {
    if (tok) *tok = next_token();
    return S_OK;
}
HRESULT __stdcall xpkg_avail(const PlatObject*, const char*, uint32_t, const void*, uint32_t* out) {
    if (out) *out = 0u; // Ready
    return S_OK;
}
HRESULT __stdcall xpkg_ok_id(const PlatObject*, const char*, uint32_t, const void*) { return S_OK; }
HRESULT __stdcall xpkg_est_dl(const PlatObject*, const char*, uint32_t, const void*, uint64_t* bytes, bool* confirm) {
    if (bytes) *bytes = 0;
    if (confirm) *confirm = false;
    return S_OK;
}
HRESULT __stdcall xpkg_enum(const PlatObject*, uint32_t, uint32_t, void*, const void*) { return S_OK; }

const void* const kPkgVtable[40] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xpkg_cur_id),     // 0x18
    reinterpret_cast<const void*>(&xpkg_is_packaged),// 0x20
    reinterpret_cast<const void*>(&xpkg_create_mon), // 0x28
    reinterpret_cast<const void*>(&xpkg_close_mon),  // 0x30
    reinterpret_cast<const void*>(&xpkg_progress),   // 0x38
    reinterpret_cast<const void*>(&plat_missing<8>),
    reinterpret_cast<const void*>(&xpkg_reg_prog),   // 0x48
    reinterpret_cast<const void*>(&plat_missing<10>),
    reinterpret_cast<const void*>(&plat_missing<11>),
    reinterpret_cast<const void*>(&xpkg_avail),      // 0x60
    reinterpret_cast<const void*>(&plat_missing<13>),
    reinterpret_cast<const void*>(&xpkg_ok_id),      // 0x70
    reinterpret_cast<const void*>(&plat_missing<15>),
    reinterpret_cast<const void*>(&plat_missing<16>),
    reinterpret_cast<const void*>(&plat_missing<17>),
    reinterpret_cast<const void*>(&xpkg_est_dl),     // 0x90
    reinterpret_cast<const void*>(&xpkg_ok_id),      // 0x98
    reinterpret_cast<const void*>(&plat_missing<20>),
    reinterpret_cast<const void*>(&plat_missing<21>),
    reinterpret_cast<const void*>(&plat_missing<22>),
    reinterpret_cast<const void*>(&plat_missing<23>),
    reinterpret_cast<const void*>(&plat_missing<24>),
    reinterpret_cast<const void*>(&plat_missing<25>),
    reinterpret_cast<const void*>(&plat_missing<26>),
    reinterpret_cast<const void*>(&plat_missing<27>),
    reinterpret_cast<const void*>(&plat_missing<28>),
    reinterpret_cast<const void*>(&plat_missing<29>),
    reinterpret_cast<const void*>(&plat_missing<30>),
    reinterpret_cast<const void*>(&plat_missing<31>),
    reinterpret_cast<const void*>(&plat_missing<32>),
    reinterpret_cast<const void*>(&plat_missing<33>),
    reinterpret_cast<const void*>(&plat_missing<34>),
    reinterpret_cast<const void*>(&plat_missing<35>),
    reinterpret_cast<const void*>(&plat_missing<36>),
    reinterpret_cast<const void*>(&plat_missing<37>),
    reinterpret_cast<const void*>(&plat_missing<38>),
    reinterpret_cast<const void*>(&xpkg_enum),       // 0x138
};
const PlatObject kPkgObj{kPkgVtable, "package"};

uint32_t __stdcall xdisp_try_hdr(const PlatObject*, uint32_t, void*) { return 2u; /* SDR */ }
const void* const kHdrVtable[5] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_missing<3>),
    reinterpret_cast<const void*>(&xdisp_try_hdr),
};
const PlatObject kHdrObj{kHdrVtable, "hdr"};

HRESULT __stdcall xshell_launch_uri(const PlatObject*, void*, const char*) { return kHrNotSupported; }
HRESULT __stdcall xshell_acq_def(const PlatObject*, void** out) {
    if (out) *out = reinterpret_cast<void*>(static_cast<uintptr_t>(1));
    return S_OK;
}
void __stdcall xshell_cls_def(const PlatObject*, void*) {}
const void* const kShellVtable[6] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&xshell_launch_uri),
    reinterpret_cast<const void*>(&xshell_acq_def),
    reinterpret_cast<const void*>(&xshell_cls_def),
};
const PlatObject kShellObj{kShellVtable, "shell"};

// ===========================================================================
// 7. Native PC COM `IGameInput` Hub (Live XInput + Keyboard + Rumble)
// ===========================================================================
constexpr HRESULT kHrDeviceDisconnected = static_cast<HRESULT>(0x838A0001u);
constexpr HRESULT kHrDeviceNotFound     = static_cast<HRESULT>(0x838A0002u);
constexpr HRESULT kHrReadingNotFound    = static_cast<HRESULT>(0x838A0003u);
constexpr HRESULT kHrReferenceTooOld    = static_cast<HRESULT>(0x838A0004u);

constexpr uint32_t kGiKindKeyboard      = 0x00000010u;
constexpr uint32_t kGiKindGamepad       = 0x00040000u;
constexpr uint32_t kGiStatusConnected   = 0x00000003u;
constexpr uint32_t kGiAsyncEnum         = 1u;

// GameInputGamepadButtons
constexpr uint32_t kGiBtnMenu           = 0x0001u;
constexpr uint32_t kGiBtnView           = 0x0002u;
constexpr uint32_t kGiBtnA              = 0x0004u;
constexpr uint32_t kGiBtnB              = 0x0008u;
constexpr uint32_t kGiBtnX              = 0x0010u;
constexpr uint32_t kGiBtnY              = 0x0020u;
constexpr uint32_t kGiBtnUp             = 0x0040u;
constexpr uint32_t kGiBtnDown           = 0x0080u;
constexpr uint32_t kGiBtnLeft           = 0x0100u;
constexpr uint32_t kGiBtnRight          = 0x0200u;
constexpr uint32_t kGiBtnLB             = 0x0400u;
constexpr uint32_t kGiBtnRB             = 0x0800u;
constexpr uint32_t kGiBtnLStick         = 0x1000u;
constexpr uint32_t kGiBtnRStick         = 0x2000u;

struct GiPadState {
    uint32_t buttons       = 0;
    float    left_trigger  = 0.0f;
    float    right_trigger = 0.0f;
    float    left_x        = 0.0f;
    float    left_y        = 0.0f;
    float    right_x       = 0.0f;
    float    right_y       = 0.0f;
};
static_assert(sizeof(GiPadState) == 28, "GameInputGamepadState ABI size");

struct GiKeyState {
    uint32_t scan_code   = 0;
    uint32_t code_point  = 0;
    uint8_t  virtual_key = 0;
    bool     dead_key    = false;
    uint8_t  pad[2]      = {0, 0};
};
static_assert(sizeof(GiKeyState) == 12, "GameInputKeyState ABI size");

struct GiDeviceInfo {
    uint32_t size            = 0;
    uint16_t vendor          = 0;
    uint16_t product         = 0;
    uint16_t revision        = 0;
    uint8_t  iface           = 0;
    uint8_t  collection      = 0;
    uint16_t usage[2]        = {};
    uint16_t versions[8]     = {};
    uint8_t  id[32]          = {};
    uint8_t  root_id[32]     = {};
    int32_t  family          = 0;
    uint32_t capabilities    = 0;
    uint32_t supported_input = 0;
    uint32_t rumble_motors   = 0;
    uint64_t rest[26]        = {};
};
static_assert(offsetof(GiDeviceInfo, id) == 0x20, "GameInputDeviceInfo::deviceId offset");

struct GiDevice;
struct GiReading;

struct GiXInputGamepad {
    uint16_t wButtons;
    uint8_t  bLeftTrigger;
    uint8_t  bRightTrigger;
    int16_t  sThumbLX;
    int16_t  sThumbLY;
    int16_t  sThumbRX;
    int16_t  sThumbRY;
};
struct GiXInputState {
    uint32_t        dwPacketNumber;
    GiXInputGamepad Gamepad;
};
struct GiXInputVibration {
    uint16_t wLeftMotorSpeed;
    uint16_t wRightMotorSpeed;
};
using GiXInputGetStateFn = DWORD(WINAPI*)(DWORD, GiXInputState*);
using GiXInputSetStateFn = DWORD(WINAPI*)(DWORD, GiXInputVibration*);

struct GiDevice {
    const void* const* vtable;
    uint32_t           index;
    GiDeviceInfo       info;
};

struct GiReading {
    const void* const*      vtable;
    std::atomic<uint32_t>   refs;
    const GiDevice*         device;
    uint32_t                kind;
    uint64_t                sequence;
    uint64_t                timestamp;
    GiPadState              pad;
    std::vector<GiKeyState> keys;
};

using GiDeviceCallbackFn = void(__stdcall*)(uint64_t, void*, const GiDevice*, uint64_t, uint32_t, uint32_t);

struct GiDevCallbackReg {
    uint64_t           token;
    const GiDevice*    filter_device;
    uint32_t           kind;
    uint32_t           status;
    void*              context;
    GiDeviceCallbackFn fn;
};

struct GiPendingEvent {
    GiDevCallbackReg reg;
    const GiDevice*  device;
    uint64_t         timestamp;
    uint32_t         current;
    uint32_t         previous;
};

uint64_t gi_now_us() {
    LARGE_INTEGER qpc{}, freq{};
    QueryPerformanceCounter(&qpc);
    QueryPerformanceFrequency(&freq);
    return freq.QuadPart ? static_cast<uint64_t>((qpc.QuadPart * 1000000LL) / freq.QuadPart) : 0ULL;
}

bool gi_process_has_focus() {
    HWND fg = GetForegroundWindow();
    if (!fg) return false;
    DWORD pid = 0;
    GetWindowThreadProcessId(fg, &pid);
    return pid == GetCurrentProcessId();
}

// ---- Native Sony DualSense / DualSense Edge / DualShock 4 HID (USB + Bluetooth) ----
struct PsHidAttributes {
    ULONG  Size;
    USHORT VendorID;
    USHORT ProductID;
    USHORT VersionNumber;
};

struct PsHidCaps {
    USHORT Usage;
    USHORT UsagePage;
    USHORT InputReportByteLength;
    USHORT OutputReportByteLength;
    USHORT FeatureReportByteLength;
    USHORT Reserved[17];
    USHORT NumberLinkCollectionNodes;
    USHORT NumberInputButtonCaps;
    USHORT NumberInputValueCaps;
    USHORT NumberInputDataIndices;
    USHORT NumberOutputButtonCaps;
    USHORT NumberOutputValueCaps;
    USHORT NumberOutputDataIndices;
    USHORT NumberFeatureButtonCaps;
    USHORT NumberFeatureValueCaps;
    USHORT NumberFeatureDataIndices;
};

struct PsSpDevInterfaceData {
    DWORD     cbSize;
    GUID      InterfaceClassGuid;
    DWORD     Flags;
    ULONG_PTR Reserved;
};

struct PsSpDevInterfaceDetailW {
    DWORD   cbSize;
    wchar_t DevicePath[1];
};

enum class PsPadKind : uint8_t {
    None = 0,
    DualShock4 = 1,
    DualSense = 2,
};

struct PsHidState {
    std::mutex             mtx;
    bool                   connected       = false;
    PsPadKind              kind            = PsPadKind::None;
    bool                   bluetooth       = false;
    GiPadState             pad             = {};
    std::atomic<uint32_t>  rumble_packed{0u}; // low | (high << 16)
    std::atomic<uint32_t>  rumble_seq{0u};
    std::atomic<bool>      started{false};
};

PsHidState g_ps_hid;

uint32_t ps_crc32_bt(const uint8_t* data, size_t len) {
    uint32_t crc = 0xFFFFFFFFu;
    auto feed = [&crc](uint8_t byte) {
        crc ^= static_cast<uint32_t>(byte);
        for (int b = 0; b < 8; ++b) {
            const uint32_t mask = 0u - (crc & 1u);
            crc = (crc >> 1) ^ (0xEDB88320u & mask);
        }
    };
    feed(0xA2u); // Sony Bluetooth HID output report seed
    for (size_t i = 0; i < len; ++i) feed(data[i]);
    return ~crc;
}

bool ps_parse_report(PsPadKind kind, const uint8_t* report, size_t len, bool bluetooth, GiPadState& out) {
    if (!report || len < 10u) return false;
    const uint8_t rid = report[0];
    size_t sticks = 0, triggers = 0, buttons = 0;
    if (kind == PsPadKind::DualSense) {
        if (rid == 0x01u && !bluetooth)      { sticks = 1; triggers = 5; buttons = 8; }
        else if (rid == 0x31u && bluetooth)  { sticks = 2; triggers = 6; buttons = 9; }
        else if (rid == 0x01u && bluetooth)  { sticks = 1; triggers = 8; buttons = 5; }
        else return false;
    } else if (kind == PsPadKind::DualShock4) {
        if (rid == 0x01u)      { sticks = 1; triggers = 8;  buttons = 5; }
        else if (rid == 0x11u) { sticks = 3; triggers = 10; buttons = 7; }
        else return false;
    } else {
        return false;
    }
    if (len < sticks + 4u || len < triggers + 2u || len < buttons + 3u) return false;

    const uint8_t b0 = report[buttons + 0u];
    const uint8_t b1 = report[buttons + 1u];
    const uint8_t b2 = report[buttons + 2u];

    uint32_t btns = 0u;
    switch (b0 & 0x0Fu) {
        case 0u: btns |= kGiBtnUp; break;
        case 1u: btns |= kGiBtnUp | kGiBtnRight; break;
        case 2u: btns |= kGiBtnRight; break;
        case 3u: btns |= kGiBtnRight | kGiBtnDown; break;
        case 4u: btns |= kGiBtnDown; break;
        case 5u: btns |= kGiBtnDown | kGiBtnLeft; break;
        case 6u: btns |= kGiBtnLeft; break;
        case 7u: btns |= kGiBtnLeft | kGiBtnUp; break;
        default: break;
    }
    if (b0 & 0x10u) btns |= kGiBtnX;      // Square -> X
    if (b0 & 0x20u) btns |= kGiBtnA;      // Cross -> A
    if (b0 & 0x40u) btns |= kGiBtnB;      // Circle -> B
    if (b0 & 0x80u) btns |= kGiBtnY;      // Triangle -> Y
    if (b1 & 0x01u) btns |= kGiBtnLB;     // L1 -> LB
    if (b1 & 0x02u) btns |= kGiBtnRB;     // R1 -> RB
    if (b1 & 0x10u) btns |= kGiBtnView;   // Create / Share -> View
    if (b1 & 0x20u) btns |= kGiBtnMenu;   // Options -> Menu
    if (b1 & 0x40u) btns |= kGiBtnLStick; // L3
    if (b1 & 0x80u) btns |= kGiBtnRStick; // R3
    if (b2 & 0x02u) btns |= kGiBtnView;   // Touchpad click -> View

    auto axis = [](uint8_t v) -> float {
        const float f = (static_cast<float>(v) - 127.5f) / 127.5f;
        return std::clamp(f, -1.0f, 1.0f);
    };
    out.buttons       = btns;
    out.left_trigger  = static_cast<float>(report[triggers + 0u]) / 255.0f;
    out.right_trigger = static_cast<float>(report[triggers + 1u]) / 255.0f;
    out.left_x        = axis(report[sticks + 0u]);
    out.left_y        = -axis(report[sticks + 1u]);
    out.right_x       = axis(report[sticks + 2u]);
    out.right_y       = -axis(report[sticks + 3u]);
    return true;
}

void ps_build_rumble(PsPadKind kind, bool bluetooth, size_t out_len, uint8_t low, uint8_t high, std::vector<uint8_t>& buf) {
    const size_t min_len = bluetooth ? (out_len > 78u ? out_len : 78u) : (out_len > 32u ? out_len : 32u);
    buf.assign(min_len, 0u);
    size_t common = 0u;
    if (kind == PsPadKind::DualSense) {
        if (!bluetooth) {
            buf[0] = 0x02u;
            common = 1u;
        } else {
            buf[0] = 0x31u;
            buf[1] = 0x00u;
            buf[2] = 0x10u;
            common = 3u;
        }
        buf[common + 0u] = 0x03u; // compatible vibration + haptics
        buf[common + 2u] = high;
        buf[common + 3u] = low;
    } else if (kind == PsPadKind::DualShock4) {
        if (!bluetooth) {
            buf[0] = 0x05u;
            common = 1u;
        } else {
            buf[0] = 0x11u;
            buf[1] = 0xC0u;
            common = 3u;
        }
        buf[common + 0u] = 0x01u; // motors only
        buf[common + 3u] = high;
        buf[common + 4u] = low;
    }
    if (bluetooth && buf.size() >= 78u) {
        const uint32_t crc = ps_crc32_bt(buf.data(), 74u);
        std::memcpy(buf.data() + 74u, &crc, sizeof(crc));
    }
}

void ps_hid_thread_main() {
    HMODULE hid_mod   = LoadLibraryA("hid.dll");
    HMODULE setup_mod = LoadLibraryA("setupapi.dll");
    if (!hid_mod || !setup_mod) return;

    using HidD_GetHidGuidFn         = void(WINAPI*)(GUID*);
    using HidD_GetAttributesFn      = BOOLEAN(WINAPI*)(HANDLE, PsHidAttributes*);
    using HidD_GetFeatureFn         = BOOLEAN(WINAPI*)(HANDLE, PVOID, ULONG);
    using HidD_GetPreparsedDataFn   = BOOLEAN(WINAPI*)(HANDLE, void**);
    using HidD_FreePreparsedDataFn  = BOOLEAN(WINAPI*)(void*);
    using HidP_GetCapsFn            = LONG(WINAPI*)(void*, PsHidCaps*);
    using SetupDiGetClassDevsWFn    = HANDLE(WINAPI*)(const GUID*, LPCWSTR, HWND, DWORD);
    using SetupDiEnumDevIfFn        = BOOL(WINAPI*)(HANDLE, void*, const GUID*, DWORD, PsSpDevInterfaceData*);
    using SetupDiGetDevIfDetailWFn  = BOOL(WINAPI*)(HANDLE, PsSpDevInterfaceData*, PsSpDevInterfaceDetailW*, DWORD, DWORD*, void*);
    using SetupDiDestroyDevInfoFn   = BOOL(WINAPI*)(HANDLE);

    auto pGetHidGuid        = reinterpret_cast<HidD_GetHidGuidFn>(GetProcAddress(hid_mod, "HidD_GetHidGuid"));
    auto pGetAttributes     = reinterpret_cast<HidD_GetAttributesFn>(GetProcAddress(hid_mod, "HidD_GetAttributes"));
    auto pGetFeature        = reinterpret_cast<HidD_GetFeatureFn>(GetProcAddress(hid_mod, "HidD_GetFeature"));
    auto pGetPreparsed      = reinterpret_cast<HidD_GetPreparsedDataFn>(GetProcAddress(hid_mod, "HidD_GetPreparsedData"));
    auto pFreePreparsed     = reinterpret_cast<HidD_FreePreparsedDataFn>(GetProcAddress(hid_mod, "HidD_FreePreparsedData"));
    auto pGetCaps           = reinterpret_cast<HidP_GetCapsFn>(GetProcAddress(hid_mod, "HidP_GetCaps"));
    auto pGetClassDevs      = reinterpret_cast<SetupDiGetClassDevsWFn>(GetProcAddress(setup_mod, "SetupDiGetClassDevsW"));
    auto pEnumDevIf         = reinterpret_cast<SetupDiEnumDevIfFn>(GetProcAddress(setup_mod, "SetupDiEnumDeviceInterfaces"));
    auto pGetDevIfDetail    = reinterpret_cast<SetupDiGetDevIfDetailWFn>(GetProcAddress(setup_mod, "SetupDiGetDeviceInterfaceDetailW"));
    auto pDestroyDevInfo    = reinterpret_cast<SetupDiDestroyDevInfoFn>(GetProcAddress(setup_mod, "SetupDiDestroyDeviceInfoList"));
    if (!pGetHidGuid || !pGetAttributes || !pGetPreparsed || !pFreePreparsed || !pGetCaps
        || !pGetClassDevs || !pEnumDevIf || !pGetDevIfDetail || !pDestroyDevInfo) {
        return;
    }

    GUID hid_guid{};
    pGetHidGuid(&hid_guid);

    HANDLE read_evt = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!read_evt) return;

    for (;;) {
        HANDLE found_handle = INVALID_HANDLE_VALUE;
        PsPadKind found_kind = PsPadKind::None;
        bool found_bt = false;
        size_t in_len = 64u;
        size_t out_len = 64u;
        size_t feat_len = 64u;

        // DIGCF_PRESENT (0x02) | DIGCF_DEVICEINTERFACE (0x10)
        HANDLE dev_info = pGetClassDevs(&hid_guid, nullptr, nullptr, 0x12u);
        if (dev_info != INVALID_HANDLE_VALUE) {
            PsSpDevInterfaceData if_data{};
            if_data.cbSize = sizeof(if_data);
            for (DWORD idx = 0; pEnumDevIf(dev_info, nullptr, &hid_guid, idx, &if_data); ++idx) {
                DWORD req = 0u;
                pGetDevIfDetail(dev_info, &if_data, nullptr, 0u, &req, nullptr);
                if (req < sizeof(PsSpDevInterfaceDetailW)) continue;
                std::vector<uint8_t> detail_buf(req, 0u);
                auto* detail = reinterpret_cast<PsSpDevInterfaceDetailW*>(detail_buf.data());
                detail->cbSize = sizeof(PsSpDevInterfaceDetailW);
                if (!pGetDevIfDetail(dev_info, &if_data, detail, req, nullptr, nullptr)) continue;

                HANDLE h = CreateFileW(
                    detail->DevicePath,
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    nullptr,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    nullptr);
                if (h == INVALID_HANDLE_VALUE) {
                    h = CreateFileW(
                        detail->DevicePath,
                        GENERIC_READ,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        nullptr,
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        nullptr);
                }
                if (h == INVALID_HANDLE_VALUE) continue;

                PsHidAttributes attr{};
                attr.Size = sizeof(attr);
                PsPadKind kind = PsPadKind::None;
                if (pGetAttributes(h, &attr) && attr.VendorID == 0x054Cu) {
                    if (attr.ProductID == 0x0CE6u || attr.ProductID == 0x0DF2u) {
                        kind = PsPadKind::DualSense;
                    } else if (attr.ProductID == 0x05C4u || attr.ProductID == 0x09CCu || attr.ProductID == 0x0BA0u) {
                        kind = PsPadKind::DualShock4;
                    }
                }
                if (kind == PsPadKind::None) {
                    CloseHandle(h);
                    continue;
                }

                void* preparsed = nullptr;
                PsHidCaps caps{};
                bool ok_caps = false;
                if (pGetPreparsed(h, &preparsed) && preparsed) {
                    ok_caps = (pGetCaps(preparsed, &caps) >= 0);
                    pFreePreparsed(preparsed);
                }
                // UsagePage 0x01 (Generic Desktop), Usage 0x05 (Game Pad)
                if (!ok_caps || caps.UsagePage != 0x01u || caps.Usage != 0x05u || caps.InputReportByteLength < 10u) {
                    CloseHandle(h);
                    continue;
                }

                // Detect Bluetooth via either HID Bluetooth service GUID `{00001124-` in path
                // or report length > 64 bytes (USB reports are 64 bytes).
                std::wstring path_w(detail->DevicePath);
                for (wchar_t& ch : path_w) {
                    if (ch >= L'A' && ch <= L'Z') ch = static_cast<wchar_t>(ch + 32);
                }
                const bool is_bt = (path_w.find(L"{00001124-") != std::wstring::npos)
                    || (caps.InputReportByteLength > 64u);

                found_handle = h;
                found_kind   = kind;
                found_bt     = is_bt;
                in_len       = caps.InputReportByteLength;
                out_len      = caps.OutputReportByteLength;
                feat_len     = caps.FeatureReportByteLength;
                break;
            }
            pDestroyDevInfo(dev_info);
        }

        if (found_handle == INVALID_HANDLE_VALUE) {
            Sleep(1000u);
            continue;
        }

        // Switch Bluetooth DualSense/DS4 from short 0x01 reports to full 0x31/0x11 reports + rumble.
        if (found_bt && pGetFeature && feat_len >= 2u) {
            std::vector<uint8_t> feat(feat_len, 0u);
            feat[0] = (found_kind == PsPadKind::DualSense) ? 0x05u : 0x02u;
            pGetFeature(found_handle, feat.data(), static_cast<ULONG>(feat.size()));
        }

        {
            std::lock_guard<std::mutex> lk(g_ps_hid.mtx);
            g_ps_hid.connected = true;
            g_ps_hid.kind      = found_kind;
            g_ps_hid.bluetooth = found_bt;
            g_ps_hid.pad       = GiPadState{};
        }
        plat_logf("[PLAT] PlayStation HID controller connected: %s (%s, in=%zu out=%zu)",
                  found_kind == PsPadKind::DualSense ? "DualSense" : "DualShock 4",
                  found_bt ? "Bluetooth" : "USB",
                  in_len, out_len);

        std::vector<uint8_t> report(in_len, 0u);
        std::vector<uint8_t> out_buf;
        uint32_t last_rumble_seq = g_ps_hid.rumble_seq.load(std::memory_order_acquire);

        for (;;) {
            // Flush pending rumble write if requested by game
            const uint32_t cur_seq = g_ps_hid.rumble_seq.load(std::memory_order_acquire);
            if (cur_seq != last_rumble_seq && out_len >= 32u) {
                last_rumble_seq = cur_seq;
                const uint32_t packed = g_ps_hid.rumble_packed.load(std::memory_order_relaxed);
                const auto low  = static_cast<uint8_t>(packed & 0xFFu);
                const auto high = static_cast<uint8_t>((packed >> 16) & 0xFFu);
                ps_build_rumble(found_kind, found_bt, out_len, low, high, out_buf);
                OVERLAPPED wov{};
                wov.hEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
                if (wov.hEvent) {
                    DWORD written = 0u;
                    if (!WriteFile(found_handle, out_buf.data(), static_cast<DWORD>(out_buf.size()), &written, &wov)) {
                        if (GetLastError() == ERROR_IO_PENDING) {
                            if (WaitForSingleObject(wov.hEvent, 50u) == WAIT_TIMEOUT) {
                                CancelIoEx(found_handle, &wov);
                            }
                        }
                    }
                    CloseHandle(wov.hEvent);
                }
            }

            ResetEvent(read_evt);
            OVERLAPPED rov{};
            rov.hEvent = read_evt;
            DWORD bytes_read = 0u;
            BOOL ok = ReadFile(found_handle, report.data(), static_cast<DWORD>(report.size()), &bytes_read, &rov);
            if (!ok) {
                const DWORD err = GetLastError();
                if (err == ERROR_IO_PENDING) {
                    const DWORD wait = WaitForSingleObject(read_evt, 50u);
                    if (wait == WAIT_TIMEOUT) {
                        CancelIoEx(found_handle, &rov);
                        GetOverlappedResult(found_handle, &rov, &bytes_read, TRUE);
                        continue;
                    }
                    if (!GetOverlappedResult(found_handle, &rov, &bytes_read, FALSE)) {
                        break; // disconnected
                    }
                } else {
                    break; // disconnected
                }
            }
            if (bytes_read > 0u) {
                GiPadState parsed{};
                if (ps_parse_report(found_kind, report.data(), bytes_read, found_bt, parsed)) {
                    std::lock_guard<std::mutex> lk(g_ps_hid.mtx);
                    g_ps_hid.pad = parsed;
                }
            }
        }

        CloseHandle(found_handle);
        {
            std::lock_guard<std::mutex> lk(g_ps_hid.mtx);
            g_ps_hid.connected = false;
            g_ps_hid.kind      = PsPadKind::None;
            g_ps_hid.pad       = GiPadState{};
        }
        plat_logf("[PLAT] PlayStation HID controller disconnected");
        Sleep(500u);
    }
}

struct GiHubState {
    std::mutex                   mtx;
    bool                         initialized       = false;
    HMODULE                      xinput_mod        = nullptr;
    GiXInputGetStateFn           xinput_get        = nullptr;
    GiXInputSetStateFn           xinput_set        = nullptr;
    bool                         xinput_connected  = false;
    uint32_t                     xinput_slot       = 0u;
    uint64_t                     last_xinput_probe = 0;
    uint64_t                     last_poll_us      = 0;
    GiDevice                     devices[2]        = {}; // 0 = gamepad (XInput + PS HID + KB fallback), 1 = keyboard
    uint64_t                     seq[2]            = {0, 0};
    std::deque<GiReading*>       history[2];
    std::vector<GiDevCallbackReg> callbacks;
    std::vector<GiPendingEvent>   pending_events;
};

GiHubState g_gi;

extern const void* const kGiDeviceVtable[21];
extern const void* const kGiReadingVtable[25];

void gi_reading_release_internal(GiReading* r) {
    if (!r) return;
    if (r->refs.fetch_sub(1u, std::memory_order_acq_rel) == 1u) {
        delete r;
    }
}

void gi_ensure_init_locked() {
    if (g_gi.initialized) return;
    g_gi.initialized = true;

    g_gi.xinput_mod = LoadLibraryA("xinput1_4.dll");
    if (!g_gi.xinput_mod) g_gi.xinput_mod = LoadLibraryA("xinput9_1_0.dll");
    if (g_gi.xinput_mod) {
        g_gi.xinput_get = reinterpret_cast<GiXInputGetStateFn>(GetProcAddress(g_gi.xinput_mod, "XInputGetState"));
        g_gi.xinput_set = reinterpret_cast<GiXInputSetStateFn>(GetProcAddress(g_gi.xinput_mod, "XInputSetState"));
    }

    if (!g_ps_hid.started.exchange(true, std::memory_order_acq_rel)) {
        std::thread(&ps_hid_thread_main).detach();
    }

    for (uint32_t i = 0; i < 2u; ++i) {
        GiDevice& d = g_gi.devices[i];
        d.vtable = kGiDeviceVtable;
        d.index  = i;
        std::memset(&d.info, 0, sizeof(d.info));
        d.info.size = sizeof(GiDeviceInfo);
        std::memcpy(d.info.id, "yellowst", 8);
        d.info.id[31] = static_cast<uint8_t>(i + 1u);
        std::memcpy(d.info.root_id, d.info.id, 32);
        d.info.supported_input = (i == 0u) ? kGiKindGamepad : kGiKindKeyboard;
        d.info.rumble_motors   = (i == 0u) ? 0x3u : 0u;
    }
}

GiPadState gi_sample_pad_locked(const std::vector<GiKeyState>& keys, uint64_t now_us) {
    GiPadState pad{};

    // 1) Live XInput controller (auto-scans slots 0..3 when disconnected; throttles re-probes to 1s).
    if (g_gi.xinput_get && (g_gi.xinput_connected || (now_us - g_gi.last_xinput_probe >= 1000000ULL))) {
        g_gi.last_xinput_probe = now_us;
        GiXInputState xs{};
        bool got_pad = false;
        if (g_gi.xinput_connected) {
            if (g_gi.xinput_get(g_gi.xinput_slot, &xs) == ERROR_SUCCESS) {
                got_pad = true;
            }
        }
        if (!got_pad) {
            for (uint32_t slot = 0u; slot < 4u; ++slot) {
                if (g_gi.xinput_get(slot, &xs) == ERROR_SUCCESS) {
                    g_gi.xinput_slot = slot;
                    got_pad = true;
                    break;
                }
            }
        }
        if (got_pad) {
            g_gi.xinput_connected = true;
            const auto& gp = xs.Gamepad;
            if (gp.wButtons & 0x0010u) pad.buttons |= kGiBtnMenu;    // START
            if (gp.wButtons & 0x0020u) pad.buttons |= kGiBtnView;    // BACK
            if (gp.wButtons & 0x1000u) pad.buttons |= kGiBtnA;
            if (gp.wButtons & 0x2000u) pad.buttons |= kGiBtnB;
            if (gp.wButtons & 0x4000u) pad.buttons |= kGiBtnX;
            if (gp.wButtons & 0x8000u) pad.buttons |= kGiBtnY;
            if (gp.wButtons & 0x0001u) pad.buttons |= kGiBtnUp;
            if (gp.wButtons & 0x0002u) pad.buttons |= kGiBtnDown;
            if (gp.wButtons & 0x0004u) pad.buttons |= kGiBtnLeft;
            if (gp.wButtons & 0x0008u) pad.buttons |= kGiBtnRight;
            if (gp.wButtons & 0x0100u) pad.buttons |= kGiBtnLB;
            if (gp.wButtons & 0x0200u) pad.buttons |= kGiBtnRB;
            if (gp.wButtons & 0x0040u) pad.buttons |= kGiBtnLStick;
            if (gp.wButtons & 0x0080u) pad.buttons |= kGiBtnRStick;
            pad.left_trigger  = static_cast<float>(gp.bLeftTrigger) / 255.0f;
            pad.right_trigger = static_cast<float>(gp.bRightTrigger) / 255.0f;
            auto norm_s = [](int16_t v) -> float {
                const float f = static_cast<float>(v) / 32767.0f;
                return (f < -1.0f) ? -1.0f : f;
            };
            pad.left_x  = norm_s(gp.sThumbLX);
            pad.left_y  = norm_s(gp.sThumbLY);
            pad.right_x = norm_s(gp.sThumbRX);
            pad.right_y = norm_s(gp.sThumbRY);
        } else {
            g_gi.xinput_connected = false;
        }
    }

    // 1b) Native Sony DualSense / DualSense Edge / DualShock 4 HID (USB + Bluetooth) when no XInput pad is active.
    if (!g_gi.xinput_connected) {
        std::lock_guard<std::mutex> lk(g_ps_hid.mtx);
        if (g_ps_hid.connected) {
            pad = g_ps_hid.pad;
        }
    }

    // 2) Overlay PC keyboard + native raw mouse camera controls whenever our window is focused.
    auto key_on = [&keys](uint8_t vk) -> float {
        for (const auto& k : keys) {
            if (k.virtual_key == vk) return 1.0f;
        }
        return 0.0f;
    };
    const bool focused = gi_process_has_focus();
    const bool pad_active = g_gi.xinput_connected || [&]() {
        std::lock_guard<std::mutex> lk(g_ps_hid.mtx);
        return g_ps_hid.connected;
    }();

    // Native PC Mouse-Look toggle (F8 toggles cursor lock on/off; automatically releases on Alt-Tab / Esc / F10 menu).
    static bool s_mouse_look = false;
    static bool s_f8_prev = false;
    static const uint32_t s_env_mouse_sens_x100 = []() -> uint32_t {
        char buf[32] = {};
        if (GetEnvironmentVariableA("YS_MOUSE_SENS", buf, sizeof(buf)) > 0) {
            const float v = std::strtof(buf, nullptr);
            if (v >= 0.1f && v <= 10.0f) return static_cast<uint32_t>(v * 100.0f + 0.5f);
        }
        return 100u;
    }();
    const uint32_t live_sens_x100 = g_mouse_sens_x100.load(std::memory_order_relaxed);
    const float s_mouse_sens = static_cast<float>(live_sens_x100 > 0u ? live_sens_x100 : s_env_mouse_sens_x100) * 0.01f;
    static float s_smooth_mx = 0.0f;
    static float s_smooth_my = 0.0f;

    if (!focused || g_pause_menu_release_mouse.exchange(false, std::memory_order_acq_rel)) {
        if (s_mouse_look) {
            s_mouse_look = false;
            ClipCursor(nullptr);
            while (ShowCursor(TRUE) < 0) {}
        }
        s_smooth_mx = 0.0f;
        s_smooth_my = 0.0f;
    } else {
        const bool f8_down = (GetAsyncKeyState(VK_F8) & 0x8000) != 0;
        if (f8_down && !s_f8_prev) {
            s_mouse_look = !s_mouse_look;
            if (s_mouse_look) {
                HWND fg = GetForegroundWindow();
                RECT rc{};
                if (fg && GetClientRect(fg, &rc)) {
                    POINT tl{rc.left, rc.top}, br{rc.right, rc.bottom};
                    ClientToScreen(fg, &tl);
                    ClientToScreen(fg, &br);
                    RECT clip{tl.x, tl.y, br.x, br.y};
                    ClipCursor(&clip);
                    SetCursorPos((tl.x + br.x) / 2, (tl.y + br.y) / 2);
                }
                while (ShowCursor(FALSE) >= 0) {}
                plat_logf("[INPUT] Native PC Mouse-Look ON (F8 or Esc to release)");
            } else {
                ClipCursor(nullptr);
                while (ShowCursor(TRUE) < 0) {}
                plat_logf("[INPUT] Native PC Mouse-Look OFF");
            }
        }
        s_f8_prev = f8_down;

        if (s_mouse_look && (GetAsyncKeyState(VK_ESCAPE) & 0x8000) != 0) {
            s_mouse_look = false;
            ClipCursor(nullptr);
            while (ShowCursor(TRUE) < 0) {}
        }

        if (s_mouse_look) {
            HWND fg = GetForegroundWindow();
            RECT rc{};
            POINT cur{};
            if (fg && GetClientRect(fg, &rc) && GetCursorPos(&cur)) {
                POINT tl{rc.left, rc.top}, br{rc.right, rc.bottom};
                ClientToScreen(fg, &tl);
                ClientToScreen(fg, &br);
                const int cx = (tl.x + br.x) / 2;
                const int cy = (tl.y + br.y) / 2;
                const float dx = static_cast<float>(cur.x - cx);
                const float dy = static_cast<float>(cur.y - cy);
                if (dx != 0.0f || dy != 0.0f) {
                    SetCursorPos(cx, cy);
                }
                // Convert pixel delta into responsive right-stick deflection with mild smoothing.
                const float gain = 0.032f * s_mouse_sens;
                const float tx = std::clamp(dx * gain, -1.0f, 1.0f);
                const float ty = std::clamp(-dy * gain, -1.0f, 1.0f);
                s_smooth_mx = s_smooth_mx * 0.35f + tx * 0.65f;
                s_smooth_my = s_smooth_my * 0.35f + ty * 0.65f;
                if (std::fabs(s_smooth_mx) > 0.01f) pad.right_x = std::clamp(pad.right_x + s_smooth_mx, -1.0f, 1.0f);
                if (std::fabs(s_smooth_my) > 0.01f) pad.right_y = std::clamp(pad.right_y + s_smooth_my, -1.0f, 1.0f);
            }
        } else {
            s_smooth_mx = 0.0f;
            s_smooth_my = 0.0f;
        }

        // Mouse buttons -> Shoot/Aim/Look-Behind when mouse-look is active or no controller is plugged in.
        if (s_mouse_look || !pad_active) {
            if ((GetAsyncKeyState(VK_LBUTTON) & 0x8000) != 0) pad.right_trigger = 1.0f;
            if ((GetAsyncKeyState(VK_RBUTTON) & 0x8000) != 0) pad.left_trigger  = 1.0f;
            if ((GetAsyncKeyState(VK_MBUTTON) & 0x8000) != 0) pad.buttons |= kGiBtnRStick;
        }
    }

    if (!keys.empty()) {
        if (key_on(VK_ESCAPE)   > 0.0f) pad.buttons |= kGiBtnMenu;
        if (key_on(VK_TAB)      > 0.0f) pad.buttons |= kGiBtnView;
        if (key_on(VK_RETURN)   > 0.0f) pad.buttons |= kGiBtnA;
        if (key_on(VK_SPACE)    > 0.0f) pad.buttons |= kGiBtnA;
        if (key_on(VK_LSHIFT)   > 0.0f) pad.buttons |= kGiBtnA;
        if (key_on(VK_BACK)     > 0.0f) pad.buttons |= kGiBtnB;
        if (key_on('R')         > 0.0f) pad.buttons |= kGiBtnB;
        if (key_on('X')         > 0.0f) pad.buttons |= kGiBtnX;
        if (key_on('Y')         > 0.0f) pad.buttons |= kGiBtnY;
        if (key_on('F')         > 0.0f) pad.buttons |= kGiBtnY;
        if (key_on(VK_UP)       > 0.0f) pad.buttons |= kGiBtnUp;
        if (key_on(VK_DOWN)     > 0.0f) pad.buttons |= kGiBtnDown;
        if (key_on(VK_LEFT)     > 0.0f) pad.buttons |= kGiBtnLeft;
        if (key_on(VK_RIGHT)    > 0.0f) pad.buttons |= kGiBtnRight;
        if (key_on('Q')         > 0.0f) pad.buttons |= kGiBtnLB;
        if (key_on('E')         > 0.0f) pad.buttons |= kGiBtnRB;
        if (key_on(VK_LCONTROL) > 0.0f) pad.buttons |= kGiBtnLStick;
        if (key_on('H')         > 0.0f) pad.buttons |= kGiBtnRStick;

        const float kb_lt = key_on('Z');
        const float kb_rt = key_on('C');
        const float kb_lx = key_on('D') - key_on('A');
        const float kb_ly = key_on('W') - key_on('S');
        const float kb_rx = key_on('L') - key_on('J');
        const float kb_ry = key_on('I') - key_on('K');
        if (kb_lt != 0.0f) pad.left_trigger  = kb_lt;
        if (kb_rt != 0.0f) pad.right_trigger = kb_rt;
        if (kb_lx != 0.0f) pad.left_x        = kb_lx;
        if (kb_ly != 0.0f) pad.left_y        = kb_ly;
        if (kb_rx != 0.0f) pad.right_x       = kb_rx;
        if (kb_ry != 0.0f) pad.right_y       = kb_ry;
    }

    // 3) Opt-in automated menu progression (`YS_AUTO_START=1`) for headless/benchmark runs:
    //    taps A briefly during the initial PLAYER (A) + landing screen window (8s..60s), then goes idle.
    static const bool auto_start = (GetEnvironmentVariableA("YS_AUTO_START", nullptr, 0) > 0);
    if (auto_start) {
        static const uint64_t t0 = GetTickCount64();
        const uint64_t elapsed = GetTickCount64() - t0;
        if (elapsed >= 8000ULL && elapsed <= 60000ULL && ((elapsed - 8000ULL) % 3000ULL) < 160ULL) {
            pad.buttons |= kGiBtnA;
        }
    }
    return pad;
}

std::vector<GiKeyState> gi_sample_keys() {
    std::vector<GiKeyState> out;
    if (!gi_process_has_focus()) return out;
    for (uint32_t vk = 0x08u; vk <= 0xFEu; ++vk) {
        if (vk >= 0x10u && vk <= 0x12u) continue; // report left/right modifiers only
        if (GetAsyncKeyState(static_cast<int>(vk)) < 0) {
            GiKeyState ks{};
            ks.scan_code   = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX);
            ks.code_point  = 0u;
            ks.virtual_key = static_cast<uint8_t>(vk);
            ks.dead_key    = false;
            out.push_back(ks);
        }
    }
    return out;
}

void gi_push_reading_locked(uint32_t dev_idx, GiReading* r) {
    auto& h = g_gi.history[dev_idx];
    h.push_back(r);
    while (h.size() > 32u) {
        gi_reading_release_internal(h.front());
        h.pop_front();
    }
}

void gi_poll_if_due_locked() {
    gi_ensure_init_locked();
    const uint64_t now = gi_now_us();
    if (g_gi.last_poll_us != 0u && (now - g_gi.last_poll_us) < 4000ULL && !g_gi.history[0].empty() && !g_gi.history[1].empty()) {
        return;
    }
    g_gi.last_poll_us = now;

    std::vector<GiKeyState> keys = gi_sample_keys();
    GiPadState              pad  = gi_sample_pad_locked(keys, now);

    // Poll our in-game Pause & Settings Menu (`F10` or Controller `L1+R1+Options` / `LB+RB+Menu`).
    // When the menu is open (or swallowing button release after close), suppress game pad/key input
    // so navigating settings never moves the character or triggers game buttons behind the overlay.
    if (PcPauseMenuPollFn poll_fn = g_pause_menu_poll_fn.load(std::memory_order_acquire)) {
        auto has_key = [&](uint8_t vk) -> bool {
            for (const auto& k : keys) {
                if (k.virtual_key == vk) return true;
            }
            return false;
        };
        constexpr uint32_t kActUp         = 1u << 0;
        constexpr uint32_t kActDown       = 1u << 1;
        constexpr uint32_t kActLeft       = 1u << 2;
        constexpr uint32_t kActRight      = 1u << 3;
        constexpr uint32_t kActConfirm    = 1u << 4;
        constexpr uint32_t kActBack       = 1u << 5;
        constexpr uint32_t kActToggle     = 1u << 6;
        constexpr uint32_t kActRestartKey = 1u << 7;
        constexpr uint32_t kActPrevPage   = 1u << 8;
        constexpr uint32_t kActNextPage   = 1u << 9;

        uint32_t actions = 0u;
        const bool pad_combo = (pad.buttons & (kGiBtnLB | kGiBtnRB | kGiBtnMenu)) == (kGiBtnLB | kGiBtnRB | kGiBtnMenu);
        if (has_key(VK_F10) || pad_combo)                                         actions |= kActToggle;
        if (has_key(VK_UP)    || (pad.buttons & kGiBtnUp)    || pad.left_y >  0.55f) actions |= kActUp;
        if (has_key(VK_DOWN)  || (pad.buttons & kGiBtnDown)  || pad.left_y < -0.55f) actions |= kActDown;
        if (has_key(VK_LEFT)  || (pad.buttons & kGiBtnLeft)  || pad.left_x < -0.55f) actions |= kActLeft;
        if (has_key(VK_RIGHT) || (pad.buttons & kGiBtnRight) || pad.left_x >  0.55f) actions |= kActRight;
        if (has_key(VK_RETURN) || has_key(VK_SPACE) || (pad.buttons & kGiBtnA))   actions |= kActConfirm;
        if (has_key(VK_ESCAPE) || has_key(VK_BACK)  || (pad.buttons & kGiBtnB))   actions |= kActBack;
        if (has_key('R') || (pad.buttons & kGiBtnY))                              actions |= kActRestartKey;
        if (!pad_combo && ((pad.buttons & kGiBtnLB) != 0u))                       actions |= kActPrevPage;
        if (!pad_combo && (has_key(VK_TAB) || (pad.buttons & kGiBtnRB) != 0u))    actions |= kActNextPage;

        if (poll_fn(actions) != 0u) {
            g_pause_menu_release_mouse.store(true, std::memory_order_release);
            pad = GiPadState{};
            keys.clear();
        }
    }

    // Update Gamepad reading if first or changed
    bool pad_changed = g_gi.history[0].empty();
    if (!pad_changed) {
        const GiPadState& prev = g_gi.history[0].back()->pad;
        pad_changed = (std::memcmp(&prev, &pad, sizeof(GiPadState)) != 0);
    }
    if (pad_changed) {
        auto* r = new GiReading{};
        r->vtable    = kGiReadingVtable;
        r->refs.store(1u, std::memory_order_relaxed);
        r->device    = &g_gi.devices[0];
        r->kind      = kGiKindGamepad;
        r->sequence  = ++g_gi.seq[0];
        r->timestamp = now;
        r->pad       = pad;
        gi_push_reading_locked(0u, r);
    }

    // Update Keyboard reading if first or changed
    bool keys_changed = g_gi.history[1].empty();
    if (!keys_changed) {
        const auto& prev = g_gi.history[1].back()->keys;
        if (prev.size() != keys.size()) {
            keys_changed = true;
        } else {
            for (size_t i = 0; i < keys.size(); ++i) {
                if (prev[i].virtual_key != keys[i].virtual_key || prev[i].scan_code != keys[i].scan_code) {
                    keys_changed = true;
                    break;
                }
            }
        }
    }
    if (keys_changed) {
        auto* r = new GiReading{};
        r->vtable    = kGiReadingVtable;
        r->refs.store(1u, std::memory_order_relaxed);
        r->device    = &g_gi.devices[1];
        r->kind      = kGiKindKeyboard;
        r->sequence  = ++g_gi.seq[1];
        r->timestamp = now;
        r->keys      = keys;
        gi_push_reading_locked(1u, r);
    }
}

void gi_flush_pending_events() {
    std::vector<GiPendingEvent> events;
    {
        std::lock_guard<std::mutex> lk(g_gi.mtx);
        if (g_gi.pending_events.empty()) return;
        events.swap(g_gi.pending_events);
    }
    for (const auto& ev : events) {
        if (ev.reg.fn) {
            ev.reg.fn(ev.reg.token, ev.reg.context, ev.device, ev.timestamp, ev.current, ev.previous);
        }
    }
}

// ---- IGameInputDevice (21 slots) ----
HRESULT __stdcall gid_qi(const void*, REFIID, void** out) {
    if (out) *out = nullptr;
    return E_NOINTERFACE;
}
ULONG __stdcall gid_addref_release(const void*) { return 1u; }
const GiDeviceInfo* __stdcall gid_info(const GiDevice* d) { return d ? &d->info : nullptr; }
uint32_t __stdcall gid_status(const GiDevice*) { return kGiStatusConnected; }
void __stdcall gid_set_rumble(const GiDevice* d, const float* params) {
    if (!d || d->index != 0u) return;
    const float low  = params ? std::clamp(params[0], 0.0f, 1.0f) : 0.0f;
    const float high = params ? std::clamp(params[1], 0.0f, 1.0f) : 0.0f;
    GiXInputSetStateFn fn = nullptr;
    uint32_t slot = 0u;
    {
        std::lock_guard<std::mutex> lk(g_gi.mtx);
        if (g_gi.xinput_connected) {
            fn = g_gi.xinput_set;
            slot = g_gi.xinput_slot;
        }
    }
    if (fn) {
        GiXInputVibration vib{
            static_cast<uint16_t>(low * 65535.0f),
            static_cast<uint16_t>(high * 65535.0f),
        };
        fn(slot, &vib);
    } else {
        const uint32_t lo_u8 = static_cast<uint32_t>(low * 255.0f) & 0xFFu;
        const uint32_t hi_u8 = static_cast<uint32_t>(high * 255.0f) & 0xFFu;
        g_ps_hid.rumble_packed.store(lo_u8 | (hi_u8 << 16), std::memory_order_relaxed);
        g_ps_hid.rumble_seq.fetch_add(1u, std::memory_order_release);
    }
}
HRESULT __stdcall gid_notimpl(const void*) { return E_NOTIMPL; }

const void* const kGiDeviceVtable[21] = {
    reinterpret_cast<const void*>(&gid_qi),             // 0x00 QueryInterface
    reinterpret_cast<const void*>(&gid_addref_release), // 0x08 AddRef
    reinterpret_cast<const void*>(&gid_addref_release), // 0x10 Release
    reinterpret_cast<const void*>(&gid_info),           // 0x18 GetDeviceInfo
    reinterpret_cast<const void*>(&gid_status),         // 0x20 GetDeviceStatus
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x28 GetBatteryState
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x30 CreateForceFeedbackEffect
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x38 IsForceFeedbackMotorPoweredOn
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x40 SetForceFeedbackMotorGain
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x48 SetHapticMotorState
    reinterpret_cast<const void*>(&gid_set_rumble),     // 0x50 SetRumbleState
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x58 SetInputSynchronizationState
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x60 SendInputSynchronizationHint
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x68 PowerOff
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x70 CreateRawDeviceReport
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x78 GetRawDeviceFeature
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x80 SetRawDeviceFeature
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x88 SendRawDeviceOutput
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x90 SendRawDeviceOutputWithResponse
    reinterpret_cast<const void*>(&gid_notimpl),        // 0x98 ExecuteRawDeviceIoControl
    reinterpret_cast<const void*>(&gid_notimpl),        // 0xA0 AcquireExclusiveRawDeviceAccess
};

// ---- IGameInputReading (25 slots) ----
ULONG __stdcall gir_addref(GiReading* r) {
    return r ? (r->refs.fetch_add(1u, std::memory_order_relaxed) + 1u) : 0u;
}
ULONG __stdcall gir_release(GiReading* r) {
    if (!r) return 0u;
    const uint32_t left = r->refs.fetch_sub(1u, std::memory_order_acq_rel) - 1u;
    if (left == 0u) delete r;
    return left;
}
uint32_t __stdcall gir_kind(const GiReading* r) { return r ? r->kind : 0u; }
uint64_t __stdcall gir_seq(const GiReading* r, uint32_t kind) {
    return (r && (r->kind & kind) != 0u) ? r->sequence : 0ULL;
}
uint64_t __stdcall gir_timestamp(const GiReading* r) { return r ? r->timestamp : 0ULL; }
void __stdcall gir_device(const GiReading* r, const GiDevice** out) {
    if (out) *out = r ? r->device : nullptr;
}
uint32_t __stdcall gir_key_count(const GiReading* r) {
    return (r && r->kind == kGiKindKeyboard) ? static_cast<uint32_t>(r->keys.size()) : 0u;
}
uint32_t __stdcall gir_key_state(const GiReading* r, uint32_t count, GiKeyState* out) {
    if (!r || r->kind != kGiKindKeyboard || !out || count == 0u) return 0u;
    const size_t n = (std::min)(static_cast<size_t>(count), r->keys.size());
    if (n > 0u) std::memcpy(out, r->keys.data(), n * sizeof(GiKeyState));
    return static_cast<uint32_t>(n);
}
struct GiMouseState {
    uint32_t buttons;
    int64_t  position_x;
    int64_t  position_y;
    int64_t  wheel_x;
    int64_t  wheel_y;
};

bool __stdcall gir_mouse_state(const GiReading* r, GiMouseState* out) {
    if (!r || !out) return false;
    std::memset(out, 0, sizeof(GiMouseState));
    if (!gi_process_has_focus()) return false;
    POINT pt{};
    if (GetCursorPos(&pt)) {
        out->position_x = pt.x;
        out->position_y = pt.y;
    }
    if ((GetAsyncKeyState(VK_LBUTTON)  & 0x8000) != 0) out->buttons |= 0x01u;
    if ((GetAsyncKeyState(VK_RBUTTON)  & 0x8000) != 0) out->buttons |= 0x02u;
    if ((GetAsyncKeyState(VK_MBUTTON)  & 0x8000) != 0) out->buttons |= 0x04u;
    if ((GetAsyncKeyState(VK_XBUTTON1) & 0x8000) != 0) out->buttons |= 0x08u;
    if ((GetAsyncKeyState(VK_XBUTTON2) & 0x8000) != 0) out->buttons |= 0x10u;
    return true;
}

bool __stdcall gir_gamepad_state(const GiReading* r, GiPadState* out) {
    if (!r || r->kind != kGiKindGamepad || !out) return false;
    *out = r->pad;
    return true;
}
size_t __stdcall gir_zero(const void*) { return 0u; }

const void* const kGiReadingVtable[25] = {
    reinterpret_cast<const void*>(&gid_qi),            // 0x00 QueryInterface
    reinterpret_cast<const void*>(&gir_addref),        // 0x08 AddRef
    reinterpret_cast<const void*>(&gir_release),       // 0x10 Release
    reinterpret_cast<const void*>(&gir_kind),          // 0x18 GetInputKind
    reinterpret_cast<const void*>(&gir_seq),           // 0x20 GetSequenceNumber
    reinterpret_cast<const void*>(&gir_timestamp),     // 0x28 GetTimestamp
    reinterpret_cast<const void*>(&gir_device),        // 0x30 GetDevice
    reinterpret_cast<const void*>(&gir_zero),          // 0x38 GetRawReport
    reinterpret_cast<const void*>(&gir_zero),          // 0x40
    reinterpret_cast<const void*>(&gir_zero),          // 0x48
    reinterpret_cast<const void*>(&gir_zero),          // 0x50
    reinterpret_cast<const void*>(&gir_zero),          // 0x58
    reinterpret_cast<const void*>(&gir_zero),          // 0x60
    reinterpret_cast<const void*>(&gir_zero),          // 0x68
    reinterpret_cast<const void*>(&gir_key_count),     // 0x70 GetKeyCount
    reinterpret_cast<const void*>(&gir_key_state),     // 0x78 GetKeyState
    reinterpret_cast<const void*>(&gir_mouse_state),   // 0x80 GetMouseState
    reinterpret_cast<const void*>(&gir_zero),          // 0x88 GetTouchCount
    reinterpret_cast<const void*>(&gir_zero),          // 0x90 GetTouchState
    reinterpret_cast<const void*>(&gir_zero),          // 0x98 GetMotionState
    reinterpret_cast<const void*>(&gir_zero),          // 0xA0 GetArcadeStickState
    reinterpret_cast<const void*>(&gir_zero),          // 0xA8 GetFlightStickState
    reinterpret_cast<const void*>(&gir_gamepad_state), // 0xB0 GetGamepadState
    reinterpret_cast<const void*>(&gir_zero),          // 0xB8 GetRacingWheelState
    reinterpret_cast<const void*>(&gir_zero),          // 0xC0 GetUiNavigationState
};

// ---- IGameInput (22 slots) ----
HRESULT __stdcall gi_qi(const PlatObject*, REFIID, void** out) {
    if (out) *out = nullptr;
    return E_NOINTERFACE;
}
uint64_t __stdcall gi_timestamp(const PlatObject*) {
    gi_flush_pending_events();
    return gi_now_us();
}
HRESULT __stdcall gi_current_reading(const PlatObject*, uint32_t kind, const GiDevice* dev, void** out) {
    gi_flush_pending_events();
    if (out) *out = nullptr;
    std::lock_guard<std::mutex> lk(g_gi.mtx);
    gi_poll_if_due_locked();

    GiReading* best = nullptr;
    for (uint32_t i = 0; i < 2u; ++i) {
        if (dev && dev != &g_gi.devices[i]) continue;
        if ((g_gi.devices[i].info.supported_input & kind) == 0u) continue;
        if (!g_gi.history[i].empty()) {
            GiReading* cand = g_gi.history[i].back();
            if (!best || cand->timestamp >= best->timestamp) best = cand;
        }
    }
    if (!best) return kHrReadingNotFound;
    best->refs.fetch_add(1u, std::memory_order_relaxed);
    if (out) *out = best;
    return S_OK;
}
HRESULT __stdcall gi_rel_reading(const PlatObject*, const GiReading* ref, uint32_t kind, const GiDevice* dev, void** out, bool forward) {
    if (out) *out = nullptr;
    if (!ref) return E_INVALIDARG;
    std::lock_guard<std::mutex> lk(g_gi.mtx);
    gi_poll_if_due_locked();

    uint32_t idx = 0xFFFFFFFFu;
    for (uint32_t i = 0; i < 2u; ++i) {
        if (ref->device == &g_gi.devices[i]) { idx = i; break; }
    }
    if (idx == 0xFFFFFFFFu) return E_INVALIDARG;
    if (dev && dev != ref->device) return E_INVALIDARG;

    const auto& h = g_gi.history[idx];
    if (h.empty() || ref->sequence < h.front()->sequence) return kHrReferenceTooOld;

    GiReading* found = nullptr;
    if (forward) {
        for (auto* r : h) {
            if (r->sequence > ref->sequence && (r->kind & kind) != 0u) { found = r; break; }
        }
    } else {
        for (auto it = h.rbegin(); it != h.rend(); ++it) {
            if ((*it)->sequence < ref->sequence && ((*it)->kind & kind) != 0u) { found = *it; break; }
        }
    }
    if (!found) return kHrReadingNotFound;
    found->refs.fetch_add(1u, std::memory_order_relaxed);
    if (out) *out = found;
    return S_OK;
}
HRESULT __stdcall gi_next_reading(const PlatObject* self, const GiReading* ref, uint32_t kind, const GiDevice* dev, void** out) {
    return gi_rel_reading(self, ref, kind, dev, out, true);
}
HRESULT __stdcall gi_prev_reading(const PlatObject* self, const GiReading* ref, uint32_t kind, const GiDevice* dev, void** out) {
    return gi_rel_reading(self, ref, kind, dev, out, false);
}
HRESULT __stdcall gi_temp_reading(const PlatObject*, uint64_t ts, const GiDevice* dev, void** out) {
    if (out) *out = nullptr;
    std::lock_guard<std::mutex> lk(g_gi.mtx);
    gi_poll_if_due_locked();

    uint32_t idx = 0xFFFFFFFFu;
    for (uint32_t i = 0; i < 2u; ++i) {
        if (dev == &g_gi.devices[i]) { idx = i; break; }
    }
    if (idx == 0xFFFFFFFFu) return E_INVALIDARG;

    GiReading* found = nullptr;
    for (auto it = g_gi.history[idx].rbegin(); it != g_gi.history[idx].rend(); ++it) {
        if ((*it)->timestamp <= ts) { found = *it; break; }
    }
    if (!found) return kHrReadingNotFound;
    found->refs.fetch_add(1u, std::memory_order_relaxed);
    if (out) *out = found;
    return S_OK;
}
HRESULT __stdcall gi_reg_reading(const PlatObject*, const void*, uint32_t, float, void*, const void*, uint64_t* tok) {
    if (tok) *tok = next_token();
    return S_OK;
}
HRESULT __stdcall gi_reg_device(
    const PlatObject*, const GiDevice* dev, uint32_t kind, uint32_t status, uint32_t enumeration,
    void* ctx, GiDeviceCallbackFn cb, uint64_t* tok) {
    if (!cb) return E_INVALIDARG;
    const uint64_t token = next_token();
    std::vector<GiPendingEvent> sync_events;
    {
        std::lock_guard<std::mutex> lk(g_gi.mtx);
        gi_ensure_init_locked();
        const GiDevCallbackReg reg{token, dev, kind, status, ctx, cb};
        g_gi.callbacks.push_back(reg);
        if (enumeration != 0u && (status & kGiStatusConnected) != 0u) {
            const uint64_t now = gi_now_us();
            for (uint32_t i = 0; i < 2u; ++i) {
                const GiDevice* d = &g_gi.devices[i];
                if ((d->info.supported_input & kind) == 0u) continue;
                if (dev && dev != d) continue;
                GiPendingEvent ev{reg, d, now, kGiStatusConnected, 0u};
                if (enumeration == kGiAsyncEnum) {
                    g_gi.pending_events.push_back(ev);
                } else {
                    sync_events.push_back(ev);
                }
            }
        }
    }
    if (tok) *tok = token;
    for (const auto& ev : sync_events) {
        ev.reg.fn(ev.reg.token, ev.reg.context, ev.device, ev.timestamp, ev.current, ev.previous);
    }
    return S_OK;
}
HRESULT __stdcall gi_reg_other(const PlatObject*, const void*, void*, const void*, uint64_t* tok) {
    if (tok) *tok = next_token();
    return S_OK;
}
void __stdcall gi_stop_cb(const PlatObject*, uint64_t token) {
    std::lock_guard<std::mutex> lk(g_gi.mtx);
    g_gi.callbacks.erase(
        std::remove_if(g_gi.callbacks.begin(), g_gi.callbacks.end(),
                       [token](const GiDevCallbackReg& r) { return r.token == token; }),
        g_gi.callbacks.end());
    g_gi.pending_events.erase(
        std::remove_if(g_gi.pending_events.begin(), g_gi.pending_events.end(),
                       [token](const GiPendingEvent& e) { return e.reg.token == token; }),
        g_gi.pending_events.end());
}
bool __stdcall gi_unreg_cb(const PlatObject* self, uint64_t token, uint64_t) {
    gi_stop_cb(self, token);
    return true;
}
HRESULT __stdcall gi_find_by_id(const PlatObject*, const uint8_t* id, void** out) {
    if (out) *out = nullptr;
    if (!id || !out) return E_INVALIDARG;
    std::lock_guard<std::mutex> lk(g_gi.mtx);
    gi_ensure_init_locked();
    for (uint32_t i = 0; i < 2u; ++i) {
        if (std::memcmp(g_gi.devices[i].info.id, id, 32) == 0) {
            *out = &g_gi.devices[i];
            return S_OK;
        }
    }
    return kHrDeviceNotFound;
}
HRESULT __stdcall gi_not_found(const PlatObject*, const void*, void** out) {
    if (out) *out = nullptr;
    return kHrDeviceNotFound;
}
HRESULT __stdcall gi_enable_oem(const PlatObject*, uint16_t, uint16_t, uint8_t, uint8_t) { return S_OK; }
void __stdcall gi_focus_policy(const PlatObject*, uint32_t) {}

const void* const kGameInputVtable[22] = {
    reinterpret_cast<const void*>(&gi_qi),              // 0x00 QueryInterface
    reinterpret_cast<const void*>(&plat_addref_release),// 0x08 AddRef
    reinterpret_cast<const void*>(&plat_addref_release),// 0x10 Release
    reinterpret_cast<const void*>(&gi_timestamp),       // 0x18 GetCurrentTimestamp
    reinterpret_cast<const void*>(&gi_current_reading), // 0x20 GetCurrentReading
    reinterpret_cast<const void*>(&gi_next_reading),    // 0x28 GetNextReading
    reinterpret_cast<const void*>(&gi_prev_reading),    // 0x30 GetPreviousReading
    reinterpret_cast<const void*>(&gi_temp_reading),    // 0x38 GetTemporalReading
    reinterpret_cast<const void*>(&gi_reg_reading),     // 0x40 RegisterReadingCallback
    reinterpret_cast<const void*>(&gi_reg_device),      // 0x48 RegisterDeviceCallback
    reinterpret_cast<const void*>(&gi_reg_other),       // 0x50 RegisterSystemButtonCallback
    reinterpret_cast<const void*>(&gi_reg_other),       // 0x58 RegisterKeyboardLayoutCallback
    reinterpret_cast<const void*>(&gi_stop_cb),         // 0x60 StopCallback
    reinterpret_cast<const void*>(&gi_unreg_cb),        // 0x68 UnregisterCallback
    reinterpret_cast<const void*>(&plat_missing<14>),   // 0x70 CreateDispatcher
    reinterpret_cast<const void*>(&plat_missing<15>),   // 0x78 CreateAggregateDevice
    reinterpret_cast<const void*>(&gi_find_by_id),      // 0x80 FindDeviceFromId
    reinterpret_cast<const void*>(&gi_not_found),       // 0x88 FindDeviceFromObject
    reinterpret_cast<const void*>(&gi_not_found),       // 0x90 FindDeviceFromPlatformHandle
    reinterpret_cast<const void*>(&gi_not_found),       // 0x98 FindDeviceFromPlatformString
    reinterpret_cast<const void*>(&gi_enable_oem),      // 0xA0 EnableOemDeviceSupport
    reinterpret_cast<const void*>(&gi_focus_policy),    // 0xA8 SetFocusPolicy
};
const PlatObject kGameInputObj{kGameInputVtable, "pc_gameinput"};

// ===========================================================================
// Dynamic LoadLibrary IAT Intercepts (`xgameruntime.dll` -> `yellowstone_pc.dll`)
// ===========================================================================
using LoadLibraryExAFn     = HMODULE(WINAPI*)(LPCSTR, HANDLE, DWORD);
using LoadLibraryExWFn     = HMODULE(WINAPI*)(LPCWSTR, HANDLE, DWORD);
using LoadLibraryWFn       = HMODULE(WINAPI*)(LPCWSTR);
using CreateFileWFn        = HANDLE(WINAPI*)(LPCWSTR, DWORD, DWORD, LPSECURITY_ATTRIBUTES, DWORD, DWORD, HANDLE);
using GetFileAttributesWFn = DWORD(WINAPI*)(LPCWSTR);
using GetFileAttributesExWFn = BOOL(WINAPI*)(LPCWSTR, GET_FILEEX_INFO_LEVELS, LPVOID);
using FindFirstFileWFn     = HANDLE(WINAPI*)(LPCWSTR, LPWIN32_FIND_DATAW);
using CreateDirectoryWFn   = BOOL(WINAPI*)(LPCWSTR, LPSECURITY_ATTRIBUTES);

LoadLibraryExAFn       g_orig_ll_exa = nullptr;
LoadLibraryExWFn       g_orig_ll_exw = nullptr;
LoadLibraryWFn         g_orig_ll_w   = nullptr;
CreateFileWFn          g_orig_cf_w   = nullptr;
GetFileAttributesWFn   g_orig_gfa_w  = nullptr;
GetFileAttributesExWFn g_orig_gfae_w = nullptr;
FindFirstFileWFn       g_orig_fff_w  = nullptr;
CreateDirectoryWFn     g_orig_cd_w   = nullptr;

bool needs_path_translate_w(const wchar_t* p) {
    if (!p) return false;
    const wchar_t* s = p;
    if (s[0] == L'\\' && s[1] == L'\\' && s[2] == L'?' && s[3] == L'\\') s += 4;
    if (s[0] == 0 || s[1] != L':') return false;
    const wchar_t d = static_cast<wchar_t>(towupper(s[0]));
    return (d == L'G' || d == L'T' || d == L'S' || d == L'X');
}

HANDLE WINAPI hook_CreateFileW(
    LPCWSTR name, DWORD access, DWORD share, LPSECURITY_ATTRIBUTES sa, DWORD disp, DWORD flags, HANDLE tmpl) {
    const std::wstring mapped = needs_path_translate_w(name) ? pc_platform_translate_path_w(name) : std::wstring();
    LPCWSTR eff = mapped.empty() ? name : mapped.c_str();
    // Enforce strictly read-only protection on the retail game package drive (`G:\`)!
    if (name && (name[0] == L'G' || name[0] == L'g') && name[1] == L':') {
        access &= ~(GENERIC_WRITE | FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE);
    }
    return g_orig_cf_w ? g_orig_cf_w(eff, access, share, sa, disp, flags, tmpl)
                       : CreateFileW(eff, access, share, sa, disp, flags, tmpl);
}

DWORD WINAPI hook_GetFileAttributesW(LPCWSTR name) {
    const std::wstring mapped = needs_path_translate_w(name) ? pc_platform_translate_path_w(name) : std::wstring();
    LPCWSTR eff = mapped.empty() ? name : mapped.c_str();
    return g_orig_gfa_w ? g_orig_gfa_w(eff) : GetFileAttributesW(eff);
}

BOOL WINAPI hook_GetFileAttributesExW(LPCWSTR name, GET_FILEEX_INFO_LEVELS level, LPVOID info) {
    const std::wstring mapped = needs_path_translate_w(name) ? pc_platform_translate_path_w(name) : std::wstring();
    LPCWSTR eff = mapped.empty() ? name : mapped.c_str();
    return g_orig_gfae_w ? g_orig_gfae_w(eff, level, info) : GetFileAttributesExW(eff, level, info);
}

HANDLE WINAPI hook_FindFirstFileW(LPCWSTR name, LPWIN32_FIND_DATAW fd) {
    const std::wstring mapped = needs_path_translate_w(name) ? pc_platform_translate_path_w(name) : std::wstring();
    LPCWSTR eff = mapped.empty() ? name : mapped.c_str();
    return g_orig_fff_w ? g_orig_fff_w(eff, fd) : FindFirstFileW(eff, fd);
}

BOOL WINAPI hook_CreateDirectoryW(LPCWSTR name, LPSECURITY_ATTRIBUTES sa) {
    const std::wstring mapped = needs_path_translate_w(name) ? pc_platform_translate_path_w(name) : std::wstring();
    LPCWSTR eff = mapped.empty() ? name : mapped.c_str();
    if (!mapped.empty() && mapped.rfind(L"D:\\GTA6\\GTA6", 0) == 0) {
        SetLastError(ERROR_ACCESS_DENIED);
        return FALSE;
    }
    return g_orig_cd_w ? g_orig_cd_w(eff, sa) : CreateDirectoryW(eff, sa);
}

bool ends_with_ci(const char* str, const char* suffix) {
    if (!str || !suffix) return false;
    const size_t sl = std::strlen(str);
    const size_t fl = std::strlen(suffix);
    if (sl < fl) return false;
    for (size_t i = 0; i < fl; ++i) {
        if (std::tolower(static_cast<unsigned char>(str[sl - fl + i]))
            != std::tolower(static_cast<unsigned char>(suffix[i]))) {
            return false;
        }
    }
    return true;
}

bool ends_with_ci_w(const wchar_t* str, const char* suffix) {
    if (!str || !suffix) return false;
    size_t sl = 0;
    while (str[sl] != 0) ++sl;
    const size_t fl = std::strlen(suffix);
    if (sl < fl) return false;
    for (size_t i = 0; i < fl; ++i) {
        const wchar_t wc = str[sl - fl + i];
        if (wc > 127 || std::tolower(static_cast<int>(wc)) != std::tolower(static_cast<unsigned char>(suffix[i]))) {
            return false;
        }
    }
    return true;
}

HMODULE WINAPI hook_LoadLibraryExA(LPCSTR lpLibFileName, HANDLE hFile, DWORD dwFlags) {
    if (ends_with_ci(lpLibFileName, "xgameruntime.dll") && g_self_module) {
        plat_logf("[PLAT] Redirected dynamic LoadLibraryExA(\"%s\") -> yellowstone_pc.dll", lpLibFileName);
        return g_self_module;
    }
    return g_orig_ll_exa ? g_orig_ll_exa(lpLibFileName, hFile, dwFlags)
                         : LoadLibraryExA(lpLibFileName, hFile, dwFlags);
}

HMODULE WINAPI hook_LoadLibraryExW(LPCWSTR lpLibFileName, HANDLE hFile, DWORD dwFlags) {
    if (ends_with_ci_w(lpLibFileName, "xgameruntime.dll") && g_self_module) {
        plat_logf("[PLAT] Redirected dynamic LoadLibraryExW(xgameruntime.dll) -> yellowstone_pc.dll");
        return g_self_module;
    }
    return g_orig_ll_exw ? g_orig_ll_exw(lpLibFileName, hFile, dwFlags)
                         : LoadLibraryExW(lpLibFileName, hFile, dwFlags);
}

HMODULE WINAPI hook_LoadLibraryW(LPCWSTR lpLibFileName) {
    if (ends_with_ci_w(lpLibFileName, "xgameruntime.dll") && g_self_module) {
        plat_logf("[PLAT] Redirected dynamic LoadLibraryW(xgameruntime.dll) -> yellowstone_pc.dll");
        return g_self_module;
    }
    return g_orig_ll_w ? g_orig_ll_w(lpLibFileName) : LoadLibraryW(lpLibFileName);
}

// Detect the host's best CPU cache/core cluster (e.g. AMD 9950X3D 3D V-Cache CCD0 = 16 logical CPUs,
// or Intel P-cores >= 12 logical CPUs) so title threads stay inside one giant shared L3 cache without
// cross-CCD Infinity Fabric stalls, while leaving the other CCD/E-cores free for shader compiles,
// DirectStorage I/O, and GPU driver threads.
static DWORD_PTR g_fast_core_mask = 0u;
static HANDLE(WINAPI* g_orig_create_thread)(
    LPSECURITY_ATTRIBUTES, SIZE_T, LPTHREAD_START_ROUTINE, LPVOID, DWORD, LPDWORD) = nullptr;

static DWORD_PTR compute_fast_core_mask() {
    char mode_buf[32] = {};
    if (GetEnvironmentVariableA("YS_CORES", mode_buf, sizeof(mode_buf)) > 0) {
        if (_stricmp(mode_buf, "free") == 0) return 0u;
    }
    DWORD_PTR proc_mask = 0, sys_mask = 0;
    if (!GetProcessAffinityMask(GetCurrentProcess(), &proc_mask, &sys_mask) || proc_mask == 0) {
        return 0u;
    }
    auto popcnt = [](uint64_t m) -> uint32_t {
        uint32_t n = 0;
        while (m) { m &= (m - 1); ++n; }
        return n;
    };

    // 1. Collect processor cores in group 0 with their efficiency classes.
    DWORD len = 0;
    GetLogicalProcessorInformationEx(RelationProcessorCore, nullptr, &len);
    if (len == 0) return 0u;
    std::vector<uint8_t> core_buf(len);
    if (!GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            reinterpret_cast<PSYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(core_buf.data()),
            &len)) {
        return 0u;
    }
    std::vector<std::pair<uint8_t, uint64_t>> cores;
    uint8_t max_eff = 0, min_eff = 255;
    size_t off = 0;
    while (off + sizeof(DWORD) * 2 <= len) {
        const auto* info = reinterpret_cast<const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX*>(core_buf.data() + off);
        if (info->Size < sizeof(DWORD) * 2 || off + info->Size > len) break;
        if (info->Relationship == RelationProcessorCore && info->Processor.GroupCount == 1
            && info->Processor.GroupMask[0].Group == 0) {
            const uint8_t eff = info->Processor.EfficiencyClass;
            const uint64_t mask = static_cast<uint64_t>(info->Processor.GroupMask[0].Mask) & proc_mask;
            if (mask != 0) {
                cores.emplace_back(eff, mask);
                if (eff > max_eff) max_eff = eff;
                if (eff < min_eff) min_eff = eff;
            }
        }
        off += info->Size;
    }
    if (cores.empty()) return 0u;

    uint64_t fast = 0;
    for (const auto& [eff, m] : cores) {
        if (eff == max_eff) fast |= m;
    }
    // Expand down through sibling P-core efficiency tiers above min_eff if < 12 logical CPUs.
    constexpr uint32_t kMinBoundThreads = 12u;
    if (popcnt(fast) < kMinBoundThreads && max_eff > min_eff) {
        for (int cls = static_cast<int>(max_eff) - 1; cls > static_cast<int>(min_eff); --cls) {
            for (const auto& [eff, m] : cores) {
                if (eff == static_cast<uint8_t>(cls)) fast |= m;
            }
            if (popcnt(fast) >= kMinBoundThreads) break;
        }
    }

    // 2. Intersect with largest L3 cache domain if L3 sizes differ (e.g. AMD X3D 96MB V-Cache CCD0 vs 32MB CCD1).
    DWORD clen = 0;
    GetLogicalProcessorInformationEx(RelationCache, nullptr, &clen);
    if (clen > 0) {
        std::vector<uint8_t> cache_buf(clen);
        if (GetLogicalProcessorInformationEx(
                RelationCache,
                reinterpret_cast<PSYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(cache_buf.data()),
                &clen)) {
            uint32_t max_l3 = 0, min_l3 = UINT32_MAX;
            std::vector<std::pair<uint32_t, uint64_t>> l3s;
            size_t coff = 0;
            while (coff + sizeof(DWORD) * 2 <= clen) {
                const auto* ci = reinterpret_cast<const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX*>(cache_buf.data() + coff);
                if (ci->Size < sizeof(DWORD) * 2 || coff + ci->Size > clen) break;
                if (ci->Relationship == RelationCache && ci->Cache.Level == 3 && ci->Cache.GroupMask.Group == 0) {
                    const uint64_t cmask = static_cast<uint64_t>(ci->Cache.GroupMask.Mask) & fast;
                    if (cmask != 0) {
                        l3s.emplace_back(ci->Cache.CacheSize, cmask);
                        if (ci->Cache.CacheSize > max_l3) max_l3 = ci->Cache.CacheSize;
                        if (ci->Cache.CacheSize < min_l3) min_l3 = ci->Cache.CacheSize;
                    }
                }
                coff += ci->Size;
            }
            if (max_l3 > min_l3) {
                uint64_t vcache = 0;
                for (const auto& [sz, cm] : l3s) {
                    if (sz == max_l3) vcache |= cm;
                }
                if (popcnt(vcache) >= kMinBoundThreads) {
                    fast = vcache;
                }
            }
        }
    }

    // Only pin when fast mask is a proper subset of proc_mask with >= 12 logical threads.
    if (fast == 0 || fast == proc_mask || popcnt(fast) < kMinBoundThreads) {
        return 0u;
    }
    return static_cast<DWORD_PTR>(fast);
}

static void bind_title_thread(HANDLE hThread) {
    if (g_fast_core_mask != 0u && hThread != nullptr) {
        SetThreadAffinityMask(hThread, g_fast_core_mask);
    }
}

// Prevent Xbox Series X's 7-core/14-thread console affinity masks from crowding RAGE's
// 5-8 subrender recording threads onto 2.5 logical cores on Windows PC, while keeping
// title threads inside the 3D V-Cache / P-core cluster when available.
BOOL WINAPI hook_SetThreadGroupAffinity(HANDLE hThread, const GROUP_AFFINITY* /*GroupAffinity*/, PGROUP_AFFINITY PreviousGroupAffinity) {
    if (PreviousGroupAffinity) {
        GetThreadGroupAffinity(hThread, PreviousGroupAffinity);
    }
    bind_title_thread(hThread);
    return TRUE;
}

DWORD_PTR WINAPI hook_SetThreadAffinityMask(HANDLE hThread, DWORD_PTR dwThreadAffinityMask) {
    if (g_fast_core_mask != 0u && hThread != nullptr) {
        const DWORD_PTR prev = SetThreadAffinityMask(hThread, g_fast_core_mask);
        return prev ? prev : (dwThreadAffinityMask ? dwThreadAffinityMask : 1u);
    }
    return dwThreadAffinityMask ? dwThreadAffinityMask : 1u;
}

// Virtual HKLM\Software\Microsoft\Windows NT\CurrentVersion\OEM\ConsoleMode registry hook
// so RAGE selects the requested console render pipeline (0x64 = Series X, 0x60 = Series S lean graph).
static uint8_t g_fake_oem_key_sentinel = 0;
static HKEY fake_oem_hkey() { return reinterpret_cast<HKEY>(&g_fake_oem_key_sentinel); }
static LSTATUS(WINAPI* g_orig_reg_open_w)(HKEY, LPCWSTR, PHKEY) = nullptr;
static LSTATUS(WINAPI* g_orig_reg_open_ex_w)(HKEY, LPCWSTR, DWORD, REGSAM, PHKEY) = nullptr;
static LSTATUS(WINAPI* g_orig_reg_query_w)(HKEY, LPCWSTR, LPDWORD, LPDWORD, LPBYTE, LPDWORD) = nullptr;
static LSTATUS(WINAPI* g_orig_reg_close)(HKEY) = nullptr;

static bool is_oem_subkey_w(LPCWSTR s) {
    return s && _wcsicmp(s, L"Software\\Microsoft\\Windows NT\\CurrentVersion\\OEM") == 0;
}

LSTATUS WINAPI hook_RegOpenKeyW(HKEY hKey, LPCWSTR lpSubKey, PHKEY phkResult) {
    if (hKey == fake_oem_hkey()) return ERROR_FILE_NOT_FOUND;
    if (hKey == HKEY_LOCAL_MACHINE && is_oem_subkey_w(lpSubKey) && phkResult) {
        *phkResult = fake_oem_hkey();
        return ERROR_SUCCESS;
    }
    return g_orig_reg_open_w ? g_orig_reg_open_w(hKey, lpSubKey, phkResult) : RegOpenKeyW(hKey, lpSubKey, phkResult);
}

LSTATUS WINAPI hook_RegOpenKeyExW(HKEY hKey, LPCWSTR lpSubKey, DWORD ulOptions, REGSAM samDesired, PHKEY phkResult) {
    if (hKey == fake_oem_hkey()) return ERROR_FILE_NOT_FOUND;
    if (hKey == HKEY_LOCAL_MACHINE && is_oem_subkey_w(lpSubKey) && phkResult) {
        *phkResult = fake_oem_hkey();
        return ERROR_SUCCESS;
    }
    return g_orig_reg_open_ex_w ? g_orig_reg_open_ex_w(hKey, lpSubKey, ulOptions, samDesired, phkResult)
                                : RegOpenKeyExW(hKey, lpSubKey, ulOptions, samDesired, phkResult);
}

LSTATUS WINAPI hook_RegQueryValueExW(
    HKEY hKey, LPCWSTR lpValueName, LPDWORD lpReserved, LPDWORD lpType, LPBYTE lpData, LPDWORD lpcbData) {
    if (hKey != fake_oem_hkey()) {
        return g_orig_reg_query_w ? g_orig_reg_query_w(hKey, lpValueName, lpReserved, lpType, lpData, lpcbData)
                                  : RegQueryValueExW(hKey, lpValueName, lpReserved, lpType, lpData, lpcbData);
    }
    if (!lpValueName || _wcsicmp(lpValueName, L"ConsoleMode") != 0) return ERROR_FILE_NOT_FOUND;
    if (lpData && !lpcbData) return ERROR_INVALID_PARAMETER;
    if (lpType) *lpType = REG_DWORD;
    if (!lpcbData) return ERROR_SUCCESS;
    const DWORD room = *lpcbData;
    *lpcbData = 4u;
    if (!lpData) return ERROR_SUCCESS;
    if (room < 4u) return ERROR_MORE_DATA;
    const uint32_t mode = want_series_s() ? 0x60u : 0x64u;
    std::memcpy(lpData, &mode, 4u);
    static std::atomic<bool> logged{false};
    if (!logged.exchange(true, std::memory_order_relaxed)) {
        plat_logf("[PLAT] ConsoleMode query -> 0x%02X (%s)", mode, want_series_s() ? "Xbox Series S" : "Xbox Series X");
    }
    return ERROR_SUCCESS;
}

LSTATUS WINAPI hook_RegCloseKey(HKEY hKey) {
    if (hKey == fake_oem_hkey()) return ERROR_SUCCESS;
    return g_orig_reg_close ? g_orig_reg_close(hKey) : RegCloseKey(hKey);
}

HANDLE WINAPI hook_CreateThread(
    LPSECURITY_ATTRIBUTES lpThreadAttributes,
    SIZE_T dwStackSize,
    LPTHREAD_START_ROUTINE lpStartAddress,
    LPVOID lpParameter,
    DWORD dwCreationFlags,
    LPDWORD lpThreadId) {
    const bool start_suspended = (dwCreationFlags & CREATE_SUSPENDED) != 0;
    const DWORD flags = (g_fast_core_mask != 0u) ? (dwCreationFlags | CREATE_SUSPENDED) : dwCreationFlags;
    HANDLE h = g_orig_create_thread
        ? g_orig_create_thread(lpThreadAttributes, dwStackSize, lpStartAddress, lpParameter, flags, lpThreadId)
        : CreateThread(lpThreadAttributes, dwStackSize, lpStartAddress, lpParameter, flags, lpThreadId);
    if (h != nullptr && g_fast_core_mask != 0u) {
        SetThreadAffinityMask(h, g_fast_core_mask);
        if (!start_suspended) {
            ResumeThread(h);
        }
    }
    return h;
}

using CreateWindowExAFn = HWND(WINAPI*)(
    DWORD, LPCSTR, LPCSTR, DWORD, int, int, int, int, HWND, HMENU, HINSTANCE, LPVOID);
static CreateWindowExAFn g_orig_create_window_exa = nullptr;

static int resolve_startup_display_mode_cpp() {
    // 0 = Windowed, 1 = Borderless Fullscreen (default), 2 = Fullscreen (Topmost)
    char buf[64] = {};
    DWORD n = GetEnvironmentVariableA("FOXHUNT_DISPLAY_MODE", buf, sizeof(buf));
    if (n == 0) {
        n = GetEnvironmentVariableA("DARNER_DISPLAY_MODE", buf, sizeof(buf));
    }
    if (n > 0 && n < sizeof(buf)) {
        std::string s(buf, n);
        for (char& c : s) {
            if (c >= 'A' && c <= 'Z') c = static_cast<char>(c - 'A' + 'a');
        }
        while (!s.empty() && (s.back() == ' ' || s.back() == '\t' || s.back() == '\r' || s.back() == '\n')) s.pop_back();
        size_t first = 0;
        while (first < s.size() && (s[first] == ' ' || s[first] == '\t')) ++first;
        s = s.substr(first);
        if (s == "windowed" || s == "window") return 0;
        if (s == "fullscreen" || s == "exclusive" || s == "exclusive-fullscreen") return 2;
        if (s == "borderless" || s == "borderless-fullscreen" || s == "borderless_fullscreen") return 1;
    }
    return 1;
}

HWND WINAPI hook_CreateWindowExA(
    DWORD dwExStyle,
    LPCSTR lpClassName,
    LPCSTR lpWindowName,
    DWORD dwStyle,
    int X,
    int Y,
    int nWidth,
    int nHeight,
    HWND hWndParent,
    HMENU hMenu,
    HINSTANCE hInstance,
    LPVOID lpParam) {
    const bool is_sga = (reinterpret_cast<uintptr_t>(lpClassName) > 0xFFFFu) &&
        (std::strcmp(lpClassName, "sgaWindowClass") == 0);
    if (is_sga) {
        using SetDpiFn = BOOL(WINAPI*)(DPI_AWARENESS_CONTEXT);
        if (HMODULE u32 = GetModuleHandleW(L"user32.dll")) {
            if (auto fn = reinterpret_cast<SetDpiFn>(GetProcAddress(u32, "SetProcessDpiAwarenessContext"))) {
                fn(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        }
        const int mode = resolve_startup_display_mode_cpp();
        MONITORINFO mi{};
        mi.cbSize = sizeof(mi);
        const BOOL has_mon = GetMonitorInfoW(
            MonitorFromPoint(POINT{0, 0}, MONITOR_DEFAULTTOPRIMARY), &mi);
        if (mode != 0 && has_mon) {
            const RECT& m = mi.rcMonitor;
            const int mw = m.right - m.left;
            const int mh = m.bottom - m.top;
            const bool topmost = (mode == 2);
            dwStyle = WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN;
            dwExStyle = WS_EX_APPWINDOW | (topmost ? WS_EX_TOPMOST : 0u);
            X = m.left;
            Y = m.top;
            nWidth = mw;
            nHeight = mh;
            HWND hwnd = g_orig_create_window_exa
                ? g_orig_create_window_exa(dwExStyle, lpClassName, "Yellowstone - Grand Theft Auto VI",
                    dwStyle, X, Y, nWidth, nHeight, hWndParent, hMenu, hInstance, lpParam)
                : CreateWindowExA(dwExStyle, lpClassName, "Yellowstone - Grand Theft Auto VI",
                    dwStyle, X, Y, nWidth, nHeight, hWndParent, hMenu, hInstance, lpParam);
            if (hwnd) {
                SetWindowPos(hwnd, topmost ? HWND_TOPMOST : HWND_TOP,
                    m.left, m.top, mw, mh, SWP_FRAMECHANGED | SWP_SHOWWINDOW);
                ShowWindow(hwnd, SW_SHOW);
                BringWindowToTop(hwnd);
                SetForegroundWindow(hwnd);
                plat_logf("[WINDOW] Created sgaWindowClass directly in %s (%d,%d %dx%d style=0x%08lX ex=0x%08lX) for intro & game",
                    topmost ? "Fullscreen" : "Borderless Fullscreen",
                    m.left, m.top, mw, mh, dwStyle, dwExStyle);
            }
            return hwnd;
        }
    }
    return g_orig_create_window_exa
        ? g_orig_create_window_exa(dwExStyle, lpClassName, lpWindowName, dwStyle,
            X, Y, nWidth, nHeight, hWndParent, hMenu, hInstance, lpParam)
        : CreateWindowExA(dwExStyle, lpClassName, lpWindowName, dwStyle,
            X, Y, nWidth, nHeight, hWndParent, hMenu, hInstance, lpParam);
}

} // namespace

void pc_platform_set_logger(PlatformLogFn fn) {
    g_log_fn.store(fn, std::memory_order_release);
}

uint64_t pc_platform_fast_core_mask() {
    return static_cast<uint64_t>(g_fast_core_mask);
}

uint64_t pc_platform_bg_core_mask() {
    const uint64_t fast = static_cast<uint64_t>(g_fast_core_mask);
    if (fast == 0u) return 0u;
    DWORD_PTR proc_mask = 0, sys_mask = 0;
    if (!GetProcessAffinityMask(GetCurrentProcess(), &proc_mask, &sys_mask) || proc_mask == 0u) {
        return 0u;
    }
    const uint64_t bg = static_cast<uint64_t>(proc_mask) & ~fast;
    uint32_t bits = 0u;
    for (uint64_t m = bg; m; m &= (m - 1u)) ++bits;
    return (bits >= 2u) ? bg : 0u;
}

uint32_t pc_platform_detected_pad_kind() {
    {
        std::lock_guard<std::mutex> lk(g_gi.mtx);
        gi_ensure_init_locked();
        if (g_gi.xinput_get) {
            GiXInputState xs{};
            for (DWORD s = 0; s < 4u; ++s) {
                if (g_gi.xinput_get(s, &xs) == ERROR_SUCCESS) {
                    return 1u; // Xbox / XInput
                }
            }
        }
    }
    // Give the background DualSense/DS4 HID thread a brief window if it just started.
    for (int tries = 0; tries < 6; ++tries) {
        {
            std::lock_guard<std::mutex> lk(g_ps_hid.mtx);
            if (g_ps_hid.connected) {
                return 2u; // PlayStation DualSense / DualSense Edge / DS4
            }
        }
        Sleep(15u);
    }
    return 0u; // Keyboard & Mouse
}

uint32_t pc_platform_hook_host_loadlibrary(HMODULE host_module, HMODULE self_module) {
    if (!host_module || !self_module) return 0u;
    g_self_module = self_module;

    // Request high-resolution Windows timer (0.5-1.0 ms) so title Sleep(1) loops
    // and GPU condvar/frame-pace waits never quantize to the default 15.6 ms tick.
    {
        if (HMODULE winmm = LoadLibraryA("winmm.dll")) {
            using TimeBeginPeriodFn = UINT(WINAPI*)(UINT);
            if (auto fn = reinterpret_cast<TimeBeginPeriodFn>(GetProcAddress(winmm, "timeBeginPeriod"))) {
                fn(1u);
            }
        }
        if (HMODULE ntdll = GetModuleHandleA("ntdll.dll")) {
            using NtSetTimerResolutionFn = LONG(NTAPI*)(ULONG, BOOLEAN, PULONG);
            if (auto fn = reinterpret_cast<NtSetTimerResolutionFn>(GetProcAddress(ntdll, "NtSetTimerResolution"))) {
                ULONG current_res = 0u;
                if (fn(5000u, TRUE, &current_res) == 0) {
                    plat_logf("[PLAT] High-res Windows timer enabled (actual=%.2f ms)",
                              static_cast<double>(current_res) / 10000.0);
                }
            }
        }
    }

    g_fast_core_mask = compute_fast_core_mask();
    if (g_fast_core_mask != 0u) {
        SetThreadAffinityMask(GetCurrentThread(), g_fast_core_mask);
        uint32_t bits = 0;
        for (uint64_t m = static_cast<uint64_t>(g_fast_core_mask); m; m &= (m - 1)) ++bits;
        plat_logf("[PLAT] CPU placement: bound title threads to fast L3/V-Cache/P-core cluster mask=0x%llX (%u logical CPUs)",
                  static_cast<unsigned long long>(g_fast_core_mask), bits);
    } else {
        plat_logf("[PLAT] CPU placement: uniform/free scheduling across all host logical CPUs");
    }

    auto* base = reinterpret_cast<uint8_t*>(host_module);
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(base);
    if (dos->e_magic != IMAGE_DOS_SIGNATURE) return 0u;
    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(base + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE) return 0u;

    const auto& imp_dir = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if (imp_dir.VirtualAddress == 0 || imp_dir.Size == 0) return 0u;

    uint32_t patched = 0;
    const auto* desc = reinterpret_cast<const IMAGE_IMPORT_DESCRIPTOR*>(base + imp_dir.VirtualAddress);
    for (; desc->Name != 0; ++desc) {
        if (desc->OriginalFirstThunk == 0 || desc->FirstThunk == 0) continue;
        const auto* ilt = reinterpret_cast<const IMAGE_THUNK_DATA64*>(base + desc->OriginalFirstThunk);
        auto* iat = reinterpret_cast<IMAGE_THUNK_DATA64*>(base + desc->FirstThunk);
        for (size_t i = 0; ilt[i].u1.AddressOfData != 0; ++i) {
            if (IMAGE_SNAP_BY_ORDINAL64(ilt[i].u1.Ordinal)) continue;
            const auto* ibn = reinterpret_cast<const IMAGE_IMPORT_BY_NAME*>(base + ilt[i].u1.AddressOfData);
            void* replacement = nullptr;
            void** orig_slot = nullptr;
            if (std::strcmp(ibn->Name, "LoadLibraryExA") == 0) {
                replacement = reinterpret_cast<void*>(&hook_LoadLibraryExA);
                orig_slot = reinterpret_cast<void**>(&g_orig_ll_exa);
            } else if (std::strcmp(ibn->Name, "LoadLibraryExW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_LoadLibraryExW);
                orig_slot = reinterpret_cast<void**>(&g_orig_ll_exw);
            } else if (std::strcmp(ibn->Name, "LoadLibraryW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_LoadLibraryW);
                orig_slot = reinterpret_cast<void**>(&g_orig_ll_w);
            } else if (std::strcmp(ibn->Name, "CreateFileW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_CreateFileW);
                orig_slot = reinterpret_cast<void**>(&g_orig_cf_w);
            } else if (std::strcmp(ibn->Name, "GetFileAttributesW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_GetFileAttributesW);
                orig_slot = reinterpret_cast<void**>(&g_orig_gfa_w);
            } else if (std::strcmp(ibn->Name, "GetFileAttributesExW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_GetFileAttributesExW);
                orig_slot = reinterpret_cast<void**>(&g_orig_gfae_w);
            } else if (std::strcmp(ibn->Name, "FindFirstFileW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_FindFirstFileW);
                orig_slot = reinterpret_cast<void**>(&g_orig_fff_w);
            } else if (std::strcmp(ibn->Name, "CreateDirectoryW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_CreateDirectoryW);
                orig_slot = reinterpret_cast<void**>(&g_orig_cd_w);
            } else if (std::strcmp(ibn->Name, "SetThreadGroupAffinity") == 0) {
                replacement = reinterpret_cast<void*>(&hook_SetThreadGroupAffinity);
            } else if (std::strcmp(ibn->Name, "SetThreadAffinityMask") == 0) {
                replacement = reinterpret_cast<void*>(&hook_SetThreadAffinityMask);
            } else if (std::strcmp(ibn->Name, "CreateThread") == 0) {
                replacement = reinterpret_cast<void*>(&hook_CreateThread);
                orig_slot = reinterpret_cast<void**>(&g_orig_create_thread);
            } else if (std::strcmp(ibn->Name, "CreateWindowExA") == 0) {
                replacement = reinterpret_cast<void*>(&hook_CreateWindowExA);
                orig_slot = reinterpret_cast<void**>(&g_orig_create_window_exa);
            } else if (std::strcmp(ibn->Name, "RegOpenKeyW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_RegOpenKeyW);
                orig_slot = reinterpret_cast<void**>(&g_orig_reg_open_w);
            } else if (std::strcmp(ibn->Name, "RegOpenKeyExW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_RegOpenKeyExW);
                orig_slot = reinterpret_cast<void**>(&g_orig_reg_open_ex_w);
            } else if (std::strcmp(ibn->Name, "RegQueryValueExW") == 0) {
                replacement = reinterpret_cast<void*>(&hook_RegQueryValueExW);
                orig_slot = reinterpret_cast<void**>(&g_orig_reg_query_w);
            } else if (std::strcmp(ibn->Name, "RegCloseKey") == 0) {
                replacement = reinterpret_cast<void*>(&hook_RegCloseKey);
                orig_slot = reinterpret_cast<void**>(&g_orig_reg_close);
            }
            if (replacement) {
                DWORD old_prot = 0;
                if (VirtualProtect(&iat[i].u1.Function, sizeof(ULONGLONG), PAGE_READWRITE, &old_prot)) {
                    if (orig_slot && !*orig_slot) {
                        *orig_slot = reinterpret_cast<void*>(iat[i].u1.Function);
                    }
                    iat[i].u1.Function = reinterpret_cast<ULONGLONG>(replacement);
                    DWORD tmp = 0;
                    VirtualProtect(&iat[i].u1.Function, sizeof(ULONGLONG), old_prot, &tmp);
                    ++patched;
                }
            }
        }
    }
    return patched;
}

bool pc_platform_hook_host_import_prefix(
    HMODULE host_module,
    const char* dll_substr,
    const char* sym_prefix,
    void* replacement,
    void** out_orig) {
    if (!host_module || !dll_substr || !sym_prefix || !replacement) return false;
    auto* base = reinterpret_cast<uint8_t*>(host_module);
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(base);
    if (dos->e_magic != IMAGE_DOS_SIGNATURE) return false;
    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(base + dos->e_lfanew);
    if (nt->Signature != IMAGE_NT_SIGNATURE) return false;

    const auto& imp_dir = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if (imp_dir.VirtualAddress == 0 || imp_dir.Size == 0) return false;

    std::string needle(dll_substr);
    for (char& c : needle) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    const size_t prefix_len = std::strlen(sym_prefix);

    const auto* desc = reinterpret_cast<const IMAGE_IMPORT_DESCRIPTOR*>(base + imp_dir.VirtualAddress);
    for (; desc->Name != 0; ++desc) {
        if (desc->OriginalFirstThunk == 0 || desc->FirstThunk == 0) continue;
        std::string dll_name(reinterpret_cast<const char*>(base + desc->Name));
        for (char& c : dll_name) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
        if (dll_name.find(needle) == std::string::npos) continue;

        const auto* ilt = reinterpret_cast<const IMAGE_THUNK_DATA64*>(base + desc->OriginalFirstThunk);
        auto* iat = reinterpret_cast<IMAGE_THUNK_DATA64*>(base + desc->FirstThunk);
        for (size_t i = 0; ilt[i].u1.AddressOfData != 0; ++i) {
            if (IMAGE_SNAP_BY_ORDINAL64(ilt[i].u1.Ordinal)) continue;
            const auto* ibn = reinterpret_cast<const IMAGE_IMPORT_BY_NAME*>(base + ilt[i].u1.AddressOfData);
            if (std::strncmp(ibn->Name, sym_prefix, prefix_len) == 0) {
                DWORD old_prot = 0;
                if (VirtualProtect(&iat[i].u1.Function, sizeof(ULONGLONG), PAGE_READWRITE, &old_prot)) {
                    if (out_orig) {
                        *out_orig = reinterpret_cast<void*>(iat[i].u1.Function);
                    }
                    iat[i].u1.Function = reinterpret_cast<ULONGLONG>(replacement);
                    DWORD tmp = 0;
                    VirtualProtect(&iat[i].u1.Function, sizeof(ULONGLONG), old_prot, &tmp);
                    return true;
                }
            }
        }
    }
    return false;
}

// ===========================================================================
// 10. Accessibility / Speech Synthesis (`speech` — silent valid WAVE streams)
// ===========================================================================
constexpr GUID kGuidSpeechProv = {0x3e241977, 0x6237, 0x41e9, {0x85, 0x59, 0x10, 0x2c, 0x2d, 0x99, 0x83, 0xf1}};
constexpr GUID kGuidSpeechIid  = {0xd722b373, 0x8c4d, 0x4692, {0x9e, 0x51, 0xd6, 0xad, 0x9b, 0x37, 0xaa, 0x7d}};

static const uint8_t kSpeechSynthToken = 0;
static const uint8_t kSpeechStreamToken = 0;
static constexpr uint8_t kSilentWave[44] = {
    'R','I','F','F', 0x24,0x00,0x00,0x00, 'W','A','V','E',
    'f','m','t',' ', 0x10,0x00,0x00,0x00, 0x01,0x00, 0x01,0x00,
    0x80,0x3E,0x00,0x00, 0x00,0x7D,0x00,0x00, 0x02,0x00, 0x10,0x00,
    'd','a','t','a', 0x00,0x00,0x00,0x00
};

HRESULT __stdcall speech_enum_voices(const PlatObject*, void*, const void*) { return S_OK; }
HRESULT __stdcall speech_create(const PlatObject*, const uint8_t** out) {
    if (!out) return E_INVALIDARG;
    *out = &kSpeechSynthToken;
    return S_OK;
}
HRESULT __stdcall speech_close(const PlatObject*, const uint8_t*) { return S_OK; }
HRESULT __stdcall speech_set_voice(const PlatObject*, const uint8_t*, const char*) { return S_OK; }
HRESULT __stdcall speech_create_stream(const PlatObject*, const uint8_t*, const char*, const uint8_t** out) {
    if (!out) return E_INVALIDARG;
    *out = &kSpeechStreamToken;
    return S_OK;
}
HRESULT __stdcall speech_stream_size(const PlatObject*, const uint8_t*, size_t* out) {
    if (!out) return E_INVALIDARG;
    *out = sizeof(kSilentWave);
    return S_OK;
}
HRESULT __stdcall speech_stream_data(const PlatObject*, const uint8_t*, size_t size, uint8_t* buf, size_t* used) {
    if (!buf || size < sizeof(kSilentWave)) return static_cast<HRESULT>(0x8007007Au);
    std::memcpy(buf, kSilentWave, sizeof(kSilentWave));
    if (used) *used = sizeof(kSilentWave);
    return S_OK;
}

const void* const kSpeechVtable[22] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_missing<3>),
    reinterpret_cast<const void*>(&plat_missing<4>),
    reinterpret_cast<const void*>(&plat_missing<5>),
    reinterpret_cast<const void*>(&plat_missing<6>),
    reinterpret_cast<const void*>(&plat_missing<7>),
    reinterpret_cast<const void*>(&speech_enum_voices),   // 0x40
    reinterpret_cast<const void*>(&speech_create),        // 0x48
    reinterpret_cast<const void*>(&speech_close),         // 0x50
    reinterpret_cast<const void*>(&speech_close),         // 0x58 set_default_voice
    reinterpret_cast<const void*>(&speech_set_voice),     // 0x60 set_custom_voice
    reinterpret_cast<const void*>(&speech_create_stream), // 0x68
    reinterpret_cast<const void*>(&speech_close),         // 0x70
    reinterpret_cast<const void*>(&speech_stream_size),   // 0x78
    reinterpret_cast<const void*>(&speech_stream_data),   // 0x80
    reinterpret_cast<const void*>(&plat_missing<17>),
    reinterpret_cast<const void*>(&plat_missing<18>),
    reinterpret_cast<const void*>(&plat_missing<19>),
    reinterpret_cast<const void*>(&plat_missing<20>),
    reinterpret_cast<const void*>(&speech_create_stream), // 0xA8 SSML
};
const PlatObject kSpeechObj{kSpeechVtable, "speech"};

// ===========================================================================
// 11. Native PC Local Game Saves (`xgamesave` -> out\pc_storage\saves\)
// ===========================================================================
constexpr GUID kGuidSaveProv    = {0x704c3f58, 0xe629, 0x4cc2, {0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2}};
constexpr GUID kGuidSaveIid2026 = {0x1bfff3af, 0xf14a, 0x40a3, {0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9}};
constexpr HRESULT kHrSaveNoAccess    = static_cast<HRESULT>(0x80830002u);
constexpr HRESULT kHrSaveBufTooSmall = static_cast<HRESULT>(0x80830007u);
constexpr HRESULT kHrSaveBlobMissing = static_cast<HRESULT>(0x80830008u);

struct PcSaveProvider {
    std::wstring root;
};
struct PcSaveContainer {
    std::string  name;
    std::wstring dir;
};
struct PcSaveUpdate {
    std::string  name;
    std::wstring dir;
    bool         has_display = false;
    std::string  display;
    std::vector<std::pair<std::string, std::vector<uint8_t>>> writes;
    std::vector<std::string> deletes;
};
struct PcSaveBlobInfo {
    const char* name;
    uint32_t    size;
};
struct PcSaveBlob {
    PcSaveBlobInfo info;
    uint8_t*       data;
};
struct PcSaveContainerInfo {
    const char* name;
    const char* display_name;
    uint32_t    blob_count;
    uint64_t    total_size;
    int64_t     last_modified;
    bool        needs_sync;
};

static std::mutex g_save_mtx;
static std::unordered_map<std::string, std::unordered_map<std::string, std::vector<uint8_t>>> g_save_store;
static std::unordered_map<std::string, int64_t> g_save_mtime;
static std::unordered_map<std::string, std::string> g_save_display;
static bool g_save_disk_loaded = false;

static int64_t file_mtime_unix(const std::filesystem::path& p) {
    WIN32_FILE_ATTRIBUTE_DATA fad{};
    if (!GetFileAttributesExW(p.c_str(), GetFileExInfoStandard, &fad)) return 1700000000LL;
    ULARGE_INTEGER ull{};
    ull.LowPart = fad.ftLastWriteTime.dwLowDateTime;
    ull.HighPart = fad.ftLastWriteTime.dwHighDateTime;
    constexpr uint64_t kEpochDiff = 116444736000000000ULL;
    if (ull.QuadPart <= kEpochDiff) return 1700000000LL;
    return static_cast<int64_t>((ull.QuadPart - kEpochDiff) / 10000000ULL);
}

static std::string save_key(const std::string& container) {
    return container;
}

static std::wstring save_encode_name(const std::string& s) {
    static const wchar_t kHex[] = L"0123456789ABCDEF";
    std::wstring out;
    out.reserve(s.size() + 8);
    if (s.empty() || s == "." || s == "..") {
        out = L"%5F";
    }
    for (unsigned char c : s) {
        const bool safe = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z')
            || (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.';
        if (safe) {
            out.push_back(static_cast<wchar_t>(c));
        } else {
            out.push_back(L'%');
            out.push_back(kHex[(c >> 4) & 0xFu]);
            out.push_back(kHex[c & 0xFu]);
        }
    }
    return out;
}

static std::string save_decode_name(const std::wstring& w) {
    auto hex_val = [](wchar_t ch) -> int {
        if (ch >= L'0' && ch <= L'9') return ch - L'0';
        if (ch >= L'A' && ch <= L'F') return 10 + (ch - L'A');
        if (ch >= L'a' && ch <= L'f') return 10 + (ch - L'a');
        return -1;
    };
    std::string out;
    out.reserve(w.size());
    for (size_t i = 0; i < w.size(); ++i) {
        if (w[i] == L'%' && i + 2 < w.size()) {
            const int hi = hex_val(w[i + 1]);
            const int lo = hex_val(w[i + 2]);
            if (hi >= 0 && lo >= 0) {
                out.push_back(static_cast<char>((hi << 4) | lo));
                i += 2;
                continue;
            }
        }
        out.push_back(static_cast<char>(w[i] & 0xFFu));
    }
    return out;
}

static void save_load_disk_locked(const std::wstring& root) {
    if (g_save_disk_loaded) return;
    g_save_disk_loaded = true;
    std::error_code ec;
    const std::filesystem::path root_p(root);
    if (!std::filesystem::exists(root_p, ec)) return;
    for (const auto& c_ent : std::filesystem::directory_iterator(root_p, ec)) {
        if (!c_ent.is_directory(ec)) continue;
        const std::wstring dir_w = c_ent.path().filename().wstring();
        if (dir_w.empty() || dir_w[0] == L'.') continue;
        const std::string cname = save_decode_name(dir_w);
        const std::string ckey = save_key(cname);
        std::unordered_map<std::string, std::vector<uint8_t>> loaded_blobs;
        std::string display_name;
        int64_t newest = 0;
        for (const auto& b_ent : std::filesystem::directory_iterator(c_ent.path(), ec)) {
            if (!b_ent.is_regular_file(ec)) continue;
            const std::wstring fname = b_ent.path().filename().wstring();
            if (fname.empty()) continue;
            if (fname == L".display") {
                std::ifstream difs(b_ent.path(), std::ios::binary);
                if (difs) {
                    display_name.assign((std::istreambuf_iterator<char>(difs)), std::istreambuf_iterator<char>());
                }
                continue;
            }
            if (fname[0] == L'.') continue;
            if (fname.size() >= 4 && fname.compare(fname.size() - 4, 4, L".tmp") == 0) continue;
            const std::string bname = save_decode_name(fname);
            std::ifstream ifs(b_ent.path(), std::ios::binary | std::ios::ate);
            if (!ifs) continue;
            const std::streamoff sz = ifs.tellg();
            std::vector<uint8_t> bytes;
            if (sz > 0) {
                bytes.resize(static_cast<size_t>(sz));
                ifs.seekg(0, std::ios::beg);
                ifs.read(reinterpret_cast<char*>(bytes.data()), sz);
            }
            const int64_t mt = file_mtime_unix(b_ent.path());
            if (mt > newest) newest = mt;
            loaded_blobs[bname] = std::move(bytes);
        }
        // Never expose empty/broken container folders to XGameSaveEnumerateContainerInfo.
        if (loaded_blobs.empty()) continue;
        g_save_store[ckey] = std::move(loaded_blobs);
        g_save_mtime[ckey] = newest > 0 ? newest : 1700000000LL;
        if (!display_name.empty()) {
            g_save_display[ckey] = std::move(display_name);
        }
    }
    if (!g_save_store.empty()) {
        std::string summary;
        for (const auto& [cname, blobs] : g_save_store) {
            if (!summary.empty()) summary += ", ";
            size_t total = 0;
            for (const auto& [_, data] : blobs) total += data.size();
            summary += cname + "(" + std::to_string(blobs.size()) + " blobs, " + std::to_string(total) + " B)";
        }
        plat_logf("[SAVE] Loaded %zu container(s) from disk: %s", g_save_store.size(), summary.c_str());
    }
}

static bool save_write_file_atomic(const std::filesystem::path& dst, const uint8_t* data, size_t len) {
    std::error_code ec;
    std::filesystem::create_directories(dst.parent_path(), ec);
    const std::filesystem::path tmp = dst.wstring() + L".tmp";
    {
        std::ofstream ofs(tmp, std::ios::binary | std::ios::trunc);
        if (!ofs) {
            const DWORD err = GetLastError();
            plat_logf("[SAVE] WRITE FAILED (open tmp err=%lu): %s%s",
                      static_cast<unsigned long>(err), dst.string().c_str(),
                      err == ERROR_ACCESS_DENIED ? " (if running from Desktop/Documents, move outside Windows Controlled Folder Access)" : "");
            return false;
        }
        if (data && len > 0) {
            ofs.write(reinterpret_cast<const char*>(data), static_cast<std::streamsize>(len));
        }
        ofs.flush();
        if (!ofs.good()) {
            plat_logf("[SAVE] WRITE FAILED (flush): %s", dst.string().c_str());
            return false;
        }
    }
    for (int attempt = 0; attempt < 5; ++attempt) {
        if (MoveFileExW(tmp.c_str(), dst.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
            return true;
        }
        const DWORD err = GetLastError();
        if (err == ERROR_SHARING_VIOLATION || err == ERROR_LOCK_VIOLATION || err == ERROR_ACCESS_DENIED) {
            Sleep(10);
            continue;
        }
        break;
    }
    // Fallback: direct overwrite in place if AV briefly holds the rename target.
    const DWORD rename_err = GetLastError();
    std::ofstream direct(dst, std::ios::binary | std::ios::trunc);
    if (direct) {
        if (data && len > 0) {
            direct.write(reinterpret_cast<const char*>(data), static_cast<std::streamsize>(len));
        }
        direct.flush();
        if (direct.good()) {
            std::filesystem::remove(tmp, ec);
            return true;
        }
    }
    plat_logf("[SAVE] WRITE FAILED (rename err=%lu, direct err=%lu): %s",
              static_cast<unsigned long>(rename_err), static_cast<unsigned long>(GetLastError()), dst.string().c_str());
    return false;
}

static bool save_write_blob_disk(const std::wstring& root, const std::string& cname, const std::string& bname, const std::vector<uint8_t>& data) {
    const std::filesystem::path dst = std::filesystem::path(root) / save_encode_name(cname) / save_encode_name(bname);
    return save_write_file_atomic(dst, data.data(), data.size());
}

static void save_write_display_disk(const std::wstring& root, const std::string& cname, const std::string& display) {
    const std::filesystem::path dst = std::filesystem::path(root) / save_encode_name(cname) / L".display";
    save_write_file_atomic(dst, reinterpret_cast<const uint8_t*>(display.data()), display.size());
}

static void save_delete_blob_disk(const std::wstring& root, const std::string& cname, const std::string& bname) {
    std::error_code ec;
    const std::filesystem::path dst = std::filesystem::path(root) / save_encode_name(cname) / save_encode_name(bname);
    std::filesystem::remove(dst, ec);
}

static void save_delete_container_disk(const std::wstring& root, const std::string& cname) {
    std::error_code ec;
    const std::filesystem::path cdir = std::filesystem::path(root) / save_encode_name(cname);
    std::filesystem::remove_all(cdir, ec);
}

static std::wstring pc_storage_dir_w() {
    static const std::wstring dir = []() -> std::wstring {
        wchar_t env_buf[MAX_PATH] = {};
        const DWORD env_len = GetEnvironmentVariableW(L"YS_STORAGE_DIR", env_buf, MAX_PATH);
        if (env_len > 0 && env_len < MAX_PATH) {
            std::wstring s(env_buf, env_len);
            if (!s.empty() && s.back() != L'\\' && s.back() != L'/') {
                s.push_back(L'\\');
            }
            std::error_code ec;
            std::filesystem::create_directories(std::filesystem::path(s), ec);
            return s;
        }
        wchar_t mod_path[MAX_PATH] = {};
        HMODULE self_mod = nullptr;
        if (GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                reinterpret_cast<LPCWSTR>(&pc_storage_dir_w),
                &self_mod) && self_mod) {
            GetModuleFileNameW(self_mod, mod_path, MAX_PATH);
        } else {
            GetModuleFileNameW(nullptr, mod_path, MAX_PATH);
        }
        std::wstring s(mod_path);
        const size_t slash = s.find_last_of(L"\\/");
        if (slash != std::wstring::npos) {
            s.resize(slash + 1);
        } else {
            s.clear();
        }
        s += L"pc_storage\\";
        std::error_code ec;
        std::filesystem::create_directories(std::filesystem::path(s), ec);
        return s;
    }();
    return dir;
}

static std::wstring pc_saves_dir_w() {
    std::wstring root = pc_storage_dir_w();
    if (!root.empty() && root.back() != L'\\' && root.back() != L'/') root.push_back(L'\\');
    root += L"saves";
    std::error_code ec;
    std::filesystem::create_directories(std::filesystem::path(root), ec);
    return root;
}

HRESULT __stdcall save_init_sync(const PlatObject*, void*, const char*, bool, void** out) {
    if (!out) return E_INVALIDARG;
    const std::wstring saves = pc_saves_dir_w();
    auto* p = new PcSaveProvider{saves};
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        save_load_disk_locked(p->root);
    }
    *out = p;
    return S_OK;
}
HRESULT __stdcall save_init_provider_cb(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) {
        pc_async_complete_impl(d->async, S_OK, sizeof(void*));
    } else if (op == 2u && d->buffer && d->buffer_size >= sizeof(void*)) {
        const std::wstring saves = pc_saves_dir_w();
        auto* p = new PcSaveProvider{saves};
        {
            std::lock_guard<std::mutex> lk(g_save_mtx);
            save_load_disk_locked(p->root);
        }
        std::memcpy(d->buffer, &p, sizeof(p));
    }
    return S_OK;
}
HRESULT __stdcall save_init_async(const PlatObject*, void*, const char*, bool, PcAsyncBlock* blk) {
    return pc_async_begin_impl(blk, nullptr, &save_init_provider_cb, nullptr, &save_init_provider_cb);
}
HRESULT __stdcall save_init_result(const PlatObject*, PcAsyncBlock* blk, void** out) {
    return pc_async_get_result_impl(blk, &save_init_provider_cb, sizeof(void*), out, nullptr);
}
void __stdcall save_close_provider(const PlatObject*, void* p) {
    delete static_cast<PcSaveProvider*>(p);
}

static int64_t save_remaining_quota_bytes() {
    constexpr int64_t kQuota = 256LL * 1024LL * 1024LL;
    int64_t used = 0;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        for (const auto& [_, blobs] : g_save_store) {
            for (const auto& [__, data] : blobs) used += static_cast<int64_t>(data.size());
        }
    }
    return used < kQuota ? (kQuota - used) : 0LL;
}

HRESULT __stdcall save_quota_sync(const PlatObject*, void*, int64_t* out) {
    if (!out) return E_INVALIDARG;
    *out = save_remaining_quota_bytes();
    return S_OK;
}
HRESULT __stdcall save_quota_cb(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) pc_async_complete_impl(d->async, S_OK, sizeof(int64_t));
    else if (op == 2u && d->buffer && d->buffer_size >= sizeof(int64_t)) {
        const int64_t q = save_remaining_quota_bytes();
        std::memcpy(d->buffer, &q, sizeof(q));
    }
    return S_OK;
}
HRESULT __stdcall save_quota_async(const PlatObject*, void*, PcAsyncBlock* blk) {
    return pc_async_begin_impl(blk, nullptr, &save_quota_cb, nullptr, &save_quota_cb);
}
HRESULT __stdcall save_quota_result(const PlatObject*, PcAsyncBlock* blk, int64_t* out) {
    return pc_async_get_result_impl(blk, &save_quota_cb, sizeof(int64_t), out, nullptr);
}

HRESULT __stdcall save_noop_async_cb(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) {
        const HRESULT hr = static_cast<HRESULT>(reinterpret_cast<intptr_t>(d->context));
        pc_async_complete_impl(d->async, hr, 0u);
    }
    return S_OK;
}
static void save_delete_container_impl(void* prov, const char* name) {
    if (!name) return;
    std::wstring root = pc_saves_dir_w();
    if (prov) root = static_cast<const PcSaveProvider*>(prov)->root;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        const std::string k = save_key(name);
        g_save_store.erase(k);
        g_save_mtime.erase(k);
        g_save_display.erase(k);
    }
    save_delete_container_disk(root, name);
    plat_logf("[SAVE] Deleted container '%s'", name);
}
HRESULT __stdcall save_delete_sync(const PlatObject*, void* prov, const char* name) {
    if (!name) return E_INVALIDARG;
    save_delete_container_impl(prov, name);
    return S_OK;
}
HRESULT __stdcall save_delete_async(const PlatObject*, void* prov, const char* name, PcAsyncBlock* blk) {
    save_delete_container_impl(prov, name);
    return pc_async_begin_impl(blk, reinterpret_cast<void*>(static_cast<intptr_t>(S_OK)), &save_noop_async_cb, nullptr, &save_noop_async_cb);
}
HRESULT __stdcall save_delete_result(const PlatObject*, PcAsyncBlock* blk) {
    return pc_async_get_result_impl(blk, &save_noop_async_cb, 0u, nullptr, nullptr);
}

using SaveContainerCb = bool(__stdcall*)(const PcSaveContainerInfo*, void*);
using SaveBlobCb      = bool(__stdcall*)(const PcSaveBlobInfo*, void*);

HRESULT __stdcall save_container_info(const PlatObject*, void*, const char* name, void* ctx, SaveContainerCb cb) {
    if (!name || !cb) return E_INVALIDARG;
    bool found = false;
    uint32_t blob_count = 0;
    uint64_t total = 0;
    int64_t mtime = 1700000000LL;
    std::string display;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        const std::string k = save_key(name);
        auto it = g_save_store.find(k);
        if (it != g_save_store.end() && !it->second.empty()) {
            found = true;
            blob_count = static_cast<uint32_t>(it->second.size());
            for (const auto& [_, data] : it->second) total += data.size();
            auto mit = g_save_mtime.find(k);
            if (mit != g_save_mtime.end()) mtime = mit->second;
            auto dit = g_save_display.find(k);
            if (dit != g_save_display.end()) display = dit->second;
        }
    }
    if (found) {
        PcSaveContainerInfo info{name, display.empty() ? name : display.c_str(), blob_count, total, mtime, false};
        cb(&info, ctx);
    }
    return S_OK;
}
HRESULT __stdcall save_enum_containers_by_prefix(const PlatObject*, void*, const char* prefix, void* ctx, SaveContainerCb cb) {
    if (!cb) return E_INVALIDARG;
    const std::string pfx = prefix ? prefix : "";
    struct Snap { std::string name; std::string display; uint32_t count; uint64_t total; int64_t mtime; };
    std::vector<Snap> snaps;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        snaps.reserve(g_save_store.size());
        for (const auto& [cname, blobs] : g_save_store) {
            if (blobs.empty()) continue;
            if (!pfx.empty() && cname.rfind(pfx, 0) != 0) continue;
            uint64_t total = 0;
            for (const auto& [_, data] : blobs) total += data.size();
            auto mit = g_save_mtime.find(cname);
            const int64_t mt = (mit != g_save_mtime.end()) ? mit->second : 1700000000LL;
            auto dit = g_save_display.find(cname);
            const std::string disp = (dit != g_save_display.end()) ? dit->second : std::string();
            snaps.push_back(Snap{cname, disp, static_cast<uint32_t>(blobs.size()), total, mt});
        }
    }
    for (const auto& s : snaps) {
        PcSaveContainerInfo info{s.name.c_str(), s.display.empty() ? s.name.c_str() : s.display.c_str(), s.count, s.total, s.mtime, false};
        if (!cb(&info, ctx)) break;
    }
    return S_OK;
}
HRESULT __stdcall save_enum_containers(const PlatObject* self, void* prov, void* ctx, SaveContainerCb cb) {
    return save_enum_containers_by_prefix(self, prov, nullptr, ctx, cb);
}
HRESULT __stdcall save_create_container(const PlatObject*, void* prov, const char* name, void** out) {
    if (!prov || !name || !out) return E_INVALIDARG;
    auto* p = static_cast<PcSaveProvider*>(prov);
    *out = new PcSaveContainer{name, p->root};
    return S_OK;
}
void __stdcall save_close_container(const PlatObject*, void* c) {
    delete static_cast<PcSaveContainer*>(c);
}
HRESULT __stdcall save_enum_blobs(const PlatObject*, void* cptr, const char* prefix, void* ctx, SaveBlobCb cb) {
    if (!cptr || !cb) return E_INVALIDARG;
    const auto* c = static_cast<const PcSaveContainer*>(cptr);
    const std::string pfx = prefix ? prefix : "";
    std::vector<std::pair<std::string, uint32_t>> snaps;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        auto it = g_save_store.find(save_key(c->name));
        if (it != g_save_store.end()) {
            for (const auto& [bname, bdata] : it->second) {
                if (pfx.empty() || bname.rfind(pfx, 0) == 0) {
                    snaps.emplace_back(bname, static_cast<uint32_t>(bdata.size()));
                }
            }
        }
    }
    for (const auto& [bname, bsz] : snaps) {
        PcSaveBlobInfo info{bname.c_str(), bsz};
        if (!cb(&info, ctx)) break;
    }
    return S_OK;
}
HRESULT __stdcall save_enum_blobs_all(const PlatObject* self, void* cptr, void* ctx, SaveBlobCb cb) {
    return save_enum_blobs(self, cptr, nullptr, ctx, cb);
}

static HRESULT save_pack_blobs(
    const std::vector<std::pair<std::string, std::vector<uint8_t>>>& found,
    size_t buf_sz, uint8_t* out, uint32_t* count) {
    size_t needed = found.size() * sizeof(PcSaveBlob);
    for (const auto& [bn, bd] : found) needed += bn.size() + 1u + bd.size();
    if (!out || buf_sz < needed) return kHrSaveBufTooSmall;
    size_t cursor = found.size() * sizeof(PcSaveBlob);
    auto* arr = reinterpret_cast<PcSaveBlob*>(out);
    for (size_t i = 0; i < found.size(); ++i) {
        char* name_dst = reinterpret_cast<char*>(out + cursor);
        std::memcpy(name_dst, found[i].first.c_str(), found[i].first.size() + 1u);
        cursor += found[i].first.size() + 1u;
        uint8_t* data_dst = out + cursor;
        if (!found[i].second.empty()) std::memcpy(data_dst, found[i].second.data(), found[i].second.size());
        cursor += found[i].second.size();
        arr[i] = PcSaveBlob{PcSaveBlobInfo{name_dst, static_cast<uint32_t>(found[i].second.size())}, data_dst};
    }
    if (count) *count = static_cast<uint32_t>(found.size());
    return S_OK;
}

HRESULT __stdcall save_read_blobs(
    const PlatObject*, void* cptr, const char* const* names, uint32_t* count, size_t buf_sz, uint8_t* out) {
    if (!cptr || !count) return E_INVALIDARG;
    const auto* c = static_cast<const PcSaveContainer*>(cptr);
    const uint32_t want = *count;
    std::lock_guard<std::mutex> lk(g_save_mtx);
    auto cit = g_save_store.find(save_key(c->name));
    if (cit == g_save_store.end() || cit->second.empty()) return kHrSaveBlobMissing;
    std::vector<std::pair<std::string, std::vector<uint8_t>>> found;
    if (!names || want == 0u) {
        for (const auto& kv : cit->second) found.push_back(kv);
    } else {
        for (uint32_t i = 0; i < want; ++i) {
            if (!names[i]) continue;
            auto bit = cit->second.find(names[i]);
            if (bit == cit->second.end()) return kHrSaveBlobMissing;
            found.emplace_back(bit->first, bit->second);
        }
    }
    return save_pack_blobs(found, buf_sz, out, count);
}

struct PcSaveAsyncReadCtx {
    HRESULT                                                   hr = kHrSaveBlobMissing;
    std::vector<std::pair<std::string, std::vector<uint8_t>>> found;
    uint32_t                                                  out_count = 0u;
};

static std::mutex                                              g_save_read_mtx;
static std::unordered_map<const PcAsyncBlock*, PcSaveAsyncReadCtx> g_save_reads;

HRESULT __stdcall save_read_async_cb(uint32_t op, const PcAsyncProviderData* d) {
    if (op == 0u) {
        HRESULT hr = kHrSaveBlobMissing;
        size_t needed = 0u;
        {
            std::lock_guard<std::mutex> lk(g_save_read_mtx);
            auto it = g_save_reads.find(d->async);
            if (it != g_save_reads.end()) {
                hr = it->second.hr;
                if (SUCCEEDED(hr)) {
                    needed = it->second.found.size() * sizeof(PcSaveBlob);
                    for (const auto& [bn, bd] : it->second.found) needed += bn.size() + 1u + bd.size();
                } else {
                    g_save_reads.erase(it);
                }
            }
        }
        pc_async_complete_impl(d->async, hr, needed);
    } else if (op == 2u) {
        std::vector<std::pair<std::string, std::vector<uint8_t>>> found;
        HRESULT hr = kHrSaveBlobMissing;
        {
            std::lock_guard<std::mutex> lk(g_save_read_mtx);
            auto it = g_save_reads.find(d->async);
            if (it == g_save_reads.end()) return kHrSaveBlobMissing;
            hr    = it->second.hr;
            found = it->second.found;
        }
        if (FAILED(hr)) return hr;
        uint32_t cnt = 0u;
        hr = save_pack_blobs(found, d->buffer_size, static_cast<uint8_t*>(d->buffer), &cnt);
        if (SUCCEEDED(hr)) {
            std::lock_guard<std::mutex> lk(g_save_read_mtx);
            auto it = g_save_reads.find(d->async);
            if (it != g_save_reads.end()) it->second.out_count = cnt;
        }
        return hr;
    }
    return S_OK;
}

HRESULT __stdcall save_read_async(
    const PlatObject*, void* cptr, const char* const* names, uint32_t want, PcAsyncBlock* blk) {
    if (!cptr || !blk) return E_INVALIDARG;
    const auto* c = static_cast<const PcSaveContainer*>(cptr);
    PcSaveAsyncReadCtx ctx{};
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        auto cit = g_save_store.find(save_key(c->name));
        if (cit != g_save_store.end() && !cit->second.empty()) {
            bool ok = true;
            if (!names || want == 0u) {
                for (const auto& kv : cit->second) ctx.found.push_back(kv);
            } else {
                for (uint32_t i = 0; i < want; ++i) {
                    if (!names[i]) continue;
                    auto bit = cit->second.find(names[i]);
                    if (bit == cit->second.end()) { ok = false; break; }
                    ctx.found.emplace_back(bit->first, bit->second);
                }
            }
            if (ok && !ctx.found.empty()) ctx.hr = S_OK;
        }
    }
    {
        std::lock_guard<std::mutex> lk(g_save_read_mtx);
        g_save_reads[blk] = std::move(ctx);
    }
    return pc_async_begin_impl(blk, nullptr, &save_read_async_cb, nullptr, &save_read_async_cb);
}

HRESULT __stdcall save_read_result(const PlatObject*, PcAsyncBlock* blk, size_t buf_sz, uint8_t* out, uint32_t* count) {
    HRESULT hr = pc_async_get_result_impl(blk, &save_read_async_cb, buf_sz, out, nullptr);
    if (hr == static_cast<HRESULT>(0x8007007Au)) {
        hr = kHrSaveBufTooSmall;
    }
    if (hr == kHrSaveBufTooSmall) {
        if (count) *count = 0u;
        return hr; // Keep result stored for retry with a larger buffer!
    }
    uint32_t out_cnt = 0u;
    {
        std::lock_guard<std::mutex> lk(g_save_read_mtx);
        auto it = g_save_reads.find(blk);
        if (it != g_save_reads.end()) {
            out_cnt = it->second.out_count;
            g_save_reads.erase(it);
        }
    }
    if (count) *count = SUCCEEDED(hr) ? out_cnt : 0u;
    return hr;
}
HRESULT __stdcall save_create_update(const PlatObject*, void* cptr, const char* display_name, void** out) {
    if (!cptr || !out) return E_INVALIDARG;
    const auto* c = static_cast<const PcSaveContainer*>(cptr);
    auto* u = new PcSaveUpdate{c->name, c->dir, display_name != nullptr, display_name ? std::string(display_name) : std::string(), {}, {}};
    *out = u;
    return S_OK;
}
void __stdcall save_close_update(const PlatObject*, void* u) {
    delete static_cast<PcSaveUpdate*>(u);
}
HRESULT __stdcall save_write_blob(const PlatObject*, void* uptr, const char* name, const uint8_t* data, size_t sz) {
    if (!uptr || !name) return E_INVALIDARG;
    auto* u = static_cast<PcSaveUpdate*>(uptr);
    std::vector<uint8_t> bytes;
    if (data && sz > 0) bytes.assign(data, data + sz);
    u->writes.emplace_back(name, std::move(bytes));
    return S_OK;
}
HRESULT __stdcall save_delete_blob(const PlatObject*, void* uptr, const char* name) {
    if (!uptr || !name) return E_INVALIDARG;
    static_cast<PcSaveUpdate*>(uptr)->deletes.emplace_back(name);
    return S_OK;
}
static HRESULT save_commit_update_impl(PcSaveUpdate* u) {
    if (!u) return E_INVALIDARG;
    size_t total_bytes = 0;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        const std::string k = save_key(u->name);
        auto& cont = g_save_store[k];
        for (const auto& d : u->deletes) cont.erase(d);
        for (const auto& [bn, bd] : u->writes) {
            total_bytes += bd.size();
            cont[bn] = bd;
        }
        g_save_mtime[k] = static_cast<int64_t>(std::time(nullptr));
        if (u->has_display) {
            g_save_display[k] = u->display;
        }
    }
    bool all_ok = true;
    for (const auto& d : u->deletes) save_delete_blob_disk(u->dir, u->name, d);
    for (const auto& [bn, bd] : u->writes) {
        if (!save_write_blob_disk(u->dir, u->name, bn, bd)) {
            all_ok = false;
        }
    }
    if (u->has_display && !u->display.empty()) {
        save_write_display_disk(u->dir, u->name, u->display);
    }
    plat_logf("[SAVE] Submit container='%s' writes=%zu deletes=%zu bytes=%zu disk=%s",
              u->name.c_str(), u->writes.size(), u->deletes.size(), total_bytes, all_ok ? "OK" : "FAILED");
    return all_ok ? S_OK : kHrSaveNoAccess;
}
HRESULT __stdcall save_submit_sync(const PlatObject*, void* uptr) {
    return save_commit_update_impl(static_cast<PcSaveUpdate*>(uptr));
}
HRESULT __stdcall save_submit_async(const PlatObject*, void* uptr, PcAsyncBlock* blk) {
    const HRESULT hr = save_commit_update_impl(static_cast<PcSaveUpdate*>(uptr));
    return pc_async_begin_impl(blk, reinterpret_cast<void*>(static_cast<intptr_t>(hr)), &save_noop_async_cb, nullptr, &save_noop_async_cb);
}
HRESULT __stdcall save_submit_result(const PlatObject*, PcAsyncBlock* blk) {
    return pc_async_get_result_impl(blk, &save_noop_async_cb, 0u, nullptr, nullptr);
}

const void* const kSaveVtable[30] = {
    reinterpret_cast<const void*>(&plat_missing<0>),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&plat_addref_release),
    reinterpret_cast<const void*>(&save_init_sync),                // 0x18
    reinterpret_cast<const void*>(&save_init_async),               // 0x20
    reinterpret_cast<const void*>(&save_init_result),              // 0x28
    reinterpret_cast<const void*>(&save_close_provider),           // 0x30
    reinterpret_cast<const void*>(&save_quota_sync),               // 0x38
    reinterpret_cast<const void*>(&save_quota_async),              // 0x40
    reinterpret_cast<const void*>(&save_quota_result),             // 0x48
    reinterpret_cast<const void*>(&save_delete_sync),              // 0x50
    reinterpret_cast<const void*>(&save_delete_async),             // 0x58
    reinterpret_cast<const void*>(&save_delete_result),            // 0x60
    reinterpret_cast<const void*>(&save_container_info),           // 0x68
    reinterpret_cast<const void*>(&save_enum_containers),          // 0x70
    reinterpret_cast<const void*>(&save_enum_containers_by_prefix),// 0x78
    reinterpret_cast<const void*>(&save_create_container),         // 0x80
    reinterpret_cast<const void*>(&save_close_container),          // 0x88
    reinterpret_cast<const void*>(&save_enum_blobs_all),           // 0x90
    reinterpret_cast<const void*>(&save_enum_blobs),               // 0x98
    reinterpret_cast<const void*>(&save_read_blobs),               // 0xA0
    reinterpret_cast<const void*>(&save_read_async),               // 0xA8
    reinterpret_cast<const void*>(&save_read_result),              // 0xB0
    reinterpret_cast<const void*>(&save_create_update),            // 0xB8
    reinterpret_cast<const void*>(&save_close_update),             // 0xC0
    reinterpret_cast<const void*>(&save_write_blob),               // 0xC8
    reinterpret_cast<const void*>(&save_delete_blob),              // 0xD0
    reinterpret_cast<const void*>(&save_submit_sync),              // 0xD8
    reinterpret_cast<const void*>(&save_submit_async),             // 0xE0
    reinterpret_cast<const void*>(&save_submit_result),            // 0xE8
};
const PlatObject kSaveObj{kSaveVtable, "gamesave"};

HRESULT pc_platform_query_api(const GUID* provider, const GUID* iid, void** out_obj) {
    if (!provider || !iid) return kHrNotSupported;

    struct AreaEntry {
        GUID              prov;
        GUID              id;
        const PlatObject* obj;
    };
    static const AreaEntry kTable[] = {
        {kGuidAsync,     kGuidAsync,      &kAsyncObj},
        {kGuidSysProv,   kGuidSysIid,     &kSysObj},
        {kGuidSysProv,   kGuidSysIid2026, &kSysObj},
        {kGuidAnalytics, kGuidAnalytics,  &kAnalyticsObj},
        {kGuidTitleProv, kGuidTitleIid,   &kTitleObj},
        {kGuidFeatures,  kGuidFeatures,   &kFeaturesObj},
        {kGuidInvites,   kGuidInvites,    &kInvitesObj},
        {kGuidEvents,    kGuidEvents,     &kEventsObj},
        {kGuidUserProv,    kGuidUserIid,     &kUserObj},
        {kGuidUserProv,    kGuidUserProv,    &kUserObj},
        {kGuidUserProv,    kGuidGamertagIid, &kGamertagObj},
        {kGuidNetProv,     kGuidNetProv,     &kNetObj},
        {kGuidNetProv,     kGuidNetIid2026,  &kNetObj},
        {kGuidStorageProv, kGuidStorageIid1, &kStorageObj},
        {kGuidStorageProv, kGuidStorageIid2, &kStorageObj},
        {kGuidPkgProv,     kGuidPkgIid2026,  &kPkgObj},
        {kGuidHdrProv,     kGuidHdrIid,      &kHdrObj},
        {kGuidShell,       kGuidShell,       &kShellObj},
        {kGuidSpeechProv,  kGuidSpeechIid,   &kSpeechObj},
        {kGuidSaveProv,    kGuidSaveProv,    &kSaveObj},
        {kGuidSaveProv,    kGuidSaveIid2026, &kSaveObj},
    };

    static std::atomic<uint32_t> logged_mask{0u};
    for (size_t idx = 0; idx < (sizeof(kTable) / sizeof(kTable[0])); ++idx) {
        const auto& e = kTable[idx];
        if (guid_eq(*provider, e.prov) && guid_eq(*iid, e.id)) {
            if (out_obj) *out_obj = const_cast<PlatObject*>(e.obj);
            const uint32_t bit = (idx < 31u) ? (1u << idx) : 0u;
            if ((logged_mask.fetch_or(bit, std::memory_order_relaxed) & bit) == 0u) {
                plat_logf("[PLAT] QueryApiImpl(%s) -> %s OK", guid_str(*provider).c_str(), e.obj->area);
            }
            return S_OK;
        }
    }
    plat_logf("[PLAT] QueryApiImpl UNIMPLEMENTED prov=%s iid=%s",
              guid_str(*provider).c_str(), guid_str(*iid).c_str());
    return kHrNotSupported;
}

void pc_platform_error_report(HRESULT hr, const char* message) {
    plat_logf("[PLAT] XErrorReport(hr=0x%08lX, msg=\"%s\")", static_cast<unsigned long>(hr), message ? message : "");
}

HRESULT pc_platform_create_gameinput(void** out_obj) {
    if (!out_obj) return E_POINTER;
    *out_obj = const_cast<PlatObject*>(&kGameInputObj);
    plat_logf("[PLAT] GameInputCreate -> native PC COM IGameInput hub (%p)", *out_obj);
    return S_OK;
}

std::wstring pc_platform_translate_path_w(const wchar_t* path) {
    if (!path || !path[0]) return {};
    std::wstring s(path);
    // Strip extended-length prefix \\?\ if present
    if (s.rfind(L"\\\\?\\", 0) == 0) {
        s.erase(0, 4);
    }
    if (s.size() >= 2 && s[1] == L':') {
        const wchar_t drive = static_cast<wchar_t>(towupper(s[0]));
        const std::wstring rest = (s.size() >= 3 && (s[2] == L'\\' || s[2] == L'/')) ? s.substr(3) : s.substr(2);
        if (drive == L'G') {
            // Game package drive -> strictly read-only retail root (YS_GAME_DIR or current working directory)
            wchar_t root_buf[MAX_PATH] = {};
            DWORD n = GetEnvironmentVariableW(L"YS_GAME_DIR", root_buf, MAX_PATH);
            if (n == 0 || n >= MAX_PATH) {
                n = GetCurrentDirectoryW(MAX_PATH, root_buf);
            }
            std::wstring root = (n > 0 && n < MAX_PATH) ? std::wstring(root_buf, n) : std::wstring(L".");
            if (!root.empty() && root.back() != L'\\') root.push_back(L'\\');
            return root + rest;
        }
        if (drive == L'T' || drive == L'S' || drive == L'X') {
            // Temporary / scratch / persistent local storage -> portable writable folder beside yellowstone_pc.dll
            std::wstring root = pc_storage_dir_w();
            if (!root.empty() && root.back() != L'\\') root.push_back(L'\\');
            CreateDirectoryW(root.c_str(), nullptr);
            return root + rest;
        }
    }
    return s;
}

void pc_platform_set_pause_menu_poller(PcPauseMenuPollFn fn) {
    g_pause_menu_poll_fn.store(fn, std::memory_order_release);
}

} // namespace yellowstone::pc

extern "C" void pc_platform_set_mouse_sens(uint32_t sens_x100) {
    const uint32_t clamped = std::clamp(sens_x100, 10u, 1000u);
    yellowstone::pc::g_mouse_sens_x100.store(clamped, std::memory_order_relaxed);
    yellowstone::pc::plat_logf("[INPUT] Live mouse sensitivity updated to %.2fx", static_cast<double>(clamped) * 0.01);
}

extern "C" uint32_t pc_platform_flush_saves(void) {
    using namespace yellowstone::pc;
    const std::wstring saves_root  = pc_saves_dir_w();
    const std::wstring backup_root = pc_storage_dir_w() + L"\\saves_backup\\latest";
    uint32_t flushed = 0u;
    {
        std::lock_guard<std::mutex> lk(g_save_mtx);
        save_load_disk_locked(saves_root);
        for (const auto& [cname, blobs] : g_save_store) {
            for (const auto& [bname, data] : blobs) {
                save_write_blob_disk(saves_root, cname, bname, data);
                save_write_blob_disk(backup_root, cname, bname, data);
                ++flushed;
            }
        }
    }
    plat_logf("[SAVE] Flushed %u save blob(s) to disk + backup snapshot before restart", flushed);
    return flushed;
}

#endif // _WIN32
