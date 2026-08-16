#!/usr/bin/env python3
"""Compare the official realm-core dump against the Rust reader dump."""
import json
import sys

def load(path):
    rows = {}
    with open(path) as f:
        for line in f:
            obj = json.loads(line)
            key = (obj["table"], obj["row"])
            rows[key] = obj["cols"]
    return rows

NPOS = 2**64 - 1

def normalize(v):
    if isinstance(v, list):
        return [normalize(x) for x in v if not (isinstance(x, dict) and x.get("r") == NPOS)]
    return v

def eq(a, b):
    a, b = normalize(a), normalize(b)
    # Floats may be printed with different formatting; compare with tolerance.
    if isinstance(a, (dict,)) and isinstance(b, (dict,)):
        if set(a) != set(b):
            return False
        for k in a:
            if not eq(a[k], b[k]):
                return False
        return True
    if isinstance(a, float) or isinstance(b, float):
        if isinstance(a, (int, float)) and isinstance(b, (int, float)):
            fa, fb = float(a), float(b)
            return abs(fa - fb) <= 1e-9 * max(1.0, abs(fa), abs(fb))
        return False
    if isinstance(a, str) and isinstance(b, str):
        # Float values are quoted on both sides to preserve precision.
        try:
            return eq(float(a), float(b))
        except ValueError:
            return a == b
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(eq(x, y) for x, y in zip(a, b))
    return a == b

core = load(sys.argv[1])
rust = load(sys.argv[2])

print(f"core rows: {len(core)}, rust rows: {len(rust)}")

only_core = set(core) - set(rust)
only_rust = set(rust) - set(core)
if only_core:
    print(f"rows only in core dump: {len(only_core)}, e.g. {sorted(only_core)[:5]}")
if only_rust:
    print(f"rows only in rust dump: {len(only_rust)}, e.g. {sorted(only_rust)[:5]}")

mismatched_cols = 0
mismatched_values = []
for key in sorted(set(core) & set(rust)):
    c, r = core[key], rust[key]
    if set(c) != set(r):
        only_in_c = set(c) - set(r)
        only_in_r = set(r) - set(c)
        mismatched_cols += 1
        if len(mismatched_values) < 10:
            mismatched_values.append((key, f"columns differ: core-only={sorted(only_in_c)[:3]} rust-only={sorted(only_in_r)[:3]}"))
        continue
    for col in c:
        if not eq(c[col], r[col]):
            mismatched_values.append((key, f"{col}: core={c[col]!r} rust={r[col]!r}"))

print(f"rows with column mismatches: {mismatched_cols}")
print(f"value mismatches: {len(mismatched_values)}")
for key, msg in mismatched_values[:15]:
    print(f"  {key}: {msg}")

if not only_core and not only_rust and not mismatched_values and not mismatched_cols:
    print("DUMPS IDENTICAL (floats within 1e-9 relative tolerance)")
