FROM node:24-alpine AS frontend-builder

WORKDIR /app/admin-ui
RUN npm install --global pnpm@12.11.2
COPY admin-ui/package.json admin-ui/pnpm-lock.yaml ./
RUN pnpm install --frozen-lockfile
COPY admin-ui ./
RUN pnpm run build

FROM rust:1.92-alpine AS builder

RUN apk add --no-cache build-base perl make cmake clang clang-libs clang21-libclang linux-headers
ENV LIBCLANG_PATH=/usr/lib/llvm21/lib
ENV RUSTFLAGS=-Ctarget-feature=-crt-static

WORKDIR /app
COPY Cargo.toml Cargo.lock* ./
COPY src ./src
COPY --from=frontend-builder /app/admin-ui/dist /app/admin-ui/dist

RUN cargo build --release --no-default-features

FROM alpine:3.21

# tzdata：Alpine 默认无时区数据库，装上后 TZ 才能生效（chrono::Local 依赖它）。
# 默认使用美国西部时区，与当前美国出口部署的客户端时间一致；可用 TZ 覆盖。
RUN apk add --no-cache ca-certificates tzdata libstdc++
ENV TZ=America/Los_Angeles

WORKDIR /app
COPY --from=builder /app/target/release/kiro-rs /app/kiro-rs

VOLUME ["/app/config"]

EXPOSE 8990

CMD ["./kiro-rs", "-c", "/app/config/config.json", "--credentials", "/app/config/credentials.json"]
