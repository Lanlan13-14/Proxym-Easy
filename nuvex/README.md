# Nuvex

Nuvex 是基于 Rust 和 Tokio 的代理转换器。一个进程、一个 YAML 文件可以同时运行 SOCKS5、Shadowsocks 2017/2022、Hysteria2 和 Xray VLESS Encryption 的多个入站与出站。每个入站绑定一个默认出站。代理出站会透传目标域名，不把代理目标交给 DNS 解析。

可选的 `dns.server` 是独立的 DNS listener，只在显式配置后启动。远程规则集同样可选。下面的状态只根据本仓库代码和测试编写，没有与 Xray、sing-box、Shadowsocks 或 Hysteria 官方实现对端互操作的证据，因此不写“已互通”。

安装后，在终端输入 **`nuvex-easy`**，即可进入统一管理界面。界面支持 **English、简体中文、繁体中文**，可完成安装、配置预览、ENC 入站生成与 URI 输出、配置编辑和校验、服务启动/停止/重启、状态、日志、升级与卸载。

## 协议组合

路由可以为任意入站选择任意出站。`tests/matrix.rs` 只覆盖 SOCKS5 与 VLESS ENC TCP 之间的组合；其余组合有转发代码，但只有协议自己的单元测试。

| 入站 \ 出站 | `direct` | `socks` | `vless-enc` | `shadowsocks` | `hysteria2` |
|---|---|---|---|---|---|
| `socks` | 矩阵 TCP/UDP | 矩阵 TCP/UDP | 矩阵 TCP/UDP | 有代码，无矩阵 | 有代码，无矩阵 |
| `vless-enc` | 矩阵 TCP/UDP | 矩阵 TCP/UDP | 矩阵 TCP/UDP | 有代码，无矩阵 | 有代码，无矩阵 |
| `shadowsocks` | 有代码，无矩阵 | 有代码，无矩阵 | 有代码，无矩阵 | 有代码，无矩阵 | 有代码，无矩阵 |
| `hysteria2` | 有代码，无矩阵 | 有代码，无矩阵 | 有代码，无矩阵 | 有代码，无矩阵 | 有代码，无矩阵 |

矩阵里的 VLESS ENC 是 `network: tcp`，不是 WebSocket，也不是 TLS。

## 协议能力

| 协议 | network | TLS | UDP | mux |
|---|---|---|---|---|
| SOCKS5 | TCP 监听 | 未实现 | 已实现，`udp: true` 时接受 `UDP ASSOCIATE` | 未实现 |
| VLESS ENC | `tcp` 或 `ws` | 已实现。`tls` 可与 `tcp` 或 `ws` 组合；省略 `tls` 为明文 | 已实现。`command = 2` 的 XUDP，每个数据报带自己的目标地址 | `mux: true` 时同一出站共用一条 command 3（`v1.mux.cool`）连接，承载多个 TCP 流与 UDP 数据报，child id 单调递增不复用 |
| Shadowsocks | TCP 监听 | 未实现 | 已实现，SIP004 与 SIP022 数据报 | 未实现 |
| Hysteria2 | QUIC | 已实现。入站使用 PEM 文件，出站只校验 Web PKI | 已实现，QUIC datagram | 未实现 |
| `direct` | 系统 TCP/UDP | 不适用 | 已实现 | 不适用 |

VLESS ENC 的 WebSocket、TLS 和 mux 都有单元测试。它们没有矩阵测试，也没有与 Xray 对端的互操作测试。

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

脚本自动检测架构，下载对应的 musl Release，校验 `.sha256`，安装 Nuvex、`nuvex-easy`、配置样例、管理脚本和 systemd 服务。系统依赖：root、curl、tar、sha256sum、python3。指定版本时设置 `VERSION` 为对应的 `nuvex-v` 前缀标签，再执行 `sudo -E ./deploy.sh install`。

安装后只需：

```sh
nuvex-easy
```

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

## 配置

先复制 `config.example.yaml`，再用 `nuvex --config config.yaml --check` 校验。未指定 `-c/--config` 时，先找当前目录 `config.yaml`，再找 `/etc/nuvex/config.yaml`。所有配置结构都是 `deny_unknown_fields`，文档和示例里没有代码中不存在的字段。

完整示例见 `config.example.yaml`。它包含 SOCKS5、VLESS ENC TCP、VLESS ENC WebSocket + TLS、Shadowsocks 2017、Shadowsocks 2022、Hysteria2，以及一个 MRS 源和一个 SRS 源。密钥、UUID 和证书路径都是占位值。

### `log`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `level` | string | 否 | `info` | 日志级别：`error`、`warn`、`info`、`debug`、`trace` |

### `runtime`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `worker_threads` | 正整数 | 否 | 省略 | 设置后 `serve` 使用该数量的 Tokio worker。`0` 在配置校验时拒绝 |

### `dns`

这些字段只用于 Nuvex 自己解析 DoH 主机、`direct` 目标和上游服务器地址。SOCKS、VLESS ENC、Shadowsocks 和 Hysteria2 出站会透传目标域名。

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `doh` | string | 否 | `https://dns.google/dns-query` | 主动解析使用的 DoH HTTPS URL |
| `bootstrap` | string 列表 | 否 | 空 | 解析 DoH 域名所用的 IP。没有有效条目时使用内置引导地址 |
| `timeout_ms` | 整数 | 否 | `3000` | DoH 查询超时，最低按 100 毫秒处理 |
| `retries` | 整数 | 否 | `2` | DoH 尝试次数，最低按 1 次处理 |
| `cache_ttl_seconds` | 整数 | 否 | `300` | 主动 IP 解析缓存的固定有效期，不缓存 DNS listener 的 wire 响应 |
| `server` | 对象 | 否 | 省略 | 省略时不绑定 DNS 端口 |

### `dns.server`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `listen` | `IP:port` | 否 | `127.0.0.1:53` | UDP 与 TCP 共用的监听地址 |
| `routes` | 对象列表 | 否 | 空 | 按顺序匹配的 DoH 上游 |

### `dns.server.routes[]`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `qtypes` | 整数列表 | 否 | 省略 | 数字 QTYPE。`1` 是 A，`28` 是 AAAA。省略表示匹配任意类型 |
| `doh` | string | 是 | 无 | 这条路由使用的 HTTPS DoH URL |
| `bootstrap` | string 列表 | 否 | 空 | 连接该 DoH 主机所用的 IP，避免启动前递归解析 |
| `timeout_ms` | 整数 | 否 | `3000` | 这条上游的超时，最低按 100 毫秒处理 |
| `retries` | 整数 | 否 | `2` | 这条上游的尝试次数，最低按 1 次处理 |

UDP 和 TCP 共用 `listen`。请求使用第一条匹配的 `qtypes`，省略 `qtypes` 表示兜底。QTYPE 保留原始数值，不限制为 A/AAAA。标准 IN 类请求透传应答记录、TTL 和 RDATA。无路由返回 REFUSED，上游负响应保留 RCODE，超时或其他错误返回 SERVFAIL，畸形包丢弃。示例只绑定 `127.0.0.1`。不要未经访问控制暴露公网，否则会成为开放递归解析器。EDNS(0) 选项和 DNSSEC 查询参数没有透明透传。

### `inbounds[]`：`socks`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `socks` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 入站唯一标签 |
| `listen` | IP | 否 | `0.0.0.0` | 监听地址 |
| `port` | 整数 | 是 | 无 | 监听端口，不能为 0 |
| `authentication` | 对象 | 否 | `method: none` | `method: none`，或 `method: password` 加 `username`、`password` |
| `udp` | bool | 否 | `false` | `true` 才接受 `UDP ASSOCIATE` |
| `outbound` | string | 是 | 无 | 未命中规则时使用的出站标签 |

### `inbounds[]`：`vless-enc`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `vless-enc` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 入站唯一标签 |
| `listen` | IP | 否 | `0.0.0.0` | 监听地址 |
| `port` | 整数 | 是 | 无 | 监听端口，不能为 0 |
| `uuid` | UUID | 是 | 无 | 只接受这个 UUID |
| `decryption` | string | 是 | 无 | 服务端私钥串，必须与客户端 `encryption` 成对 |
| `encryption` | string | 否 | 省略 | 仅供 `nuvex uri` 使用的客户端公钥串，不参与入站解密 |
| `share_host` | string | 否 | 省略 | `nuvex uri` 使用的分享地址 |
| `remark` | string | 否 | 省略 | URI 备注 |
| `network` | `tcp` 或 `ws` | 否 | `tcp` | `ws` 时必须设置 `ws_path` |
| `ws_path` | string | `ws` 时必填 | 省略 | 以 `/` 开头。`tcp` 时不能出现 |
| `tls` | 对象 | 否 | 省略 | 省略表示明文。存在时先做 TLS，再做 WebSocket 或 VLESS |
| `outbound` | string | 是 | 无 | 未命中规则时使用的出站标签 |

`tls`：

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `certificate` | 文件路径 | 是 | 无 | PEM 证书链。校验时读取并确认能构成 rustls 服务端配置 |
| `private_key` | 文件路径 | 是 | 无 | PEM 私钥 |
| `alpn` | string 列表 | 否 | `h2`、`http/1.1` | 省略或空列表使用 Xray 的默认 ALPN。每一项必须是 1 到 255 字节 |

请求版本字节只接受 Xray 当前的 `0`。响应的第一个字节回显该版本。其他版本直接关闭连接。没有 `allowInsecure` 字段，证书校验失败、握手超时和 WebSocket upgrade 失败都会关闭连接，不降级明文。

### `inbounds[]`：`shadowsocks`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `shadowsocks` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 入站唯一标签 |
| `listen` | IP | 否 | `0.0.0.0` | 监听地址 |
| `port` | 整数 | 是 | 无 | 监听端口 |
| `method` | string | 是 | 无 | `aes-128-gcm`、`aes-256-gcm`、`chacha20-ietf-poly1305`、`2022-blake3-aes-128-gcm`、`2022-blake3-aes-256-gcm`、`2022-blake3-chacha20-poly1305` |
| `password` | string | 是 | 无 | SS2017 是任意字符串。SS2022 是长度正确的 base64 PSK |
| `outbound` | string | 是 | 无 | 未命中规则时使用的出站标签 |

### `inbounds[]`：`hysteria2`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `hysteria2` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 入站唯一标签 |
| `listen` | IP | 否 | `0.0.0.0` | 监听地址 |
| `port` | 整数 | 是 | 无 | QUIC 端口 |
| `password` | string | 是 | 无 | 认证密码 |
| `certificate` | 文件路径 | 是 | 无 | PEM 证书 |
| `private_key` | 文件路径 | 是 | 无 | PEM 私钥 |
| `outbound` | string | 是 | 无 | 未命中规则时使用的出站标签 |

### `outbounds[]`：`direct`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `direct` | 是 | 无 | 直接连接目标 |
| `tag` | string | 是 | 无 | 出站唯一标签 |

### `outbounds[]`：`socks`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `socks` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 出站唯一标签 |
| `address` | string | 是 | 无 | 上游主机 |
| `port` | 整数 | 是 | 无 | 上游端口，不能为 0 |
| `username` | string | 否 | 空 | 与 `password` 同时为空或同时有效，长度不超过 255 |
| `password` | string | 否 | 空 | 同上 |
| `udp` | bool | 否 | `true` | `false` 时拒绝通过这条出站转发 UDP |

### `outbounds[]`：`vless-enc`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `vless-enc` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 出站唯一标签 |
| `address` | string | 是 | 无 | 上游主机 |
| `port` | 整数 | 是 | 无 | 上游端口，不能为 0 |
| `uuid` | UUID | 是 | 无 | 写进 VLESS 请求的 UUID |
| `encryption` | string | 是 | 无 | 客户端公钥串 |
| `network` | `tcp` 或 `ws` | 否 | `tcp` | `ws` 时必须设置 `ws_path` |
| `ws_path` | string | `ws` 时必填 | 省略 | 以 `/` 开头。`tcp` 时不能出现 |
| `tls` | 对象 | 否 | 省略 | 省略表示明文。存在时先 TLS，再 WebSocket 或 VLESS |
| `mux` | bool | 否 | `false` | `true` 时该出站所有目标共用一条 command 3 连接（`v1.mux.cool`，端口 0）。TCP child 是按 8 KiB 切分的流；UDP child 一帧一个完整数据报并携带自己的地址。上限：每个 tag 一条 carrier、每条 carrier 1024 个 child、有界队列、无 child 时 60 秒空闲关闭 |

`tls`：

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `server_name` | DNS 名或 IP | 是 | 无 | SNI 和证书校验名称 |
| `alpn` | string 列表 | 否 | 见右 | WebSocket 省略时为 `http/1.1`。纯 TCP 省略时为 `h2`、`http/1.1` |

没有跳过证书校验的字段。出站只信任 Web PKI 根证书，自签证书不能通过这条出站。

### `outbounds[]`：`shadowsocks`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `shadowsocks` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 出站唯一标签 |
| `address` | string | 是 | 无 | 上游主机 |
| `port` | 整数 | 是 | 无 | 上游端口 |
| `method` | string | 是 | 无 | 与入站相同的六个方法名 |
| `password` | string | 是 | 无 | SS2017 任意字符串，SS2022 为 base64 PSK |

### `outbounds[]`：`hysteria2`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `protocol` | `hysteria2` | 是 | 无 | 协议标识 |
| `tag` | string | 是 | 无 | 出站唯一标签 |
| `address` | string | 是 | 无 | 上游主机 |
| `port` | 整数 | 是 | 无 | QUIC 端口 |
| `password` | string | 是 | 无 | 认证密码 |
| `server_name` | DNS 名或 IP | 是 | 无 | 证书名称。只信任 Web PKI，没有自定义 CA 字段 |

## Mux 与 UDP 转发

`outbounds[].mux: true` 时，该出站只拨一条 VLESS command 3 连接，目标为 `v1.mux.cool`、端口 0。每个入站连接变成这条连接上的一个 child：

- TCP child：`New` 后按 8 KiB 切成 `Keep` + data 帧，对应 Xray `encodeBatch`。
- UDP child：每个数据报一帧，`New` 带目标，`Keep` 重复该数据报自己的地址；`New` 带数据时还会带 8 字节 XUDP `GlobalID`。
- child id 在一条 carrier 内从 1 单调递增，不复用；关闭发送一个 `End`，队列满时发送 `End(error)` 而不是无限堆积。
- 资源上限：每个出站 tag 一条 carrier、每条 carrier 最多 1024 个 child、每条 child 有界队列、无 child 60 秒后关闭 carrier。carrier 退出时关闭所有 child。
- 载体建立按 tag 串行（`dns.mux_init`），不持有全局池锁做网络握手。

UDP 转发（SOCKS `UDP ASSOCIATE`、Shadowsocks UDP、Hysteria2 UDP、VLESS XUDP）现在都是并发模型：每个 `(client, target)` 一对一持有自己的上游 socket 和收发任务，DNS 与连接在各自任务里完成，静默或慢目标不会阻塞其他数据报。上游 socket 在该对空闲 60 秒内保留，因此回复总是从请求使用的同一上游返回，并且总是从客户端被告知的 association 地址发出。SOCKS association 只接受控制连接对端（或请求里声明的地址）发来的数据报，其它来源直接丢弃。

Shadowsocks UDP 的 cipher 按客户端地址保存在入站 actor 里，只要该客户端还有活跃 pair 或在 60 秒内发过包就不会被重建，因此 SIP022 的 session id 与 packet id 不会在客户端仍可能复用时被重置。cipher 只由该 actor 使用，不跨任务共享。

## 可复制示例

占位密码和密钥不能用于生产。证书路径指向本机 PEM 文件，配置校验会读取 VLESS ENC 与 Hysteria2 入站证书。

```yaml
inbounds:
  - protocol: socks
    tag: socks-in
    listen: 127.0.0.1
    port: 1080
    authentication: { method: none }
    udp: true
    outbound: direct
  - protocol: vless-enc
    tag: vless-wss
    listen: 0.0.0.0
    port: 443
    uuid: YOUR_UUID
    decryption: YOUR_DECRYPTION
    network: ws
    ws_path: /vless
    tls:
      certificate: /etc/nuvex/tls/fullchain.pem
      private_key: /etc/nuvex/tls/privkey.pem
    outbound: direct
  - protocol: shadowsocks
    tag: ss2017-in
    listen: 0.0.0.0
    port: 8388
    method: aes-256-gcm
    password: change-me
    outbound: direct
  - protocol: hysteria2
    tag: hy2-in
    listen: 0.0.0.0
    port: 4430
    password: change-me
    certificate: /etc/nuvex/tls/fullchain.pem
    private_key: /etc/nuvex/tls/privkey.pem
    outbound: direct
outbounds:
  - { protocol: direct, tag: direct }
  - protocol: vless-enc
    tag: vless-wss-out
    address: example.com
    port: 443
    uuid: YOUR_UUID
    encryption: YOUR_ENCRYPTION
    network: ws
    ws_path: /vless
    tls:
      server_name: example.com
    mux: false
```

SS2022 入站把 `method` 换成 `2022-blake3-aes-256-gcm`，`password` 换成 `openssl rand -base64 32` 的输出。Hysteria2 出站还需要 `server_name`，并且证书必须由公共 CA 签发。

## 路由

规则按声明顺序匹配。一条规则里的所有非空条件必须同时满足，未命中时使用入站自己的 `outbound`。一个连接只选择一个出站。

### `routing.rules[]`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `inbound` | string 列表 | 否 | 空 | 入站标签。空表示不限制入站 |
| `domain` | string 列表 | 否 | 空 | 目标域名或父域名后缀 |
| `ip` | string 列表 | 否 | 空 | 目标 IP 精确匹配。目标是域名时不会先解析再匹配 |
| `port` | 整数列表 | 否 | 空 | 目标端口 |
| `rule_set` | string 列表 | 否 | 空 | `routing.rule_sets[].name`。引用不存在的名称会在校验时失败 |
| `outbound` | string | 是 | 无 | 命中后使用的出站标签 |

### `routing.rule_sets[]`

| 字段 | 类型 | 必填 | 默认值 | 含义 |
|---|---|---|---|---|
| `name` | string | 是 | 无 | 稳定名称，用于缓存文件和规则引用。不能重复，也不能包含路径分隔符 |
| `url` | string | 是 | 无 | 只接受 `http` 或 `https`。允许 query，不允许用户名、密码和 `#fragment` |
| `format` | `mrs` 或 `srs` | 否 | 省略 | 省略时按 body magic 识别。写了就必须与 body 一致 |
| `interval_seconds` | 整数 | 否 | `86400` | `0` 表示不参加定期刷新 |
| `size_limit_bytes` | 整数 | 否 | `16777216` | 下载 body 超过这个大小时，在解码前拒绝。不能为 0 |
| `cache_dir` | 目录 | 是 | 无 | 保存 `<name>.bin` 和 `<name>.meta` |

```yaml
routing:
  rule_sets:
    - name: mrs-geo
      url: https://example.com/rules/geo.mrs?version=1
      format: mrs
      interval_seconds: 86400
      size_limit_bytes: 16777216
      cache_dir: /var/lib/nuvex/rules
    - name: srs-proxy
      url: https://example.com/rules/proxy.srs
      format: srs
      interval_seconds: 0
      size_limit_bytes: 16777216
      cache_dir: /var/lib/nuvex/rules
  rules:
    - rule_set: [mrs-geo]
      port: [443]
      outbound: vless-wss-out
```

MRS 的 magic 是 zstd 的 `28 b5 2f fd`，SRS 的 magic 是 ASCII `SRS`。声明的 `format` 与 magic 不一致时拒绝该 body。

后台刷新间隔是所有 `interval_seconds > 0` 的最小值。全部为 0 时不启动后台任务。某个源是否重新下载，仍由它自己的缓存到期时间决定。下载、超限、magic 不符或解析失败时，如果磁盘上已有上一份成功发布的缓存，就保留并继续使用那一份，同时记录 warn。只有新 body 被完整解析成功后才替换缓存。

启动时调用 `load_configured`。某个源既没有缓存，下载又失败，进程启动失败。

MRS 和 SRS 会保留能够表达的逻辑组合。SRS 接受域名匹配、域名关键字、目标 IP CIDR 和端口集合，并拒绝 `query_type`、`network`、`domain_regex`、`source_ip_cidr`、源端口、端口范围、进程、包名、Wi-Fi、AdGuard 域名和网络接口等不能表达的项。遇到这些项时拒绝整个 body，不忽略。

## 测试状态

`tests/matrix.rs` 在本地回环上覆盖 SOCKS5 与 VLESS ENC TCP 的六种入站/出站组合，每种都检查 TCP 和 UDP。它不覆盖 Shadowsocks、Hysteria2、WebSocket、TLS、mux 或规则集。

单元测试覆盖：

- VLESS ENC 握手、记录层、请求头和 XUDP 元数据块（与 Mux 帧同一布局）。
- 非 0 的 VLESS version 字节被拒绝，响应版本回显 0。
- WebSocket upgrade 和 masked binary frame。
- 本机生成证书上的 WebSocket over TLS 往返，等待有超时。
- mux 帧编解码、Xray 布局的 golden 字节、UDP `New`/`Keep` 帧携带地址与 GlobalID、超过 8192 字节的 payload 被拒绝。
- Shadowsocks 2017/2022 的编解码。
- Hysteria2 使用本机证书的 TCP/UDP 回环。
- 规则集容器的解析和 URL 限制。

这些测试不构成与外部实现的互操作证据。UDP 现在按 `(client, target)` 复用上游 socket 与 cipher，但没有吞吐基准。

## 未实现

- VLESS Vision flow，以及标准 VLESS `encryption: none`。
- 跳过 TLS 证书校验，以及 VLESS ENC、Hysteria2 的自定义 CA。
- Xray mux 的 XUDP `GlobalID` 关联表（`XUDPManager`）。带非零 GlobalID 的 UDP `New` 帧会被解析，但按普通 UDP child 处理，不跨 carrier 合并同一 GlobalID 的流。
- Shadowsocks 2022 的 EIH 身份头，因此多用户 SS2022 不可用。
- SOCKS5、Shadowsocks 自己的 TLS 监听。
- DNS listener 的 EDNS(0) 与 DNSSEC 透明透传。
- 规则集中上一节列出的、不能表达的 SRS 谓词。

## 开发与发布

```sh
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo run --locked --bin nuvex -- --config config.example.yaml --check
```

`nuvex-release.yml` 可通过 GitHub **Run workflow** 手动运行：`version` 填写与 `Cargo.toml` 相同的 SemVer，`prerelease` 控制是否标为预发布，`target_sha` 可选指定待发布提交。工作流要求版本与 `Cargo.toml` 完全一致，两个架构均完成测试、Clippy、静态构建和打包后才上传 Release 资产。也可推送 `nuvex-v*` tag 触发同一构建和发布；含预发布后缀的 tag 自动标为预发布。
