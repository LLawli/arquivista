#!/usr/bin/env bash
# Notas do GitHub Release: a seção da versão no CHANGELOG.md, como instalar e
# os sha256 dos artefatos.
#
#   scripts/notas-release.sh <tag> [diretório dos artefatos]
set -euo pipefail
cd "$(dirname "$0")/.."
tag=$1
dist=${2:-dist}
versao=${tag#v}
repo=https://github.com/LLawli/arquivista
baixar="$repo/releases/download/$tag"
imagem=ghcr.io/llawli/arquivista

secao=$(awk -v cab="## [$versao]" '
  index($0, "## [") == 1 { if (dentro) exit; if (index($0, cab) == 1) { dentro = 1; next } }
  /^\[[^]]+\]: / { next }
  dentro
' CHANGELOG.md)
if [ -z "$(tr -d '[:space:]' <<<"$secao")" ]; then
  echo "CHANGELOG.md não tem a seção [$versao]" >&2
  exit 1
fi

cat <<FIM
$secao

## Instalar

Imagem FROM scratch, amd64 e arm64:

\`\`\`sh
docker pull $imagem:$versao
\`\`\`

Binário estático (musl), para qualquer Linux:

\`\`\`sh
curl -LO $baixar/arquivista-v${versao}-x86_64-unknown-linux-musl.tar.gz
tar -xzf arquivista-v${versao}-x86_64-unknown-linux-musl.tar.gz
\`\`\`

Em arm64, troque \`x86_64\` por \`aarch64\`. Do código:
\`cargo install --locked --git $repo --tag $tag\`. Depois, siga o README:
credenciais do Google e \`.env\`.

## sha256

| Arquivo | sha256 |
|---|---|
FIM
for f in "$dist"/*.sha256; do
  read -r hash nome <"$f"
  echo "| \`$nome\` | \`$hash\` |"
done
