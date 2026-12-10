#!/usr/bin/env python3
r"""
Read-only PE binary verifier for Yellowstone Recomp.

Opens a user-supplied retail game_scarlett_master.exe strictly read-only ("rb"),
parses its PE32+ section table, and validates 100% of exported detour prologues
and binary patch sites in symbols/rage_scarlett_1.0.2.1.json against actual bytes
on disk.

Usage:
    python scripts/verify_pe_symbols.py <path-to-game_scarlett_master.exe>
    (or set YS_GAME_DIR to the retail game directory)
"""
from __future__ import annotations

import json
import os
import struct
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SYM_JSON = REPO_ROOT / "symbols" / "rage_scarlett_1.0.2.1.json"
if len(sys.argv) > 1:
    EXE_PATH = Path(sys.argv[1])
elif os.environ.get("YS_GAME_DIR"):
    EXE_PATH = Path(os.environ["YS_GAME_DIR"]) / "game_scarlett_master.exe"
else:
    EXE_PATH = Path("game_scarlett_master.exe")


def parse_pe_sections(f) -> list[tuple[str, int, int, int, int]]:
    f.seek(0)
    dos = f.read(64)
    if dos[:2] != b"MZ":
        raise ValueError("Not a valid MZ/PE executable")
    pe_off = struct.unpack_from("<I", dos, 0x3C)[0]
    f.seek(pe_off)
    sig = f.read(4)
    if sig != b"PE\x00\x00":
        raise ValueError("Missing PE signature")
    coff = f.read(20)
    _machine, num_sections, _ts, _sym, _nsym, opt_size, _chars = struct.unpack("<HHIIIHH", coff)
    f.seek(pe_off + 24 + opt_size)
    sections: list[tuple[str, int, int, int, int]] = []
    for _ in range(num_sections):
        hdr = f.read(40)
        name = hdr[:8].rstrip(b"\x00").decode("ascii", errors="replace")
        vsize, vaddr, raw_size, raw_ptr = struct.unpack_from("<IIII", hdr, 8)
        sections.append((name, vaddr, vsize, raw_ptr, raw_size))
    return sections


def rva_to_file_offset(sections: list[tuple[str, int, int, int, int]], rva: int) -> int | None:
    for _name, vaddr, vsize, raw_ptr, raw_size in sections:
        span = max(vsize, raw_size)
        if vaddr <= rva < vaddr + span:
            off = rva - vaddr
            if off < raw_size:
                return raw_ptr + off
    return None


def main() -> int:
    catalog = json.loads(SYM_JSON.read_text(encoding="utf-8"))
    if not EXE_PATH.is_file():
        print(f"ERROR: Target executable not found: {EXE_PATH}", file=sys.stderr)
        return 2

    detours = catalog["detours"]
    patches = catalog["patches"]
    mismatches = 0

    with EXE_PATH.open("rb") as f:
        sections = parse_pe_sections(f)
        print(f"PE sections ({len(sections)}): " + ", ".join(f"{s[0]}@0x{s[1]:X}" for s in sections))

        for d in detours:
            rva = d["rva_int"]
            expected = bytes(d["entry"])
            off = rva_to_file_offset(sections, rva)
            if off is None:
                print(f"MISS detour {d['name']} @ 0x{rva:08X}: unmapped RVA")
                mismatches += 1
                continue
            f.seek(off)
            actual = f.read(len(expected))
            if actual != expected:
                print(
                    f"MISMATCH detour {d['name']} @ 0x{rva:08X}: "
                    f"expected {expected.hex(' ')}, got {actual.hex(' ')}"
                )
                mismatches += 1

        for p in patches:
            rva = p["rva_int"]
            expected = bytes(p["old"])
            off = rva_to_file_offset(sections, rva)
            if off is None:
                print(f"MISS patch {p['name']} @ 0x{rva:08X}: unmapped RVA")
                mismatches += 1
                continue
            f.seek(off)
            actual = f.read(len(expected))
            if actual != expected:
                print(
                    f"MISMATCH patch {p['name']} @ 0x{rva:08X}: "
                    f"expected {expected.hex(' ')}, got {actual.hex(' ')}"
                )
                mismatches += 1

    print(
        f"Verified {len(detours)} detours + {len(patches)} binary patches against "
        f"{EXE_PATH.name} (read-only): {mismatches} mismatches."
    )
    return 1 if mismatches else 0


if __name__ == "__main__":
    raise SystemExit(main())
