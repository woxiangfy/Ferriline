# ferriline 单镜像（服务端 + 客户端）
#
# 构建：docker build -f packaging/Dockerfile -t ferriline:dev .
# 运行：docker run -d --name ferriline -p 8024:8024 -p 10000-10100:10000-10100 \
#         -v frl-data:/var/lib/frl ferriline:dev
#
# 说明：
# - 承载监听默认在容器内的 127.0.0.1，必须改 listen 为 0.0.0.0 才能被外部访问
#   （`frl carrier enable tls --listen 0.0.0.0:8024`）；
# - 公网端口范围建议显式映射（`-p 10000-10100:10000-10100`），否则隧道绑定不到宿主机；
# - 管理面默认只监听 127.0.0.1:8080，需要远程访问时用 `-p 127.0.0.1:8080:8080` 再走 SSH 隧道。

FROM rust:1-slim AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY migrations ./migrations
# 品牌资源会随镜像发布（/usr/share/ferriline/brand），也供 include_str 之外的用途
COPY assets ./assets
# sqlx 用 bundled SQLite，无需系统库；rustls 也不需要 OpenSSL
RUN cargo build --release --all && strip target/release/frl target/release/frl-client

FROM debian:bookworm-slim
LABEL org.opencontainers.image.title="ferriline" \
      org.opencontainers.image.description="自托管内网穿透与端口映射（TCP/UDP）：一条接入码零配置上线，内嵌 Web 管理面" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.base.name="docker.io/library/debian:bookworm-slim"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home /var/lib/frl --shell /usr/sbin/nologin frl \
    && mkdir -p /var/lib/frl /etc/frl \
    && chown -R frl:frl /var/lib/frl /etc/frl

COPY --from=build /src/target/release/frl /usr/local/bin/frl
COPY --from=build /src/target/release/frl-client /usr/local/bin/frl-client
# 品牌资源（只读）：容器内可取 SVG 作反向代理错误页、文档插图
COPY --from=build /src/assets/brand /usr/share/ferriline/brand

USER frl
WORKDIR /var/lib/frl
ENV FRL_LOG_LEVEL=info
VOLUME ["/var/lib/frl"]
EXPOSE 8024 8025 8026 8027 8028 8029
ENTRYPOINT ["frl", "--config", "/etc/frl/frl.toml"]
CMD ["server"]
