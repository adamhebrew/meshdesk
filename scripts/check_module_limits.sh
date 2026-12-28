#!/usr/bin/env bash
# MeshDesk 架构边界与生产代码行数门禁脚本（CI / 本地通用）
# 规则：
#   1. 生产代码行数统计自动剥离内联 `#[cfg(test)] mod ...` 测试块与独立测试文件；
#   2. 默认全仓任意生产 .rs 文件不得超过 MAX_LINES 行（默认 400 行）；
#      历史遗留超限大文件纳入棘轮基线（RATCHET_LIMITS）：只许减不许增；
#   3. 禁止历史单体上帝文件（desktop_ui.rs / client_app.rs / connect_diag.rs）回流；
#   4. 严格层级依赖隔离（覆盖 use / pub use / 多行分组 use { ... } / crate:: 全限定路径）：
#      - state/ 为纯无头状态机，禁止引用 eframe/egui/winit/softbuffer/iroh/meshdesk_transport/tokio
#      - ui/    为纯视图展示层，禁止直接引用 iroh/meshdesk_transport/tokio
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MAX_LINES="${MESHDESK_MAX_LINES:-400}"

python3 - "$ROOT_DIR" "$MAX_LINES" << 'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
max_lines = int(sys.argv[2])
crates_dir = root / "crates"
meshdesk_src = crates_dir / "meshdesk" / "src"

# 历史超限生产文件棘轮基线（仅计 #[cfg(test)] 之前的生产代码行；只许减不许增）
RATCHET_LIMITS = {
    "crates/meshdesk/src/host_service/mod.rs": 1211,
    "crates/meshdesk/src/host_service/video_pipeline.rs": 1048,
    "crates/meshdesk/src/main.rs": 455,
    "crates/meshdesk-media/src/audio.rs": 744,
    "crates/meshdesk-media/src/codec.rs": 776,
    "crates/meshdesk-media/src/convert.rs": 799,
    "crates/meshdesk-media/src/display_mode.rs": 1007,
    "crates/meshdesk-media/src/input.rs": 1526,
    "crates/meshdesk-media/src/power.rs": 492,
    "crates/meshdesk-proto/src/lib.rs": 722,
    "crates/meshdesk-transport/src/keystore.rs": 454,
}

LEGACY_MONOLITHS = ("desktop_ui.rs", "client_app.rs", "connect_diag.rs")

LAYER_FORBIDDEN = {
    "state": (
        ("eframe", "egui", "winit", "softbuffer", "iroh", "meshdesk_transport", "tokio"),
        "state/ must remain headless & transport-agnostic",
    ),
    "ui": (
        ("iroh", "meshdesk_transport", "tokio"),
        "ui/ must not reference network/transport/runtime crates directly",
    ),
}

CFG_TEST_RE = re.compile(r"^\s*#\[cfg\(test\)\]\s*\n\s*mod\s+", re.M)
BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.S)
LINE_COMMENT_RE = re.compile(r"//[^\n]*")


def is_test_file(path: pathlib.Path, rel: str) -> bool:
    return path.name == "tests.rs" or path.name.endswith("_test.rs") or "/tests/" in rel


def strip_cfg_test(text: str) -> str:
    m = CFG_TEST_RE.search(text)
    return text[: m.start()] if m else text


def strip_comments(text: str) -> str:
    text = BLOCK_COMMENT_RE.sub("", text)
    return LINE_COMMENT_RE.sub("", text)


violations = 0

# 1. 全仓生产文件行数上限 + 棘轮基线
if crates_dir.is_dir():
    for rs in sorted(crates_dir.rglob("*.rs")):
        rel = rs.relative_to(root).as_posix()
        if is_test_file(rs, rel):
            continue
        prod_text = strip_cfg_test(rs.read_text(encoding="utf-8"))
        lines = len(prod_text.splitlines())
        limit = max(max_lines, RATCHET_LIMITS.get(rel, max_lines))
        if lines > limit:
            tag = "RATCHET-LIMIT" if rel in RATCHET_LIMITS else "LINE-LIMIT"
            print(f"[FAIL][{tag}] {rel} has {lines} prod lines (limit: {limit})")
            violations += 1

# 2. 禁止历史单体上帝文件回流
for legacy in LEGACY_MONOLITHS:
    if (meshdesk_src / legacy).is_file():
        print(f"[FAIL][LEGACY-MONOLITH] crates/meshdesk/src/{legacy} must remain deleted")
        violations += 1

# 3. 严格层级隔离（检测任意非注释生产代码中的 crate_name:: 或 use 树引用）
for layer, (forbidden_crates, reason) in LAYER_FORBIDDEN.items():
    layer_dir = meshdesk_src / layer
    if not layer_dir.is_dir():
        continue
    crate_alt = "|".join(re.escape(c) for c in forbidden_crates)
    # 捕获: (a) 任意 crate:: 路径 (含 use/pub use/多行 use { ... }/内联全限定调用)
    #       (b) 裸 `use crate;` 或 `pub use crate;`
    pat = re.compile(rf"\b(?:{crate_alt})\s*::|\b(?:pub(?:\([^)]*\))?\s+)?use\s+(?:{crate_alt})\b")
    for rs in sorted(layer_dir.rglob("*.rs")):
        rel = rs.relative_to(root).as_posix()
        if is_test_file(rs, rel):
            continue
        prod_no_comments = strip_comments(strip_cfg_test(rs.read_text(encoding="utf-8")))
        matches = list(pat.finditer(prod_no_comments))
        if matches:
            print(f"[FAIL][LAYER-BOUNDARY] {rel} violates rule: {reason}")
            for m in matches[:5]:
                line_no = prod_no_comments[: m.start()].count("\n") + 1
                line_txt = prod_no_comments.splitlines()[line_no - 1].strip()
                print(f"    line {line_no}: {line_txt}")
            violations += 1

if violations > 0:
    print(f"\nModule limit & architecture boundary check FAILED with {violations} violation(s).")
    sys.exit(1)

print(
    f"OK: all workspace production modules pass <= {max_lines}-line limit (with ratchet baseline), "
    "legacy monoliths removed, and strict layer isolation checks pass."
)
PY
