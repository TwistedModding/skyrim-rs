"""Writes crates/host/profiles/1-4-15.profile, Skyrim VR 1.4.15's difference from 1.7.104.

VR shares SE's Address Library ids, so every id row comes from the 1.5.97 profile and VR Address
Library for SKSEVR's version-1-4-15-0.csv resolves it. Layouts are another matter: VR moved parts of
the engine (NiAVObject is 0x138 instead of 0x110, PlayerCharacter, the renderer, input), so no SE
member, size, slot, base or site row is trusted on VR. Every ledger item is written unverified, and
a plugin that uses one is refused, until scripts/vr-1-4-15.overrides gives it a value checked against
SkyrimVR.exe. Enum rows are copied from SE unless overridden.

    python -I scripts/vr_profile.py            # writes the profile
    python -I scripts/vr_profile.py --check    # fails when the written profile is stale
"""

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SE_PROFILE = ROOT / "crates/host/profiles/1-5-97.profile"
LEDGER = ROOT / "crates/sre/src/generated/ledger_tables.rs"
OVERRIDES = ROOT / "scripts/vr-1-4-15.overrides"
OUT = ROOT / "crates/host/profiles/1-4-15.profile"

HEADER = ["skyrim-rs-profile 1", "runtime 1.4.15", "address-library version-1-4-15-0.csv", "database se"]
ID_KINDS = ("id", "id-missing", "id-unverified", "id-address")


def ledger_tables(text):
    """The four raw-string tables of ledger_tables.rs, each a list of tab-separated lines."""
    tables = {}
    for name in ("MEMBERS", "BASES", "SIZES", "SLOTS"):
        start = text.index(f'pub const {name}: &str = r"') + len(f'pub const {name}: &str = r"')
        end = text.index('";', start)
        tables[name] = [line for line in text[start:end].split("\n") if line]
    return tables


def ledger_keys(tables):
    """Profile keys of every ledger item, by row kind."""
    members = [line.split("\t")[0] for line in tables["MEMBERS"]]
    bases = [line.split("\t")[0] for line in tables["BASES"]]
    sizes = [line.split("\t")[0] for line in tables["SIZES"]]
    slots = []
    for line in tables["SLOTS"]:
        cls, spec = line.split("\t")
        for table in spec.split(","):
            vtable, count = table.split(":")
            slots.extend(f"{cls}[{vtable}].{index:x}" for index in range(int(count, 16)))
    return {"member": members, "base": bases, "size": sizes, "slot": slots}


def row_key(fields):
    """(kind family, key) of a profile row, as the reader keys it."""
    kind = fields[0]
    family = kind.split("-")[0] if not kind.startswith("id") else "id"
    if family == "site":
        return family, (fields[1], fields[2])
    return family, fields[1]


def read_overrides():
    rows = {}
    for number, raw in enumerate(OVERRIDES.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        fields = line.split()
        key = row_key(fields)
        if key in rows:
            raise SystemExit(f"{OVERRIDES.name}:{number}: a second row for {key}")
        rows[key] = " ".join(fields)
    return rows


def build():
    overrides = read_overrides()
    used = set()

    def emit(family, key, default):
        if (family, key) in overrides:
            used.add((family, key))
            return overrides[(family, key)]
        return default

    out = list(HEADER)
    se_sites = []
    se_enums = []
    for line in SE_PROFILE.read_text(encoding="utf-8").splitlines()[4:]:
        fields = line.split(" ")
        if fields[0] in ID_KINDS:
            out.append(emit("id", fields[1], line))
        elif fields[0].startswith("site"):
            se_sites.append((fields[1], fields[2]))
        elif fields[0].startswith("enum"):
            se_enums.append((fields[1], line))
    for (family, key), row in overrides.items():
        if family == "id" and (family, key) not in used:
            used.add((family, key))
            out.append(row)
    keys = ledger_keys(ledger_tables(LEDGER.read_text(encoding="utf-8")))
    for family in ("member", "size", "slot", "base"):
        for key in keys[family]:
            out.append(emit(family, key, f"{family}-unverified {key}"))
    for site in sorted(set(se_sites)):
        out.append(emit("site", site, f"site-unverified {site[0]} {site[1]}"))
    for key, line in se_enums:
        out.append(emit("enum", key, line))
    for (family, key), row in overrides.items():
        if (family, key) not in used:
            if family in ("member", "size", "slot", "base"):
                raise SystemExit(f"{OVERRIDES.name}: {row!r} names no ledger item")
            out.append(row)
    return "\n".join(out) + "\n"


def main():
    text = build()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            raise SystemExit(f"{OUT.relative_to(ROOT)} is stale: run scripts/vr_profile.py")
        return
    OUT.write_text(text, encoding="utf-8", newline="\n")
    print(f"wrote {OUT.relative_to(ROOT)}: {text.count(chr(10))} rows")


if __name__ == "__main__":
    main()
