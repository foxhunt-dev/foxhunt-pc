//! Native PC Streamed Geometry Pieces & Write-Combined Buffer Hooks (`pieces` + `wcheap`).
//!
//! Replaces RAGE 1.0.2.1's 6 buffer-address functions via pre-relocated `.recomp` trampolines
//! (paired with the 13 `pieces.load` `+0x18 -> +0x38` binary patches already baked into
//! `game_pc_native.exe`) so streamed vertex/index/constant buffers live directly on discrete
//! VRAM (`foxhunt_gpu::pieces`) with zero redundant CPU->GPU shadow copies, and write-combined
//! heap buffers finalize cleanly (`foxhunt_gpu::wcheap`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::heap_events::InstallHookFn;

// Verified RAGE 1.0.2.1 `.recomp` replacement RVAs
const RVA_CREATE: u32 = 0x0006_DC20;
const RVA_LOCK: u32 = 0x0512_1690;
const RVA_GRAPHICS_ROOT_VIEW: u32 = 0x04F8_0240;
const RVA_COMPUTE_ROOT_VIEW: u32 = 0x0248_FF90;
const RVA_BVH_GEOMETRY: u32 = 0x04EE_0430;
const RVA_UAV_ALIAS: u32 = 0x006E_B570;

// Verified RAGE 1.0.2.1 `wcheap` detour RVAs
const RVA_RELEASE_PARTS: u32 = 0x04FA_FE10;
const RVA_TEX_UNLOCK: u32 = 0x04E8_ABE0;
const RVA_RING_FILL: u32 = 0x0249_59D0;
const RVA_TAKEN_RINGS: [u32; 4] = [0x05D1_58A0, 0x0022_C990, 0x015E_1170, 0x00CB_C970];
const RVA_OBJECT_RINGS: [u32; 1] = [0x00CB_BFE0];
const RVA_BUFFER_RELEASE: u32 = 0x04FA_FDB0;

// Verified RAGE 1.0.2.1 internal helper function RVAs
const CALL_ALLOC_GPU_MEMORY: usize = 0x0247_4690;
const CALL_FREE_GPU_MEMORY: usize = 0x0010_86B0;
const CALL_WANTS_D3D_RESOURCE: usize = 0x055A_C2B0;
const CALL_CHECK_HRESULT: usize = 0x04E9_B660;
const CALL_VIEW_POOL_ALLOC: usize = 0x0006_DE60;
const CALL_TRANSIENT_PAGE_RELEASE: usize = 0x04DA_9F50;
const CALL_PLANE_LAYOUT: usize = 0x0512_1980;
const CALL_BITS_PER_ELEMENT: usize = 0x04D9_F3C0;
const CALL_NEW_RW: usize = 0x006E_BAA0;
const CALL_ALIAS_MAKE_VIEWS: usize = 0x006E_B6B0;
const CALL_ALIAS_VIEWS_RELEASE: usize = 0x0119_0230;
const CALL_BUFFER_RELEASE: usize = 0x04FA_F600;

// Verified RAGE 1.0.2.1 global RVAs
const GLOB_DEVICE: usize = 0x075D_F048;
const GLOB_DEVICE_MAIN: usize = 0x0875_9D00;
const GLOB_RESOURCE_IID: usize = 0x063F_A690;
const GLOB_BUFFER_DESC: usize = 0x0615_C080;
const GLOB_WINDOW_A: usize = 0x09E1_DAC0;
const GLOB_WINDOW_SIZE: usize = 0x09E1_DAC8;
const GLOB_WINDOW_B: usize = 0x09E1_DAD0;
const GLOB_PLACED_VTABLE: usize = 0x061E_0350;
const GLOB_VERTEX_VTABLE: usize = 0x065F_6FB0;

// Context field offsets
const GFX_ADDR_AT: usize = 0xDA40;
const GFX_SIZE_AT: usize = 0xDA60;
const GFX_DIRTY_AT: usize = 0x24;
const GFX_PAGE_AT: usize = 0x4_7A00;
const CMP_ADDR_AT: usize = 0xDAC0;
const CMP_SIZE_AT: usize = 0xDAE0;
const CMP_DIRTY_AT: usize = 0x1_252C;

static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static WCHEAP_LOCKS: AtomicBool = AtomicBool::new(false);
static WCHEAP_CREATES: AtomicBool = AtomicBool::new(false);
static PIECES_CREATED: AtomicU64 = AtomicU64::new(0);

static RELEASE_PARTS_ORIG: AtomicUsize = AtomicUsize::new(0);
static TEX_UNLOCK_ORIG: AtomicUsize = AtomicUsize::new(0);
static RING_FILL_ORIG: AtomicUsize = AtomicUsize::new(0);
static TAKEN_RINGS_ORIG: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static OBJECT_RINGS_ORIG: [AtomicUsize; 1] = [const { AtomicUsize::new(0) }; 1];
static BUFFER_RELEASE_ORIG: AtomicUsize = AtomicUsize::new(0);

pub fn pieces_created() -> u64 {
    PIECES_CREATED.load(Ordering::Relaxed)
}

#[inline]
unsafe fn get<T: Copy>(at: usize) -> T {
    unsafe { (at as *const T).read_unaligned() }
}

#[inline]
unsafe fn put<T>(at: usize, value: T) {
    unsafe { (at as *mut T).write_unaligned(value) }
}

#[inline]
fn base() -> usize {
    IMAGE_BASE.load(Ordering::Acquire)
}

#[inline]
fn global_u64(rva: usize) -> u64 {
    unsafe { get::<u64>(base() + rva) }
}

#[inline]
fn b_to_a(x: u64) -> u64 {
    let a = global_u64(GLOB_WINDOW_A);
    let size = global_u64(GLOB_WINDOW_SIZE);
    let b = global_u64(GLOB_WINDOW_B);
    if x >= b && x < b.wrapping_add(size) {
        x - b + a
    } else {
        x
    }
}

#[inline]
fn check_hr(hr: i32) {
    let f: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(base() + CALL_CHECK_HRESULT) };
    f(hr as u32 as u64);
}

#[inline]
unsafe fn resource_at(resource: *const u8) -> foxhunt_gpu::wcheap::Resource {
    unsafe {
        let count = resource.add(8).cast::<u32>().read_unaligned() as usize;
        let stride = (resource.add(0xC).cast::<u16>().read_unaligned() & 0xFFF) as usize;
        foxhunt_gpu::wcheap::Resource {
            mem_flags: resource.add(0x10).cast::<u16>().read_unaligned(),
            bind: resource.add(0xE).cast::<u16>().read_unaligned(),
            memory: resource.add(0x18).cast::<u64>().read_unaligned() as usize,
            len: count * stride,
        }
    }
}

#[inline]
unsafe fn lock_at(lock: *const u8) -> foxhunt_gpu::wcheap::Lock {
    unsafe {
        let resource = lock.add(0x30).cast::<u64>().read_unaligned() as *const u8;
        foxhunt_gpu::wcheap::Lock {
            ptr: lock.cast::<u64>().read_unaligned() as usize,
            size: lock.add(0x18).cast::<u32>().read_unaligned() as usize,
            mode: lock.add(0x3C).read(),
            resource: (!resource.is_null()).then(|| resource_at(resource)),
        }
    }
}

// ===========================================================================
// 1. Pieces Replacements (6 functions)
// ===========================================================================

extern "system" fn create(buf: usize, init: usize) -> u64 {
    let wcheap = WCHEAP_CREATES.load(Ordering::Relaxed);
    let (allocates, data) = if init == 0 {
        (true, false)
    } else {
        unsafe { (get::<u64>(init + 0x10) == 0, get::<u64>(init) != 0) }
    };
    if wcheap {
        let before = unsafe { resource_at(buf as *const u8) };
        foxhunt_gpu::wcheap::creating(before.bind, before.mem_flags, allocates, data);
    }
    let ok = unsafe { create_buffer(buf, init) };
    if wcheap {
        if ok {
            let resource = unsafe { resource_at(buf as *const u8) };
            if allocates {
                foxhunt_gpu::wcheap::created(resource, data);
            } else {
                foxhunt_gpu::wcheap::created_borrowed(resource);
            }
        }
        foxhunt_gpu::wcheap::create_ended(ok);
    }
    u64::from(ok)
}

unsafe fn create_buffer(buf: usize, init: usize) -> bool {
    let img = base();
    unsafe {
        let bind = get::<u16>(buf + 0xE);
        let size = get::<u32>(buf + 8).wrapping_mul(u32::from(get::<u16>(buf + 0xC) & 0xFFF));
        let rounded = if bind & 4 != 0 || bind & 3 != 0 {
            size.wrapping_add(15) & !15
        } else {
            size
        };
        let mut desc = [0u8; 64];
        desc[0..4].copy_from_slice(&1u32.to_le_bytes());
        desc[16..24].copy_from_slice(&u64::from(rounded).to_le_bytes());
        desc[24..32].copy_from_slice(&0x1_0001_0000_0001u64.to_le_bytes());
        let shape = global_u64(GLOB_BUFFER_DESC);
        desc[32..40].copy_from_slice(&shape.to_le_bytes());
        desc[40..48].copy_from_slice(&shape.to_le_bytes());
        let flags = ((u32::from(bind) >> 5) | (u32::from(bind) << 13)) & 0x20004;
        desc[48..52].copy_from_slice(&flags.to_le_bytes());

        let memory = if init == 0 || get::<u64>(init + 0x10) == 0 {
            let mem_flags = get::<u8>(buf + 0x10);
            let alloc: extern "system" fn(u64, u64, u64, u64) -> u64 =
                std::mem::transmute(img + CALL_ALLOC_GPU_MEMORY);
            let memory = alloc(u64::from((mem_flags >> 3) & 3), u64::from(mem_flags & 3), u64::from(size), 16);
            if memory == 0 {
                return false;
            }
            put::<u8>(buf + 0x10, get::<u8>(buf + 0x10) | 4);
            if init != 0 && get::<u64>(init) != 0 {
                std::ptr::copy_nonoverlapping(
                    get::<u64>(init) as *const u8,
                    memory as *mut u8,
                    get::<u64>(init + 8) as usize,
                );
            }
            memory
        } else {
            get::<u64>(init + 0x10)
        };

        let mut piece = None;
        let (gpu, system) = if foxhunt_gpu::pieces::holds(memory, 1) {
            (memory, foxhunt_gpu::pieces::system(memory).unwrap_or(memory))
        } else {
            piece = foxhunt_gpu::pieces::make(buf, get::<usize>(buf), memory as usize, size as usize, bind);
            if piece.is_some() {
                PIECES_CREATED.fetch_add(1, Ordering::Relaxed);
            }
            (piece.unwrap_or(memory), memory)
        };

        let wants: extern "system" fn(usize) -> u64 = std::mem::transmute(img + CALL_WANTS_D3D_RESOURCE);
        if wants(buf) & 0xff != 0 {
            let device = global_u64(GLOB_DEVICE) as usize;
            let make: extern "system" fn(usize, u64, *const u8, u32, usize, usize, usize) -> i32 =
                std::mem::transmute(get::<usize>(get::<usize>(device) + 0x428));
            let hr = make(device, gpu, desc.as_ptr(), u32::MAX, 0, img + GLOB_RESOURCE_IID, buf + 0x20);
            check_hr(hr);
            if hr < 0 {
                let mem_flags = get::<u16>(buf + 0x10);
                if mem_flags & 4 != 0 {
                    let free: extern "system" fn(u64, u64) -> u64 =
                        std::mem::transmute(img + CALL_FREE_GPU_MEMORY);
                    free(u64::from(mem_flags & 3), memory);
                }
                if let Some(p) = piece {
                    foxhunt_gpu::pieces::unmade(p);
                }
                return false;
            }
        } else {
            put::<u64>(buf + 0x20, 0);
        }

        put::<u64>(buf + 0x18, system);
        put::<u64>(buf + 0x38, gpu);

        if bind & 4 != 0 {
            let mut slot = [0u64; 7];
            let alloc: extern "system" fn(*mut u64) -> u64 = std::mem::transmute(img + CALL_VIEW_POOL_ALLOC);
            alloc(slot.as_mut_ptr());
            let record = slot[0];
            put::<u64>(buf + 0x38, record);
            let main = global_u64(GLOB_DEVICE_MAIN) as usize;
            if get::<u8>(main + 0x18) != 0 {
                let view: [u64; 2] = [gpu, u64::from(rounded)];
                let write: extern "system" fn(usize, *const u64, u64) -> u64 =
                    std::mem::transmute(get::<usize>(get::<usize>(main) + 0x88));
                write(main, view.as_ptr(), record);
            } else {
                put::<u64>(record as usize, gpu.wrapping_add(1 << 52));
                put::<u64>(
                    record as usize + 8,
                    ((u64::from(rounded) + 15) >> 4) | 0x2_403C_0000_0000,
                );
            }
        }
        true
    }
}

extern "system" fn graphics_root_view(context: usize, address: u64, size: u64) -> u64 {
    let img = base();
    unsafe {
        let page = get::<u64>(context + GFX_PAGE_AT);
        put::<u64>(context + GFX_PAGE_AT, 0);
        if page != 0 {
            let release: extern "system" fn(usize, u64) -> u64 =
                std::mem::transmute(img + CALL_TRANSIENT_PAGE_RELEASE);
            release(context, page);
        }
        let size = u64::from(size as u32);
        put::<u64>(context + GFX_ADDR_AT, address);
        put::<u64>(context + GFX_SIZE_AT, size);
        put::<u8>(context + GFX_DIRTY_AT, get::<u8>(context + GFX_DIRTY_AT) | 0x10);
        foxhunt_gpu::rootsize::learned(false, address, size);
        size
    }
}

extern "system" fn compute_root_view(context: usize, address: u64, size: u64) -> u64 {
    unsafe {
        let size = u64::from(size as u32);
        put::<u64>(context + CMP_ADDR_AT, address);
        put::<u64>(context + CMP_SIZE_AT, size);
        put::<u8>(context + CMP_DIRTY_AT, get::<u8>(context + CMP_DIRTY_AT) | 0x10);
        foxhunt_gpu::rootsize::learned(true, address, size);
        size
    }
}

extern "system" fn bvh_geometry(out: usize, geometry: usize, opaque: u64, own_format: u64) -> u64 {
    unsafe {
        let packed = get::<usize>(geometry + 0x40);
        let vb = get::<usize>(geometry + 8);
        let ib = get::<usize>(geometry + 0x10);
        let indices = if packed != 0 {
            (get::<u32>(packed + 0xA) & 0x7F_FFFF).wrapping_mul(3)
        } else {
            get::<u32>(ib + 8)
        };
        let format = get::<usize>(vb + 0x40);
        let flags = ((opaque as u8).wrapping_add(opaque as u8) | (get::<u8>(out) & 0xF8)).wrapping_add(1);
        put::<u8>(out, flags);
        put::<u64>(out + 8, get::<u64>(vb + 0x38));
        put::<u8>(out + 0x18, 6);
        put::<u16>(out + 0x1A, 12);
        put::<u32>(out + 0x24, get::<u32>(format));
        put::<u32>(out + 0x1C, get::<u32>(format + 0x138) >> 10);
        put::<u32>(out + 0x20, indices);
        if packed != 0 || ib == 0 {
            put::<u64>(out + 0x10, 0);
            put::<u8>(out + 0x19, 0x39);
        } else {
            put::<u64>(out + 0x10, get::<u64>(ib + 0x38));
            put::<u8>(out + 0x19, if get::<u16>(ib + 0xC) & 0xFFF == 2 { 0x39 } else { 0x2A });
        }
        put::<u64>(out + 0x28, 0);
        if own_format as u8 != 0 {
            put::<u8>(out + 0x18, get::<u8>(format + 0x104));
            put::<u16>(out + 0x1A, u16::from(get::<u8>(format + 0xD0)));
        }
        if packed != 0 {
            put::<u64>(out + 0x10, get::<u64>(get::<usize>(packed) + 0x38));
            put::<u8>(out + 0x19, 0x35);
        }
        put::<u64>(out + 0x28, 0);
    }
    0
}

extern "system" fn uav_alias(slot: usize, key: u64, source: usize) -> u64 {
    let img = base();
    unsafe {
        let size = get::<u32>(source + 0x28);
        let buffer = get::<usize>(source + 0x10);
        let mut init = [0u8; 0x28];
        if buffer != 0 {
            let memory = foxhunt_gpu::pieces::alias_source(buffer, u64::from(size)).unwrap_or(get::<u64>(buffer + 0x18));
            init[0x10..0x18].copy_from_slice(&memory.to_le_bytes());
            init[0x18..0x20].copy_from_slice(&u64::from(size).to_le_bytes());
        } else {
            let from = get::<u64>(source + 0x18);
            if from == 0 {
                return 0;
            }
            init[0..8].copy_from_slice(&from.to_le_bytes());
            init[8..0x10].copy_from_slice(&u64::from(size).to_le_bytes());
        }
        let bits: extern "system" fn(u64) -> u64 = std::mem::transmute(img + CALL_BITS_PER_ELEMENT);
        let stride = (bits(0x39) as u32) >> 3;
        let new_rw: extern "system" fn(u64, u64, u64, *const u8, u64, u64, u64, u64, u64) -> usize =
            std::mem::transmute(img + CALL_NEW_RW);
        let made = new_rw(u64::from(size >> 1), u64::from(stride), 0, init.as_ptr(), 0x88, 0, 0xFF, 0x39, 0);
        put::<usize>(slot + 0x10, made);
        let views_release: extern "system" fn(usize) -> u64 = std::mem::transmute(img + CALL_ALIAS_VIEWS_RELEASE);
        let counted = &*((slot + 8) as *const std::sync::atomic::AtomicU32);
        if made == 0 {
            put::<u64>(slot, 0);
            counted.swap(0, Ordering::SeqCst);
            views_release(slot + 0x18);
            put::<usize>(slot + 0x10, 0);
            return 0;
        }
        let make_views: extern "system" fn(usize, usize) -> u64 = std::mem::transmute(img + CALL_ALIAS_MAKE_VIEWS);
        make_views(slot + 0x18, made);
        if get::<u64>(slot + 0x18) == 0 || get::<u64>(slot + 0x20) == 0 {
            views_release(slot + 0x18);
            let release: extern "system" fn(usize) -> u64 = std::mem::transmute(img + CALL_BUFFER_RELEASE);
            release(get::<usize>(slot + 0x10));
            put::<u64>(slot, 0);
            counted.swap(0, Ordering::SeqCst);
            put::<usize>(slot + 0x10, 0);
            return 0;
        }
        put::<u64>(slot, key);
        counted.swap(1, Ordering::SeqCst);
        1
    }
}

extern "system" fn lock(lock_ptr: usize) -> u64 {
    let ok = unsafe { lock_resource(lock_ptr) };
    if ok && WCHEAP_LOCKS.load(Ordering::Relaxed) {
        foxhunt_gpu::wcheap::locked(unsafe { lock_at(lock_ptr as *const u8) });
    }
    u64::from(ok)
}

unsafe fn lock_resource(lock_ptr: usize) -> bool {
    let img = base();
    unsafe {
        let r = get::<usize>(lock_ptr + 0x30);
        let mem_flags = get::<u16>(r + 0x10);
        let kind = mem_flags & 0x1F80;
        let bytes = get::<u32>(r + 8).wrapping_mul(u32::from(get::<u16>(r + 0xC) & 0xFFF));
        let added = if mem_flags & 0x2040 != 0 {
            u64::from(get::<u32>(r + 0x14))
        } else {
            0
        };

        if kind == 0x980 {
            let sub = get::<u32>(lock_ptr + 0x38);
            let mips = u32::from(get::<u8>(r + 0x42));
            let resource = get::<usize>(r + 0x20);
            let mip = sub % mips;
            let format = get::<u8>(r + 0x3F);
            let planes = if format == 0x14 || format == 0x76 { 2 } else { 1 };
            let slice = sub / mips / planes;
            let arrays = if get::<u8>(r + 0x3E) != 3 {
                u32::from(get::<u16>(r + 0x3C))
            } else {
                1
            };
            let plane = sub / arrays.wrapping_mul(mips);
            let swizzle = (mem_flags & 0xFF00) | (((mem_flags & 0xFF) >> 3) & 3);
            let mut layout = [0u64; 0x6D0 / 8];
            let plane_layout: extern "system" fn(*mut u64, usize, u64, u64, u64) -> u64 =
                std::mem::transmute(img + CALL_PLANE_LAYOUT);
            plane_layout(
                layout.as_mut_ptr(),
                r + 0x38,
                u64::from(get::<u16>(r + 0xE)),
                u64::from(swizzle),
                u64::from(plane),
            );
            let bytes_of = |at: usize| get::<u64>(layout.as_ptr() as usize + at);
            let level = 0x38 + 0x70 * mip as usize;
            let offset = u64::from(slice).wrapping_mul(bytes_of(0x10)).wrapping_add(bytes_of(level + 8));
            let size = bytes_of(level);
            let pitch = get::<u32>(layout.as_ptr() as usize + level + 0x1C);
            let slice_pitch = bytes_of(level + 0x10) as u32;
            let range: [u64; 2] = [u64::from(offset as u32), u64::from((size as u32).wrapping_add(offset as u32))];
            let map: extern "system" fn(usize, u32, *const u64, usize) -> i32 =
                std::mem::transmute(get::<usize>(get::<usize>(resource) + 0x40));
            let hr = map(resource, 0, range.as_ptr(), lock_ptr);
            check_hr(hr);
            if hr < 0 {
                return false;
            }
            put::<u32>(lock_ptr + 8, pitch);
            put::<u32>(lock_ptr + 0xC, slice_pitch);
            put::<u32>(lock_ptr + 0x18, size as u32);
            put::<usize>(lock_ptr + 0x10, resource);
            put::<u64>(lock_ptr, b_to_a(u64::from(offset as u32).wrapping_add(get::<u64>(lock_ptr))));
            return true;
        }

        if kind == 0x1600 && get::<u64>(r + 0x18) != 0 {
            let memory = b_to_a(get::<u64>(r + 0x18));
            put::<u64>(lock_ptr, memory.wrapping_add(u64::from(get::<u32>(lock_ptr + 0x38))));
            put::<u64>(lock_ptr + 8, 0);
            put::<u32>(lock_ptr + 0x18, bytes);
            put::<u64>(lock_ptr + 0x10, 0);
            return true;
        }

        let resource = get::<usize>(r + 0x20);
        if resource == 0 {
            put::<u64>(lock_ptr, get::<u64>(r + 0x18).wrapping_add(added));
            put::<u64>(lock_ptr + 8, 0);
            put::<u32>(lock_ptr + 0x18, bytes);
            put::<u64>(lock_ptr + 0x10, 0);
            return true;
        }

        let range: [u64; 2] = [0, u64::from(bytes)];
        let map: extern "system" fn(usize, u32, *const u64, usize) -> i32 =
            std::mem::transmute(get::<usize>(get::<usize>(resource) + 0x40));
        let hr = map(resource, get::<u32>(lock_ptr + 0x38), range.as_ptr(), lock_ptr);
        check_hr(hr);
        if hr < 0 {
            return false;
        }
        put::<u64>(lock_ptr + 8, 0);
        put::<u32>(lock_ptr + 0x18, bytes);
        put::<usize>(lock_ptr + 0x10, resource);
        put::<u64>(lock_ptr, get::<u64>(lock_ptr).wrapping_add(added));
        true
    }
}

// ===========================================================================
// 2. Write-Combined Heap Finalization Detours (8 functions)
// ===========================================================================

extern "system" fn buffer_parts_released(parts: *const u8) -> u64 {
    let orig: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(RELEASE_PARTS_ORIG.load(Ordering::Acquire)) };
    if !parts.is_null() {
        let (memory, cpu_kind) = unsafe { (parts.add(0x18).cast::<u64>().read_unaligned() as usize, parts.add(0x10).read()) };
        foxhunt_gpu::wcheap::released(memory, cpu_kind);
    }
    orig(parts)
}

extern "system" fn tex_unlocking(lock_ptr: *mut u8) -> u64 {
    let orig: extern "system" fn(*mut u8) -> u64 =
        unsafe { std::mem::transmute(TEX_UNLOCK_ORIG.load(Ordering::Acquire)) };
    if !lock_ptr.is_null() {
        let l = unsafe { lock_at(lock_ptr) };
        foxhunt_gpu::wcheap::unlocking(l);
        foxhunt_gpu::texevents::unlocking(Some(l.mode));
        let r = orig(lock_ptr);
        foxhunt_gpu::texevents::unlocking(None);
        return r;
    }
    orig(lock_ptr)
}

extern "system" fn ring_filled(ring: *mut u8, flags: u32, factory: *const u8) -> u64 {
    let orig: extern "system" fn(*mut u8, u32, *const u8) -> u64 =
        unsafe { std::mem::transmute(RING_FILL_ORIG.load(Ordering::Acquire)) };
    foxhunt_gpu::wcheap::ring_filling(true);
    let r = orig(ring, flags, factory);
    foxhunt_gpu::wcheap::ring_filling(false);
    r
}

extern "system" fn taken_rings_made<const N: usize>(a: u64, b: u64, c: u64, d: u64) -> u64 {
    let orig: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(TAKEN_RINGS_ORIG[N].load(Ordering::Acquire)) };
    foxhunt_gpu::wcheap::taken_rings_making(true);
    let r = orig(a, b, c, d);
    foxhunt_gpu::wcheap::taken_rings_making(false);
    r
}

extern "system" fn object_rings_made<const N: usize>(a: u64, b: u64, c: u64, d: u64) -> u64 {
    let orig: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(OBJECT_RINGS_ORIG[N].load(Ordering::Acquire)) };
    foxhunt_gpu::wcheap::object_rings_making(true);
    let r = orig(a, b, c, d);
    foxhunt_gpu::wcheap::object_rings_making(false);
    r
}

extern "system" fn buffer_released(buffer: *const u8) -> u64 {
    let orig: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(BUFFER_RELEASE_ORIG.load(Ordering::Acquire)) };
    if !buffer.is_null() {
        let resource = unsafe { resource_at(buffer) };
        foxhunt_gpu::pieces::ended(buffer as usize, resource.memory);
        foxhunt_gpu::wcheap::buffer_releasing(resource);
    }
    orig(buffer)
}

// ===========================================================================
// Installer
// ===========================================================================

fn place(install_fn: InstallHookFn, rva: u32, hook: *const c_void, orig_slot: Option<&AtomicUsize>) -> bool {
    let mut orig: *const c_void = std::ptr::null();
    if install_fn(rva, hook, &mut orig) != 0 {
        if let Some(slot) = orig_slot {
            slot.store(orig as usize, Ordering::Release);
        }
        true
    } else {
        false
    }
}

/// Installs all 6 `pieces` replacements and 8 `wcheap` detours (14 hooks total).
pub fn install(image_base: usize, install_fn: InstallHookFn) -> u32 {
    IMAGE_BASE.store(image_base, Ordering::Release);
    let mut count = 0u32;

    // 1. Pieces (6 replacements; the 13 `pieces.load` patches are already baked into game_pc_native.exe)
    foxhunt_gpu::pieces::classes(image_base + GLOB_PLACED_VTABLE, image_base + GLOB_VERTEX_VTABLE);
    let piece_repls: [(u32, *const c_void); 6] = [
        (RVA_CREATE, create as *const c_void),
        (RVA_LOCK, lock as *const c_void),
        (RVA_GRAPHICS_ROOT_VIEW, graphics_root_view as *const c_void),
        (RVA_COMPUTE_ROOT_VIEW, compute_root_view as *const c_void),
        (RVA_BVH_GEOMETRY, bvh_geometry as *const c_void),
        (RVA_UAV_ALIAS, uav_alias as *const c_void),
    ];
    let mut all_pieces = true;
    for (rva, hook) in piece_repls {
        if place(install_fn, rva, hook, None) {
            count += 1;
        } else {
            all_pieces = false;
        }
    }
    if all_pieces {
        foxhunt_gpu::rootsize::hooked();
    }

    // 2. Write-Combined Heap Finalization (8 detours)
    let r_parts = place(install_fn, RVA_RELEASE_PARTS, buffer_parts_released as *const c_void, Some(&RELEASE_PARTS_ORIG));
    let r_unlock = place(install_fn, RVA_TEX_UNLOCK, tex_unlocking as *const c_void, Some(&TEX_UNLOCK_ORIG));
    let r_fill = place(install_fn, RVA_RING_FILL, ring_filled as *const c_void, Some(&RING_FILL_ORIG));
    if r_parts {
        count += 1;
    }
    if r_unlock {
        count += 1;
    }
    if r_fill {
        count += 1;
    }
    if r_parts && r_unlock {
        WCHEAP_LOCKS.store(true, Ordering::Relaxed);
        WCHEAP_CREATES.store(r_fill, Ordering::Relaxed);
    }

    let taken_hooks: [*const c_void; 4] = [
        taken_rings_made::<0> as *const c_void,
        taken_rings_made::<1> as *const c_void,
        taken_rings_made::<2> as *const c_void,
        taken_rings_made::<3> as *const c_void,
    ];
    for (i, (&rva, &hook)) in RVA_TAKEN_RINGS.iter().zip(&taken_hooks).enumerate() {
        if place(install_fn, rva, hook, Some(&TAKEN_RINGS_ORIG[i])) {
            count += 1;
        }
    }
    if place(
        install_fn,
        RVA_OBJECT_RINGS[0],
        object_rings_made::<0> as *const c_void,
        Some(&OBJECT_RINGS_ORIG[0]),
    ) {
        count += 1;
    }
    if place(
        install_fn,
        RVA_BUFFER_RELEASE,
        buffer_released as *const c_void,
        Some(&BUFFER_RELEASE_ORIG),
    ) {
        foxhunt_gpu::wcheap::borrowed_releases_seen();
        count += 1;
    }

    count
}
