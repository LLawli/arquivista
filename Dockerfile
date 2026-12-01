# Imagem FROM scratch: só o binário estático (musl). As raízes TLS vêm
# embutidas (webpki-roots) e o /etc/resolv.conf é o que o Docker monta.
#
#   docker build --build-arg REVISAO=$(git rev-parse --short HEAD) -t arquivista:<rev> .
#
# O release (.github/workflows/release.yml) não compila de novo: passa
# ORIGEM=pronto e põe em dist/imagem/<arch>/ o binário do tarball e a pasta
# vazia de /dados.
ARG ORIGEM=compilado

FROM docker.io/library/rust:1.99-slim-trixie@sha256:7eab7ce19273ce785e0ca7578bdf7bc1fcbae621775a8197379a04c9f6e03cd5 AS compilado
RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add "$(uname -m)-unknown-linux-musl"
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    alvo="$(uname -m)-unknown-linux-musl" \
 && cargo build --release --locked --target "$alvo" \
 && install -Dm755 "target/$alvo/release/arquivista" /out/arquivista \
 && install -d /out/dados

FROM scratch AS pronto
ARG TARGETARCH
COPY dist/imagem/${TARGETARCH}/ /out/

FROM ${ORIGEM} AS binario

FROM scratch
ARG REVISAO=desconhecida
LABEL org.opencontainers.image.source="https://github.com/LLawli/arquivista" \
      org.opencontainers.image.revision="$REVISAO" \
      org.opencontainers.image.licenses="GPL-3.0-or-later"
COPY --from=binario /out/arquivista /usr/local/bin/arquivista
COPY --from=binario --chown=10001:10001 --chmod=0750 /out/dados/ /dados/
USER 10001:10001
ENV ARQUIVISTA_DADOS=/dados
VOLUME /dados
ENTRYPOINT ["/usr/local/bin/arquivista"]
CMD ["rodar"]
