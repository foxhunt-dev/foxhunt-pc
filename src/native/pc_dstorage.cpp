#include "yellowstone_pc_platform.h"

#ifdef _WIN32

#include <algorithm>
#include <array>
#include <atomic>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <deque>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace yellowstone::pc {

namespace {

constexpr GUID kGuidDStorageFactory = {
    0x62959d11, 0xd45f, 0x4884, {0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae}
};
constexpr HRESULT kHrDsPending     = static_cast<HRESULT>(0x8000000Au);
constexpr HRESULT kHrDsInvalidData = static_cast<HRESULT>(0x8007000Du);

constexpr uint64_t kOptZlib       = 1ULL;
constexpr uint64_t kOptBcpackMask = 0xFULL << 1;
constexpr uint64_t kOptPageDest   = 1ULL << 21;
constexpr uint64_t kOptMemSource  = 1ULL << 22;

std::atomic<PcDsWriteNotifyFn> g_ds_write_begin{nullptr};
std::atomic<PcDsWriteNotifyFn> g_ds_write_end{nullptr};
std::atomic<PcDsBcpackFn>      g_ds_bcpack_fn{nullptr};
std::atomic<PcDsZlibFn>        g_ds_zlib_fn{nullptr};
std::atomic<PcDsMipsDestFn>    g_ds_mips_dest{nullptr};
std::atomic<PcDsMipsLandedFn>  g_ds_mips_landed{nullptr};

void pin_dstorage_worker_to_bg_cores() {
    const uint64_t bg = pc_platform_bg_core_mask();
    if (bg != 0u) {
        SetThreadAffinityMask(GetCurrentThread(), static_cast<DWORD_PTR>(bg));
    }
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
}

// Active DirectStorage destination ranges (enqueued or executing) so `foxhunt_gpu::pager`
// never recycles or decommits an arena block while a storage read is still targeting it.
struct DsInFlightRange {
    uint64_t  id = 0;
    uintptr_t start = 0;
    uintptr_t end = 0;
};
std::mutex                   g_inflight_mtx;
std::vector<DsInFlightRange> g_inflight_ranges;
std::atomic<uint64_t>        g_inflight_next_id{1};

uint64_t inflight_add(void* dst, uint32_t dst_size) {
    if (!dst || dst_size == 0u) return 0u;
    const uintptr_t s = reinterpret_cast<uintptr_t>(dst);
    const uintptr_t e = s + static_cast<uintptr_t>(dst_size);
    const uint64_t id = g_inflight_next_id.fetch_add(1u, std::memory_order_relaxed);
    std::lock_guard<std::mutex> lk(g_inflight_mtx);
    g_inflight_ranges.push_back(DsInFlightRange{id, s, e});
    return id;
}

void inflight_remove(uint64_t id) {
    if (id == 0u) return;
    std::lock_guard<std::mutex> lk(g_inflight_mtx);
    for (size_t i = 0; i < g_inflight_ranges.size(); ++i) {
        if (g_inflight_ranges[i].id == id) {
            g_inflight_ranges[i] = g_inflight_ranges.back();
            g_inflight_ranges.pop_back();
            return;
        }
    }
}

// ===========================================================================
// Cleanroom RFC 1950 / RFC 1951 Zlib + DEFLATE Inflater (Zero Dependencies)
// ===========================================================================

struct InflateBitReader {
    const uint8_t* data = nullptr;
    size_t         len = 0;
    size_t         pos = 0;
    uint64_t       bitbuf = 0;
    uint32_t       bitcnt = 0;

    void refill(uint32_t need) {
        while (bitcnt < need && pos < len) {
            bitbuf |= static_cast<uint64_t>(data[pos++]) << bitcnt;
            bitcnt += 8u;
        }
    }
    bool read_bits(uint32_t n, uint32_t& out) {
        if (n == 0u) { out = 0u; return true; }
        refill(n);
        if (bitcnt < n) return false;
        out = static_cast<uint32_t>(bitbuf & ((1ULL << n) - 1ULL));
        bitbuf >>= n;
        bitcnt -= n;
        return true;
    }
    void align_byte() {
        const uint32_t drop = bitcnt & 7u;
        bitbuf >>= drop;
        bitcnt -= drop;
    }
    bool read_bytes(uint8_t* dst, size_t n) {
        align_byte();
        size_t i = 0;
        while (i < n && bitcnt >= 8u) {
            dst[i++] = static_cast<uint8_t>(bitbuf & 0xFFu);
            bitbuf >>= 8u;
            bitcnt -= 8u;
        }
        const size_t rem = n - i;
        if (pos + rem > len) return false;
        if (rem > 0) {
            std::memcpy(dst + i, data + pos, rem);
            pos += rem;
        }
        return true;
    }
};

struct HuffTable {
    static constexpr uint32_t kMaxBits = 15u;
    uint16_t count[kMaxBits + 1] = {};
    uint16_t symbol[320] = {};

    bool build(const uint8_t* lengths, uint32_t nsyms) {
        std::memset(count, 0, sizeof(count));
        for (uint32_t i = 0; i < nsyms; ++i) {
            if (lengths[i] > kMaxBits) return false;
            count[lengths[i]]++;
        }
        count[0] = 0;
        uint16_t offs[kMaxBits + 1] = {};
        uint32_t sum = 0;
        for (uint32_t bits = 1; bits <= kMaxBits; ++bits) {
            offs[bits] = static_cast<uint16_t>(sum);
            sum += count[bits];
        }
        if (sum > std::size(symbol)) return false;
        for (uint32_t i = 0; i < nsyms; ++i) {
            const uint8_t len = lengths[i];
            if (len != 0u) {
                symbol[offs[len]++] = static_cast<uint16_t>(i);
            }
        }
        return true;
    }

    bool decode(InflateBitReader& br, uint32_t& out_sym) const {
        int32_t code = 0;
        int32_t first = 0;
        int32_t index = 0;
        for (uint32_t len = 1; len <= kMaxBits; ++len) {
            uint32_t bit = 0;
            if (!br.read_bits(1u, bit)) return false;
            code |= static_cast<int32_t>(bit);
            const int32_t cnt = count[len];
            if (code - cnt < first) {
                out_sym = symbol[index + (code - first)];
                return true;
            }
            index += cnt;
            first = (first + cnt) << 1;
            code <<= 1;
        }
        return false;
    }
};

bool inflate_deflate_stream(
    const uint8_t* src, size_t src_len, uint8_t* dst, size_t dst_cap, size_t& out_written, int& err_code) {
    static constexpr uint16_t kLenBase[29] = {
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
        35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258
    };
    static constexpr uint8_t kLenExtra[29] = {
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
        3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0
    };
    static constexpr uint16_t kDistBase[30] = {
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193,
        257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577
    };
    static constexpr uint8_t kDistExtra[30] = {
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
        7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13
    };
    static constexpr uint8_t kCodeOrder[19] = {
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15
    };

    InflateBitReader br{src, src_len, 0, 0, 0};
    out_written = 0;
    err_code = 0;

    uint32_t bfinal = 0;
    do {
        uint32_t btype = 0;
        if (!br.read_bits(1u, bfinal) || !br.read_bits(2u, btype)) { err_code = 1; return false; }

        if (btype == 0u) {
            uint8_t hdr[4] = {};
            if (!br.read_bytes(hdr, 4u)) { err_code = 2; return false; }
            const uint16_t len  = static_cast<uint16_t>(hdr[0] | (hdr[1] << 8));
            const uint16_t nlen = static_cast<uint16_t>(hdr[2] | (hdr[3] << 8));
            if (static_cast<uint16_t>(len ^ 0xFFFFu) != nlen) { err_code = 3; return false; }
            if (out_written + len > dst_cap) { err_code = 4; return false; }
            if (!br.read_bytes(dst + out_written, len)) { err_code = 5; return false; }
            out_written += len;
        } else if (btype == 1u || btype == 2u) {
            HuffTable litlen{}, dist{};
            if (btype == 1u) {
                uint8_t ll[288];
                for (uint32_t i = 0; i <= 143; ++i) ll[i] = 8u;
                for (uint32_t i = 144; i <= 255; ++i) ll[i] = 9u;
                for (uint32_t i = 256; i <= 279; ++i) ll[i] = 7u;
                for (uint32_t i = 280; i <= 287; ++i) ll[i] = 8u;
                uint8_t dl[32];
                std::memset(dl, 5u, sizeof(dl));
                if (!litlen.build(ll, 288u) || !dist.build(dl, 32u)) { err_code = 6; return false; }
            } else {
                uint32_t hlit = 0, hdist = 0, hclen = 0;
                if (!br.read_bits(5u, hlit) || !br.read_bits(5u, hdist) || !br.read_bits(4u, hclen)) {
                    err_code = 7; return false;
                }
                hlit += 257u;
                hdist += 1u;
                hclen += 4u;
                if (hlit > 288u || hdist > 32u) { err_code = 8; return false; }

                uint8_t clen[19] = {};
                for (uint32_t i = 0; i < hclen; ++i) {
                    uint32_t v = 0;
                    if (!br.read_bits(3u, v)) { err_code = 9; return false; }
                    clen[kCodeOrder[i]] = static_cast<uint8_t>(v);
                }
                HuffTable code_tbl{};
                if (!code_tbl.build(clen, 19u)) { err_code = 10; return false; }

                uint8_t lengths[320] = {};
                const uint32_t total = hlit + hdist;
                uint32_t idx = 0;
                while (idx < total) {
                    uint32_t sym = 0;
                    if (!code_tbl.decode(br, sym)) { err_code = 11; return false; }
                    if (sym < 16u) {
                        lengths[idx++] = static_cast<uint8_t>(sym);
                    } else if (sym == 16u) {
                        uint32_t rep = 0;
                        if (idx == 0u || !br.read_bits(2u, rep)) { err_code = 12; return false; }
                        rep += 3u;
                        const uint8_t prev = lengths[idx - 1u];
                        if (idx + rep > total) { err_code = 13; return false; }
                        while (rep--) lengths[idx++] = prev;
                    } else if (sym == 17u) {
                        uint32_t rep = 0;
                        if (!br.read_bits(3u, rep)) { err_code = 14; return false; }
                        rep += 3u;
                        if (idx + rep > total) { err_code = 15; return false; }
                        while (rep--) lengths[idx++] = 0u;
                    } else if (sym == 18u) {
                        uint32_t rep = 0;
                        if (!br.read_bits(7u, rep)) { err_code = 16; return false; }
                        rep += 11u;
                        if (idx + rep > total) { err_code = 17; return false; }
                        while (rep--) lengths[idx++] = 0u;
                    } else {
                        err_code = 18; return false;
                    }
                }
                if (!litlen.build(lengths, hlit) || !dist.build(lengths + hlit, hdist)) { err_code = 19; return false; }
            }

            for (;;) {
                uint32_t sym = 0;
                if (!litlen.decode(br, sym)) { err_code = 20; return false; }
                if (sym < 256u) {
                    if (out_written >= dst_cap) { err_code = 21; return false; }
                    dst[out_written++] = static_cast<uint8_t>(sym);
                } else if (sym == 256u) {
                    break;
                } else {
                    const uint32_t li = sym - 257u;
                    if (li >= 29u) { err_code = 22; return false; }
                    uint32_t extra = 0;
                    if (!br.read_bits(kLenExtra[li], extra)) { err_code = 23; return false; }
                    const size_t match_len = static_cast<size_t>(kLenBase[li] + extra);

                    uint32_t dsym = 0;
                    if (!dist.decode(br, dsym) || dsym >= 30u) { err_code = 24; return false; }
                    uint32_t dextra = 0;
                    if (!br.read_bits(kDistExtra[dsym], dextra)) { err_code = 25; return false; }
                    const size_t match_dist = static_cast<size_t>(kDistBase[dsym] + dextra);
                    if (match_dist == 0u || match_dist > out_written || out_written + match_len > dst_cap) {
                        err_code = 26; return false;
                    }
                    for (size_t k = 0; k < match_len; ++k) {
                        dst[out_written] = dst[out_written - match_dist];
                        ++out_written;
                    }
                }
            }
        } else {
            err_code = 27; return false;
        }
    } while (!bfinal);
    return true;
}

bool inflate_zlib(const uint8_t* src, size_t src_len, uint8_t* dst, size_t dst_cap, size_t& out_written, int& err_code) {
    if (!src || !dst || src_len < 2u) { err_code = -1; return false; }
    // Fast path: 30-50x faster AVX2 SIMD `zlib-rs` inflater registered by `yellowstone_gpu_bridge`.
    if (const PcDsZlibFn fn_zlib = g_ds_zlib_fn.load(std::memory_order_acquire)) {
        size_t written = 0;
        if (fn_zlib(src, src_len, dst, dst_cap, &written) != 0) {
            out_written = written;
            err_code = 0;
            return true;
        }
    }
    // Fallback cleanroom scalar inflater (used in standalone unit tests without Rust bridge).
    // RFC 1950 zlib header check: CM == 8 (deflate) and (CMF*256 + FLG) % 31 == 0.
    const uint8_t cmf = src[0];
    const uint8_t flg = src[1];
    if ((cmf & 0x0Fu) == 8u && (((static_cast<uint32_t>(cmf) << 8) | flg) % 31u) == 0u) {
        size_t hdr = 2u;
        if ((flg & 0x20u) != 0u) hdr += 4u; // FDICT
        if (src_len > hdr) {
            return inflate_deflate_stream(src + hdr, src_len - hdr, dst, dst_cap, out_written, err_code);
        }
    }
    // Fallback: raw DEFLATE stream without 2-byte zlib wrapper.
    return inflate_deflate_stream(src, src_len, dst, dst_cap, out_written, err_code);
}

// ===========================================================================
// COM-Style DirectStorage Objects
// ===========================================================================

struct DsObject {
    const void* const* vtable;
    const char*        name;
};

ULONG __stdcall ds_static_addref_release(const DsObject*) { return 1u; }

template <size_t Slot>
HRESULT __stdcall ds_missing(const DsObject* self) {
    static std::atomic<uint32_t> once{0};
    if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
        char msg[128];
        std::snprintf(msg, sizeof(msg), "[DStorage] Unimplemented %s slot 0x%zX",
                      (self && self->name) ? self->name : "obj", Slot * 8u);
        pc_platform_error_report(E_NOTIMPL, msg);
    }
    return E_NOTIMPL;
}

template <typename T>
struct DsInstance {
    DsObject              base;
    std::atomic<uint32_t> refs{1};
    T                     state;
};

template <typename T>
ULONG __stdcall ds_addref(DsInstance<T>* self) {
    return self ? (self->refs.fetch_add(1, std::memory_order_relaxed) + 1u) : 0u;
}

template <typename T>
ULONG __stdcall ds_release(DsInstance<T>* self) {
    if (!self) return 0u;
    const uint32_t left = self->refs.fetch_sub(1, std::memory_order_acq_rel) - 1u;
    if (left == 0u) {
        delete self;
    }
    return left;
}

// ---------------------------------------------------------------------------
// File Object
// ---------------------------------------------------------------------------
struct DsFileState {
    HANDLE file = INVALID_HANDLE_VALUE;
    std::wstring path;
    ~DsFileState() {
        if (file != INVALID_HANDLE_VALUE) {
            CloseHandle(file);
            file = INVALID_HANDLE_VALUE;
        }
    }
};
using DsFileObj = DsInstance<DsFileState>;

HRESULT __stdcall ds_file_get_info(DsFileObj* self, BY_HANDLE_FILE_INFORMATION* info) {
    if (!self || !info || self->state.file == INVALID_HANDLE_VALUE) return E_INVALIDARG;
    return GetFileInformationByHandle(self->state.file, info) ? S_OK : HRESULT_FROM_WIN32(GetLastError());
}

void __stdcall ds_file_close(DsFileObj* self) {
    if (self && self->state.file != INVALID_HANDLE_VALUE) {
        CloseHandle(self->state.file);
        self->state.file = INVALID_HANDLE_VALUE;
    }
}

const void* const kDsFileVtable[8] = {
    reinterpret_cast<const void*>(&ds_missing<0>),
    reinterpret_cast<const void*>(&ds_addref<DsFileState>),
    reinterpret_cast<const void*>(&ds_release<DsFileState>),
    reinterpret_cast<const void*>(&ds_file_close),     // 0x18 Close
    reinterpret_cast<const void*>(&ds_file_get_info),  // 0x20 GetFileInformation
    reinterpret_cast<const void*>(&ds_missing<5>),
    reinterpret_cast<const void*>(&ds_missing<6>),
    reinterpret_cast<const void*>(&ds_missing<7>),
};

// ---------------------------------------------------------------------------
// Status Array Object
// ---------------------------------------------------------------------------
struct DsStatusState {
    std::vector<std::atomic<HRESULT>> entries;
    explicit DsStatusState(uint32_t cap) : entries(cap) {
        for (auto& e : entries) e.store(S_OK, std::memory_order_relaxed);
    }
};
using DsStatusObj = DsInstance<DsStatusState>;

HRESULT __stdcall ds_status_result(DsStatusObj* self, uint32_t index) {
    if (!self || index >= self->state.entries.size()) return E_INVALIDARG;
    return self->state.entries[index].load(std::memory_order_acquire);
}

bool __stdcall ds_status_is_complete(DsStatusObj* self, uint32_t index) {
    return ds_status_result(self, index) != kHrDsPending;
}

const void* const kDsStatusVtable[5] = {
    reinterpret_cast<const void*>(&ds_missing<0>),
    reinterpret_cast<const void*>(&ds_addref<DsStatusState>),
    reinterpret_cast<const void*>(&ds_release<DsStatusState>),
    reinterpret_cast<const void*>(&ds_status_is_complete), // 0x18
    reinterpret_cast<const void*>(&ds_status_result),      // 0x20
};

// ---------------------------------------------------------------------------
// Queue Object & FIFO Worker Thread with Win32 Overlapped I/O + Zlib Inflate
// ---------------------------------------------------------------------------
struct DsRequest {
    uint64_t    options;
    void*       destination;
    uint64_t    page_offset;
    uint32_t    destination_size;
    const void* source;
    uint64_t    offset;
    uint32_t    source_size;
    uint32_t    intermediate_size;
    uint64_t    tag;
    const char* name;
};
static_assert(sizeof(DsRequest) == 0x48);

struct DsQueueCmd {
    bool         is_status = false;
    DsRequest    req{};
    uint64_t     inflight_id = 0;
    void*        mips_token = nullptr;
    DsStatusObj* status_arr = nullptr;
    uint32_t     status_idx = 0;
};

HRESULT read_source_bytes(const DsRequest& req, uint8_t* dst, size_t len) {
    if (len == 0u) return S_OK;
    if ((req.options & kOptMemSource) != 0u) {
        if (!req.source) return E_INVALIDARG;
        std::memcpy(dst, req.source, len);
        return S_OK;
    }
    auto* fobj = reinterpret_cast<DsFileObj*>(const_cast<void*>(req.source));
    if (!fobj || fobj->state.file == INVALID_HANDLE_VALUE) {
        return E_INVALIDARG;
    }
    struct ThreadEvent {
        HANDLE h = nullptr;
        ThreadEvent() { h = CreateEventW(nullptr, TRUE, FALSE, nullptr); }
        ~ThreadEvent() { if (h) CloseHandle(h); }
    };
    thread_local ThreadEvent tls_ev;
    if (!tls_ev.h) return HRESULT_FROM_WIN32(GetLastError());

    uint64_t cur_off = req.offset;
    size_t remaining = len;
    uint8_t* out = dst;
    while (remaining > 0u) {
        ResetEvent(tls_ev.h);
        OVERLAPPED ov{};
        ov.Offset = static_cast<DWORD>(cur_off & 0xFFFFFFFFULL);
        ov.OffsetHigh = static_cast<DWORD>((cur_off >> 32) & 0xFFFFFFFFULL);
        ov.hEvent = tls_ev.h;
        const DWORD chunk = (remaining > 0x40000000u) ? 0x40000000u : static_cast<DWORD>(remaining);
        DWORD got = 0;
        const BOOL ok = ReadFile(fobj->state.file, out, chunk, &got, &ov);
        if (!ok) {
            const DWORD err = GetLastError();
            if (err == ERROR_IO_PENDING) {
                if (!GetOverlappedResult(fobj->state.file, &ov, &got, TRUE)) {
                    const DWORD ov_err = GetLastError();
                    if (ov_err == ERROR_HANDLE_EOF) break;
                    return HRESULT_FROM_WIN32(ov_err);
                }
            } else if (err == ERROR_HANDLE_EOF) {
                break;
            } else {
                return HRESULT_FROM_WIN32(err);
            }
        }
        if (got == 0u) break;
        out += got;
        cur_off += got;
        remaining -= got;
    }
    return S_OK;
}

HRESULT execute_ds_read(const DsRequest& req, void* mips_token) {
    if (reinterpret_cast<uintptr_t>(mips_token) == 1u) {
        return E_INVALIDARG;
    }
    if ((req.options & kOptPageDest) != 0u) {
        static std::atomic<uint32_t> once{0};
        if (once.fetch_add(1, std::memory_order_relaxed) < 2u) {
            pc_platform_error_report(E_NOTIMPL, "[DStorage] PAGE_DESTINATION request not supported");
        }
        return E_NOTIMPL;
    }
    if (!req.destination || !req.source) {
        return E_INVALIDARG;
    }
    const bool use_zlib = (req.options & kOptZlib) != 0u;
    const uint32_t bc_fmt = static_cast<uint32_t>((req.options & kOptBcpackMask) >> 1);
    const auto dst_addr = reinterpret_cast<uintptr_t>(req.destination);
    const bool announce = (mips_token == nullptr);
    const PcDsWriteNotifyFn fn_beg = announce ? g_ds_write_begin.load(std::memory_order_acquire) : nullptr;
    const PcDsWriteNotifyFn fn_end = announce ? g_ds_write_end.load(std::memory_order_acquire) : nullptr;

    if (!use_zlib && bc_fmt == 0u) {
        const size_t copy_len = (req.source_size > 0u && req.source_size <= req.destination_size)
            ? req.source_size
            : req.destination_size;
        if (fn_beg) fn_beg(dst_addr, copy_len);
        const HRESULT hr = read_source_bytes(req, static_cast<uint8_t*>(req.destination), copy_len);
        if (fn_end) fn_end(dst_addr, copy_len);
        return hr;
    }

    // Read compressed source into reusable per-worker TLS staging buffer
    // (eliminates per-read multi-MB VirtualAlloc/memset overhead during high-speed driving).
    constexpr size_t kTlsScratchCap = 16u * 1024u * 1024u;
    thread_local std::vector<uint8_t> tls_compressed;
    thread_local std::vector<uint8_t> tls_intermediate;
    struct ScratchTrim {
        std::vector<uint8_t>& v;
        ~ScratchTrim() {
            if (v.capacity() > kTlsScratchCap) {
                std::vector<uint8_t>().swap(v);
            }
        }
    };
    tls_compressed.resize(req.source_size);
    ScratchTrim trim_comp{tls_compressed};
    const HRESULT rhr = read_source_bytes(req, tls_compressed.data(), tls_compressed.size());
    if (FAILED(rhr)) return rhr;

    if (bc_fmt == 0u) {
        // Pure Zlib inflate directly into req.destination!
        if (fn_beg) fn_beg(dst_addr, req.destination_size);
        size_t written = 0;
        int err_code = 0;
        const bool ok = inflate_zlib(
            tls_compressed.data(), tls_compressed.size(),
            static_cast<uint8_t*>(req.destination), req.destination_size, written, err_code);
        if (fn_end) fn_end(dst_addr, req.destination_size);
        if (!ok) {
            static std::atomic<uint32_t> err_cnt{0};
            if (err_cnt.fetch_add(1, std::memory_order_relaxed) < 6u) {
                const uint8_t b0 = tls_compressed.size() > 0 ? tls_compressed[0] : 0;
                const uint8_t b1 = tls_compressed.size() > 1 ? tls_compressed[1] : 0;
                const uint8_t b2 = tls_compressed.size() > 2 ? tls_compressed[2] : 0;
                const uint8_t b3 = tls_compressed.size() > 3 ? tls_compressed[3] : 0;
                char msg[200];
                std::snprintf(msg, sizeof(msg),
                              "[DStorage] zlib inflate err=%d (hdr=%02X %02X %02X %02X src=%u dst=%u wrote=%zu off=0x%llX)",
                              err_code, b0, b1, b2, b3, req.source_size, req.destination_size, written,
                              static_cast<unsigned long long>(req.offset));
                pc_platform_error_report(kHrDsInvalidData, msg);
            }
            return kHrDsInvalidData;
        }
        return S_OK;
    }

    // BCPack (optionally preceded by Zlib): decode via native BCPack rANS decoder!
    const uint8_t* bc_src = tls_compressed.data();
    size_t bc_src_len = tls_compressed.size();
    ScratchTrim trim_inter{tls_intermediate};
    if (use_zlib) {
        const size_t inter_sz = req.intermediate_size ? req.intermediate_size : req.destination_size;
        tls_intermediate.resize(inter_sz);
        size_t written = 0;
        int err_code = 0;
        if (!inflate_zlib(tls_compressed.data(), tls_compressed.size(), tls_intermediate.data(), tls_intermediate.size(), written, err_code)) {
            return kHrDsInvalidData;
        }
        bc_src = tls_intermediate.data();
        bc_src_len = written;
    }

    if (fn_beg) fn_beg(dst_addr, req.destination_size);
    const PcDsBcpackFn fn_bc = g_ds_bcpack_fn.load(std::memory_order_acquire);
    int32_t decoded = 0;
    if (fn_bc) {
        decoded = fn_bc(static_cast<uint8_t>(bc_fmt), bc_src, bc_src_len,
                        static_cast<uint8_t*>(req.destination), req.destination_size);
    }
    if (!decoded) {
        std::memset(req.destination, 0, req.destination_size);
    }
    if (fn_end) fn_end(dst_addr, req.destination_size);
    return S_OK;
}

// Global 8-thread parallel I/O & decompression pool for DirectStorage read batches.
struct DsReadBatchItem {
    DsQueueCmd             cmd{};
    std::atomic<HRESULT>*  batch_hr = nullptr;
    std::atomic<uint32_t>* remaining = nullptr;
    std::mutex*            done_mtx = nullptr;
    std::condition_variable* done_cv = nullptr;
};

class DsReadPool {
public:
    DsReadPool() {
        const unsigned hw = std::thread::hardware_concurrency();
        const unsigned count = (hw >= 8u) ? 8u : (hw >= 4u ? 4u : 2u);
        workers_.reserve(count);
        for (unsigned i = 0; i < count; ++i) {
            workers_.emplace_back([this]() { worker_main(); });
        }
    }
    ~DsReadPool() {
        {
            std::lock_guard<std::mutex> lk(mtx_);
            stop_ = true;
        }
        cv_.notify_all();
        for (auto& t : workers_) {
            if (t.joinable()) t.join();
        }
    }
    void enqueue(DsReadBatchItem item) {
        {
            std::lock_guard<std::mutex> lk(mtx_);
            items_.push_back(item);
        }
        cv_.notify_one();
    }

private:
    static void run_one(const DsQueueCmd& cmd, std::atomic<HRESULT>& batch_hr) {
        const HRESULT hr = execute_ds_read(cmd.req, cmd.mips_token);
        if (cmd.mips_token) {
            const PcDsMipsLandedFn fn_landed = g_ds_mips_landed.load(std::memory_order_acquire);
            if (fn_landed) fn_landed(cmd.mips_token, SUCCEEDED(hr) ? 1u : 0u);
        }
        inflight_remove(cmd.inflight_id);
        if (FAILED(hr)) {
            HRESULT expected = S_OK;
            batch_hr.compare_exchange_strong(expected, hr, std::memory_order_acq_rel);
        }
        if ((cmd.req.options & kOptMemSource) == 0u && cmd.req.source) {
            ds_release(reinterpret_cast<DsFileObj*>(const_cast<void*>(cmd.req.source)));
        }
    }

    void worker_main() {
        pin_dstorage_worker_to_bg_cores();
        for (;;) {
            DsReadBatchItem item{};
            {
                std::unique_lock<std::mutex> lk(mtx_);
                cv_.wait(lk, [this]() { return stop_ || !items_.empty(); });
                if (items_.empty()) {
                    if (stop_) return;
                    continue;
                }
                item = items_.front();
                items_.pop_front();
            }
            run_one(item.cmd, *item.batch_hr);
            if (item.remaining->fetch_sub(1u, std::memory_order_acq_rel) == 1u) {
                std::lock_guard<std::mutex> dlk(*item.done_mtx);
                item.done_cv->notify_one();
            }
        }
    }

    std::mutex                  mtx_;
    std::condition_variable     cv_;
    std::deque<DsReadBatchItem> items_;
    bool                        stop_ = false;
    std::vector<std::thread>    workers_;
};

DsReadPool& ds_read_pool() {
    static DsReadPool pool;
    return pool;
}

struct DsQueueState {
    std::mutex              mtx;
    std::condition_variable cv;
    std::deque<DsQueueCmd>  unsubmitted;
    std::deque<DsQueueCmd>  submitted;
    bool                    closed = false;
    std::thread             worker;

    DsQueueState() {
        worker = std::thread([this]() { run_worker(); });
    }
    ~DsQueueState() {
        {
            std::lock_guard<std::mutex> lk(mtx);
            closed = true;
        }
        cv.notify_all();
        if (worker.joinable()) worker.join();
        const PcDsMipsLandedFn fn_landed = g_ds_mips_landed.load(std::memory_order_acquire);
        auto drop_queue = [&](std::deque<DsQueueCmd>& q) {
            for (auto& c : q) {
                if (!c.is_status) {
                    if (fn_landed && c.mips_token) fn_landed(c.mips_token, 0u);
                    inflight_remove(c.inflight_id);
                    if ((c.req.options & kOptMemSource) == 0u && c.req.source) {
                        ds_release(reinterpret_cast<DsFileObj*>(const_cast<void*>(c.req.source)));
                    }
                }
            }
            q.clear();
        };
        drop_queue(unsubmitted);
        drop_queue(submitted);
    }

    void run_worker() {
        pin_dstorage_worker_to_bg_cores();
        std::atomic<HRESULT> batch_hr{S_OK};
        std::vector<DsQueueCmd> batch;
        batch.reserve(64);
        for (;;) {
            batch.clear();
            DsQueueCmd status_cmd{};
            bool has_status = false;
            {
                std::unique_lock<std::mutex> lk(mtx);
                cv.wait(lk, [&]() { return closed || !submitted.empty(); });
                if (submitted.empty()) {
                    if (closed) break;
                    continue;
                }
                while (!submitted.empty()) {
                    DsQueueCmd front = submitted.front();
                    submitted.pop_front();
                    if (front.is_status) {
                        status_cmd = front;
                        has_status = true;
                        break;
                    }
                    batch.push_back(front);
                    if (batch.size() >= 64u) break;
                }
            }

            if (batch.size() == 1u) {
                const auto& cmd = batch[0];
                const HRESULT hr = execute_ds_read(cmd.req, cmd.mips_token);
                if (cmd.mips_token) {
                    const PcDsMipsLandedFn fn_landed = g_ds_mips_landed.load(std::memory_order_acquire);
                    if (fn_landed) fn_landed(cmd.mips_token, SUCCEEDED(hr) ? 1u : 0u);
                }
                inflight_remove(cmd.inflight_id);
                if (FAILED(hr)) {
                    HRESULT expected = S_OK;
                    batch_hr.compare_exchange_strong(expected, hr, std::memory_order_acq_rel);
                }
                if ((cmd.req.options & kOptMemSource) == 0u && cmd.req.source) {
                    ds_release(reinterpret_cast<DsFileObj*>(const_cast<void*>(cmd.req.source)));
                }
            } else if (batch.size() > 1u) {
                std::atomic<uint32_t> remaining{static_cast<uint32_t>(batch.size())};
                std::mutex done_mtx;
                std::condition_variable done_cv;
                DsReadPool& pool = ds_read_pool();
                for (const auto& cmd : batch) {
                    pool.enqueue(DsReadBatchItem{cmd, &batch_hr, &remaining, &done_mtx, &done_cv});
                }
                std::unique_lock<std::mutex> dlk(done_mtx);
                done_cv.wait(dlk, [&]() { return remaining.load(std::memory_order_acquire) == 0u; });
            }

            if (has_status) {
                const HRESULT hr_out = batch_hr.exchange(S_OK, std::memory_order_acq_rel);
                status_cmd.status_arr->state.entries[status_cmd.status_idx].store(hr_out, std::memory_order_release);
                ds_release(status_cmd.status_arr);
            }
        }
    }
};
using DsQueueObj = DsInstance<DsQueueState>;

void __stdcall ds_enqueue_request(DsQueueObj* self, const DsRequest* req) {
    if (!self || !req) return;
    DsQueueCmd cmd{};
    cmd.is_status = false;
    cmd.req = *req;
    if ((req->options & kOptPageDest) == 0u && req->destination && req->destination_size > 0u) {
        const PcDsMipsDestFn fn_dest = g_ds_mips_dest.load(std::memory_order_acquire);
        if (fn_dest) {
            cmd.mips_token = fn_dest(reinterpret_cast<uintptr_t>(req->destination), req->destination_size);
        }
        cmd.inflight_id = inflight_add(req->destination, req->destination_size);
    }
    if ((req->options & kOptMemSource) == 0u && req->source) {
        ds_addref(reinterpret_cast<DsFileObj*>(const_cast<void*>(req->source)));
    }
    std::lock_guard<std::mutex> lk(self->state.mtx);
    if (!self->state.closed) {
        self->state.unsubmitted.push_back(cmd);
    } else {
        if (cmd.mips_token) {
            const PcDsMipsLandedFn fn_landed = g_ds_mips_landed.load(std::memory_order_acquire);
            if (fn_landed) fn_landed(cmd.mips_token, 0u);
        }
        inflight_remove(cmd.inflight_id);
        if ((req->options & kOptMemSource) == 0u && req->source) {
            ds_release(reinterpret_cast<DsFileObj*>(const_cast<void*>(req->source)));
        }
    }
}

void __stdcall ds_enqueue_status(DsQueueObj* self, DsStatusObj* arr, uint32_t index) {
    if (!self || !arr || index >= arr->state.entries.size()) return;
    arr->state.entries[index].store(kHrDsPending, std::memory_order_release);
    ds_addref(arr);
    DsQueueCmd cmd{};
    cmd.is_status = true;
    cmd.status_arr = arr;
    cmd.status_idx = index;
    std::lock_guard<std::mutex> lk(self->state.mtx);
    if (!self->state.closed) {
        self->state.unsubmitted.push_back(cmd);
    } else {
        arr->state.entries[index].store(E_ABORT, std::memory_order_release);
        ds_release(arr);
    }
}

void __stdcall ds_submit(DsQueueObj* self) {
    if (!self) return;
    {
        std::lock_guard<std::mutex> lk(self->state.mtx);
        if (self->state.unsubmitted.empty()) return;
        while (!self->state.unsubmitted.empty()) {
            self->state.submitted.push_back(self->state.unsubmitted.front());
            self->state.unsubmitted.pop_front();
        }
    }
    self->state.cv.notify_one();
}

void __stdcall ds_close(DsQueueObj* self) {
    if (!self) return;
    std::deque<DsQueueCmd> leftover;
    {
        std::lock_guard<std::mutex> lk(self->state.mtx);
        self->state.closed = true;
        leftover.swap(self->state.unsubmitted);
    }
    self->state.cv.notify_all();
    for (auto& cmd : leftover) {
        if (cmd.is_status && cmd.status_arr) {
            cmd.status_arr->state.entries[cmd.status_idx].store(E_ABORT, std::memory_order_release);
            ds_release(cmd.status_arr);
        } else {
            inflight_remove(cmd.inflight_id);
            if ((cmd.req.options & kOptMemSource) == 0u && cmd.req.source) {
                ds_release(reinterpret_cast<DsFileObj*>(const_cast<void*>(cmd.req.source)));
            }
        }
    }
}

const void* const kDsQueueVtable[12] = {
    reinterpret_cast<const void*>(&ds_missing<0>),
    reinterpret_cast<const void*>(&ds_addref<DsQueueState>),
    reinterpret_cast<const void*>(&ds_release<DsQueueState>),
    reinterpret_cast<const void*>(&ds_enqueue_request), // 0x18
    reinterpret_cast<const void*>(&ds_enqueue_status),  // 0x20
    reinterpret_cast<const void*>(&ds_missing<5>),      // 0x28
    reinterpret_cast<const void*>(&ds_submit),          // 0x30
    reinterpret_cast<const void*>(&ds_missing<7>),      // 0x38
    reinterpret_cast<const void*>(&ds_close),           // 0x40
    reinterpret_cast<const void*>(&ds_missing<9>),      // 0x48
    reinterpret_cast<const void*>(&ds_missing<10>),     // 0x50
    reinterpret_cast<const void*>(&ds_missing<11>),     // 0x58
};

// ---------------------------------------------------------------------------
// Factory Object
// ---------------------------------------------------------------------------
HRESULT __stdcall ds_open_file(const DsObject*, const wchar_t* path, const GUID*, void** out) {
    if (!path || !out) return E_INVALIDARG;
    *out = nullptr;
    const std::wstring real_path = pc_platform_translate_path_w(path);
    HANDLE h = CreateFileW(
        real_path.c_str(),
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        nullptr,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
        nullptr);
    if (h == INVALID_HANDLE_VALUE) {
        return HRESULT_FROM_WIN32(GetLastError());
    }
    auto* obj = new DsFileObj{};
    obj->base = DsObject{kDsFileVtable, "dstorage file"};
    obj->state.file = h;
    obj->state.path = real_path;
    *out = obj;
    return S_OK;
}

HRESULT __stdcall ds_create_status_array(const DsObject*, uint32_t capacity, const char*, const GUID*, void** out) {
    if (!out) return E_INVALIDARG;
    auto* obj = new DsStatusObj{DsObject{kDsStatusVtable, "dstorage status"}, {1u}, DsStatusState(capacity)};
    *out = obj;
    return S_OK;
}

HRESULT __stdcall ds_create_queue(const DsObject*, const void* desc, const GUID*, void** out) {
    if (!desc || !out) return E_INVALIDARG;
    auto* obj = new DsQueueObj{};
    obj->base = DsObject{kDsQueueVtable, "dstorage queue"};
    *out = obj;
    return S_OK;
}

HRESULT __stdcall ds_set_staging_size(const DsObject*, uint32_t) { return S_OK; }

const void* const kDsFactoryVtable[16] = {
    reinterpret_cast<const void*>(&ds_missing<0>),
    reinterpret_cast<const void*>(&ds_static_addref_release),
    reinterpret_cast<const void*>(&ds_static_addref_release),
    reinterpret_cast<const void*>(&ds_create_queue),        // 0x18 CreateQueue
    reinterpret_cast<const void*>(&ds_open_file),           // 0x20 OpenFile
    reinterpret_cast<const void*>(&ds_create_status_array), // 0x28 CreateStatusArray
    reinterpret_cast<const void*>(&ds_missing<6>),          // 0x30
    reinterpret_cast<const void*>(&ds_set_staging_size),    // 0x38 SetDebugFlags
    reinterpret_cast<const void*>(&ds_set_staging_size),    // 0x40 SetStagingBufferSize
    reinterpret_cast<const void*>(&ds_missing<9>),          // 0x48
    reinterpret_cast<const void*>(&ds_create_queue),        // 0x50 CreateQueue1
    reinterpret_cast<const void*>(&ds_missing<11>),         // 0x58
    reinterpret_cast<const void*>(&ds_missing<12>),         // 0x60
    reinterpret_cast<const void*>(&ds_missing<13>),         // 0x68
    reinterpret_cast<const void*>(&ds_missing<14>),         // 0x70
    reinterpret_cast<const void*>(&ds_missing<15>),         // 0x78
};

const DsObject g_ds_factory{kDsFactoryVtable, "dstorage factory"};

} // namespace

void pc_dstorage_set_gpu_hooks(PcDsWriteNotifyFn write_begin, PcDsWriteNotifyFn write_end, PcDsBcpackFn bcpack_fn) {
    g_ds_write_begin.store(write_begin, std::memory_order_release);
    g_ds_write_end.store(write_end, std::memory_order_release);
    g_ds_bcpack_fn.store(bcpack_fn, std::memory_order_release);
}

void pc_dstorage_set_zlib_hook(PcDsZlibFn zlib_fn) {
    g_ds_zlib_fn.store(zlib_fn, std::memory_order_release);
}

void pc_dstorage_set_mips_hooks(PcDsMipsDestFn dest_fn, PcDsMipsLandedFn landed_fn) {
    g_ds_mips_dest.store(dest_fn, std::memory_order_release);
    g_ds_mips_landed.store(landed_fn, std::memory_order_release);
}

bool pc_dstorage_destination_in_flight(uintptr_t addr, size_t len) {
    if (len == 0u) return false;
    const uintptr_t end = addr + len;
    std::lock_guard<std::mutex> lk(g_inflight_mtx);
    for (const auto& r : g_inflight_ranges) {
        if (r.start < end && addr < r.end) {
            return true;
        }
    }
    return false;
}

HRESULT pc_dstorage_get_factory(const GUID* iid, void** out_factory) {
    if (!out_factory) return E_POINTER;
    *out_factory = nullptr;
    if (!iid || std::memcmp(iid, &kGuidDStorageFactory, sizeof(GUID)) != 0) {
        return E_NOINTERFACE;
    }
    *out_factory = const_cast<DsObject*>(&g_ds_factory);
    return S_OK;
}

} // namespace yellowstone::pc

#endif // _WIN32
