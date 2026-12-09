//! NVIDIA Driver Settings (DRS) shader heap configuration for `game_pc_native.exe`.
//!
//! NVIDIA's D3D12 driver keeps compiled GPU pipeline code in a fixed 512 MiB per-app
//! shader heap by default. During extended open-world gameplay in RAGE 1.0.2.1,
//! thousands of unique graphics/compute/raytracing pipelines overflow that 512 MiB
//! heap and trigger `DXGI_ERROR_DEVICE_REMOVED` (`0x887A0005`) outside any command
//! list (zero page faults, zero DRED breadcrumbs).
//!
//! Setting NVIDIA DRS DWORD `0x001ABC0F` to 2048 MiB (`0x80000000`) on a profile
//! bound to `game_pc_native.exe` prevents the 10-minute device-removed crash
//! without requiring manual NVIDIA Profile Inspector edits.

use std::ffi::c_void;

/// NVIDIA DRS setting ID: D3D12 shader heap size in bytes (DWORD).
pub const SHADER_HEAP_SETTING: u32 = 0x001A_BC0F;
/// Yellowstone Native PC NVIDIA DRS profile name.
pub const PROFILE_NAME: &str = "Yellowstone Native PC (shader heap)";
/// Default native PC game executable name.
pub const DEFAULT_EXE: &str = "game_pc_native.exe";
/// Recommended shader heap size in MiB (fits in u32 bytes: 2048 << 20 = 0x8000_0000).
pub const RECOMMENDED_MB: u32 = 2048;
/// Supported shader heap sizes in MiB.
pub const SIZES_MB: [u32; 2] = [1024, 2048];

const UNICODE_LEN: usize = 2048;
type Unicode = [u16; UNICODE_LEN];

const OK: i32 = 0;
const INVALID_USER_PRIVILEGE: i32 = -137;
const SETTING_NOT_FOUND: i32 = -160;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;

const fn version<T>(v: u32) -> u32 {
    size_of::<T>() as u32 | (v << 16)
}

#[repr(C)]
struct Profile {
    version: u32,
    name: Unicode,
    gpu_support: u32,
    is_predefined: u32,
    num_apps: u32,
    num_settings: u32,
}

#[repr(C)]
struct Application {
    version: u32,
    is_predefined: u32,
    app_name: Unicode,
    friendly_name: Unicode,
    launcher: Unicode,
}

#[repr(C)]
struct Setting {
    version: u32,
    name: Unicode,
    id: u32,
    kind: u32,
    location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: [u8; 4100],
    current: [u8; 4100],
}

const _: () = assert!(size_of::<Profile>() == 4116);
const _: () = assert!(size_of::<Application>() == 12296);
const _: () = assert!(size_of::<Setting>() == 12320);

/// Result of querying an executable's NVIDIA DRS shader heap configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NvProfileStatus {
    /// `nvapi64.dll` is not installed or no NVIDIA GPU is active.
    NoNvidiaDriver,
    /// Executable is attached to an NVIDIA DRS profile with an explicit shader heap size.
    Configured { profile_name: String, mb: u32 },
    /// NVIDIA driver is present, but the executable still uses the default 512 MiB heap.
    Default512 { existing_profile: Option<String> },
    /// Unexpected NvAPI error while querying DRS.
    Error(String),
}

/// Failure modes when modifying the NVIDIA DRS shader heap profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallError {
    /// No NVIDIA driver/GPU present; nothing to configure.
    NoNvidiaDriver,
    /// `NvAPI_DRS_SaveSettings` returned `NVAPI_INVALID_USER_PRIVILEGE (-137)`.
    NeedsElevation(String),
    /// Any other NvAPI or argument error.
    Other(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoNvidiaDriver => write!(f, "no NVIDIA driver detected"),
            Self::NeedsElevation(s) | Self::Other(s) => write!(f, "{s}"),
        }
    }
}

fn unicode(s: &str) -> Box<Unicode> {
    let mut out = Box::new([0u16; UNICODE_LEN]);
    for (slot, unit) in out.iter_mut().take(UNICODE_LEN - 1).zip(s.encode_utf16()) {
        *slot = unit;
    }
    out
}

fn from_unicode(s: &Unicode) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

fn zeroed<T>() -> Box<T> {
    // SAFETY: all DRS structs here are plain integer/array repr(C) POD layouts.
    unsafe { Box::new(std::mem::zeroed()) }
}

pub const fn bytes_of(mb: u32) -> u32 {
    mb << 20
}

type Session = *mut c_void;
type Handle = *mut c_void;

struct Api {
    create_session: unsafe extern "C" fn(*mut Session) -> i32,
    destroy_session: unsafe extern "C" fn(Session) -> i32,
    load_settings: unsafe extern "C" fn(Session) -> i32,
    save_settings: unsafe extern "C" fn(Session) -> i32,
    find_profile: unsafe extern "C" fn(Session, *const u16, *mut Handle) -> i32,
    create_profile: unsafe extern "C" fn(Session, *mut Profile, *mut Handle) -> i32,
    delete_profile: unsafe extern "C" fn(Session, Handle) -> i32,
    create_application: unsafe extern "C" fn(Session, Handle, *mut Application) -> i32,
    find_application: unsafe extern "C" fn(Session, *const u16, *mut Handle, *mut Application) -> i32,
    set_setting: unsafe extern "C" fn(Session, Handle, *mut Setting) -> i32,
    get_setting: unsafe extern "C" fn(Session, Handle, u32, *mut Setting) -> i32,
    get_profile_info: unsafe extern "C" fn(Session, Handle, *mut Profile) -> i32,
}

impl Api {
    fn load() -> Result<Self, InstallError> {
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(InstallError::NoNvidiaDriver);
        }
        let Some(query_raw) =
            (unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) })
        else {
            return Err(InstallError::Other(
                "nvapi64.dll does not export nvapi_QueryInterface".to_owned(),
            ));
        };
        let query: unsafe extern "C" fn(u32) -> *mut c_void =
            unsafe { std::mem::transmute(query_raw) };
        let get = |id: u32, what: &str| -> Result<*mut c_void, InstallError> {
            let f = unsafe { query(id) };
            if f.is_null() {
                Err(InstallError::Other(format!(
                    "NVIDIA driver does not expose {what}"
                )))
            } else {
                Ok(f)
            }
        };
        let initialize = get(0x0150_E828, "NvAPI_Initialize")?;
        let status = unsafe {
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(initialize)()
        };
        if status != OK {
            return Err(InstallError::NoNvidiaDriver);
        }
        unsafe {
            Ok(Self {
                create_session: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut Session) -> i32,
                >(get(0x0694_D52E, "NvAPI_DRS_CreateSession")?),
                destroy_session: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session) -> i32,
                >(get(0xDAD9_CFF8, "NvAPI_DRS_DestroySession")?),
                load_settings: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session) -> i32,
                >(get(0x375D_BD6B, "NvAPI_DRS_LoadSettings")?),
                save_settings: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session) -> i32,
                >(get(0xFCBC_7E14, "NvAPI_DRS_SaveSettings")?),
                find_profile: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, *const u16, *mut Handle) -> i32,
                >(get(0x7E4A_9A0B, "NvAPI_DRS_FindProfileByName")?),
                create_profile: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, *mut Profile, *mut Handle) -> i32,
                >(get(0xCC17_6068, "NvAPI_DRS_CreateProfile")?),
                delete_profile: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, Handle) -> i32,
                >(get(0x1709_3206, "NvAPI_DRS_DeleteProfile")?),
                create_application: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, Handle, *mut Application) -> i32,
                >(get(0x4347_A9DE, "NvAPI_DRS_CreateApplication")?),
                find_application: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, *const u16, *mut Handle, *mut Application) -> i32,
                >(get(0xEEE5_66B2, "NvAPI_DRS_FindApplicationByName")?),
                set_setting: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, Handle, *mut Setting) -> i32,
                >(get(0x577D_D202, "NvAPI_DRS_SetSetting")?),
                get_setting: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, Handle, u32, *mut Setting) -> i32,
                >(get(0x73BF_8338, "NvAPI_DRS_GetSetting")?),
                get_profile_info: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(Session, Handle, *mut Profile) -> i32,
                >(get(0x61CD_6FD6, "NvAPI_DRS_GetProfileInfo")?),
            })
        }
    }
}

struct Drs {
    api: Api,
    session: Session,
}

impl Drs {
    fn open() -> Result<Self, InstallError> {
        let api = Api::load()?;
        let mut session: Session = std::ptr::null_mut();
        let status = unsafe { (api.create_session)(&mut session) };
        if status != OK {
            return Err(InstallError::Other(format!(
                "NvAPI_DRS_CreateSession failed ({status})"
            )));
        }
        let drs = Self { api, session };
        let status = unsafe { (drs.api.load_settings)(drs.session) };
        if status != OK {
            return Err(InstallError::Other(format!(
                "NvAPI_DRS_LoadSettings failed ({status})"
            )));
        }
        Ok(drs)
    }

    fn find_profile(&self, name: &str) -> Result<Option<Handle>, InstallError> {
        let name = unicode(name);
        let mut handle: Handle = std::ptr::null_mut();
        match unsafe { (self.api.find_profile)(self.session, name.as_ptr(), &mut handle) } {
            OK => Ok(Some(handle)),
            PROFILE_NOT_FOUND => Ok(None),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_FindProfileByName failed ({status})"
            ))),
        }
    }

    fn profile_of(&self, exe: &str) -> Result<Option<(Handle, String)>, InstallError> {
        let name = unicode(exe);
        let mut handle: Handle = std::ptr::null_mut();
        let mut app = zeroed::<Application>();
        app.version = version::<Application>(1);
        match unsafe {
            (self.api.find_application)(self.session, name.as_ptr(), &mut handle, &mut *app)
        } {
            OK => Ok(Some((handle, self.profile_name(handle)?))),
            EXECUTABLE_NOT_FOUND => Ok(None),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_FindApplicationByName({exe}) failed ({status})"
            ))),
        }
    }

    fn profile_name(&self, handle: Handle) -> Result<String, InstallError> {
        let mut info = zeroed::<Profile>();
        info.version = version::<Profile>(1);
        let status = unsafe { (self.api.get_profile_info)(self.session, handle, &mut *info) };
        if status != OK {
            return Err(InstallError::Other(format!(
                "NvAPI_DRS_GetProfileInfo failed ({status})"
            )));
        }
        Ok(from_unicode(&info.name))
    }

    fn heap(&self, profile: Handle) -> Result<Option<u32>, InstallError> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        match unsafe {
            (self.api.get_setting)(self.session, profile, SHADER_HEAP_SETTING, &mut *setting)
        } {
            OK => Ok(Some(u32::from_le_bytes(
                setting.current[..4].try_into().expect("4 bytes"),
            ))),
            SETTING_NOT_FOUND => Ok(None),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_GetSetting failed ({status})"
            ))),
        }
    }

    fn set_heap(&self, profile: Handle, bytes: u32) -> Result<(), InstallError> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        setting.id = SHADER_HEAP_SETTING;
        setting.kind = 0; // NVDRS_DWORD_TYPE
        setting.current[..4].copy_from_slice(&bytes.to_le_bytes());
        match unsafe { (self.api.set_setting)(self.session, profile, &mut *setting) } {
            OK => Ok(()),
            INVALID_USER_PRIVILEGE => Err(InstallError::NeedsElevation(
                "Administrator permission required to modify NVIDIA driver profile".to_owned(),
            )),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_SetSetting failed ({status})"
            ))),
        }
    }

    fn create_profile(&self, name: &str) -> Result<Handle, InstallError> {
        let mut profile = zeroed::<Profile>();
        profile.version = version::<Profile>(1);
        profile.name = *unicode(name);
        let mut handle: Handle = std::ptr::null_mut();
        match unsafe { (self.api.create_profile)(self.session, &mut *profile, &mut handle) } {
            OK => Ok(handle),
            INVALID_USER_PRIVILEGE => Err(InstallError::NeedsElevation(
                "Administrator permission required to create NVIDIA driver profile".to_owned(),
            )),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_CreateProfile failed ({status})"
            ))),
        }
    }

    fn add_app(&self, profile: Handle, exe: &str) -> Result<(), InstallError> {
        let mut app = zeroed::<Application>();
        app.version = version::<Application>(1);
        app.app_name = *unicode(exe);
        app.friendly_name = *unicode(exe);
        match unsafe { (self.api.create_application)(self.session, profile, &mut *app) } {
            OK => Ok(()),
            INVALID_USER_PRIVILEGE => Err(InstallError::NeedsElevation(
                "Administrator permission required to attach executable to NVIDIA profile".to_owned(),
            )),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_CreateApplication({exe}) failed ({status})"
            ))),
        }
    }

    fn delete_profile(&self, profile: Handle) -> Result<(), InstallError> {
        match unsafe { (self.api.delete_profile)(self.session, profile) } {
            OK => Ok(()),
            INVALID_USER_PRIVILEGE => Err(InstallError::NeedsElevation(
                "Administrator permission required to delete NVIDIA driver profile".to_owned(),
            )),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_DeleteProfile failed ({status})"
            ))),
        }
    }

    fn save(&self) -> Result<(), InstallError> {
        match unsafe { (self.api.save_settings)(self.session) } {
            OK => Ok(()),
            INVALID_USER_PRIVILEGE => Err(InstallError::NeedsElevation(
                "Administrator permission required to save NVIDIA driver profile".to_owned(),
            )),
            status => Err(InstallError::Other(format!(
                "NvAPI_DRS_SaveSettings failed ({status})"
            ))),
        }
    }
}

impl Drop for Drs {
    fn drop(&mut self) {
        unsafe { (self.api.destroy_session)(self.session) };
    }
}

/// Normalize an executable path/name down to its bare `.exe` filename.
pub fn normalize_exe_name(exe: &str) -> String {
    let base = exe.rsplit(['\\', '/']).next().unwrap_or(exe).trim();
    if base.is_empty() {
        return DEFAULT_EXE.to_owned();
    }
    if base.to_ascii_lowercase().ends_with(".exe") {
        base.to_owned()
    } else {
        format!("{base}.exe")
    }
}

/// Query the current NVIDIA DRS shader heap status for `exe` (read-only).
pub fn query_status(exe: &str) -> NvProfileStatus {
    let exe = normalize_exe_name(exe);
    let drs = match Drs::open() {
        Ok(d) => d,
        Err(InstallError::NoNvidiaDriver) => return NvProfileStatus::NoNvidiaDriver,
        Err(e) => return NvProfileStatus::Error(e.to_string()),
    };
    match drs.profile_of(&exe) {
        Ok(Some((handle, profile_name))) => match drs.heap(handle) {
            Ok(Some(bytes)) if bytes > 0 => NvProfileStatus::Configured {
                profile_name,
                mb: bytes >> 20,
            },
            Ok(_) => NvProfileStatus::Default512 {
                existing_profile: Some(profile_name),
            },
            Err(e) => NvProfileStatus::Error(e.to_string()),
        },
        Ok(None) => NvProfileStatus::Default512 {
            existing_profile: None,
        },
        Err(e) => NvProfileStatus::Error(e.to_string()),
    }
}

/// Ensure `exe` has an NVIDIA DRS shader heap of at least `mb` MiB (`1024` or `2048`).
///
/// If `exe` already has a shader heap >= `mb` MiB, returns `Ok` without writing to DRS.
pub fn ensure_shader_heap(exe: &str, mb: u32) -> Result<String, InstallError> {
    if !SIZES_MB.contains(&mb) {
        return Err(InstallError::Other(format!(
            "unsupported shader heap size {mb} MiB (expected 1024 or 2048)"
        )));
    }
    let exe = normalize_exe_name(exe);
    let bytes = bytes_of(mb);
    let drs = Drs::open()?;

    if let Some((handle, name)) = drs.profile_of(&exe)? {
        if let Some(existing) = drs.heap(handle)? {
            if existing >= bytes {
                return Ok(format!(
                    "{exe}: NVIDIA shader heap already {} MiB (profile \"{name}\")",
                    existing >> 20
                ));
            }
        }
        if name == PROFILE_NAME {
            drs.set_heap(handle, bytes)?;
            drs.save()?;
            return Ok(format!(
                "{exe}: updated \"{PROFILE_NAME}\" shader heap to {mb} MiB (0x{bytes:08X})"
            ));
        }
        // Exe is already bound to another profile: update the shader heap setting in place
        // rather than colliding with NVIDIA's one-profile-per-exe rule.
        drs.set_heap(handle, bytes)?;
        drs.save()?;
        return Ok(format!(
            "{exe}: updated existing profile \"{name}\" shader heap to {mb} MiB (0x{bytes:08X})"
        ));
    }

    let ours = match drs.find_profile(PROFILE_NAME)? {
        Some(handle) => handle,
        None => drs.create_profile(PROFILE_NAME)?,
    };
    drs.set_heap(ours, bytes)?;
    drs.add_app(ours, &exe)?;
    drs.save()?;
    Ok(format!(
        "{exe}: registered in \"{PROFILE_NAME}\" with {mb} MiB shader heap (0x{bytes:08X})"
    ))
}

/// Remove the `"Yellowstone Native PC (shader heap)"` NVIDIA DRS profile if present.
pub fn remove_profile() -> Result<String, InstallError> {
    let drs = Drs::open()?;
    match drs.find_profile(PROFILE_NAME)? {
        Some(handle) => {
            drs.delete_profile(handle)?;
            drs.save()?;
            Ok(format!(
                "removed NVIDIA profile \"{PROFILE_NAME}\"; driver default (512 MiB) restored"
            ))
        }
        None => Ok(format!(
            "NVIDIA profile \"{PROFILE_NAME}\" is not present; nothing to remove"
        )),
    }
}
