#pragma once
// Yellowstone Native PC Engine — Low-Latency WASAPI Audio Output Engine
// Event-driven shared-mode WASAPI with lock-free SPSC ring buffer and MMCSS "Pro Audio" boost.

#include <atomic>
#include <cstdint>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

namespace yellowstone::pc {

struct PcAudioStats {
    uint32_t running;
    uint32_t using_hardware_endpoint;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t buffer_frames;
    uint32_t queued_frames;
    uint64_t frames_pushed;
    uint64_t frames_played;
    uint64_t underruns;
    uint64_t overruns;
    char     device_name[128];
};

class PcWasapiAudio {
public:
    PcWasapiAudio() = default;
    ~PcWasapiAudio();

    PcWasapiAudio(const PcWasapiAudio&) = delete;
    PcWasapiAudio& operator=(const PcWasapiAudio&) = delete;

    /// Starts event-driven WASAPI output (default console/multimedia render endpoint).
    /// Falls back gracefully to a paced silent sink if no audio endpoint exists on the host.
    bool start(uint32_t ring_capacity_frames = 16384u);
    void stop();

    bool is_running() const { return running_.load(std::memory_order_acquire); }

    /// Lock-free producer push of interleaved stereo 32-bit float PCM (`frame_count` stereo frames).
    /// Returns number of frames accepted into the SPSC ring buffer.
    uint32_t submit_stereo_f32(const float* interleaved_lr, uint32_t frame_count);

    /// Sets master output gain in `[0.0, 2.0]`.
    void set_master_volume(float gain);
    float master_volume() const { return master_gain_.load(std::memory_order_relaxed); }

    PcAudioStats stats() const;

private:
    void audio_thread_main();
    uint32_t pop_ring_stereo_f32(float* dst_lr, uint32_t max_frames);

    // Lock-free SPSC ring buffer (power-of-two capacity in stereo frames; cache-line separated)
    std::vector<float>    ring_;
    uint32_t              ring_mask_ = 0;
    std::atomic<uint64_t> write_pos_{0};
    uint8_t               cacheline_pad_[56] = {};
    std::atomic<uint64_t> read_pos_{0};

    std::atomic<bool>     running_{false};
    std::atomic<bool>     stop_req_{false};
    std::atomic<bool>     hw_endpoint_{false};
    std::atomic<uint32_t> sample_rate_{48000u};
    std::atomic<uint32_t> channels_{2u};
    std::atomic<uint32_t> buffer_frames_{0u};
    std::atomic<float>    master_gain_{1.0f};
    std::atomic<uint64_t> frames_pushed_{0};
    std::atomic<uint64_t> frames_played_{0};
    std::atomic<uint64_t> underruns_{0};
    std::atomic<uint64_t> overruns_{0};

    HANDLE                wake_event_ = nullptr;
    HANDLE                ready_event_ = nullptr;
    std::thread           worker_;
    char                  device_name_[128] = {};
};

} // namespace yellowstone::pc

#endif // _WIN32
