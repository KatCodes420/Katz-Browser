#!/usr/bin/env python3
"""Generate Katz's HTML named character reference lookup table."""

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "crates/katz-html/data/entities.json"
OUTPUT = ROOT / "crates/katz-html/src/entities.rs"

def rust_string(value: str) -> str:
    result = ['"']

    for char in value:
        code = ord(char)

        if char == '"':
            result.append('\\"')
        elif char == '\\':
            result.append('\\\\')
        elif not char.isprintable():
            # Represent invisible Unicode explicitly in Rust source.
            result.append(f'\\u{{{code:X}}}')
        else:
            result.append(char)

    result.append('"')
    return ''.join(result)

data = json.loads(SOURCE.read_text(encoding="utf-8"))

entries = []

for key, entry in data.items():
    if not key.startswith("&"):
        raise ValueError(f"Unexpected entity key: {key!r}")

    # The input keys include '&'; lookup names must not.
    entries.append((key[1:], entry["characters"]))

entries.sort(key=lambda item: item[0])

if len({name for name, _ in entries}) != len(entries):
    raise ValueError("Duplicate entity names after normalization")

max_length = max(len(name.encode("ascii")) for name, _ in entries)

lines = [
    "// GENERATED FILE. DO NOT EDIT MANUALLY.",
    "// Source: https://html.spec.whatwg.org/entities.json",
    "",
    f"pub(crate) const MAX_NAMED_REFERENCE_LEN: usize = {max_length};",
    "",
    "pub(crate) static NAMED_CHARACTER_REFERENCES: &[(&str, &str)] = &[",
]

for name, replacement in entries:
    lines.append(
        f"    ({rust_string(name)}, {rust_string(replacement)}),"
    )

lines.extend(["];", ""])

OUTPUT.write_text("\n".join(lines), encoding="utf-8")

print(f"Generated {len(entries)} named references.")
print(f"Maximum name length: {max_length}.")
