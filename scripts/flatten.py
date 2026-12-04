#!/usr/bin/env python3
"""Flattens a program's sources into one file, flattened/<program>.rs, for reading or sharing the whole program at once.

Each `mod x;` is written out as `mod x { <x's file> }`, so the file still compiles to the same program.

Usage: python3 scripts/flatten.py [program ...]    (default: vanna_credit_layer)
"""
import datetime
import os
import re
import sys

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
MOD = re.compile(r"^(\s*)((?:pub(?:\([a-z]+\))? )?)mod ([a-z_][a-z0-9_]*);\s*$")


def child_path(parent, name):
    folder, base = os.path.split(parent)
    if base not in ("lib.rs", "mod.rs"):
        folder = os.path.join(folder, base[:-3])
    found = [p for p in (os.path.join(folder, name + ".rs"), os.path.join(folder, name, "mod.rs")) if os.path.exists(p)]
    if len(found) != 1:
        sys.exit(f"{parent}: cannot find the one file for `mod {name};` ({found})")
    return found[0]


def flatten(path, src, used):
    used.append(path)
    lines = []
    for line in open(path).read().rstrip("\n").split("\n"):
        declared = MOD.match(line)
        if not declared:
            lines.append(line)
            continue
        indent, visibility, name = declared.groups()
        child = child_path(path, name)
        lines.append(f"{indent}// ---- src/{os.path.relpath(child, src)} ----")
        lines.append(f"{indent}{visibility}mod {name} {{")
        lines.append(flatten(child, src, used))
        lines.append(f"{indent}}}")
    return "\n".join(lines)


def main(program):
    src = os.path.normpath(os.path.join(ROOT, "programs", program, "src"))
    used = []
    body = flatten(os.path.join(src, "lib.rs"), src, used)
    every = {os.path.join(d, f) for d, _, files in os.walk(src) for f in files if f.endswith(".rs")}
    if every - set(used):
        sys.exit(f"{program}: files no module declares: {sorted(every - set(used))}")
    header = (
        f"// {program}, flattened by scripts/flatten.py: all of programs/{program}/src in one file.\n"
        f"// Each `mod x;` is written out as `mod x {{ ... }}` holding that file, so this compiles to the same program.\n"
        f"// Generated on {datetime.date.today()} from {len(used)} files: run the script again after a change.\n"
    )
    out = os.path.normpath(os.path.join(ROOT, "flattened", program + ".rs"))
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w") as f:
        f.write(header + "\n" + body + "\n")
    print(f"{os.path.relpath(out, ROOT)}: {len(used)} files, {len((header + body).splitlines())} lines")


if __name__ == "__main__":
    for name in sys.argv[1:] or ["vanna_credit_layer"]:
        main(name)
