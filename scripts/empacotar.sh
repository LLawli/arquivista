#!/usr/bin/env bash
# Empacota um binário já compilado: tarball com o binário, a doc e as regras
# de alerta, e o seu .sha256. O release do CI usa este script.
#
#   scripts/empacotar.sh <binário> <versão> <alvo>
#   ex.: scripts/empacotar.sh target/x86_64-unknown-linux-musl/release/arquivista 0.1.0 x86_64-unknown-linux-musl
#
# Saída em dist/.
set -euo pipefail
cd "$(dirname "$0")/.."
binario=$1 versao=$2 alvo=$3
nome="arquivista-v$versao-$alvo"
mkdir -p dist
rm -rf "dist/$nome"

mkdir -p "dist/$nome/docs"
install -m 0755 "$binario" "dist/$nome/arquivista"
cp README.md LICENSE CHANGELOG.md .env.example "dist/$nome/"
cp -r docs/alertas "dist/$nome/docs/"
tar -C dist -czf "dist/$nome.tar.gz" "$nome"
rm -rf "dist/$nome"

cd dist
# artefato faltando ou vazio para o release aqui
[ -s "$nome.tar.gz" ] || { echo "faltou $nome.tar.gz" >&2; exit 1; }
sha256sum "$nome.tar.gz" >"$nome.tar.gz.sha256"
echo "$(cat "$nome.tar.gz.sha256")  ($(($(stat -c %s "$nome.tar.gz") / 1024)) KiB)"
