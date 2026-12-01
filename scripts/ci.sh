#!/usr/bin/env bash
# Todos os gates: o CI roda exatamente isto.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo audit
if command -v shellcheck >/dev/null; then
  shellcheck -x scripts/*.sh
fi
# A versão do Prometheus da VPS; sem promtool no PATH, pelo container.
PROMETHEUS_IMAGEM=prom/prometheus:v3.8.1
promtool() {
  if type -P promtool >/dev/null; then
    command promtool "$@"
  elif command -v docker >/dev/null; then
    docker run --rm -v "$PWD:/r:ro" -w /r --entrypoint promtool "$PROMETHEUS_IMAGEM" "$@"
  else
    echo "sem promtool nem docker: regras de alerta não testadas" >&2
    return 1
  fi
}
(cd docs/alertas && promtool check rules regras.yml && promtool test rules testes.yml)
