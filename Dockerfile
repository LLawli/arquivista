# Multi-stage: compila no rust:slim e entrega só o binário num debian slim.
# O binário traz as raízes TLS da Mozilla (webpki-roots), então a imagem não
# precisa de ca-certificates.
#   docker build --build-arg REVISAO=$(git rev-parse --short HEAD) -t arquivista:<rev> .
FROM docker.io/library/rust:1.99-slim-trixie@sha256:7eab7ce19273ce785e0ca7578bdf7bc1fcbae621775a8197379a04c9f6e03cd5 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && install -Dm755 target/release/arquivista /out/arquivista

FROM docker.io/library/debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
ARG REVISAO=desconhecida
LABEL org.opencontainers.image.source="https://github.com/LLawli/arquivista" \
      org.opencontainers.image.revision="$REVISAO" \
      org.opencontainers.image.licenses="GPL-3.0-or-later"
RUN useradd --system --uid 10001 --no-create-home --home-dir /dados arquivista
COPY --from=build /out/arquivista /usr/local/bin/arquivista
USER arquivista
ENV ARQUIVISTA_DADOS=/dados
VOLUME /dados
ENTRYPOINT ["/usr/local/bin/arquivista"]
CMD ["rodar"]
