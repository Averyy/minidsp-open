#!/usr/bin/env python3
"""Refuse a firmware ELF with functions that move the stack pointer unsafely.

Why: docs/bug-stack-realignment.md
"""
import re
import struct
import sys

REALIGNMENT = re.compile(
    rb"[\x00\x10\x20\x30\x40\x50\x60\x70\x80\x90\xa0\xb0\xc0\xd0\xe0\xf0].\x10"
    rb"[\x00\x10\x20\x30\x40\x50\x60\x70\x80\x90\xa0\xb0\xc0\xd0\xe0\xf0].\xc0"
    rb"(?:[\x0a\x1a\x2a\x3a\x4a\x5a\x6a\x7a\x8a\x9a\xaa\xba\xca\xda\xea\xfa]\x11"
    rb"|[\x00\x10\x20\x30\x40\x50\x60\x70\x80\x90\xa0\xb0\xc0\xd0\xe0\xf0]\x11\x80)",
    re.DOTALL,
)
EXECUTABLE = 0x4
FUNCTION = 2


def sections(elf):
    offset, count = struct.unpack_from("<I", elf, 32)[0], struct.unpack_from("<H", elf, 48)[0]
    return [struct.unpack_from("<10I", elf, offset + 40 * i) for i in range(count)]


def functions(elf, table):
    for _, kind, _, _, offset, size, link, *_ in table:
        if kind != 2:
            continue
        names = table[link][4]
        for at in range(offset, offset + size, 16):
            name, address, length, info = struct.unpack_from("<3IB", elf, at)
            if info & 0xF == FUNCTION and length:
                end = elf.index(b"\0", names + name)
                yield address, length, elf[names + name : end].decode()


def unsafe_functions(elf):
    table = sections(elf)
    known = sorted(functions(elf, table))
    for _, kind, flags, address, offset, size, *_ in table:
        if kind != 1 or not flags & EXECUTABLE:
            continue
        for match in REALIGNMENT.finditer(elf, offset, offset + size):
            at = address + match.start() - offset
            yield next((n for a, length, n in known if a <= at < a + length), hex(at))


def main():
    with open(sys.argv[1], "rb") as file:
        found = list(unsafe_functions(file.read()))
    if found:
        sys.exit(
            "These functions can corrupt the registers of their caller "
            "(docs/bug-stack-realignment.md):\n  " + "\n  ".join(found)
        )


if __name__ == "__main__":
    main()
