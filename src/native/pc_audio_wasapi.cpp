#include "yellowstone_pc_audio.h"

#ifdef _WIN32

#include <audioclient.h>
#include <mmdeviceapi.h>
#include <objbase.h>
#include <wrl/client.h>

#include <algorithm>
#include <cmath>
#include <cstring>

namespace yellowstone::pc {

namespace {

using AvSetMmThreadCharacteristicsWFn = HANDLE(WINAPI*)(LPCWSTR, LPDWORD);
using AvRevertMmThreadCharacteristicsFn = BOOL(WINAPI*)(HANDLE);

struct MmcssGuard {
    HMODULE avrt = nullptr;
    HANDLE  task = nullptr;

    MmcssGuard() {
        avrt = LoadLibraryA("avrt.dll");
        if (avrt) {
            auto set_fn = reinterpret_cast<AvSetMmThreadCharacteristicsWFn>(
                GetProcAddress(avrt, "AvSetMmThreadCharacteristicsW"));
            if (set_fn) {
                DWORD idx = 0;
                task = set_fn(L"Pro Audio", &idx);
            }
        }
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }

    ~MmcssGuard() {
        if (avrt && task) {
            auto rev_fn = reinterpret_cast<AvRevertMmThreadCharacteristicsFn>(
                GetProcAddress(avrt, "AvRevertMmThreadCharacteristics"));
            if (rev_fn) {
                rev_fn(task);
            }
        }
        if (avrt) {
            FreeLibrary(avrt);
        }
    }
};

uint32_t next_pow2(uint32_t v) {
    if (v <= 1024u) return 1024u;
    --v;
    v |= v >> 1;
    v |= v >> 2;
    v |= v >> 4;
    v |= v >> 8;
    v |= v >> 16;
    return v + 1u;
}

} // namespace

PcWasapiAudio::~PcWasapiAudio() {
    stop();
}

bool PcWasapiAudio::start(uint32_t ring_capacity_frames) {
    stop();

    const uint32_t cap = next_pow2(ring_capacity_frames);
    ring_.assign(static_cast<size_t>(cap) * 2u, 0.0f);
    ring_mask_ = cap - 1u;
    write_pos_.store(0, std::memory_order_relaxed);
    read_pos_.store(0, std::memory_order_relaxed);
    frames_pushed_.store(0, std::memory_order_relaxed);
    frames_played_.store(0, std::memory_order_relaxed);
    underruns_.store(0, std::memory_order_relaxed);
    overruns_.store(0, std::memory_order_relaxed);
    hw_endpoint_.store(false, std::memory_order_relaxed);
    std::memset(device_name_, 0, sizeof(device_name_));
    std::memcpy(device_name_, "Default WASAPI Render", 21);

    wake_event_ = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    ready_event_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!wake_event_ || !ready_event_) {
        stop();
        return false;
    }

    stop_req_.store(false, std::memory_order_release);
    running_.store(true, std::memory_order_release);
    worker_ = std::thread(&PcWasapiAudio::audio_thread_main, this);

    // Wait briefly for WASAPI endpoint negotiation to complete so stats() is immediately accurate.
    WaitForSingleObject(ready_event_, 2000u);
    return running_.load(std::memory_order_acquire);
}

void PcWasapiAudio::stop() {
    stop_req_.store(true, std::memory_order_release);
    if (wake_event_) {
        SetEvent(wake_event_);
    }
    if (worker_.joinable()) {
        worker_.join();
    }
    running_.store(false, std::memory_order_release);
    if (wake_event_) {
        CloseHandle(wake_event_);
        wake_event_ = nullptr;
    }
    if (ready_event_) {
        CloseHandle(ready_event_);
        ready_event_ = nullptr;
    }
}

uint32_t PcWasapiAudio::submit_stereo_f32(const float* interleaved_lr, uint32_t frame_count) {
    if (!interleaved_lr || frame_count == 0 || ring_.empty()) {
        return 0;
    }
    const uint32_t cap = ring_mask_ + 1u;
    const uint64_t w = write_pos_.load(std::memory_order_relaxed);
    const uint64_t r = read_pos_.load(std::memory_order_acquire);
    const uint64_t used = w - r;
    const uint64_t avail = (used < cap) ? (cap - used) : 0u;
    const uint32_t to_write = static_cast<uint32_t>(std::min<uint64_t>(frame_count, avail));
    if (to_write < frame_count) {
        overruns_.fetch_add(frame_count - to_write, std::memory_order_relaxed);
    }

    for (uint32_t i = 0; i < to_write; ++i) {
        const size_t idx = static_cast<size_t>((w + i) & ring_mask_) * 2u;
        ring_[idx + 0] = interleaved_lr[static_cast<size_t>(i) * 2u + 0];
        ring_[idx + 1] = interleaved_lr[static_cast<size_t>(i) * 2u + 1];
    }
    write_pos_.store(w + to_write, std::memory_order_release);
    frames_pushed_.fetch_add(to_write, std::memory_order_relaxed);
    return to_write;
}

uint32_t PcWasapiAudio::pop_ring_stereo_f32(float* dst_lr, uint32_t max_frames) {
    const uint64_t r = read_pos_.load(std::memory_order_relaxed);
    const uint64_t w = write_pos_.load(std::memory_order_acquire);
    const uint64_t avail = (w > r) ? (w - r) : 0u;
    const uint32_t to_read = static_cast<uint32_t>(std::min<uint64_t>(max_frames, avail));
    const float gain = master_gain_.load(std::memory_order_relaxed);

    for (uint32_t i = 0; i < to_read; ++i) {
        const size_t idx = static_cast<size_t>((r + i) & ring_mask_) * 2u;
        dst_lr[static_cast<size_t>(i) * 2u + 0] = std::clamp(ring_[idx + 0] * gain, -1.0f, 1.0f);
        dst_lr[static_cast<size_t>(i) * 2u + 1] = std::clamp(ring_[idx + 1] * gain, -1.0f, 1.0f);
    }
    read_pos_.store(r + to_read, std::memory_order_release);
    return to_read;
}

void PcWasapiAudio::set_master_volume(float gain) {
    master_gain_.store(std::clamp(gain, 0.0f, 2.0f), std::memory_order_relaxed);
}

PcAudioStats PcWasapiAudio::stats() const {
    PcAudioStats s{};
    s.running = running_.load(std::memory_order_acquire) ? 1u : 0u;
    s.using_hardware_endpoint = hw_endpoint_.load(std::memory_order_relaxed) ? 1u : 0u;
    s.sample_rate = sample_rate_.load(std::memory_order_relaxed);
    s.channels = channels_.load(std::memory_order_relaxed);
    s.buffer_frames = buffer_frames_.load(std::memory_order_relaxed);
    const uint64_t w = write_pos_.load(std::memory_order_acquire);
    const uint64_t r = read_pos_.load(std::memory_order_acquire);
    s.queued_frames = (w >= r) ? static_cast<uint32_t>(w - r) : 0u;
    s.frames_pushed = frames_pushed_.load(std::memory_order_relaxed);
    s.frames_played = frames_played_.load(std::memory_order_relaxed);
    s.underruns = underruns_.load(std::memory_order_relaxed);
    s.overruns = overruns_.load(std::memory_order_relaxed);
    std::memcpy(s.device_name, device_name_, sizeof(s.device_name));
    return s;
}

void PcWasapiAudio::audio_thread_main() {
    MmcssGuard mmcss;
    const HRESULT com_hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);

    Microsoft::WRL::ComPtr<IMMDeviceEnumerator> enumerator;
    Microsoft::WRL::ComPtr<IMMDevice>           device;
    Microsoft::WRL::ComPtr<IAudioClient>        client;
    Microsoft::WRL::ComPtr<IAudioRenderClient>  render;
    WAVEFORMATEX*                               mix_fmt = nullptr;
    UINT32                                      buf_frames = 0;

    bool has_hw = false;
    if (SUCCEEDED(CoCreateInstance(
            __uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, IID_PPV_ARGS(&enumerator)))
        && SUCCEEDED(enumerator->GetDefaultAudioEndpoint(eRender, eConsole, &device))
        && SUCCEEDED(device->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, reinterpret_cast<void**>(client.GetAddressOf())))
        && SUCCEEDED(client->GetMixFormat(&mix_fmt))
        && mix_fmt != nullptr) {
        // Request 10 ms shared event-driven buffer (100,000 * 100ns units).
        const REFERENCE_TIME hns_duration = 100000;
        const DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        if (SUCCEEDED(client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, hns_duration, 0, mix_fmt, nullptr))
            && SUCCEEDED(client->SetEventHandle(wake_event_))
            && SUCCEEDED(client->GetBufferSize(&buf_frames))
            && SUCCEEDED(client->GetService(IID_PPV_ARGS(&render)))) {
            sample_rate_.store(mix_fmt->nSamplesPerSec, std::memory_order_relaxed);
            channels_.store(mix_fmt->nChannels, std::memory_order_relaxed);
            buffer_frames_.store(buf_frames, std::memory_order_relaxed);
            hw_endpoint_.store(true, std::memory_order_relaxed);
            std::memcpy(device_name_, "WASAPI Shared Event-Driven", 27);
            has_hw = true;
        }
    }

    if (ready_event_) {
        SetEvent(ready_event_);
    }

    if (has_hw) {
        // Pre-fill initial buffer with silence before Start()
        BYTE* init_buf = nullptr;
        if (SUCCEEDED(render->GetBuffer(buf_frames, &init_buf)) && init_buf) {
            std::memset(init_buf, 0, static_cast<size_t>(buf_frames) * mix_fmt->nBlockAlign);
            render->ReleaseBuffer(buf_frames, AUDCLNT_BUFFERFLAGS_SILENT);
        }

        const bool is_float = (mix_fmt->wFormatTag == WAVE_FORMAT_IEEE_FLOAT)
            || (mix_fmt->wFormatTag == WAVE_FORMAT_EXTENSIBLE && mix_fmt->wBitsPerSample == 32);
        const uint32_t out_ch = mix_fmt->nChannels;
        std::vector<float> tmp_lr(static_cast<size_t>(buf_frames) * 2u, 0.0f);

        if (SUCCEEDED(client->Start())) {
            while (!stop_req_.load(std::memory_order_acquire)) {
                WaitForSingleObject(wake_event_, 25u);
                if (stop_req_.load(std::memory_order_acquire)) break;

                UINT32 padding = 0;
                if (FAILED(client->GetCurrentPadding(&padding))) break;
                const UINT32 avail = (buf_frames > padding) ? (buf_frames - padding) : 0u;
                if (avail == 0) continue;

                BYTE* dst = nullptr;
                if (FAILED(render->GetBuffer(avail, &dst)) || !dst) continue;

                const uint32_t got = pop_ring_stereo_f32(tmp_lr.data(), avail);
                if (got < avail) {
                    if (frames_pushed_.load(std::memory_order_relaxed) > 0) {
                        underruns_.fetch_add(1, std::memory_order_relaxed);
                    }
                    std::memset(tmp_lr.data() + static_cast<size_t>(got) * 2u, 0, static_cast<size_t>(avail - got) * 2u * sizeof(float));
                }

                if (is_float) {
                    auto* fout = reinterpret_cast<float*>(dst);
                    if (out_ch == 2u) {
                        std::memcpy(fout, tmp_lr.data(), static_cast<size_t>(avail) * 2u * sizeof(float));
                    } else {
                        std::memset(fout, 0, static_cast<size_t>(avail) * out_ch * sizeof(float));
                        for (uint32_t f = 0; f < avail; ++f) {
                            if (out_ch >= 1u) fout[static_cast<size_t>(f) * out_ch + 0] = tmp_lr[static_cast<size_t>(f) * 2u + 0];
                            if (out_ch >= 2u) fout[static_cast<size_t>(f) * out_ch + 1] = tmp_lr[static_cast<size_t>(f) * 2u + 1];
                        }
                    }
                } else if (mix_fmt->wBitsPerSample == 16) {
                    auto* iout = reinterpret_cast<int16_t*>(dst);
                    std::memset(iout, 0, static_cast<size_t>(avail) * out_ch * sizeof(int16_t));
                    for (uint32_t f = 0; f < avail; ++f) {
                        const auto l = static_cast<int16_t>(tmp_lr[static_cast<size_t>(f) * 2u + 0] * 32767.0f);
                        const auto r = static_cast<int16_t>(tmp_lr[static_cast<size_t>(f) * 2u + 1] * 32767.0f);
                        if (out_ch >= 1u) iout[static_cast<size_t>(f) * out_ch + 0] = l;
                        if (out_ch >= 2u) iout[static_cast<size_t>(f) * out_ch + 1] = r;
                    }
                } else {
                    std::memset(dst, 0, static_cast<size_t>(avail) * mix_fmt->nBlockAlign);
                }

                render->ReleaseBuffer(avail, 0);
                frames_played_.fetch_add(avail, std::memory_order_relaxed);
            }
            client->Stop();
        }
    } else {
        // Headless/no-device fallback: cleanly drain ring buffer at 48 kHz (480 frames / 10 ms)
        std::memcpy(device_name_, "Silent Fallback (No Endpoint)", 30);
        buffer_frames_.store(480u, std::memory_order_relaxed);
        std::vector<float> sink(480u * 2u, 0.0f);
        while (!stop_req_.load(std::memory_order_acquire)) {
            WaitForSingleObject(wake_event_, 10u);
            if (stop_req_.load(std::memory_order_acquire)) break;
            const uint32_t got = pop_ring_stereo_f32(sink.data(), 480u);
            frames_played_.fetch_add(got > 0 ? got : 480u, std::memory_order_relaxed);
        }
    }

    if (mix_fmt) {
        CoTaskMemFree(mix_fmt);
    }
    render.Reset();
    client.Reset();
    device.Reset();
    enumerator.Reset();
    if (SUCCEEDED(com_hr)) {
        CoUninitialize();
    }
}

} // namespace yellowstone::pc

#endif // _WIN32
