#include "yellowstone_pc_bridge.h"

#ifdef _WIN32

#include <algorithm>
#include <cmath>
#include <cstring>

namespace yellowstone::pc {

namespace {

// Self-contained XInput ABI structs (matches Windows Xinput.h without hard-linking xinput.lib)
struct RawXInputGamepad {
    uint16_t wButtons;
    uint8_t  bLeftTrigger;
    uint8_t  bRightTrigger;
    int16_t  sThumbLX;
    int16_t  sThumbLY;
    int16_t  sThumbRX;
    int16_t  sThumbRY;
};

struct RawXInputState {
    uint32_t         dwPacketNumber;
    RawXInputGamepad Gamepad;
};

struct RawXInputVibration {
    uint16_t wLeftMotorSpeed;
    uint16_t wRightMotorSpeed;
};

using XInputGetStateFn = DWORD(WINAPI*)(DWORD, RawXInputState*);
using XInputSetStateFn = DWORD(WINAPI*)(DWORD, RawXInputVibration*);

float normalize_stick(int16_t raw, float deadzone) {
    const float v = static_cast<float>(raw);
    const float mag = std::fabs(v);
    if (mag <= deadzone) return 0.0f;
    const float sign = (v < 0.0f) ? -1.0f : 1.0f;
    const float norm = (mag - deadzone) / (32767.0f - deadzone);
    return sign * std::clamp(norm, 0.0f, 1.0f);
}

float normalize_trigger(uint8_t raw, float threshold = 30.0f) {
    const float v = static_cast<float>(raw);
    if (v <= threshold) return 0.0f;
    return std::clamp((v - threshold) / (255.0f - threshold), 0.0f, 1.0f);
}

} // namespace

PcInputEngine::~PcInputEngine() {
    shutdown();
}

bool PcInputEngine::initialize(HWND hwnd) {
    shutdown();

    xinput_dll_ = LoadLibraryA("xinput1_4.dll");
    if (!xinput_dll_) {
        xinput_dll_ = LoadLibraryA("xinput9_1_0.dll");
    }
    if (xinput_dll_) {
        xinput_get_state_ = reinterpret_cast<void*>(GetProcAddress(xinput_dll_, "XInputGetState"));
        xinput_set_state_ = reinterpret_cast<void*>(GetProcAddress(xinput_dll_, "XInputSetState"));
    }

    if (hwnd) {
        RAWINPUTDEVICE rids[2] = {};
        // Generic Desktop Mouse (UsagePage 0x01, Usage 0x02)
        rids[0].usUsagePage = 0x01;
        rids[0].usUsage = 0x02;
        rids[0].dwFlags = RIDEV_INPUTSINK;
        rids[0].hwndTarget = hwnd;
        // Generic Desktop Keyboard (UsagePage 0x01, Usage 0x06)
        rids[1].usUsagePage = 0x01;
        rids[1].usUsage = 0x06;
        rids[1].dwFlags = RIDEV_INPUTSINK;
        rids[1].hwndTarget = hwnd;
        RegisterRawInputDevices(rids, 2, sizeof(RAWINPUTDEVICE));
    }

    return true;
}

void PcInputEngine::shutdown() {
    if (xinput_dll_) {
        FreeLibrary(xinput_dll_);
        xinput_dll_ = nullptr;
    }
    xinput_get_state_ = nullptr;
    xinput_set_state_ = nullptr;
    std::lock_guard<std::mutex> lock(mutex_);
    accum_mouse_dx_ = 0.0f;
    accum_mouse_dy_ = 0.0f;
    accum_wheel_ = 0.0f;
    mouse_buttons_ = 0;
    key_mask_lo_ = 0;
    key_mask_hi_ = 0;
}

bool PcInputEngine::process_raw_input(LPARAM lparam) {
    UINT size = 0;
    if (GetRawInputData(reinterpret_cast<HRAWINPUT>(lparam), RID_INPUT, nullptr, &size, sizeof(RAWINPUTHEADER)) != 0
        || size == 0 || size > 1024u) {
        return false;
    }
    alignas(8) uint8_t buf[1024] = {};
    if (GetRawInputData(reinterpret_cast<HRAWINPUT>(lparam), RID_INPUT, buf, &size, sizeof(RAWINPUTHEADER)) != size) {
        return false;
    }
    const auto* ri = reinterpret_cast<const RAWINPUT*>(buf);
    if (ri->header.dwType == RIM_TYPEMOUSE) {
        const RAWMOUSE& m = ri->data.mouse;
        int32_t dx = 0, dy = 0, wheel = 0;
        if ((m.usFlags & MOUSE_MOVE_ABSOLUTE) == 0) {
            dx = m.lLastX;
            dy = m.lLastY;
        }
        if ((m.usButtonFlags & RI_MOUSE_WHEEL) != 0) {
            wheel = static_cast<int16_t>(m.usButtonData);
        }
        if (dx != 0 || dy != 0 || wheel != 0) {
            on_mouse_delta(dx, dy, wheel);
        }
        if (m.usButtonFlags & RI_MOUSE_LEFT_BUTTON_DOWN)   on_mouse_button(0, true);
        if (m.usButtonFlags & RI_MOUSE_LEFT_BUTTON_UP)     on_mouse_button(0, false);
        if (m.usButtonFlags & RI_MOUSE_RIGHT_BUTTON_DOWN)  on_mouse_button(1, true);
        if (m.usButtonFlags & RI_MOUSE_RIGHT_BUTTON_UP)    on_mouse_button(1, false);
        if (m.usButtonFlags & RI_MOUSE_MIDDLE_BUTTON_DOWN) on_mouse_button(2, true);
        if (m.usButtonFlags & RI_MOUSE_MIDDLE_BUTTON_UP)   on_mouse_button(2, false);
        if (m.usButtonFlags & RI_MOUSE_BUTTON_4_DOWN)      on_mouse_button(3, true);
        if (m.usButtonFlags & RI_MOUSE_BUTTON_4_UP)        on_mouse_button(3, false);
        if (m.usButtonFlags & RI_MOUSE_BUTTON_5_DOWN)      on_mouse_button(4, true);
        if (m.usButtonFlags & RI_MOUSE_BUTTON_5_UP)        on_mouse_button(4, false);
        return true;
    }
    if (ri->header.dwType == RIM_TYPEKEYBOARD) {
        const RAWKEYBOARD& k = ri->data.keyboard;
        const bool up = (k.Flags & RI_KEY_BREAK) != 0;
        on_key_event(k.VKey, !up);
        return true;
    }
    return false;
}

void PcInputEngine::on_key_event(uint32_t vk_code, bool down) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (down) {
        active_device_ = PcActiveInputDevice::KeyboardMouse;
    }
    if (vk_code < 64u) {
        const uint64_t bit = 1ULL << vk_code;
        if (down) key_mask_lo_ |= bit; else key_mask_lo_ &= ~bit;
    } else if (vk_code < 128u) {
        const uint64_t bit = 1ULL << (vk_code - 64u);
        if (down) key_mask_hi_ |= bit; else key_mask_hi_ &= ~bit;
    }
}

void PcInputEngine::on_mouse_delta(int32_t dx, int32_t dy, int32_t wheel_delta) {
    std::lock_guard<std::mutex> lock(mutex_);
    if (dx != 0 || dy != 0 || wheel_delta != 0) {
        active_device_ = PcActiveInputDevice::KeyboardMouse;
    }
    accum_mouse_dx_ += static_cast<float>(dx) * mouse_sensitivity_;
    accum_mouse_dy_ += static_cast<float>(dy) * mouse_sensitivity_;
    accum_wheel_ += static_cast<float>(wheel_delta) / 120.0f;
}

void PcInputEngine::on_mouse_button(uint32_t button_bit, bool down) {
    if (button_bit >= 32u) return;
    std::lock_guard<std::mutex> lock(mutex_);
    if (down) {
        active_device_ = PcActiveInputDevice::KeyboardMouse;
        mouse_buttons_ |= (1u << button_bit);
    } else {
        mouse_buttons_ &= ~(1u << button_bit);
    }
}

void PcInputEngine::set_mouse_sensitivity(float sens) {
    std::lock_guard<std::mutex> lock(mutex_);
    mouse_sensitivity_ = std::clamp(sens, 0.05f, 10.0f);
}

float PcInputEngine::mouse_sensitivity() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return mouse_sensitivity_;
}

void PcInputEngine::poll(PcInputSnapshot& out, uint32_t user_index) {
    std::memset(&out, 0, sizeof(out));

    // Poll native Windows XInput controller
    if (xinput_get_state_) {
        RawXInputState xs{};
        auto fn = reinterpret_cast<XInputGetStateFn>(xinput_get_state_);
        if (fn(user_index, &xs) == ERROR_SUCCESS) {
            out.gamepad_connected = 1u;
            out.gamepad_buttons = xs.Gamepad.wButtons;
            out.left_stick_x = normalize_stick(xs.Gamepad.sThumbLX, 7849.0f);
            out.left_stick_y = normalize_stick(xs.Gamepad.sThumbLY, 7849.0f);
            out.right_stick_x = normalize_stick(xs.Gamepad.sThumbRX, 8689.0f);
            out.right_stick_y = normalize_stick(xs.Gamepad.sThumbRY, 8689.0f);
            out.left_trigger = normalize_trigger(xs.Gamepad.bLeftTrigger);
            out.right_trigger = normalize_trigger(xs.Gamepad.bRightTrigger);
        }
    }

    std::lock_guard<std::mutex> lock(mutex_);
    if (out.gamepad_connected && (out.gamepad_buttons != 0
            || out.left_stick_x != 0.0f || out.left_stick_y != 0.0f
            || out.right_stick_x != 0.0f || out.right_stick_y != 0.0f
            || out.left_trigger > 0.0f || out.right_trigger > 0.0f)) {
        active_device_ = PcActiveInputDevice::Gamepad;
    }
    out.active_device = static_cast<uint32_t>(active_device_);
    out.mouse_dx = accum_mouse_dx_;
    out.mouse_dy = accum_mouse_dy_;
    out.mouse_wheel = accum_wheel_;
    out.mouse_buttons = mouse_buttons_;
    out.key_mask_lo = key_mask_lo_;
    out.key_mask_hi = key_mask_hi_;

    // Reset per-frame mouse delta latches
    accum_mouse_dx_ = 0.0f;
    accum_mouse_dy_ = 0.0f;
    accum_wheel_ = 0.0f;
}

bool PcInputEngine::set_rumble(uint32_t user_index, float left_motor, float right_motor) {
    if (!xinput_set_state_) return false;
    RawXInputVibration vib{};
    vib.wLeftMotorSpeed = static_cast<uint16_t>(std::clamp(left_motor, 0.0f, 1.0f) * 65535.0f);
    vib.wRightMotorSpeed = static_cast<uint16_t>(std::clamp(right_motor, 0.0f, 1.0f) * 65535.0f);
    auto fn = reinterpret_cast<XInputSetStateFn>(xinput_set_state_);
    return fn(user_index, &vib) == ERROR_SUCCESS;
}

} // namespace yellowstone::pc

#endif // _WIN32
