/*
 * Yellowstone Native PC Modding SDK (C/C++ Header, ABI v1)
 *
 * Build any Windows x64 DLL (rename to .dll or .asi) and drop it into:
 *   <Yellowstone-folder>\mods\
 *   or %LOCALAPPDATA%\Yellowstone\mods\
 *
 * Export:
 *   __declspec(dllexport) int32_t yellowstone_mod_init(const YellowstoneModApi* api);
 * Optional:
 *   __declspec(dllexport) const YellowstoneModInfo* yellowstone_mod_info(void);
 */
#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define YELLOWSTONE_MOD_API_VERSION 1u

#define YS_MENU_PAGE_DISPLAY 0u
#define YS_MENU_PAGE_UI      1u

#define YS_DISPLAY_WINDOWED   0u
#define YS_DISPLAY_BORDERLESS 1u
#define YS_DISPLAY_FULLSCREEN 2u

#define YS_HUD_EXPANDED 0u
#define YS_HUD_MINI     1u
#define YS_HUD_OFF      2u

#define YS_PRESET_SERIES_X_ULTRA 0u
#define YS_PRESET_DEV_ULTRA      1u
#define YS_PRESET_HIGH_60        2u
#define YS_PRESET_MAX_RAW_FPS    3u

typedef struct YellowstoneModInfo {
    uint32_t    abi_version;
    const char* name;
    const char* version;
    const char* author;
    const char* description;
} YellowstoneModInfo;

typedef uint32_t (*YellowstoneRowGetFn)(void* user_data, uint8_t* out_modified);
typedef void     (*YellowstoneRowSetFn)(void* user_data, uint32_t new_index);
typedef void     (*YellowstoneTickFn)(void* user_data);

typedef struct RageSettingDesc {
    const char* key;
    const char* label;
    uint32_t    choice_count;
    uint8_t     live_capable;
    uint8_t     _pad[3];
} RageSettingDesc;

typedef struct RageSettingChoice {
    const char* label;
    double      value;
} RageSettingChoice;

typedef struct YellowstoneModApi {
    uint32_t  api_version;
    uint32_t  struct_size;
    uintptr_t game_base;

    void     (*log)(const char* msg);

    /* Native GTA VI Pause Menu -> Settings Builder API */
    uint32_t (*menu_register_category)(const char* title, uint32_t page_style);
    uint32_t (*menu_register_row)(
        uint32_t category_id,
        const char* section_title,
        uint32_t section_order,
        const char* row_title,
        const char* row_desc,
        const char* const* choices,
        uint32_t choice_count,
        YellowstoneRowGetFn get_cb,
        YellowstoneRowSetFn set_cb,
        void* user_data);
    void     (*menu_refresh)(uint32_t category_id);

    /* Live PC Display, Upscaler, Frame Gen, HUD & Controls API */
    uint32_t (*is_amd_gpu)(void);
    uint32_t (*get_display_mode)(void);
    void     (*set_display_mode)(uint32_t mode);
    uint32_t (*get_hud_mode)(void);
    void     (*set_hud_mode)(uint32_t mode);
    uint32_t (*get_upscaler_backend)(void);
    void     (*set_upscaler_backend)(uint32_t backend);
    float    (*get_upscaler_scale)(void);
    void     (*set_upscaler_scale)(float scale);
    uint32_t (*get_dlss_preset)(void);
    void     (*set_dlss_preset)(uint32_t preset_idx);
    float    (*get_sharpness)(void);
    void     (*set_sharpness)(float sharpness);
    uint32_t (*get_frame_gen)(void);
    uint32_t (*set_frame_gen)(uint32_t extra_frames);
    uint32_t (*get_fg_backend)(void);
    void     (*set_fg_backend)(uint32_t backend);
    uint32_t (*get_reflex)(void);
    void     (*set_reflex)(uint32_t mode);
    uint32_t (*get_texture_detail)(void);
    void     (*set_texture_detail)(uint32_t drop_level);
    uint32_t (*get_vram_budget_mb)(void);
    void     (*set_vram_budget_mb)(uint32_t mb);
    uint32_t (*get_mouse_sens_x100)(void);
    void     (*set_mouse_sens_x100)(uint32_t x100);
    void     (*persist_config)(void);
    void     (*save_and_restart)(void);

    /* Live RAGE 0x6F8 Engine Settings API */
    uint32_t (*rage_setting_count)(void);
    uint32_t (*rage_setting_desc)(uint32_t index, RageSettingDesc* out_desc);
    uint32_t (*rage_setting_choice)(uint32_t index, uint32_t choice_index, RageSettingChoice* out_choice);
    uint32_t (*rage_setting_get)(const char* key, double* out_value, uint8_t* out_is_override);
    uint32_t (*rage_setting_set)(const char* key, double value);
    void     (*rage_setting_reset)(const char* key);
    void     (*rage_setting_reset_all)(void);
    void     (*rage_apply_preset)(uint32_t preset_id);
    int32_t  (*rage_current_preset)(void);

    /* World, Player & Teleport API */
    uint32_t (*is_ingame)(void);
    uint32_t (*is_warp_busy)(void);
    uint32_t (*get_player_pos)(float* out_x, float* out_y, float* out_z);
    uint32_t (*warp_to)(const char* label, float x, float y, float z, float heading_deg);
    uint32_t (*warp_to_waypoint)(void);
    void     (*register_tick)(YellowstoneTickFn cb, void* user_data);

    /* Safe Prologue-Verified Detour Helper */
    uint32_t (*install_detour)(
        size_t rva,
        const uint8_t* expected_prologue,
        size_t prologue_len,
        const void* detour_fn,
        size_t* out_orig);
} YellowstoneModApi;

#ifdef __cplusplus
}
#endif
