# Nuvex

Nuvex 是基于 Rust 和 Tokio 的代理转换器，支持 SOCKS5、Shadowsocks 2017/2022、Hysteria2 和 Xray VLESS Encryption。一个进程、一个 YAML 文件即可同时运行多个入站和出站；每个入站绑定一个默认出站，支持 TCP 与 UDP。可选 DNS 服务端提供 UDP/TCP 监听并按 QTYPE 选择 DoH 上游；它仅在显式配置 `dns.server` 后启动。Shadowsocks 2017/2022、Hysteria2 和 VLESS ENC over WebSocket 已按各自官方报文接线，仓库 CI 已通过，但还没有与官方实现对端互操作的证据。SS2022 的 EIH 身份头尚未实现。Mihomo MRS 和 sing-box SRS 会保留逻辑表达式并拒绝不支持的谓词；规则 URL 会校验后发布缓存，刷新失败保留上一份。规则集与 DNS 服务端同样只有本仓库测试，没有外部对端验证。

安装后，在终端输入 **`nuvex-easy`**，即可进入统一管理界面。界面支持 **English、简体中文、繁体中文**，可完成安装、配置预览、ENC 入站生成与 URI 输出、配置编辑和校验、服务启动/停止/重启、状态、日志、升级与卸载。

| 入站 \ 出站 | `direct` | `socks` | `vless-enc` |
|---|---:|---:|---:|
| SOCKS5 | ✅ | ✅ | ✅ |
| VLESS ENC | ✅ | ✅ | ✅ |

`tests/matrix.rs` 对六种入站/出站组合分别进行 TCP 与 UDP 回环集成测试。SOCKS5 支持无认证、用户名/密码认证、`CONNECT`、`UDP ASSOCIATE`；VLESS ENC 支持 Xray 的 ML-KEM-768 + X25519 握手、记录层加密与 XUDP。**目标并非域名解析服务：代理出站（SOCKS、VLESS ENC、Shadowsocks、Hysteria2）会透传目标域名。DNS 服务端（`dns.server`）和远程规则集都是可选功能，未配置时不启动。** Hysteria2 的单元测试包含本机证书的 TCP/UDP 回环转发；Shadowsocks 的单元测试是编解码往返测试，不涉及网络。二者都不在矩阵测试内。

## 一键部署

**不需要克隆仓库。** 在带 systemd 的 Linux `x86_64` 或 `aarch64` 上，直接执行：

```sh
curl -fsSL https://raw.githubusercontent.com/Lanlan13-14/Proxym-Easy/main/nuvex/deploy.sh | sudo sh
```

或先下载再运行：

```sh
curl -fsSLO https://raw.githubusercontent.com/Lanlan13-14/Proxym-Easy/main/nuvex/deploy.sh
chmod +x deploy.sh
sudo ./deploy.sh install
```

脚本自动检测架构，下载对应的 musl Release，校验 `.sha256`，安装 Nuvex、`nuvex-easy`、配置样例、管理脚本和 systemd 服务。系统依赖：root、curl、tar、sha256sum、python3。指定版本可执行 `VERSION=nuvex-v1.0.1 sudo -E ./deploy.sh install`。

安装后只需：

```sh
nuvex-easy
```

这就是三语管理界面。所有功能都可以在这里完成，不必再次下载仓库。

- `↑/↓` 或 `j/k` 选择，`Enter` 执行，`l` 切换 **English / 简体中文 / 繁体中文**。
- 安装、生成 ENC、编辑配置、启动、停止、重启、查看状态、实时日志、更新、卸载均在同一菜单内。
- 更新和卸载会显示确认提示；`y` 或 Enter 确认，`Esc` 或 `n` 取消。

从源码构建时才需要仓库。常用入口：

```sh
nuvex-easy                         # 打开三语管理界面
nuvex uri --config config.yaml     # 纯文本输出分享 URI
nuvex --config config.yaml --check # 校验配置
```

从源码安装：

```sh
cd Proxym-Easy/nuvex
cargo build --locked --release
sudo ./deploy.sh build-install
nuvex-easy
```

默认位置：

- 代理程序：`/usr/local/bin/nuvex`
- 统一管理入口：`/usr/local/bin/nuvex-easy`
- 配置：`/etc/nuvex/config.yaml`
- 管理脚本：`/etc/nuvex/deploy.sh`
- 服务：`/etc/systemd/system/nuvex.service`

## Nuvex Easy 界面

- `↑/↓` 或 `j/k` 选择，`Enter` 执行，`l` 在英语、简体中文、繁体中文之间切换。
- 安装 Release 或本地构建后，可在同一界面管理服务。
- “生成 ENC 入站与 URI”逐项设置 VLESS ENC 入站并写入 YAML。生成操作会显示密钥材料；分享 URI 菜单则单独恢复普通终端，只输出可复制的 URI，不混入 TUI 边框。
- 配置编辑和实时日志会暂时退出界面，返回普通终端；退出编辑器或按 `Ctrl-C` 停止日志后自动回到界面。
- URI 菜单调用当前安装的 Nuvex 程序，使用 TUI 当前配置路径；安装包中的 `nuvex-easy uri` 也直接调用 Nuvex，而不依赖部署脚本支持 `uri` 子命令。没有可生成的 URI 时不输出 URI 行。
- 服务安装/更新/卸载需要 root；查看配置与协议绑定不需要 root。
- “更新”下载最新 Release、校验 SHA-256、同目录原子替换二进制并重启服务。
- “卸载”停止并禁用服务，删除 `/usr/local/bin/nuvex`、`/usr/local/bin/nuvex-easy` 和 systemd 服务，保留 `/etc/nuvex/config.yaml`。

## ENC 入站生成与管理

生成 VLESS ENC 入站、写入 YAML 并输出可复制 URI：

```sh
sudo /etc/nuvex/deploy.sh generate \
  --listen 0.0.0.0 --port 443 --tag enc-main \
  --appearance xorpub --auth mlkem768 --rtt 0rtt --ticket 600s \
  --outbound direct --host 203.0.113.10 --remark "香港节点"
```

不带参数运行 `deploy.sh` 进入交互菜单。`--appearance` 可选 `native`、`xorpub`、`random`；`--auth` 可选 `mlkem768`、`x25519`；`--rtt` 可选 `0rtt`、`1rtt`；`--server-padding` 和 `--client-padding` 可指定两侧 padding。

```sh
nuvex uri --config config.yaml
```

命令每行输出一个带客户端公钥的 VLESS ENC 入站 URI；没有可用 `encryption` 的入站会被跳过。未提供 `--host` 时使用配置中的 `share_host`，否则输出占位地址 `server-address`；指定 `--host ADDRESS` 可统一覆盖。该输出不包含服务端私钥。

管理命令：

```sh
sudo /etc/nuvex/deploy.sh restart
sudo /etc/nuvex/deploy.sh update       # 拉取最新 Release 并重启
sudo /etc/nuvex/deploy.sh uninstall    # 删除二进制和服务，保留配置
```

## 配置参数

先复制 `config.example.yaml`，再用 `nuvex --config config.yaml --check` 校验。未指定 `-c/--config` 时，先找当前目录 `config.yaml`，再找 `/etc/nuvex/config.yaml`。

```yaml
log:
  level: info
# 可选 DNS resolver 仅用于 Nuvex 本地主动解析；不是 DNS 入站/监听服务。
dns:
  doh: https://dns.google/dns-query
  bootstrap: ["8.8.8.8", "1.1.1.1"]
  timeout_ms: 3000
  retries: 2
  # 可选 DNS 服务端规则。仅启用 server 后提供 UDP/TCP DNS。
  server:
    listen: 127.0.0.1:5353
    routes:
      - qtypes: [1, 28] # A / AAAA
        doh: https://dns.google/dns-query
        bootstrap: [8.8.8.8, 8.8.4.4]
      - doh: https://cloudflare-dns.com/dns-query # 无 qtypes 时匹配其余所有类型
        bootstrap: [1.1.1.1, 1.0.0.1]
  - protocol: socks
    tag: socks-to-vless
    listen: 127.0.0.1
    port: 1080
    authentication: { method: none }
    udp: true
    outbound: vless-out
  - protocol: vless-enc
    tag: enc-in
    listen: 0.0.0.0
    port: 443
    uuid: YOUR_UUID
    decryption: YOUR_DECRYPTION
    network: tcp
    outbound: socks-out
outbounds:
  - { protocol: direct, tag: direct }
  - { protocol: socks, tag: socks-out, address: 127.0.0.1, port: 1080, udp: true }
  - { protocol: vless-enc, tag: vless-out, address: example.com, port: 443,
      uuid: YOUR_UUID, encryption: YOUR_ENCRYPTION, network: tcp }
routing:
  rules:
    - { inbound: [socks-to-vless], domain: [direct.example], outbound: direct }
```

| 参数 | 含义 |
|---|---|
| `log.level` | 日志级别：`error`、`warn`、`info`、`debug`、`trace` |
| `runtime.worker_threads` | 可选正整数。设置后 `serve` 使用该数量的 Tokio worker；省略时用 Tokio 多线程 runtime 的默认数量。`0` 在配置校验时拒绝 |
| `dns.doh` | DoH HTTPS URL；仅供 Nuvex 主动解析目的地址（direct）及上游代理服务器地址，不是本地 DNS listener。SOCKS/VLESS 代理出站会透传目标域名 |
| `dns.bootstrap` | 解析 DoH 域名所用的 IP 地址；没有有效条目时使用内置默认引导地址 |
| `dns.timeout_ms` | DoH 查询超时，最低按 100 毫秒处理 |
| `dns.retries` | DoH resolver 尝试次数，最低按 1 次处理 |
| `dns.cache_ttl_seconds` | Nuvex 本地主动 IP 解析缓存的固定有效期，不缓存 DNS listener 的 wire 响应 |
| `dns.server` | 可选 DNS listener 配置；省略时不绑定 UDP/TCP 端口，不产生服务端开销 |
| `dns.server.listen` | DNS listener 的 `IP:port`；同端口启动 UDP 与 TCP |
| `dns.server.routes` | DNS 上游路由顺序表；只对 DNS 服务端有效，与代理目标路由 `routing.rules` 独立 |
| `dns.server.routes[].qtypes` | 数字 QTYPE 列表，例如 `1` 为 A、`28` 为 AAAA；省略表示匹配任意类型。首个匹配路由生效，未知 QTYPE 数字也按原值路由 |
| `dns.server.routes[].doh` | 当前路由使用的 HTTPS DoH 上游 URL |
| `dns.server.routes[].bootstrap` | 连接该 DoH 主机所使用的上游 IP 地址，避免启动前递归解析 |
| `dns.server.routes[].timeout_ms` / `retries` | 该上游 resolver 的请求超时与重试次数 |
| `inbounds[].protocol` | `socks`、`vless-enc`、`shadowsocks` 或 `hysteria2` |
| `inbounds[].tag` | 入站唯一标签，路由规则可引用 |
| `inbounds[].listen` | 监听 IP |
| `inbounds[].port` | 监听端口 |
| `inbounds[].authentication` | SOCKS5 `method: none` 或 `method: password`，后者含 `username` 和 `password` |
| `inbounds[].udp` | 是否接受 SOCKS5 `UDP ASSOCIATE` |
| `inbounds[].uuid` | VLESS ENC 入站接受的 UUID |
| `inbounds[].decryption` | VLESS ENC 服务端私钥串，与客户端 `encryption` 配对 |
| `inbounds[].encryption` | 可选的 URI 客户端公钥串，由生成向导保存，供 `nuvex uri` 使用 |
| `inbounds[].share_host` | 可选的分享地址，供 `nuvex uri` 复现 URI |
| `inbounds[].remark` | 可选的节点备注，供 URI 使用 |
| `inbounds[].network` | VLESS ENC 支持 `tcp` 或 `ws`；`ws` 时必须同时设置以 `/` 开头的 `ws_path` |
| `inbounds[].ws_path` | WebSocket 路径，仅 `network: ws` 时使用 |
| `inbounds[].password` / `certificate` / `private_key` | Hysteria2 入站密码，以及 PEM 证书和私钥文件路径 |
| `inbounds[].method` / `password` | Shadowsocks 入站加密方法与密码（SS2022 需为 base64 编码的 PSK） |
| `inbounds[].outbound` | 此入站默认出站标签，形成一对一转发关系 |
| `outbounds[].protocol` | `direct`、`socks`、`vless-enc`、`shadowsocks` 或 `hysteria2` |
| `outbounds[].tag` | 出站唯一标签 |
| `outbounds[].address` / `port` | SOCKS5 或 VLESS ENC 上游地址和端口 |
| `outbounds[].username` / `password` | 可选 SOCKS5 上游用户名/密码 |
| `outbounds[].udp` | SOCKS5 出站是否允许 UDP，默认 `true` |
| `outbounds[].uuid` / `encryption` | 上游 VLESS ENC UUID 和客户端公钥串 |

### DNS 服务端语义与边界

`dns.server` 是独立于代理目标路由的 DNS listener。UDP 和 TCP 共用配置的 `listen` 端口；每个请求按第一条匹配的 `qtypes` 转发，省略 `qtypes` 表示 catch-all。使用原始数值 QTYPE，不限制为 A/AAAA；未知值保留并交给 Hickory 的通用查询接口。标准 IN 类请求透传应答记录、TTL 和 RDATA；无路由返回 REFUSED，上游负响应保留相应 RCODE，超时/其他错误返回 SERVFAIL。畸形包丢弃。该服务会为客户端执行递归解析，默认示例只绑定 `127.0.0.1`；不要未经防火墙/访问控制直接暴露公网，否则会成为开放递归解析器。EDNS(0) 选项与 DNSSEC 查询参数未做透明透传。

| 字段 | 说明 |
|---|---|
| `routing.rules[].inbound` | 匹配的入站标签列表 |
| `routing.rules[].domain` | 目标域名或其父域名后缀 |
| `routing.rules[].ip` | 目标 IP 字面量精确匹配；目标若是域名，不会为此规则先解析域名 |
| `routing.rules[].port` | 目标端口列表 |
| `routing.rules[].outbound` | 匹配后使用的出站标签 |

路由规则按声明顺序匹配，所有非空条件必须同时满足；未命中规则时使用该入站的 `outbound`。**不要用路由规则表达“一个入站多个并行协议转换”**：一个连接只会选择一个出站。

## Shadowsocks 与 Hysteria2 示例

```yaml
inbounds:
  - protocol: shadowsocks
    tag: ss-in
    listen: 0.0.0.0
    port: 8388
    method: 2022-blake3-aes-256-gcm   # 或 aes-256-gcm、chacha20-ietf-poly1305（SS2017）
    password: BASE64_PSK              # SS2022：base64 编码的 32 字节密钥，可用 openssl rand -base64 32 生成
    outbound: direct
  - protocol: hysteria2
    tag: hy2-in
    listen: 0.0.0.0
    port: 443
    password: YOUR_PASSWORD
    certificate: /etc/nuvex/tls/fullchain.pem   # PEM 证书文件路径
    private_key: /etc/nuvex/tls/privkey.pem     # PEM 私钥文件路径
    outbound: direct
outbounds:
  - protocol: shadowsocks
    tag: ss-out
    address: example.com
    port: 8388
    method: 2022-blake3-aes-256-gcm
    password: BASE64_PSK
  - protocol: hysteria2
    tag: hy2-out
    address: example.com
    port: 443
    password: YOUR_PASSWORD
    server_name: example.com          # 必须与服务端证书的名称一致
```

- SS2017 的 `password` 可以是任意字符串，经 `EVP_BytesToKey(MD5)` 派生主密钥。SS2022 的 `password` 必须是长度正确的 base64 PSK，否则配置校验失败。
- Shadowsocks 2022 的身份头（EIH）未实现，多用户 SS2022 配置不可用。
- Hysteria2 出站只信任 Web PKI 根证书，配置中没有自定义 CA 字段。因此自签证书无法通过出站校验，需要使用由公共 CA 签发的证书。

## TCP / UDP 与协议范围

- 当前出站 UDP 路径尚未做会话复用，也没有正式基准；现有集成测试是正确性检查，不代表吞吐结论。
- SOCKS5 UDP 转发为目标数据报维护地址映射；Direct UDP 按目标创建转发资源。
- VLESS ENC UDP 使用 `command = 2` 和 Xray 相同的 XUDP `LengthPacket`：每个 payload 前有 2 字节大端长度，仍承载于 VLESS TCP 连接。
- VLESS ENC 握手实现 `native`、`xorpub`、`random`、1-RTT 与 0-RTT 票据；记录层使用 BLAKE3 派生密钥和 AES-256-GCM / ChaCha20-Poly1305。
- 握手失败不降级明文。VLESS ENC 支持 `network: tcp` 和 `network: ws`（WebSocket 先建立，再在其上运行 VLESS ENC 记录流）。未实现 TLS、Vision flow、Mux 和标准 VLESS `none`。
- Shadowsocks 2022 的身份头（EIH）未实现，多用户 SS2022 部署不可用。

## 开发与发布

```sh
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo run --locked --bin nuvex -- --config config.example.yaml --check
```

集成测试 `tests/matrix.rs` 会启动本地 TCP/UDP 目标与上游节点，逐条验证 SOCKS5 与 VLESS ENC 之间的六种转换。Shadowsocks、Hysteria2 与 VLESS ENC over WebSocket 目前只有单元测试，没有矩阵测试或对端互操作测试。

`nuvex-release.yml` 可通过 GitHub **Run workflow** 手动运行：`version` 填写 SemVer（例如 `1.0.1-rc.1` 或 `1.0.1`），`prerelease` 控制是否标为预发布，`target_sha` 可选指定待发布提交。工作流要求版本与 `Cargo.toml` 完全一致，两个架构均完成测试、Clippy、静态构建和打包后才上传 Release 资产。也可推送 `nuvex-v*` tag 触发同一构建和发布；含预发布后缀的 tag 自动标为预发布。
