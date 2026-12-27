#!/usr/bin/env bash
# MeshDesk 架构边界与单文件行数溢出门禁脚本（CI / 本地通用）
# 规则：
#   1. 新架构目录 (app/ state/ session/ render/ ui/) 下的生产 .rs 文件不得超过 MAX_LINES 行（默认 400 行）；
#      测试文件 (*_test.rs, tests.rs, tests/) 不受此上限限制。
#   2. 层级依赖隔离：
#      - state/ 为纯无头状态机，禁止依赖 eframe/egui/winit/softbuffer/iroh/meshdesk_transport/tokio
#      - ui/    为纯视图展示层，禁止直接依赖 iroh/meshdesk_transport/tokio
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC_ROOT="$ROOT_DIR/crates/meshdesk/src"
MAX_LINES="${MESHDESK_MAX_LINES:-400}"

violations=0

check_dir_line_limits() {
  local rel_dir="$1"
  local abs_dir="$SRC_ROOT/$rel_dir"
  [[ -d "$abs_dir" ]] || return 0

  while IFS= read -r -d '' file; do
    local base
    base="$(basename "$file")"
    # 跳过纯测试文件
    if [[ "$base" == "tests.rs" || "$base" == *_test.rs || "$file" == *"/tests/"* ]]; then
      continue
    fi
    local lines
    lines="$(wc -l < "$file" | tr -d ' ')"
    if (( lines > MAX_LINES )); then
      echo "[FAIL][LINE-LIMIT] ${file#"$ROOT_DIR/"} has ${lines} lines (limit: ${MAX_LINES})"
      violations=$((violations + 1))
    fi
  done < <(find "$abs_dir" -type f -name '*.rs' -print0)
}

check_forbidden_imports() {
  local rel_dir="$1"
  local pattern="$2"
  local reason="$3"
  local abs_dir="$SRC_ROOT/$rel_dir"
  [[ -d "$abs_dir" ]] || return 0

  while IFS= read -r -d '' file; do
    local base
    base="$(basename "$file")"
    if [[ "$base" == "tests.rs" || "$base" == *_test.rs || "$file" == *"/tests/"* ]]; then
      continue
    fi
    if grep -nE "$pattern" "$file" >/dev/null 2>&1; then
      echo "[FAIL][LAYER-BOUNDARY] ${file#"$ROOT_DIR/"} violates rule: ${reason}"
      grep -nE "$pattern" "$file" | sed 's/^/    /'
      violations=$((violations + 1))
    fi
  done < <(find "$abs_dir" -type f -name '*.rs' -print0)
}

for layer in app state session render ui autostart console_state console_tasks remote_client runtime_config; do
  check_dir_line_limits "$layer"
done

# 校验无界面 CLI 模式单文件同样遵守行数上限
if [[ -f "$SRC_ROOT/cli_modes.rs" ]]; then
  cli_lines="$(wc -l < "$SRC_ROOT/cli_modes.rs" | tr -d ' ')"
  if (( cli_lines > MAX_LINES )); then
    echo "[FAIL][LINE-LIMIT] crates/meshdesk/src/cli_modes.rs has ${cli_lines} lines (limit: ${MAX_LINES})"
    violations=$((violations + 1))
  fi
fi

# 禁止已拆除的历史单体上帝文件及废弃过渡文件回流
for legacy in desktop_ui.rs client_app.rs connect_diag.rs; do
  if [[ -f "$SRC_ROOT/$legacy" ]]; then
    echo "[FAIL][LEGACY-MONOLITH] crates/meshdesk/src/${legacy} must remain deleted"
    violations=$((violations + 1))
  fi
done

check_forbidden_imports "state" \
  '^\s*use\s+(eframe|egui|winit|softbuffer|iroh|meshdesk_transport|tokio)\b' \
  'state/ must remain headless & transport-agnostic'

check_forbidden_imports "ui" \
  '^\s*use\s+(iroh|meshdesk_transport|tokio)\b' \
  'ui/ must not import network/transport/runtime crates directly'

if (( violations > 0 )); then
  echo ""
  echo "Module limit & architecture boundary check FAILED with ${violations} violation(s)."
  exit 1
fi

echo "OK: all new architecture modules pass <= ${MAX_LINES}-line limit, legacy monoliths removed, and layer isolation checks pass."
