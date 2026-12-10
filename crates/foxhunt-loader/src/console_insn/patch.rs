//! Load-time native binary patching for AMD/Zen 2 console instructions that
//! Intel (and older x86-64) CPUs lack.
//!
//! Without this pass, every `clzero` zeroing loop, SSE4a `insertq`/`extrq`,
//! and `monitorx`/`mwaitx` spin-wait raises a Windows kernel-mode
//! `STATUS_ILLEGAL_INSTRUCTION` exception into [`super::emulate`]. Patching
//! them once right after the PE is mapped (before any title thread executes)
//! replaces every verified site with native x86-64 code or a 5-byte `call`
//! into a nearby executable stub page, eliminating VEH traps completely.
//!
//! On hosts whose CPU natively supports every console instruction (e.g. AMD
//! Zen 2+), this pass returns immediately without modifying the image unless
//! `FOXHUNT_FORCE_PATCH_INSNS=1` is set for live verification.

use std::collections::HashMap;
use std::ffi::c_void;

use anyhow::{Result, bail};
use foxhunt_pe::{ImageInfo, layout};
use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, OpKind, Register};
use memchr::memmem;
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::{LINE, field_mask, gpr_number, xmm_number, zero_loop};

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const PAGE: usize = 0x1000;

/// Host CPU support for AMD/Zen 2 console instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostFeatures {
    pub(crate) clzero: bool,
    pub(crate) sse4a: bool,
    pub(crate) monitorx: bool,
    pub(crate) clwb: bool,
}

impl HostFeatures {
    fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::{__cpuid, __cpuid_count};
            let max_std = __cpuid(0).eax;
            let max_ext = __cpuid(0x8000_0000).eax;
            let ext1_ecx = if max_ext >= 0x8000_0001 {
                __cpuid(0x8000_0001).ecx
            } else {
                0
            };
            let ext8_ebx = if max_ext >= 0x8000_0008 {
                __cpuid(0x8000_0008).ebx
            } else {
                0
            };
            let std7_ebx = if max_std >= 7 {
                __cpuid_count(7, 0).ebx
            } else {
                0
            };
            HostFeatures {
                clzero: (ext8_ebx & (1 << 0)) != 0,
                sse4a: (ext1_ecx & (1 << 6)) != 0,
                monitorx: (ext1_ecx & (1 << 29)) != 0,
                clwb: (std7_ebx & (1 << 24)) != 0,
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            HostFeatures {
                clzero: true,
                sse4a: true,
                monitorx: true,
                clwb: true,
            }
        }
    }

    fn all_native(self) -> bool {
        self.clzero && self.sse4a && self.monitorx && self.clwb
    }
}

/// Summary of sites patched in one mapped image.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PatchReport {
    pub(crate) clzero_loop_a: usize,
    pub(crate) clzero_loop_b: usize,
    pub(crate) insertq: usize,
    pub(crate) extrq: usize,
    pub(crate) monitorx: usize,
    pub(crate) mwaitx: usize,
    pub(crate) clwb: usize,
}

impl PatchReport {
    pub(crate) fn total(self) -> usize {
        self.clzero_loop_a
            + self.clzero_loop_b
            + self.insertq
            + self.extrq
            + self.monitorx
            + self.mwaitx
            + self.clwb
    }
}

/// Distinct trampoline stub signatures (deduplicated per mapped image).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StubKey {
    /// `clzero; add rax, 0x40; cmp rax, <limit>; jb -12`
    ZeroLoopA { limit: u8 },
    /// `mov rax, <ptr>; add <ptr>, 0x40; clzero; cmp <ptr>, <limit>; jb -15`
    ZeroLoopB { ptr: u8, limit: u8 },
    /// `insertq xmm_dst, xmm_src, imm_len, imm_idx`
    InsertqImm { dst: u8, src: u8, len: u8, idx: u8 },
    /// `extrq xmm_dst, imm_len, imm_idx`
    ExtrqImm { dst: u8, len: u8, idx: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SiteKind {
    CallStub(StubKey),
    Nop,
    PauseNop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PatchSite {
    /// Byte offset inside the executable section.
    offset: usize,
    /// Exact byte length to overwrite.
    len: usize,
    kind: SiteKind,
}

/// Patches AMD-only console instructions inside `base` (`info`) to native
/// x86-64 code whenever the host CPU lacks them (or `FOXHUNT_FORCE_PATCH_INSNS=1`
/// is set).
///
/// # Safety
/// `base` is the mapped image described by `info`, and no title thread is
/// executing inside it yet.
pub(crate) unsafe fn patch_image(base: usize, info: &ImageInfo) -> Result<PatchReport> {
    if std::env::var_os("FOXHUNT_PATCH_CONSOLE_INSNS").is_some_and(|v| v == "0") {
        return Ok(PatchReport::default());
    }
    let force = std::env::var_os("FOXHUNT_FORCE_PATCH_INSNS").is_some_and(|v| v == "1");
    let features = if force {
        HostFeatures {
            clzero: false,
            sse4a: false,
            monitorx: false,
            clwb: true,
        }
    } else {
        HostFeatures::detect()
    };
    if features.all_native() {
        return Ok(PatchReport::default());
    }

    // SAFETY: `base` is the mapped PE image header and sections.
    let funcs = unsafe { read_pdata_functions(base, info) };

    let mut report = PatchReport::default();
    let mut section_sites: Vec<(usize, usize, Vec<PatchSite>)> = Vec::new();
    let mut stub_keys: Vec<StubKey> = Vec::new();
    let mut seen_stubs: HashMap<StubKey, usize> = HashMap::new();

    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0 && s.virtual_size > 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        // SAFETY: mapped executable section of `base`.
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let sites = scan_section(code, section.rva, &funcs, features);
        if sites.is_empty() {
            continue;
        }
        for site in &sites {
            match site.kind {
                SiteKind::CallStub(key) => {
                    match key {
                        StubKey::ZeroLoopA { .. } => report.clzero_loop_a += 1,
                        StubKey::ZeroLoopB { .. } => report.clzero_loop_b += 1,
                        StubKey::InsertqImm { .. } => report.insertq += 1,
                        StubKey::ExtrqImm { .. } => report.extrq += 1,
                    }
                    if !seen_stubs.contains_key(&key) {
                        seen_stubs.insert(key, stub_keys.len());
                        stub_keys.push(key);
                    }
                }
                SiteKind::Nop => {
                    if site.len == 3 && code[site.offset..site.offset + 3] == [0x0F, 0x01, 0xFA] {
                        report.monitorx += 1;
                    } else {
                        report.clwb += 1;
                    }
                }
                SiteKind::PauseNop => report.mwaitx += 1,
            }
        }
        section_sites.push((start, len, sites));
    }

    if report.total() == 0 {
        return Ok(report);
    }

    let stub_addrs = emit_stub_pages(base, info.size_of_image as usize, &stub_keys)?;

    for (start, len, sites) in section_sites {
        let mut old = 0;
        // SAFETY: mapped executable section of `base`, no title thread runs yet.
        if unsafe { VirtualProtect(start as *const c_void, len, PAGE_EXECUTE_READWRITE, &mut old) }
            == 0
        {
            bail!(
                "VirtualProtect(console_insn patch {start:#x}) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, no title thread runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        for site in sites {
            let site_va = start + site.offset;
            let dst = &mut code[site.offset..site.offset + site.len];
            match site.kind {
                SiteKind::CallStub(key) => {
                    let target = stub_addrs[&key];
                    let rel = (target as isize).wrapping_sub((site_va + 5) as isize);
                    let Ok(rel32) = i32::try_from(rel) else {
                        // Restore protection before bailing.
                        let mut ignored = 0;
                        // SAFETY: restoring previous protection.
                        unsafe { VirtualProtect(start as *const c_void, len, old, &mut ignored) };
                        bail!("console_insn stub at {target:#x} out of rel32 range from {site_va:#x}");
                    };
                    dst[0] = 0xE8;
                    dst[1..5].copy_from_slice(&rel32.to_le_bytes());
                    fill_nops(&mut dst[5..]);
                }
                SiteKind::Nop => fill_nops(dst),
                SiteKind::PauseNop => {
                    debug_assert_eq!(dst.len(), 3);
                    dst.copy_from_slice(&[0xF3, 0x90, 0x90]);
                }
            }
        }
        // SAFETY: restoring section protection and flushing I-cache.
        unsafe {
            let mut ignored = 0;
            VirtualProtect(start as *const c_void, len, old, &mut ignored);
            FlushInstructionCache(GetCurrentProcess(), start as *const c_void, len);
        }
    }

    tracing::info!(
        total = report.total(),
        clzero_loops = report.clzero_loop_a + report.clzero_loop_b,
        clzero_a = report.clzero_loop_a,
        clzero_b = report.clzero_loop_b,
        insertq = report.insertq,
        extrq = report.extrq,
        monitorx = report.monitorx,
        mwaitx = report.mwaitx,
        clwb = report.clwb,
        forced = force,
        "console instructions: patched natively at load time (zero VEH traps)"
    );
    Ok(report)
}

/// Patches AMD/Zen 2 console instructions directly in an already-mapped PE32+
/// executable at `base` (for direct native PC executables hosted by
/// `yellowstone_pc.dll`). Returns the total number of sites patched.
///
/// # Safety
/// `base` must point to a mapped PE32+ image and no title thread may be
/// executing inside it yet.
pub unsafe fn patch_mapped_module(base: usize) -> Result<usize> {
    if base == 0 {
        return Ok(0);
    }
    // SAFETY: mapped PE headers at `base` (first 4 KiB page).
    let hdr = unsafe { std::slice::from_raw_parts(base as *const u8, PAGE) };
    if hdr.len() < 0x40 || hdr[0] != b'M' || hdr[1] != b'Z' {
        return Ok(0);
    }
    let lfanew = u32::from_le_bytes([hdr[0x3C], hdr[0x3D], hdr[0x3E], hdr[0x3F]]) as usize;
    if lfanew.saturating_add(24 + 0x70) > hdr.len()
        || &hdr[lfanew..lfanew + 4] != b"PE\0\0"
    {
        return Ok(0);
    }
    let num_sections = u16::from_le_bytes([hdr[lfanew + 6], hdr[lfanew + 7]]) as usize;
    let opt_size = u16::from_le_bytes([hdr[lfanew + 20], hdr[lfanew + 21]]) as usize;
    let opt_off = lfanew + 24;
    if opt_off + opt_size > hdr.len() || opt_size < 0x70 {
        return Ok(0);
    }
    let size_of_image = u32::from_le_bytes([
        hdr[opt_off + 56],
        hdr[opt_off + 57],
        hdr[opt_off + 58],
        hdr[opt_off + 59],
    ]);
    let has_exception_table = layout::data_directory_offset(hdr, layout::dir::EXCEPTION)
        .and_then(|off| layout::read_u32(hdr, off))
        .is_some_and(|rva| rva != 0);

    let sec_off = opt_off + opt_size;
    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let s = sec_off + i * 40;
        if s + 40 > hdr.len() {
            break;
        }
        let name = String::from_utf8_lossy(&hdr[s..s + 8])
            .trim_end_matches('\0')
            .to_owned();
        let virtual_size = u32::from_le_bytes([hdr[s + 8], hdr[s + 9], hdr[s + 10], hdr[s + 11]]);
        let rva = u32::from_le_bytes([hdr[s + 12], hdr[s + 13], hdr[s + 14], hdr[s + 15]]);
        let file_size = u32::from_le_bytes([hdr[s + 16], hdr[s + 17], hdr[s + 18], hdr[s + 19]]);
        let file_offset = u32::from_le_bytes([hdr[s + 20], hdr[s + 21], hdr[s + 22], hdr[s + 23]]);
        let characteristics = u32::from_le_bytes([hdr[s + 36], hdr[s + 37], hdr[s + 38], hdr[s + 39]]);
        sections.push(foxhunt_pe::SectionInfo {
            name,
            rva,
            virtual_size: if virtual_size != 0 { virtual_size } else { file_size },
            file_offset,
            file_size,
            characteristics,
        });
    }

    let info = ImageInfo {
        machine: foxhunt_pe::MACHINE_AMD64,
        characteristics: 0,
        timestamp: 0,
        subsystem: 0,
        dll_characteristics: 0,
        image_base: base as u64,
        size_of_image,
        entry_rva: 0,
        stack_reserve: 0,
        stack_commit: 0,
        sections,
        imports: Vec::new(),
        delay_imports: Vec::new(),
        exports: Vec::new(),
        tls: None,
        has_relocations: false,
        has_exception_table,
        has_load_config: false,
        codeview: None,
    };

    // SAFETY: caller guarantees `base` is mapped and no title thread executes yet.
    let report = unsafe { patch_image(base, &info) }?;
    Ok(report.total())
}

/// Reads sorted `(begin_rva, end_rva)` function ranges from the mapped image's
/// `.pdata` exception directory (if present).
unsafe fn read_pdata_functions(base: usize, info: &ImageInfo) -> Vec<(u32, u32)> {
    let image_size = info.size_of_image as usize;
    if !info.has_exception_table || image_size < 0x100 {
        return Vec::new();
    }
    // SAFETY: mapped PE headers at `base`.
    let hdr = unsafe { std::slice::from_raw_parts(base as *const u8, image_size.min(0x1000)) };
    let Some(dir_off) = layout::data_directory_offset(hdr, layout::dir::EXCEPTION) else {
        return Vec::new();
    };
    let (Some(rva), Some(size)) = (
        layout::read_u32(hdr, dir_off),
        layout::read_u32(hdr, dir_off + 4),
    ) else {
        return Vec::new();
    };
    let start = rva as usize;
    let len = size as usize;
    if rva == 0 || len < 12 || start.checked_add(len).is_none_or(|e| e > image_size) {
        return Vec::new();
    }
    // SAFETY: exception directory lies inside the mapped image.
    let pdata = unsafe { std::slice::from_raw_parts((base + start) as *const u8, len) };
    let mut funcs = Vec::with_capacity(len / 12);
    for entry in pdata.chunks_exact(12) {
        let begin = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
        let end = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
        if begin < end {
            funcs.push((begin, end));
        }
    }
    funcs.sort_unstable_by_key(|&(b, _)| b);
    funcs
}

/// Scans an executable section for verified console-only instruction sites.
fn scan_section(
    code: &[u8],
    sec_rva: u32,
    funcs: &[(u32, u32)],
    features: HostFeatures,
) -> Vec<PatchSite> {
    let mut sites = Vec::new();

    if !features.clzero {
        for pos in memmem::find_iter(code, &[0x0F, 0x01, 0xFC]) {
            if let Some(site) = match_clzero_loop(code, sec_rva, pos, funcs) {
                sites.push(site);
            }
        }
    }

    if !features.sse4a {
        // Both `insertq xmm, xmm, imm8, imm8` (`F2 [REX] 0F 78 ...`) and
        // `extrq xmm, imm8, imm8` (`66 [REX] 0F 78 ...`) share `0F 78`.
        for pos in memmem::find_iter(code, &[0x0F, 0x78]) {
            if let Some(site) = match_sse4a_imm(code, sec_rva, pos, funcs) {
                sites.push(site);
            }
        }
    }

    if !features.monitorx {
        for pos in memmem::find_iter(code, &[0x0F, 0x01, 0xFA]) {
            if let Some(site) = match_monitor_wait(code, sec_rva, pos, funcs, true) {
                sites.push(site);
            }
        }
        for pos in memmem::find_iter(code, &[0x0F, 0x01, 0xFB]) {
            if let Some(site) = match_monitor_wait(code, sec_rva, pos, funcs, false) {
                sites.push(site);
            }
        }
    }

    if !features.clwb {
        for pos in memmem::find_iter(code, &[0x0F, 0xAE]) {
            if let Some(site) = match_clwb(code, sec_rva, pos, funcs) {
                sites.push(site);
            }
        }
    }

    // Sort and discard any overlapping ranges (defensive; distinct patterns never overlap).
    sites.sort_unstable_by_key(|s| s.offset);
    let mut filtered: Vec<PatchSite> = Vec::with_capacity(sites.len());
    let mut end_so_far = 0usize;
    for s in sites {
        if s.offset >= end_so_far {
            end_so_far = s.offset + s.len;
            filtered.push(s);
        }
    }
    filtered
}

/// Checks whether a `clzero` at `pos` forms either:
/// - Form A: `clzero; add rax, 0x40; cmp rax, <limit>; jb <pos>` (12 bytes)
/// - Form B: `mov rax, <ptr>; add <ptr>, 0x40; clzero; cmp <ptr>, <limit>; jb <start>` (15 bytes)
fn match_clzero_loop(
    code: &[u8],
    sec_rva: u32,
    pos: usize,
    funcs: &[(u32, u32)],
) -> Option<PatchSite> {
    // Try Form A starting right at `pos`.
    let tail_slice = code.get(pos..code.len().min(pos + 32))?;
    let mut dec = Decoder::with_ip(64, tail_slice, pos as u64, DecoderOptions::NONE);
    let ins = dec.decode();
    if ins.code() == Code::Clzeroq
        && let super::Tail::Loop { limit, end } = zero_loop(&mut dec, pos as u64)
    {
        let len = (end as usize).checked_sub(pos)?;
        if len >= 5
            && limit != 0
            && limit != 4
            && limit < 16
            && verify_range_safe(code, sec_rva, pos, len, funcs)
        {
            return Some(PatchSite {
                offset: pos,
                len,
                kind: SiteKind::CallStub(StubKey::ZeroLoopA { limit: limit as u8 }),
            });
        }
    }

    // Try Form B: `mov rax, <ptr>` (3B) + `add <ptr>, 0x40` (4B) precedes `clzero` at `pos`.
    // Also tolerate 3B-10B prefix lengths by checking offsets 6..=10 before `pos`.
    for back in 6..=10usize {
        let Some(start) = pos.checked_sub(back) else {
            continue;
        };
        let slice = code.get(start..code.len().min(start + 32))?;
        let mut dec = Decoder::with_ip(64, slice, start as u64, DecoderOptions::NONE);
        let i_mov = dec.decode();
        if dec.last_error() != DecoderError::None {
            continue;
        }
        let ptr = match i_mov.code() {
            Code::Mov_rm64_r64 | Code::Mov_r64_rm64
                if i_mov.op0_kind() == OpKind::Register
                    && i_mov.op1_kind() == OpKind::Register
                    && i_mov.op0_register() == Register::RAX
                    && i_mov.op1_register() != Register::RAX =>
            {
                gpr_number(i_mov.op1_register())
            }
            _ => None,
        };
        let Some(ptr) = ptr else { continue };
        if ptr == 0 || ptr == 4 || ptr >= 16 {
            continue;
        }
        let i_add = dec.decode();
        if dec.last_error() != DecoderError::None {
            continue;
        }
        let ptr_reg = i_mov.op1_register();
        let adds_ptr = matches!(
            i_add.code(),
            Code::Add_rm64_imm8 | Code::Add_rm64_imm32
        ) && i_add.op0_kind() == OpKind::Register
            && i_add.op0_register() == ptr_reg
            && i_add.try_immediate(1).is_ok_and(|v| v == LINE);
        if !adds_ptr {
            continue;
        }
        let i_clz = dec.decode();
        if dec.last_error() != DecoderError::None
            || i_clz.ip() != pos as u64
            || i_clz.code() != Code::Clzeroq
        {
            continue;
        }
        let i_cmp = dec.decode();
        if dec.last_error() != DecoderError::None {
            continue;
        }
        let limit = match i_cmp.code() {
            Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
                if i_cmp.op0_kind() == OpKind::Register
                    && i_cmp.op1_kind() == OpKind::Register
                    && i_cmp.op0_register() == ptr_reg
                    && i_cmp.op1_register() != ptr_reg
                    && i_cmp.op1_register() != Register::RAX =>
            {
                gpr_number(i_cmp.op1_register())
            }
            _ => None,
        };
        let Some(limit) = limit else { continue };
        if limit == 0 || limit == 4 || limit >= 16 || limit == ptr {
            continue;
        }
        let i_jb = dec.decode();
        if dec.last_error() != DecoderError::None {
            continue;
        }
        if matches!(i_jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64)
            && i_jb.near_branch_target() == start as u64
        {
            let len = (i_jb.next_ip() as usize).checked_sub(start)?;
            if len >= 5 && verify_range_safe(code, sec_rva, start, len, funcs) {
                return Some(PatchSite {
                    offset: start,
                    len,
                    kind: SiteKind::CallStub(StubKey::ZeroLoopB {
                        ptr: ptr as u8,
                        limit: limit as u8,
                    }),
                });
            }
        }
    }

    None
}

/// Checks whether `0F 78` at `pos` is a verified `insertq` or `extrq` immediate instruction.
fn match_sse4a_imm(
    code: &[u8],
    sec_rva: u32,
    pos: usize,
    funcs: &[(u32, u32)],
) -> Option<PatchSite> {
    // Prefix may be `[F2|66]` (1B before `pos`) or `[F2|66] [40..=4F]` (2B before `pos`).
    let mut candidates = [None; 2];
    if pos >= 1 && matches!(code[pos - 1], 0xF2 | 0x66) {
        candidates[0] = Some(pos - 1);
    }
    if pos >= 2 && matches!(code[pos - 2], 0xF2 | 0x66) && (0x40..=0x4F).contains(&code[pos - 1]) {
        candidates[1] = Some(pos - 2);
    }
    for start in candidates.into_iter().flatten() {
        let slice = code.get(start..code.len().min(start + 15))?;
        let mut dec = Decoder::with_ip(64, slice, start as u64, DecoderOptions::NONE);
        let ins = dec.decode();
        if dec.last_error() != DecoderError::None || ins.len() < 5 {
            continue;
        }
        match ins.code() {
            Code::Insertq_xmm_xmm_imm8_imm8 => {
                let (Some(dst), Some(src)) = (
                    xmm_number(ins.op0_register()),
                    xmm_number(ins.op1_register()),
                ) else {
                    continue;
                };
                if verify_range_safe(code, sec_rva, start, ins.len(), funcs) {
                    return Some(PatchSite {
                        offset: start,
                        len: ins.len(),
                        kind: SiteKind::CallStub(StubKey::InsertqImm {
                            dst: dst as u8,
                            src: src as u8,
                            len: ins.immediate8(),
                            idx: ins.immediate8_2nd(),
                        }),
                    });
                }
            }
            Code::Extrq_xmm_imm8_imm8 => {
                let Some(dst) = xmm_number(ins.op0_register()) else {
                    continue;
                };
                if verify_range_safe(code, sec_rva, start, ins.len(), funcs) {
                    return Some(PatchSite {
                        offset: start,
                        len: ins.len(),
                        kind: SiteKind::CallStub(StubKey::ExtrqImm {
                            dst: dst as u8,
                            len: ins.immediate8(),
                            idx: ins.immediate8_2nd(),
                        }),
                    });
                }
            }
            _ => {}
        }
    }
    None
}

fn match_monitor_wait(
    code: &[u8],
    sec_rva: u32,
    pos: usize,
    funcs: &[(u32, u32)],
    is_monitor: bool,
) -> Option<PatchSite> {
    let slice = code.get(pos..code.len().min(pos + 8))?;
    let mut dec = Decoder::with_ip(64, slice, pos as u64, DecoderOptions::NONE);
    let ins = dec.decode();
    if dec.last_error() != DecoderError::None || ins.len() != 3 {
        return None;
    }
    let ok = if is_monitor {
        matches!(ins.code(), Code::Monitorxq | Code::Monitorxd)
    } else {
        ins.code() == Code::Mwaitx
    };
    if ok && verify_range_safe(code, sec_rva, pos, 3, funcs) {
        Some(PatchSite {
            offset: pos,
            len: 3,
            kind: if is_monitor { SiteKind::Nop } else { SiteKind::PauseNop },
        })
    } else {
        None
    }
}

fn match_clwb(
    code: &[u8],
    sec_rva: u32,
    pos: usize,
    funcs: &[(u32, u32)],
) -> Option<PatchSite> {
    let mut candidates = [None; 2];
    if pos >= 1 && code[pos - 1] == 0x66 {
        candidates[0] = Some(pos - 1);
    }
    if pos >= 2 && code[pos - 2] == 0x66 && (0x40..=0x4F).contains(&code[pos - 1]) {
        candidates[1] = Some(pos - 2);
    }
    for start in candidates.into_iter().flatten() {
        let slice = code.get(start..code.len().min(start + 15))?;
        let mut dec = Decoder::with_ip(64, slice, start as u64, DecoderOptions::NONE);
        let ins = dec.decode();
        if dec.last_error() == DecoderError::None
            && ins.code() == Code::Clwb_m8
            && ins.op0_kind() == OpKind::Memory
            && verify_range_safe(code, sec_rva, start, ins.len(), funcs)
        {
            return Some(PatchSite {
                offset: start,
                len: ins.len(),
                kind: SiteKind::Nop,
            });
        }
    }
    None
}

/// Verifies that `[offset, offset + len)` starts on a real instruction boundary
/// inside its containing function (via `.pdata` or leaf-function padding), and
/// that no branch inside that function targets the interior `(offset+1)..(offset+len)`.
fn verify_range_safe(
    code: &[u8],
    sec_rva: u32,
    offset: usize,
    len: usize,
    funcs: &[(u32, u32)],
) -> bool {
    let rva = sec_rva + offset as u32;
    let (fn_start, fn_end) = match find_function_bounds(code, sec_rva, rva, funcs) {
        Some(bounds) => bounds,
        None => return false,
    };
    if fn_start > offset || offset + len > fn_end || fn_end > code.len() {
        return false;
    }

    let mut dec = Decoder::with_ip(
        64,
        &code[fn_start..fn_end],
        fn_start as u64,
        DecoderOptions::NONE,
    );
    let mut hit_start = false;
    let mut hit_end = false;
    let patch_start = offset as u64;
    let patch_end = (offset + len) as u64;

    while dec.can_decode() {
        let ins = dec.decode();
        if ins.code() == Code::INVALID {
            return false;
        }
        let ip = ins.ip();
        if ip == patch_start {
            hit_start = true;
        }
        if ins.next_ip() == patch_end {
            hit_end = true;
        }
        // Reject if any branch *outside* our patch range lands *inside* it.
        if (ip < patch_start || ip >= patch_end)
            && (ins.is_jcc_short_or_near() || ins.is_jmp_short_or_near())
        {
            let target = ins.near_branch_target();
            if target > patch_start && target < patch_end {
                return false;
            }
        }
    }

    hit_start && hit_end
}

/// Finds `[fn_start, fn_end)` offsets within `code` for the function containing `rva`.
fn find_function_bounds(
    code: &[u8],
    sec_rva: u32,
    rva: u32,
    funcs: &[(u32, u32)],
) -> Option<(usize, usize)> {
    let idx = funcs.partition_point(|&(b, _)| b <= rva);
    if idx > 0 {
        let (b, e) = funcs[idx - 1];
        if rva >= b && rva < e && b >= sec_rva {
            let start = (b - sec_rva) as usize;
            let end = (e - sec_rva) as usize;
            if end <= code.len() {
                return Some((start, end));
            }
        }
    }

    // Leaf function (not in `.pdata`): bounded by adjacent `.pdata` entries and
    // 16-byte-aligned `0xCC 0xCC` padding emitted by MSVC/Clang x64.
    let offset = (rva - sec_rva) as usize;
    let lower_limit = if idx > 0 && funcs[idx - 1].1 >= sec_rva {
        ((funcs[idx - 1].1 - sec_rva) as usize).max(offset.saturating_sub(4096))
    } else {
        offset.saturating_sub(4096)
    };
    let upper_limit = if idx < funcs.len() && funcs[idx].0 >= sec_rva {
        ((funcs[idx].0 - sec_rva) as usize).min(code.len()).min(offset + 4096)
    } else {
        code.len().min(offset + 4096)
    };

    let mut fn_start = None;
    let mut p = offset & !15;
    loop {
        if p < lower_limit {
            break;
        }
        if p >= 2 && code[p - 2] == 0xCC && code[p - 1] == 0xCC {
            fn_start = Some(p);
            break;
        }
        if p == 0 {
            fn_start = Some(0);
            break;
        }
        if p < 16 {
            break;
        }
        p -= 16;
    }
    let fn_start = fn_start.or_else(|| {
        // Fallback for tests / tight leaf functions directly after `.pdata` end.
        let aligned = lower_limit.next_multiple_of(16);
        (aligned <= offset).then_some(aligned)
    })?;

    // Find end of leaf function at the first `0xCC 0xCC` after `offset`, or `upper_limit`.
    let mut fn_end = upper_limit;
    for q in (offset + 1)..upper_limit.saturating_sub(1) {
        if code[q] == 0xCC && code[q + 1] == 0xCC {
            fn_end = q;
            break;
        }
    }
    (fn_start <= offset && offset < fn_end).then_some((fn_start, fn_end))
}

/// Allocates near executable page(s), writes all deduplicated stubs, seals them
/// `PAGE_EXECUTE_READ`, and returns each stub's runtime address.
fn emit_stub_pages(
    base: usize,
    image_size: usize,
    keys: &[StubKey],
) -> Result<HashMap<StubKey, usize>> {
    let mut map = HashMap::with_capacity(keys.len());
    if keys.is_empty() {
        return Ok(map);
    }

    let mut page = crate::tls::near(base, image_size)? as usize;
    let mut used = 0usize;
    let mut pages = vec![page];

    for &key in keys {
        let stub = encode_stub(key);
        let slot = stub.len().next_multiple_of(16);
        if used + slot > PAGE {
            page = crate::tls::near(base, image_size)? as usize;
            pages.push(page);
            used = 0;
        }
        let addr = page + used;
        // SAFETY: freshly allocated `PAGE_EXECUTE_READWRITE` page from `tls::near`.
        unsafe {
            let dst = std::slice::from_raw_parts_mut(addr as *mut u8, slot);
            dst[..stub.len()].copy_from_slice(&stub);
            dst[stub.len()..].fill(0xCC);
        }
        map.insert(key, addr);
        used += slot;
    }

    for p in pages {
        let mut old = 0;
        // SAFETY: sealing our own trampoline page(s) to RX and flushing I-cache.
        unsafe {
            if VirtualProtect(p as *const c_void, PAGE, PAGE_EXECUTE_READ, &mut old) == 0 {
                bail!(
                    "VirtualProtect(console_insn stub page) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            FlushInstructionCache(GetCurrentProcess(), p as *const c_void, PAGE);
        }
    }

    Ok(map)
}

/// Encodes a standalone native x86-64 subroutine implementing `key`.
fn encode_stub(key: StubKey) -> Vec<u8> {
    match key {
        StubKey::ZeroLoopA { limit } => encode_zero_loop_a(limit),
        StubKey::ZeroLoopB { ptr, limit } => encode_zero_loop_b(ptr, limit),
        StubKey::InsertqImm { dst, src, len, idx } => encode_insertq_imm(dst, src, len, idx),
        StubKey::ExtrqImm { dst, len, idx } => encode_extrq_imm(dst, len, idx),
    }
}

/// Picks two low scratch registers from `{rcx(1), rdx(2), rbx(3), rsi(6)}`
/// distinct from `avoid`. All candidates are `< 8` and never `rsp`/`rbp`.
fn pick_two_scratch(avoid: &[u8]) -> (u8, u8) {
    let mut iter = [1u8, 2, 3, 6].into_iter().filter(|r| !avoid.contains(r));
    (iter.next().expect("scratch 1"), iter.next().expect("scratch 2"))
}

/// Emits 8 unrolled 8-byte zero stores `[s1 + 0x00..0x38] = s2` (64 bytes).
fn emit_zero_64(out: &mut Vec<u8>, s1: u8, s2: u8) {
    debug_assert!(s1 < 8 && s1 != 4 && s1 != 5 && s2 < 8);
    // mov [s1], s2
    out.extend_from_slice(&[0x48, 0x89, (s2 << 3) | s1]);
    for disp in (8u8..64).step_by(8) {
        // mov [s1 + disp8], s2
        out.extend_from_slice(&[0x48, 0x89, 0x40 | (s2 << 3) | s1, disp]);
    }
}

/// Native stub for `clzero; add rax, 0x40; cmp rax, <limit>; jb -12`.
/// Preserves every GPR except `rax`, preserves all XMM/YMM registers, and
/// leaves `EFlags` identical to the final `cmp rax, <limit>`.
fn encode_zero_loop_a(limit: u8) -> Vec<u8> {
    let (s1, s2) = pick_two_scratch(&[limit]);
    let mut out = Vec::with_capacity(64);
    out.push(0x50 + s1); // push s1
    out.push(0x50 + s2); // push s2
    out.extend_from_slice(&[0x31, 0xC0 | (s2 << 3) | s2]); // xor s2d, s2d

    let loop_start = out.len();
    out.extend_from_slice(&[0x48, 0x89, 0xC0 + s1]); // mov s1, rax
    out.extend_from_slice(&[0x48, 0x83, 0xE0 + s1, 0xC0]); // and s1, -64
    emit_zero_64(&mut out, s1, s2);
    out.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]); // add rax, 0x40
    // cmp rax, <limit>  (REX.W + REX.R if limit >= 8, opcode 39, rm=0(rax), reg=limit&7)
    let rex = 0x48 | ((limit >> 3) << 2);
    out.extend_from_slice(&[rex, 0x39, 0xC0 | ((limit & 7) << 3)]);
    let rel = (loop_start as isize) - ((out.len() + 2) as isize);
    out.extend_from_slice(&[0x72, rel as i8 as u8]); // jb loop_start

    out.push(0x58 + s2); // pop s2 (preserves EFlags)
    out.push(0x58 + s1); // pop s1 (preserves EFlags)
    out.push(0xC3); // ret
    out
}

/// Native stub for `mov rax, <ptr>; add <ptr>, 0x40; clzero; cmp <ptr>, <limit>; jb -15`.
/// Preserves every GPR except `rax` and `<ptr>`, preserves all XMM/YMM
/// registers, and leaves `EFlags` identical to the final `cmp <ptr>, <limit>`.
fn encode_zero_loop_b(ptr: u8, limit: u8) -> Vec<u8> {
    let (s1, s2) = pick_two_scratch(&[ptr, limit]);
    let mut out = Vec::with_capacity(80);
    out.push(0x50 + s1); // push s1
    out.push(0x50 + s2); // push s2
    out.extend_from_slice(&[0x31, 0xC0 | (s2 << 3) | s2]); // xor s2d, s2d

    let loop_start = out.len();
    // mov rax, <ptr>  (REX.W + REX.R if ptr>=8, 89, rm=0(rax), reg=ptr&7)
    out.extend_from_slice(&[0x48 | ((ptr >> 3) << 2), 0x89, 0xC0 | ((ptr & 7) << 3)]);
    // add <ptr>, 0x40 (REX.W + REX.B if ptr>=8, 83, /0, rm=ptr&7, 0x40)
    out.extend_from_slice(&[0x48 | (ptr >> 3), 0x83, 0xC0 | (ptr & 7), 0x40]);
    out.extend_from_slice(&[0x48, 0x89, 0xC0 + s1]); // mov s1, rax
    out.extend_from_slice(&[0x48, 0x83, 0xE0 + s1, 0xC0]); // and s1, -64
    emit_zero_64(&mut out, s1, s2);
    // cmp <ptr>, <limit> (REX.W + REX.R(limit) + REX.B(ptr), 39, rm=ptr&7, reg=limit&7)
    let cmp_rex = 0x48 | ((limit >> 3) << 2) | (ptr >> 3);
    out.extend_from_slice(&[cmp_rex, 0x39, 0xC0 | ((limit & 7) << 3) | (ptr & 7)]);
    let rel = (loop_start as isize) - ((out.len() + 2) as isize);
    out.extend_from_slice(&[0x72, rel as i8 as u8]); // jb loop_start

    out.push(0x58 + s2); // pop s2
    out.push(0x58 + s1); // pop s1
    out.push(0xC3); // ret
    out
}

/// Native stub for `insertq xmm_dst, xmm_src, imm_len, imm_idx`.
/// Preserves all GPRs, all other XMM registers, and `EFlags`; sets `xmm_dst`
/// high 64 bits to 0 (matching AMD SSE4a `insertq` and [`super::apply`]).
fn encode_insertq_imm(dst: u8, src: u8, len: u8, idx: u8) -> Vec<u8> {
    let mask = field_mask(len);
    let at = idx & 63;
    let clear_mask = !(mask << at);

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&[0x9C, 0x50, 0x52, 0x51]); // pushfq; push rax; push rdx; push rcx
    // movq rax, xmm_dst  (66 REX.W(+R) 0F 7E ModRM(reg=dst, rm=rax))
    out.extend_from_slice(&[0x66, 0x48 | ((dst >> 3) << 2), 0x0F, 0x7E, 0xC0 | ((dst & 7) << 3)]);
    // movq rdx, xmm_src  (66 REX.W(+R) 0F 7E ModRM(reg=src, rm=rdx=2))
    out.extend_from_slice(&[0x66, 0x48 | ((src >> 3) << 2), 0x0F, 0x7E, 0xC2 | ((src & 7) << 3)]);
    // mov rcx, clear_mask; and rax, rcx
    out.extend_from_slice(&[0x48, 0xB9]);
    out.extend_from_slice(&clear_mask.to_le_bytes());
    out.extend_from_slice(&[0x48, 0x21, 0xC8]);
    // mov rcx, mask; and rdx, rcx
    out.extend_from_slice(&[0x48, 0xB9]);
    out.extend_from_slice(&mask.to_le_bytes());
    out.extend_from_slice(&[0x48, 0x21, 0xCA]);
    if at != 0 {
        // shl rdx, at
        out.extend_from_slice(&[0x48, 0xC1, 0xE2, at]);
    }
    // or rax, rdx
    out.extend_from_slice(&[0x48, 0x09, 0xD0]);
    // movq xmm_dst, rax  (66 REX.W(+R) 0F 6E ModRM(reg=dst, rm=rax)) — zeroes bits 64..127
    out.extend_from_slice(&[0x66, 0x48 | ((dst >> 3) << 2), 0x0F, 0x6E, 0xC0 | ((dst & 7) << 3)]);
    out.extend_from_slice(&[0x59, 0x5A, 0x58, 0x9D, 0xC3]); // pop rcx; pop rdx; pop rax; popfq; ret
    out
}

/// Native stub for `extrq xmm_dst, imm_len, imm_idx`.
/// Preserves all GPRs, all other XMM registers, and `EFlags`; sets `xmm_dst`
/// high 64 bits to 0.
fn encode_extrq_imm(dst: u8, len: u8, idx: u8) -> Vec<u8> {
    let mask = field_mask(len);
    let at = idx & 63;

    let mut out = Vec::with_capacity(48);
    out.extend_from_slice(&[0x9C, 0x50, 0x51]); // pushfq; push rax; push rcx
    // movq rax, xmm_dst
    out.extend_from_slice(&[0x66, 0x48 | ((dst >> 3) << 2), 0x0F, 0x7E, 0xC0 | ((dst & 7) << 3)]);
    if at != 0 {
        // shr rax, at
        out.extend_from_slice(&[0x48, 0xC1, 0xE8, at]);
    }
    // mov rcx, mask; and rax, rcx
    out.extend_from_slice(&[0x48, 0xB9]);
    out.extend_from_slice(&mask.to_le_bytes());
    out.extend_from_slice(&[0x48, 0x21, 0xC8]);
    // movq xmm_dst, rax
    out.extend_from_slice(&[0x66, 0x48 | ((dst >> 3) << 2), 0x0F, 0x6E, 0xC0 | ((dst & 7) << 3)]);
    out.extend_from_slice(&[0x59, 0x58, 0x9D, 0xC3]); // pop rcx; pop rax; popfq; ret
    out
}

/// Fills `dst` with optimal multi-byte x86-64 NOP instructions.
fn fill_nops(mut dst: &mut [u8]) {
    while !dst.is_empty() {
        let nop: &[u8] = match dst.len() {
            1 => &[0x90],
            2 => &[0x66, 0x90],
            3 => &[0x0F, 0x1F, 0x00],
            4 => &[0x0F, 0x1F, 0x40, 0x00],
            5 => &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            6 => &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            7 => &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            8 => &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            _ => &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        };
        let n = nop.len();
        dst[..n].copy_from_slice(nop);
        dst = &mut dst[n..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console_insn::{extrq, insertq};

    fn assert_decodes_cleanly(bytes: &[u8]) {
        let mut dec = Decoder::with_ip(64, bytes, 0x1000, DecoderOptions::NONE);
        let mut count = 0;
        while dec.can_decode() {
            let ins = dec.decode();
            assert_ne!(ins.code(), Code::INVALID, "invalid instruction at {:#x}", ins.ip());
            assert_eq!(dec.last_error(), DecoderError::None);
            count += 1;
        }
        assert!(count > 0);
    }

    #[test]
    fn all_emitted_stubs_decode_cleanly() {
        for limit in [1u8, 2, 3, 6, 8, 9, 10, 15] {
            assert_decodes_cleanly(&encode_zero_loop_a(limit));
        }
        for (ptr, limit) in [(2u8, 8u8), (8, 9), (9, 10), (10, 11), (1, 2)] {
            assert_decodes_cleanly(&encode_zero_loop_b(ptr, limit));
        }
        for (dst, src, len, idx) in [
            (0u8, 1u8, 16u8, 16u8),
            (4, 5, 16, 48),
            (0, 0, 8, 8),
            (12, 15, 0, 0),
        ] {
            assert_decodes_cleanly(&encode_insertq_imm(dst, src, len, idx));
            assert_decodes_cleanly(&encode_extrq_imm(dst, len, idx));
        }
    }

    #[test]
    fn scanner_matches_real_clzero_loops_and_rejects_false_call_displacement() {
        let mut code = vec![0xCCu8; 0x100];
        // Function 1 at 0x10: false positive `call rel32` whose displacement ends in `0F 01 FC`
        // (same byte pattern as `0x144c81c97` in the title binary).
        let fn1 = [0x48, 0x89, 0xCF, 0xE8, 0x46, 0x0F, 0x01, 0xFC, 0xC3];
        code[0x10..0x10 + fn1.len()].copy_from_slice(&fn1);

        // Function 2 at 0x30 (leaf): Form A loop (`r10`) + Form B loop (`r10`, `r11`) + `insertq` + `monitorx`/`mwaitx`
        let fn2 = [
            // 0x30: Form A (12B): clzero; add rax, 0x40; cmp rax, r10; jb -12
            0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC0, 0x40, 0x4C, 0x39, 0xD0, 0x72, 0xF4,
            // 0x3C: Form B (15B): mov rax, r10; add r10, 0x40; clzero; cmp r10, r11; jb -15
            0x4C, 0x89, 0xD0, 0x49, 0x83, 0xC2, 0x40, 0x0F, 0x01, 0xFC, 0x4D, 0x39, 0xDA, 0x72, 0xF1,
            // 0x4B: insertq xmm4, xmm5, 16, 48 (6B)
            0xF2, 0x0F, 0x78, 0xE5, 0x10, 0x30,
            // 0x51: monitorx (3B) + mwaitx (3B) + ret
            0x0F, 0x01, 0xFA, 0x0F, 0x01, 0xFB, 0xC3,
        ];
        code[0x30..0x30 + fn2.len()].copy_from_slice(&fn2);

        let funcs = vec![(0x1010u32, 0x1010u32 + fn1.len() as u32)];
        let features = HostFeatures {
            clzero: false,
            sse4a: false,
            monitorx: false,
            clwb: true,
        };
        let sites = scan_section(&code, 0x1000, &funcs, features);
        assert_eq!(sites.len(), 5, "unexpected sites: {sites:?}");
        assert_eq!(
            sites[0],
            PatchSite {
                offset: 0x30,
                len: 12,
                kind: SiteKind::CallStub(StubKey::ZeroLoopA { limit: 10 }),
            }
        );
        assert_eq!(
            sites[1],
            PatchSite {
                offset: 0x3C,
                len: 15,
                kind: SiteKind::CallStub(StubKey::ZeroLoopB { ptr: 10, limit: 11 }),
            }
        );
        assert_eq!(
            sites[2],
            PatchSite {
                offset: 0x4B,
                len: 6,
                kind: SiteKind::CallStub(StubKey::InsertqImm {
                    dst: 4,
                    src: 5,
                    len: 16,
                    idx: 48,
                }),
            }
        );
        assert_eq!(
            sites[3],
            PatchSite {
                offset: 0x51,
                len: 3,
                kind: SiteKind::Nop,
            }
        );
        assert_eq!(
            sites[4],
            PatchSite {
                offset: 0x54,
                len: 3,
                kind: SiteKind::PauseNop,
            }
        );
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn execute_generated_zero_loops_and_insertq_stubs_natively() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };

        // Allocate one executable page containing a small test harness + our stubs.
        // SAFETY: standard VirtualAlloc for an isolated unit test page.
        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                PAGE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        } as *mut u8;
        assert!(!page.is_null());

        // 1. Test ZeroLoopA(limit = r10): wrapper `fn(start: *mut u8, end: *mut u8) -> *mut u8`
        //    Windows x64 ABI: rcx = start, rdx = end.
        //    Wrapper: mov rax, rcx; mov r10, rdx; call stub_a; ret
        let stub_a = encode_zero_loop_a(10);
        let stub_a_off = 0x100usize;
        let wrap_a_off = 0x00usize;
        let rel_a = (stub_a_off as isize - (wrap_a_off + 11) as isize) as i32;
        let mut wrap_a = vec![
            0x48, 0x89, 0xC8, // mov rax, rcx
            0x49, 0x89, 0xD2, // mov r10, rdx
            0xE8,
        ];
        wrap_a.extend_from_slice(&rel_a.to_le_bytes());
        wrap_a.push(0xC3); // ret

        // 2. Test ZeroLoopB(ptr = r10, limit = r11): wrapper `fn(start: *mut u8, end: *mut u8) -> *mut u8`
        //    Wrapper: mov r10, rcx; mov r11, rdx; call stub_b; mov rax, r10; ret
        let stub_b = encode_zero_loop_b(10, 11);
        let stub_b_off = 0x200usize;
        let wrap_b_off = 0x40usize;
        let rel_b = (stub_b_off as isize - (wrap_b_off + 11) as isize) as i32;
        let mut wrap_b = vec![
            0x49, 0x89, 0xCA, // mov r10, rcx
            0x49, 0x89, 0xD3, // mov r11, rdx
            0xE8,
        ];
        wrap_b.extend_from_slice(&rel_b.to_le_bytes());
        wrap_b.extend_from_slice(&[0x4C, 0x89, 0xD0, 0xC3]); // mov rax, r10; ret

        // 3. Test InsertqImm(dst=xmm0, src=xmm1, len=16, idx=48):
        //    `fn(dst_u64: u64, src_u64: u64) -> u64`
        //    Wrapper: movq xmm0, rcx; movq xmm1, rdx; call stub_ins; movq rax, xmm0; ret
        let stub_ins = encode_insertq_imm(0, 1, 16, 48);
        let stub_ins_off = 0x300usize;
        let wrap_ins_off = 0x80usize;
        let rel_ins = (stub_ins_off as isize - (wrap_ins_off + 15) as isize) as i32;
        let mut wrap_ins = vec![
            0x66, 0x48, 0x0F, 0x6E, 0xC1, // movq xmm0, rcx
            0x66, 0x48, 0x0F, 0x6E, 0xCA, // movq xmm1, rdx
            0xE8,
        ];
        wrap_ins.extend_from_slice(&rel_ins.to_le_bytes());
        wrap_ins.extend_from_slice(&[0x66, 0x48, 0x0F, 0x7E, 0xC0, 0xC3]); // movq rax, xmm0; ret

        // 4. Test ExtrqImm(dst=xmm0, len=12, idx=20):
        let stub_ext = encode_extrq_imm(0, 12, 20);
        let stub_ext_off = 0x400usize;
        let wrap_ext_off = 0xC0usize;
        let rel_ext = (stub_ext_off as isize - (wrap_ext_off + 10) as isize) as i32;
        let mut wrap_ext = vec![
            0x66, 0x48, 0x0F, 0x6E, 0xC1, // movq xmm0, rcx
            0xE8,
        ];
        wrap_ext.extend_from_slice(&rel_ext.to_le_bytes());
        wrap_ext.extend_from_slice(&[0x66, 0x48, 0x0F, 0x7E, 0xC0, 0xC3]); // movq rax, xmm0; ret

        // SAFETY: writing into our freshly allocated RWX test page.
        unsafe {
            std::ptr::copy_nonoverlapping(wrap_a.as_ptr(), page.add(wrap_a_off), wrap_a.len());
            std::ptr::copy_nonoverlapping(stub_a.as_ptr(), page.add(stub_a_off), stub_a.len());
            std::ptr::copy_nonoverlapping(wrap_b.as_ptr(), page.add(wrap_b_off), wrap_b.len());
            std::ptr::copy_nonoverlapping(stub_b.as_ptr(), page.add(stub_b_off), stub_b.len());
            std::ptr::copy_nonoverlapping(wrap_ins.as_ptr(), page.add(wrap_ins_off), wrap_ins.len());
            std::ptr::copy_nonoverlapping(stub_ins.as_ptr(), page.add(stub_ins_off), stub_ins.len());
            std::ptr::copy_nonoverlapping(wrap_ext.as_ptr(), page.add(wrap_ext_off), wrap_ext.len());
            std::ptr::copy_nonoverlapping(stub_ext.as_ptr(), page.add(stub_ext_off), stub_ext.len());
            FlushInstructionCache(GetCurrentProcess(), page as *const c_void, PAGE);
        }

        // Execute ZeroLoopA over a 64-byte-aligned buffer (with sentinels before and after).
        #[repr(C, align(64))]
        struct Buf([u8; 512]);
        let mut buf = Buf([0xAA; 512]);
        let start = unsafe { buf.0.as_mut_ptr().add(64) };
        let end = unsafe { buf.0.as_mut_ptr().add(64 + 256) };
        // SAFETY: valid native test wrapper on executable page.
        let fn_a: extern "win64" fn(*mut u8, *mut u8) -> *mut u8 =
            unsafe { std::mem::transmute(page.add(wrap_a_off)) };
        let res_a = fn_a(start, end);
        assert_eq!(res_a, end);
        assert!(buf.0[..64].iter().all(|&b| b == 0xAA));
        assert!(buf.0[64..320].iter().all(|&b| b == 0x00));
        assert!(buf.0[320..].iter().all(|&b| b == 0xAA));

        // Execute ZeroLoopB over the same buffer re-filled with 0x55.
        buf.0.fill(0x55);
        // SAFETY: valid native test wrapper on executable page.
        let fn_b: extern "win64" fn(*mut u8, *mut u8) -> *mut u8 =
            unsafe { std::mem::transmute(page.add(wrap_b_off)) };
        let res_b = fn_b(start, end);
        assert_eq!(res_b, end);
        assert!(buf.0[..64].iter().all(|&b| b == 0x55));
        assert!(buf.0[64..320].iter().all(|&b| b == 0x00));
        assert!(buf.0[320..].iter().all(|&b| b == 0x55));

        // Execute InsertqImm and compare bit-exact with reference `insertq`.
        // SAFETY: valid native test wrapper on executable page.
        let fn_ins: extern "win64" fn(u64, u64) -> u64 =
            unsafe { std::mem::transmute(page.add(wrap_ins_off)) };
        let dst_val = 0x1122_3344_5566_7788u64;
        let src_val = 0xFEDC_BA98_7654_ABCDu64;
        assert_eq!(fn_ins(dst_val, src_val), insertq(dst_val, src_val, 16, 48));

        // Execute ExtrqImm and compare bit-exact with reference `extrq`.
        // SAFETY: valid native test wrapper on executable page.
        let fn_ext: extern "win64" fn(u64) -> u64 =
            unsafe { std::mem::transmute(page.add(wrap_ext_off)) };
        assert_eq!(fn_ext(dst_val), extrq(dst_val, 12, 20));

        // SAFETY: releasing the test page allocated above.
        unsafe {
            VirtualFree(page as *mut c_void, 0, MEM_RELEASE);
        }
    }
}
