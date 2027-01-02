# syntax=docker/dockerfile:1.29@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
#
# Multi-stage build of nginx + ngx_vts_rust for the examples stack.
# Build context is the repository root (see docker-compose.yml).

ARG NGINX_VERSION=1.31.11
# Of nginx-${NGINX_VERSION}.tar.gz. Change it together with the version.
ARG NGINX_SHA256=70a9423c0adb82c6092ce2aed7b724c0fb5a50ca15749b1be36f5d76eb19915e

# ---------- Stage 1: build the Rust cdylib ----------
FROM rust:1.100-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS rust-build

ARG NGINX_VERSION
ARG NGINX_SHA256

# nginx-sys runs ./configure during the Rust build (so we need the
# same toolchain bits nginx itself needs), and bindgen needs libclang.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        gcc \
        libclang-dev \
        libpcre2-dev \
        zlib1g-dev \
        wget \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
RUN wget -q "https://nginx.org/download/nginx-${NGINX_VERSION}.tar.gz" \
    && echo "${NGINX_SHA256}  nginx-${NGINX_VERSION}.tar.gz" | sha256sum -c - \
    && tar xzf "nginx-${NGINX_VERSION}.tar.gz" \
    && mv "nginx-${NGINX_VERSION}" nginx-src \
    && rm "nginx-${NGINX_VERSION}.tar.gz" \
    && cd nginx-src && ./configure --with-compat >/dev/null

WORKDIR /build/ngx_vts_rust
COPY Cargo.toml Cargo.lock build.rs ./
COPY config config.make ./
COPY src ./src

ENV NGINX_SOURCE_DIR=/build/nginx-src
RUN cargo build --release

# ---------- Stage 2: build nginx with the dynamic module ----------
FROM debian:trixie@sha256:db311a288aef4e4e0a3c2c1de9a948150774c7a16ac449fc117c899faff8902c AS nginx-build

ARG NGINX_VERSION
ARG NGINX_SHA256

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        gcc \
        make \
        libpcre2-dev \
        zlib1g-dev \
        wget \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
RUN wget -q "https://nginx.org/download/nginx-${NGINX_VERSION}.tar.gz" \
    && echo "${NGINX_SHA256}  nginx-${NGINX_VERSION}.tar.gz" | sha256sum -c - \
    && tar xzf "nginx-${NGINX_VERSION}.tar.gz" \
    && mv "nginx-${NGINX_VERSION}" nginx-src \
    && rm "nginx-${NGINX_VERSION}.tar.gz"

# Module source (the C module entrypoint) plus the prebuilt
# cdylib from Stage 1.  Layout must match what the addon `config`
# script expects: `target/release/libngx_vts_rust.so` relative to the
# addon directory.
WORKDIR /build/ngx_vts_rust
COPY config config.make ./
COPY src ./src
COPY --from=rust-build \
    /build/ngx_vts_rust/target/release/libngx_vts_rust.so \
    ./target/release/libngx_vts_rust.so

WORKDIR /build/nginx-src
# `--with-http_stub_status_module` is what defines `NGX_STAT_STUB`,
# which in turn populates the `ngx_stat_*` atomics that the Rust
# side reads for accurate connection-state counters.  Without it
# the build still works, but `nginx_vts_main_connections{status="..."}`
# falls back to a coarse approximation.
RUN ./configure \
        --prefix=/etc/nginx \
        --sbin-path=/usr/sbin/nginx \
        --conf-path=/etc/nginx/nginx.conf \
        --error-log-path=/var/log/nginx/error.log \
        --http-log-path=/var/log/nginx/access.log \
        --pid-path=/run/nginx.pid \
        --modules-path=/etc/nginx/modules \
        --with-compat \
        --with-http_stub_status_module \
        --add-dynamic-module=/build/ngx_vts_rust \
    && make -j"$(nproc)"

# ---------- Stage 3: runtime ----------
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
        libpcre2-8-0 \
        zlib1g \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system nginx \
    && useradd --system -g nginx -d /var/cache/nginx -s /sbin/nologin nginx

COPY --from=nginx-build /build/nginx-src/objs/nginx /usr/sbin/nginx
COPY --from=nginx-build \
    /build/nginx-src/objs/ngx_http_vts_module.so \
    /etc/nginx/modules/ngx_http_vts_module.so
# The dynamic module records the cdylib's build path as its NEEDED
# entry, so the runtime image must expose it at the same path.
COPY --from=rust-build \
    /build/ngx_vts_rust/target/release/libngx_vts_rust.so \
    /build/ngx_vts_rust/target/release/libngx_vts_rust.so

RUN mkdir -p /etc/nginx /var/log/nginx /var/cache/nginx/zone1 /run /srv/www \
    && chown -R nginx:nginx /var/cache/nginx \
    && head -c 16384 /dev/zero | tr '\0' 'x' > /srv/www/large

COPY examples/nginx/nginx.conf /etc/nginx/nginx.conf

EXPOSE 8080
STOPSIGNAL SIGQUIT
CMD ["nginx", "-g", "daemon off;"]
