# syntax=docker/dockerfile:1
# Self-hosted Reborn coordinator with the embedded admin panel.
FROM node:22-bookworm-slim AS web
WORKDIR /web
RUN corepack enable
COPY package.json pnpm-workspace.yaml pnpm-lock.yaml ./
COPY packages ./packages
COPY apps/admin ./apps/admin
RUN pnpm install --frozen-lockfile --filter @reborn/admin... \
 && pnpm --filter @reborn/admin build

FROM rust:1-bookworm AS build
WORKDIR /src
# rust-toolchain.toml pins the compiler; rustup installs it here.
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates
# Admin SPA, embedded into the coordinator binary at compile time.
COPY --from=web /web/apps/admin/dist ./apps/admin/dist
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p reborn-coordinator \
 && mkdir -p /out/data && cp target/release/reborn-coordinator /out/

FROM gcr.io/distroless/cc-debian12:nonroot AS coordinator
COPY --from=build /out/reborn-coordinator /usr/local/bin/reborn-coordinator
COPY --from=build --chown=65532:65532 /out/data /data
ENV REBORN_COORD_DATA=/data \
    REBORN_COORD_BIND=0.0.0.0:8080
VOLUME ["/data"]
EXPOSE 8080
USER nonroot
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/reborn-coordinator", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/reborn-coordinator"]
