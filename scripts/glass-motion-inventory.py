#!/usr/bin/env python3
"""Index Slint animation declarations, timing sources and glass consumers."""
import argparse
import re
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
IGNORED = re.compile(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*.*?\*/', re.S)
BASE = re.compile(r"\bcomponent\s+([\w-]+)\s+inherits\s+([\w-]+)")
SITE = re.compile(
    # Look ahead so GlassMotion tokens nested inside animate blocks also appear.
    r"(?=(?P<animate>\banimate\s+[^{};]+\{[^{}]*\}))"
    r"|(?P<timer>\b(?:[\w-]+\s*:=\s*)?Timer\s*\{[^{}]*?interval\s*:[^;]+;)"
    r"|(?P<tick>\banimation-tick\s*\(\s*\))"
    r"|(?P<motion>\bGlassMotion\.[\w-]+)"
    r"|(?P<inherits>\bcomponent\s+[\w-]+\s+inherits\s+[\w-]+)"
    r"|(?P<component>\b[A-Z][\w-]*)(?=\s*\{)"
)


def inventory(files):
    parents = dict(pair for src in files.values() for pair in BASE.findall(src))
    for path, src in files.items():
        for match in SITE.finditer(src):
            kind = match.lastgroup
            detail = " ".join(match[kind].split())
            if kind in ("component", "inherits"):
                chain = [detail.split()[1] if kind == "inherits" else detail]
                if kind == "inherits" and chain[0] == "GlassSurface":
                    continue
                while chain[-1] in parents and parents[chain[-1]] not in chain:
                    chain.append(parents[chain[-1]])
                if "GlassSurface" in chain:
                    if kind == "component":
                        kind = "surface"
                    detail = " -> ".join(chain[:chain.index("GlassSurface") + 1])
                elif detail in ("GlassPress", "GlassDepth"):
                    kind = "driver"
                else:
                    continue
            yield path, src.count("\n", 0, match.start()) + 1, kind, detail


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summary", action="store_true", help="print counts only")
    args = parser.parse_args()
    files = {
        path.relative_to(ROOT): IGNORED.sub(
            lambda m: " " + "\n" * m.group().count("\n"), path.read_text(encoding="utf-8")
        )
        for path in sorted((ROOT / "ui").rglob("*.slint"))
    }
    counts = Counter()
    animated = set()
    for path, line, kind, detail in inventory(files):
        counts[kind] += 1
        if kind == "animate":
            animated.add(path)
        if not args.summary:
            print(f"{path}:{line}\t{kind}\t{detail}")
    print(f"{len(files)} Slint files, {len(animated)} with animate blocks")
    print(", ".join(f"{name}={n}" for name, n in sorted(counts.items())))


if __name__ == "__main__":
    main()
