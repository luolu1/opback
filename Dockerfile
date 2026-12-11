# syntax=docker/dockerfile:1
#
# 多阶段构建：用 Rust 编译面板与 Linux agent，用 Go 交叉编译 macOS/Windows agent，
# 全部打包进运行镜像。容器内的面板通过 /downloads/agent/<os>/<arch> 把这些二进制
# 分发给待接入的机器。
#
# Rust 无法直接交叉到 darwin/windows（前者需要 macOS SDK，后者需要 mingw 且 ring
# 依赖 C 编译器），所以这两个平台的 agent 仍由 Go 源码产出——纯 Go、无 cgo，
# 交叉编译不需要额外系统包。

ARG RUST_VERSION=1.90
ARG GO_VERSION=1.24

# ---- macOS / Windows agent 构建阶段 --------------------------------------
FROM golang:${GO_VERSION}-bookworm AS goagents
WORKDIR /src
# 只复制 agent 需要的源码，保持层缓存稳定。
COPY go.mod ./
COPY cmd/agent ./cmd/agent
COPY internal ./internal
ARG VERSION=v0.1.1
# 三个平台显式列出（Dockerfile 前端会吞掉 shell 的 ${var%%pattern} 一类的写法）。
RUN set -eux; \
    mkdir -p /out/agents; \
    LDFLAGS="-s -w -X opback/internal/agent.Version=${VERSION}"; \
    CGO_ENABLED=0 GOOS=darwin  GOARCH=arm64 go build -trimpath -ldflags "$LDFLAGS" \
      -o /out/agents/opback-agent-darwin-arm64 ./cmd/agent; \
    CGO_ENABLED=0 GOOS=darwin  GOARCH=amd64 go build -trimpath -ldflags "$LDFLAGS" \
      -o /out/agents/opback-agent-darwin-amd64 ./cmd/agent; \
    CGO_ENABLED=0 GOOS=windows GOARCH=amd64 go build -trimpath -ldflags "$LDFLAGS" \
      -o /out/agents/opback-agent-windows-amd64.exe ./cmd/agent

# ---- Rust 构建阶段 -------------------------------------------------------
FROM rust:${RUST_VERSION}-bookworm AS build
WORKDIR /src

# 交叉编译 Linux agent 所需的 gcc 与目标 libc 头文件。
RUN apt-get update && apt-get install -y --no-install-recommends \
      gcc-aarch64-linux-gnu gcc-arm-linux-gnueabihf \
      libc6-dev-arm64-cross libc6-dev-armhf-cross \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add aarch64-unknown-linux-gnu armv7-unknown-linux-gnueabihf

# 先复制清单以复用依赖缓存层。
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY internal/panel/web ./internal/panel/web

ARG VERSION=v0.1.1
ENV OPBACK_VERSION=${VERSION}

# 各平台二进制（命名需与面板的下载处理器一致）。
RUN set -eux; \
    mkdir -p /out/agents; \
    cargo build --release -p opback-panel --locked; \
    cp target/release/opback-panel /out/opback-panel; \
    cargo build --release -p opback-agent --locked; \
    cp target/release/opback-agent /out/agents/opback-agent-linux-amd64; \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
      cargo build --release -p opback-agent --locked --target aarch64-unknown-linux-gnu; \
    cp target/aarch64-unknown-linux-gnu/release/opback-agent /out/agents/opback-agent-linux-arm64; \
    CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc \
      cargo build --release -p opback-agent --locked --target armv7-unknown-linux-gnueabihf; \
    cp target/armv7-unknown-linux-gnueabihf/release/opback-agent /out/agents/opback-agent-linux-arm

# ---- 运行阶段 -------------------------------------------------------------
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && adduser --uid 10001 --disabled-password --gecos '' --home /app panel

WORKDIR /app
COPY --from=build /out/opback-panel /app/bin/opback-panel
COPY --from=build /out/agents /app/bin/
COPY --from=goagents /out/agents /app/bin/
COPY deploy/config.example.json /app/config.example.json

RUN mkdir -p /data && chown -R panel:panel /data /app
USER panel

ENV OPBACK_DATA=/data \
    OPBACK_AGENT_DIR=/app/bin \
    OPBACK_WEB_ADDR=:8080 \
    OPBACK_AGENT_ADDR=:8081

EXPOSE 8080 8081
VOLUME ["/data"]

ENTRYPOINT ["/app/bin/opback-panel"]
