#!/usr/bin/env python3
r"""
Extract the complete verified RAGE Scarlett (1.0.2.1) symbol, global, patch,
and render-phase catalog from crates/foxhunt-game/src/hooks.rs into:
  - symbols/rage_scarlett_1.0.2.1.json
  - include/rage_scarlett_abi.h

Never touches any retail game directory (strictly read-only).
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

OUT_ROOT = Path(__file__).resolve().parent.parent
HOOKS_RS = Path(sys.argv[1]) if len(sys.argv) > 1 else (OUT_ROOT / "crates" / "foxhunt-game" / "src" / "hooks.rs")
OUT_JSON = OUT_ROOT / "symbols" / "rage_scarlett_1.0.2.1.json"
OUT_HDR = OUT_ROOT / "include" / "rage_scarlett_abi.h"


def parse_hex_int(tok: str) -> int:
    return int(tok.replace("_", ""), 16)


def parse_byte_slice(body: str) -> list[int]:
    return [parse_hex_int(m.group(1)) for m in re.finditer(r"0x([0-9a-fA-F_]+)", body)]


def parse_uint_slice(body: str) -> list[int]:
    vals: list[int] = []
    for tok in body.split(","):
        t = tok.strip()
        if not t:
            continue
        vals.append(parse_hex_int(t[2:]) if t.lower().startswith("0x") else int(t))
    return vals


def extract_hooks_block(src: str) -> str:
    start = src.index("const HOOKS: &[Hooks] = &[Hooks {")
    end = src.index("}];", start) + 3
    return src[start:end]


def extract_detours(block: str) -> list[dict]:
    """Walk the HOOKS block tracking subsystem nesting to produce unique qualified names."""
    lines = block.splitlines()
    stack: list[str] = []
    array_counters: dict[str, int] = {}
    detours: list[dict] = []

    # Join lines into statements for multi-line Function { ... } parsing while tracking scope.
    i = 0
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()

        # Ignore pure comments
        if stripped.startswith("//"):
            i += 1
            continue

        # Track entering `field: Some(StructName {` or `field: StructName {` or `field: [`
        # (only when the opening `{` does NOT close on the same line!)
        m_sub = re.match(r"^([a-zA-Z0-9_]+)\s*:\s*(?:Some\()?[A-Z][a-zA-Z0-9_]*\s*\{", stripped)
        m_fn_inline = re.search(r"Function\s*\{", stripped)
        if m_sub and not m_fn_inline:
            if stripped.count("{") > stripped.count("}"):
                stack.append(m_sub.group(1))
            i += 1
            continue

        m_arr = re.match(r"^([a-zA-Z0-9_]+)\s*:\s*\[$", stripped)
        if m_arr:
            stack.append(m_arr.group(1))
            array_counters[".".join(stack)] = 0
            i += 1
            continue

        if m_fn_inline:
            # Accumulate until closing `}` of Function { ... }
            buf = line
            brace_depth = line.count("{") - line.count("}")
            j = i + 1
            while brace_depth > 0 and j < len(lines):
                buf += "\n" + lines[j]
                brace_depth += lines[j].count("{") - lines[j].count("}")
                j += 1

            m_field = re.match(r"^\s*([a-zA-Z0-9_]+)\s*:\s*(?:Some\()?Function\s*\{", buf)
            if m_field:
                field_name = m_field.group(1)
                prefix = ".".join(stack)
                qname = f"{prefix}.{field_name}" if prefix else field_name
            else:
                prefix = ".".join(stack) or "root"
                idx = array_counters.get(prefix, 0)
                array_counters[prefix] = idx + 1
                qname = f"{prefix}[{idx}]"

            m_rva = re.search(r"rva:\s*0x([0-9a-fA-F_]+)", buf)
            m_entry = re.search(r"entry:\s*&\[([^\]]*)\]", buf)
            m_rip = re.search(r"rip_relative:\s*&\[([^\]]*)\]", buf)
            if m_rva and m_entry:
                rva = parse_hex_int(m_rva.group(1))
                entry_bytes = parse_byte_slice(m_entry.group(1))
                rip_rel = parse_uint_slice(m_rip.group(1)) if m_rip else []
                subsystem = stack[0] if stack else "core"
                detours.append(
                    {
                        "name": qname,
                        "subsystem": subsystem,
                        "rva": f"0x{rva:08X}",
                        "rva_int": rva,
                        "entry": entry_bytes,
                        "rip_relative": rip_rel,
                    }
                )
            i = j
            continue

        # Track leaving blocks
        if stripped in ("},", "}),", "],", "}]", "}];"):
            if stack:
                stack.pop()
        i += 1

    detours.sort(key=lambda e: e["rva_int"])
    return detours


def extract_patches(block: str) -> list[dict]:
    patches: list[dict] = []

    # 1. constant_alignments: `mov r8d, 0x10` (41 B8 10 00 00 00) -> `mov r8d, 0x100` (41 B8 00 01 00 00)
    m_ca = re.search(r"constant_alignments:\s*&\[([^\]]+)\]", block)
    if m_ca:
        for idx, m in enumerate(re.finditer(r"0x([0-9a-fA-F_]+)", m_ca.group(1))):
            rva = parse_hex_int(m.group(1))
            patches.append(
                {
                    "name": f"constant_alignment[{idx}]",
                    "subsystem": "cbv_alignment",
                    "rva": f"0x{rva:08X}",
                    "rva_int": rva,
                    "old": [0x41, 0xB8, 0x10, 0x00, 0x00, 0x00],
                    "new": [0x41, 0xB8, 0x00, 0x01, 0x00, 0x00],
                    "note": "PC D3D12 CBV alignment: 16B -> 256B",
                }
            )

    # 2. pieces.loads: UMA `+0x18` cpu_memory -> `+0x38` gpu_address
    for idx, m in enumerate(
        re.finditer(
            r"Load\s*\{\s*rva:\s*0x([0-9a-fA-F_]+),\s*old:\s*&\[([^\]]+)\],\s*new:\s*&\[([^\]]+)\]\s*\}",
            block,
        )
    ):
        rva = parse_hex_int(m.group(1))
        patches.append(
            {
                "name": f"pieces.load[{idx}]",
                "subsystem": "pieces",
                "rva": f"0x{rva:08X}",
                "rva_int": rva,
                "old": parse_byte_slice(m.group(2)),
                "new": parse_byte_slice(m.group(3)),
                "note": "Rewrite RageGpuBuffer +0x18 (cpu_memory) -> +0x38 (gpu_address)",
            }
        )

    # 3. audio_mix_unlock: je rel32 lock-leak fix
    m_au = re.search(
        r"audio_mix_unlock:\s*Some\(AudioMixUnlock\s*\{(.*?)\n\s*\}\),",
        block,
        re.DOTALL,
    )
    if m_au:
        body = m_au.group(1)
        rva = parse_hex_int(re.search(r"rva:\s*0x([0-9a-fA-F_]+)", body).group(1))
        old = parse_byte_slice(re.search(r"bytes:\s*\[([^\]]+)\]", body).group(1))
        tail = parse_hex_int(re.search(r"tail:\s*0x([0-9a-fA-F_]+)", body).group(1))
        rel = tail - (rva + 6)
        new = [0x0F, 0x84, *list(int(rel).to_bytes(4, "little", signed=True))]
        patches.append(
            {
                "name": "audio_mix_unlock.je",
                "subsystem": "audio",
                "rva": f"0x{rva:08X}",
                "rva_int": rva,
                "old": old,
                "new": new,
                "note": f"Retarget early return je -> unlocking exit 0x{tail:08X}",
            }
        )

    patches.sort(key=lambda p: p["rva_int"])
    return patches


def extract_render_phases(block: str) -> list[tuple[int, str]]:
    m_rp = re.search(r"render_phases:\s*Some\(RenderPhases\s*\{(.*?)\n\s*\}\),", block, re.DOTALL)
    if not m_rp:
        return []
    return [(int(m.group(1)), m.group(2)) for m in re.finditer(r"\((\d+),\s*\"([^\"]+)\"\)", m_rp.group(1))]


def extract_key_globals(block: str) -> list[dict]:
    """Extract curated high-value RAGE image globals for native C++ lifting."""
    specs = [
        ("g_device", r"device:\s*0x([0-9a-fA-F_]+)", "pieces"),
        ("g_device_main", r"device_main:\s*0x([0-9a-fA-F_]+)", "pieces"),
        ("g_stream_window_a", r"window_a:\s*0x([0-9a-fA-F_]+)", "streamed"),
        ("g_stream_window_size", r"window_size:\s*0x([0-9a-fA-F_]+)", "streamed"),
        ("g_stream_window_b", r"window_b:\s*0x([0-9a-fA-F_]+)", "streamed"),
        ("g_desc_global_tables", r"objects:\s*0x([0-9a-fA-F_]+)", "descriptor_tables"),
        ("g_desc_global_tables_made", r"made:\s*0x([0-9a-fA-F_]+)", "descriptor_tables"),
        ("g_desc_global_table_written", r"written:\s*0x([0-9a-fA-F_]+)", "global_tables"),
        ("g_desc_view_index_base", r"view_index_base:\s*0x([0-9a-fA-F_]+)", "materials"),
        ("g_frameheap_base", r"base:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_frameheap_state", r"state:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_frameheap_buffers", r"buffers:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_frameheap_sizes", r"sizes:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_frameheap_counts", r"counts:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_gpupool_base", r"gpupool:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_gpupool_size", r"gpupool_size:\s*0x([0-9a-fA-F_]+)", "frame_heaps"),
        ("g_transient_pool_base", r"pool_base:\s*0x([0-9a-fA-F_]+)", "transient"),
        ("g_transient_pool_size", r"pool_size:\s*0x([0-9a-fA-F_]+)", "transient"),
        ("g_transient_page_count", r"page_count:\s*0x([0-9a-fA-F_]+)", "transient"),
        ("g_transient_page_size", r"page_size:\s*0x([0-9a-fA-F_]+)", "transient"),
        ("g_mem_bvh_arena", r"bvh_arena:\s*Some\(0x([0-9a-fA-F_]+)\)", "bvh"),
        ("g_mem_bvh_alloc_fail", r"bvh_alloc_fail:\s*Some\(0x([0-9a-fA-F_]+)\)", "bvh"),
        ("g_frame_viewports", r"table:\s*0x([0-9a-fA-F_]+)", "viewports"),
        ("g_wc_heap_allocator", r"wc_heap_allocator:\s*0x([0-9a-fA-F_]+)", "capacities"),
        ("g_alias_page_table", r"alias_page_table:\s*0x([0-9a-fA-F_]+)", "capacities"),
    ]
    out: list[dict] = []
    for name, pat, sub in specs:
        m = re.search(pat, block)
        if m:
            rva = parse_hex_int(m.group(1))
            out.append({"name": name, "subsystem": sub, "rva": f"0x{rva:08X}", "rva_int": rva})
    out.sort(key=lambda g: g["rva_int"])
    return out


def fmt_bytes_cpp(bs: list[int], width: int) -> str:
    padded = bs + [0] * (width - len(bs))
    return "{" + ", ".join(f"0x{b:02X}" for b in padded) + "}"


def write_header(
    blake3: str,
    detours: list[dict],
    patches: list[dict],
    globals_list: list[dict],
    phases: list[tuple[int, str]],
) -> None:
    OUT_HDR.parent.mkdir(parents=True, exist_ok=True)
    max_entry = max((len(d["entry"]) for d in detours), default=16)
    max_patch = max((len(p["old"]) for p in patches), default=8)
    lines = [
        "#pragma once",
        "// Auto-generated from Foxhunt's verified RAGE Scarlett (1.0.2.1) hook table.",
        "// Do NOT hand-edit RVA constants; re-run scripts/export_rage_symbols.py.",
        "",
        "#include <cstdint>",
        "#include <cstddef>",
        "",
        "namespace rage::scarlett {",
        "",
        f'inline constexpr const char* kTargetExe = "game_scarlett_master.exe";',
        f'inline constexpr const char* kTargetBuild = "1.0.2.1";',
        f'inline constexpr const char* kTargetBlake3 = "{blake3}";',
        "",
        "// Verified RAGE engine struct layouts (Xbox Series X master build 1.0.2.1)",
        "#pragma pack(push, 1)",
        "struct RageGpuBuffer {",
        "    uint64_t vtable;          // +0x00",
        "    uint32_t count;           // +0x08",
        "    uint16_t stride_packed;   // +0x0C (low 12 bits = stride)",
        "    uint16_t bind_flags;      // +0x0E",
        "    uint16_t mem_flags;       // +0x10 (bits 0..1 cpu_kind, bit 2 owns memory)",
        "    uint8_t  _pad12[6];       // +0x12",
        "    uint64_t cpu_memory;      // +0x18",
        "    uint8_t  _pad20[0x18];    // +0x20",
        "    uint64_t gpu_address;     // +0x38",
        "};",
        "static_assert(offsetof(RageGpuBuffer, cpu_memory) == 0x18);",
        "static_assert(offsetof(RageGpuBuffer, gpu_address) == 0x38);",
        "",
        "struct RageTexLock {",
        "    uint64_t data_ptr;        // +0x00",
        "    uint32_t row_pitch;       // +0x08",
        "    uint32_t slice_pitch;     // +0x0C",
        "    uint64_t unmap_resource;  // +0x10",
        "    uint32_t size;            // +0x18",
        "    uint8_t  _pad1c[0x14];    // +0x1C",
        "    uint64_t resource;        // +0x30",
        "    uint32_t subresource;     // +0x38",
        "    uint8_t  mode;            // +0x3C (1=R, 2=W, 3=RW, 4=Discard, 5=NoOverwrite)",
        "    uint8_t  _pad3d[3];       // +0x3D",
        "};",
        "static_assert(sizeof(RageTexLock) == 0x40);",
        "",
        "struct RageDescTableLayout {",
        "    uint64_t _reserved0;      // +0x00",
        "    uint16_t slot_count;      // +0x08",
        "    uint8_t  srv_persist;     // +0x0A",
        "    uint8_t  srv_transient;   // +0x0B",
        "    uint8_t  uav_persist;     // +0x0C",
        "    uint8_t  uav_transient;   // +0x0D",
        "    uint8_t  _pad0e;          // +0x0E",
        "    uint8_t  cbv_count;       // +0x0F",
        "    uint64_t _reserved10;     // +0x10",
        "    uint32_t entries[1];      // +0x18 (slot index in bits 16..25)",
        "};",
        "static_assert(offsetof(RageDescTableLayout, entries) == 0x18);",
        "",
        "struct RageGlobalDescTable {",
        "    uint64_t _reserved0;      // +0x00",
        "    uint64_t layout_tagged;   // +0x08 (low 2 bits = root table index)",
        "    uint64_t table_address;   // +0x10",
        "};",
        "static_assert(offsetof(RageGlobalDescTable, layout_tagged) == 0x08);",
        "static_assert(offsetof(RageGlobalDescTable, table_address) == 0x10);",
        "",
        "struct RageMaterialHandle {",
        "    uint64_t ptr;             // +0x00 (matcb pool address, 0 = none)",
        "    uint64_t stamp;           // +0x08 (frame counter stamp)",
        "};",
        "static_assert(sizeof(RageMaterialHandle) == 0x10);",
        "",
        "struct RageFrameHeapState {",
        "    uint32_t bottom_cursor;   // +0x00 (CPU bottom-up write cursor)",
        "    uint32_t top_cursor;      // +0x04 (top-down write cursor)",
        "};",
        "static_assert(sizeof(RageFrameHeapState) == 0x08);",
        "#pragma pack(pop)",
        "",
        "// Transient page & descriptor table layout constants (verified 1.0.2.1)",
        "inline constexpr uint32_t kGlobalDescTableCount = 124;",
        "inline constexpr uint32_t kGlobalDescBlockCount = 62;",
        "inline constexpr uint32_t kFrameHeapCount = 6;",
        "inline constexpr uint32_t kTransientTrimGranule = 0x80;",
        "inline constexpr uint32_t kTransientBatchEntriesAt = 0x58;",
        "inline constexpr uint32_t kTransientEntryTakenAt = 0x60;",
        "inline constexpr uint32_t kTransientEntryFreedAt = 0x68;",
        "inline constexpr uint32_t kTransientEntryNextAt = 0x70;",
        "inline constexpr uint32_t kTransientPageMemoryAt = 0x10;",
        "inline constexpr uint32_t kTransientPageNextTakenAt = 0x30;",
        "inline constexpr uint32_t kTransientPageNextAt = 0x38;",
        "inline constexpr uint32_t kMaterialHandlesAt = 0x30;",
        "inline constexpr uint32_t kMaterialBlockSizesAt = 24;",
        "inline constexpr uint32_t kMaterialTableSlotsAt = 3325;",
        "",
        f"inline constexpr size_t kMaxEntryPrologueBytes = {max_entry};",
        f"inline constexpr size_t kMaxPatchBytes = {max_patch};",
        "",
        "struct DetourSymbol {",
        "    const char* name;",
        "    const char* subsystem;",
        "    uint64_t    rva;",
        "    uint8_t     entry_len;",
        "    uint8_t     entry[kMaxEntryPrologueBytes];",
        "    uint8_t     rip_rel_count;",
        "    uint8_t     rip_rel[4];",
        "};",
        "",
        "struct GlobalSymbol {",
        "    const char* name;",
        "    const char* subsystem;",
        "    uint64_t    rva;",
        "};",
        "",
        "struct BinaryPatch {",
        "    const char* name;",
        "    const char* subsystem;",
        "    uint64_t    rva;",
        "    uint8_t     len;",
        "    uint8_t     old_bytes[kMaxPatchBytes];",
        "    uint8_t     new_bytes[kMaxPatchBytes];",
        "};",
        "",
        "struct RenderPhaseInfo {",
        "    uint32_t    id;",
        "    const char* name;",
        "};",
        "",
        f"inline constexpr size_t kKnownDetourCount = {len(detours)};",
        "inline constexpr DetourSymbol kKnownDetours[] = {",
    ]
    for d in detours:
        rip_padded = (d["rip_relative"] + [0, 0, 0, 0])[:4]
        rip_str = "{" + ", ".join(str(x) for x in rip_padded) + "}"
        lines.append(
            f'    {{"{d["name"]}", "{d["subsystem"]}", {d["rva"]}ULL, '
            f'{len(d["entry"])}u, {fmt_bytes_cpp(d["entry"], max_entry)}, '
            f'{len(d["rip_relative"])}u, {rip_str}}},'
        )
    lines += [
        "};",
        "",
        f"inline constexpr size_t kKnownGlobalCount = {len(globals_list)};",
        "inline constexpr GlobalSymbol kKnownGlobals[] = {",
    ]
    for g in globals_list:
        lines.append(f'    {{"{g["name"]}", "{g["subsystem"]}", {g["rva"]}ULL}},')
    lines += [
        "};",
        "",
        f"inline constexpr size_t kBinaryPatchCount = {len(patches)};",
        "inline constexpr BinaryPatch kBinaryPatches[] = {",
    ]
    for p in patches:
        lines.append(
            f'    {{"{p["name"]}", "{p["subsystem"]}", {p["rva"]}ULL, '
            f'{len(p["old"])}u, {fmt_bytes_cpp(p["old"], max_patch)}, {fmt_bytes_cpp(p["new"], max_patch)}}},'
        )
    lines += [
        "};",
        "",
        f"inline constexpr size_t kRenderPhaseCount = {len(phases)};",
        "inline constexpr RenderPhaseInfo kRenderPhases[] = {",
    ]
    for pid, pname in phases:
        lines.append(f'    {{{pid}u, "{pname}"}},')
    lines += [
        "};",
        "",
        "} // namespace rage::scarlett",
        "",
    ]
    OUT_HDR.write_text("\n".join(lines), encoding="utf-8")


def main() -> None:
    src = HOOKS_RS.read_text(encoding="utf-8")
    block = extract_hooks_block(src)
    m_b3 = re.search(r'blake3:\s*"([0-9a-fA-F]+)"', block)
    blake3 = m_b3.group(1) if m_b3 else ""
    detours = extract_detours(block)
    patches = extract_patches(block)
    globals_list = extract_key_globals(block)
    phases = extract_render_phases(block)

    OUT_JSON.parent.mkdir(parents=True, exist_ok=True)
    OUT_JSON.write_text(
        json.dumps(
            {
                "target": "game_scarlett_master.exe",
                "build": "1.0.2.1",
                "blake3": blake3,
                "source": str(HOOKS_RS),
                "detour_count": len(detours),
                "global_count": len(globals_list),
                "patch_count": len(patches),
                "render_phase_count": len(phases),
                "detours": detours,
                "globals": globals_list,
                "patches": patches,
                "render_phases": [{"id": pid, "name": pname} for pid, pname in phases],
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    write_header(blake3, detours, patches, globals_list, phases)
    print(
        f"Exported {len(detours)} detours, {len(globals_list)} globals, "
        f"{len(patches)} binary patches, {len(phases)} render phases -> {OUT_JSON} & {OUT_HDR}"
    )


if __name__ == "__main__":
    main()
