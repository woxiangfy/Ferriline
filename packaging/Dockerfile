# ferriline 单镜像（服务端 + 客户端）
#
# 构建：docker build -f packaging/Dockerfile -t frl:dev .
# 运行：docker run -d --name frl -p 8024:8024/tcp -p 8024:8024/udp \
#         -p 10000-10100:10000-10100 -v frl-data:/var/lib/frl frl:dev
#
# 说明：
# - ADR-015 后「端口 + 允许的方式」归**接入点**：默认一个接入点 `0.0.0.0:8024`，
#   TCP 面默认勾选 `wss` / `httpupgrade`（裸 `tls` 与明文 `ws` / `tcp` 需显式勾选），
#   同端口号的 UDP 面承载 `quic`；容器内已是 0.0.0.0，映射端口即可，不需要再改 listen；
# - 公网端口范围建议显式映射（`-p 10000-10100:10000-10100`），否则隧道绑在容器命名空间里，
#   宿主机访问不到；
# - 管理面默认只监听 127.0.0.1:8080，需要远程访问时用 `-p 127.0.0.1:8080:8080` 再走 SSH 隧道；
# - 完整部署步骤见仓库 docs/deployment.md。

# 构建阶段固定到 MSRV（Cargo.toml `rust-version`）对应的镜像标签，避免 :1-slim 漂移
FROM rust:1.94-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY migrations ./migrations
# 品牌资源会随镜像发布（/usr/share/ferriline/brand），也供 include_str 之外的用途
COPY assets ./assets
# sqlx 用 bundled SQLite，无需系统库；rustls 也不需要 OpenSSL。
# --locked：Cargo.lock 已入库，镜像内不允许重新解析依赖。
RUN cargo build --release --all --locked \
    && strip target/release/frl target/release/frlc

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
COPY --from=build /src/target/release/frlc /usr/local/bin/frlc
# 品牌资源（只读）：容器内可取 SVG 作反向代理错误页、文档插图
COPY --from=build /src/assets/brand /usr/share/ferriline/brand

USER frl
WORKDIR /var/lib/frl
ENV FRL_LOG_LEVEL=info
VOLUME ["/var/lib/frl"]
# 默认一个接入点在监听（同端口 TCP + UDP）；隧道端口段是运行期按隧道定义绑定，EXPOSE 无法枚举
EXPOSE 8024/tcp 8024/udp
ENTRYPOINT ["frl", "--config", "/etc/frl/frl.toml"]
CMD ["server"]
