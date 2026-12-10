# socks-vless

一个 Rust 实现的多入站/多出站网络工具。同一进程可以同时提供完整 SOCKS5 服务、SOCKS5 到 Xray VLESS Encryption 的转换，以及 VLESS ENC 服务入站。TCP 与 UDP 都可按路由选择 `direct` 或 VLESS ENC 出站；UDP 经过 VLESS ENC 时使用与 Xray 相同的 XUDP 长度包。所有参数放在一个 `config.yaml` 中。

TCP 拥塞控制、缓冲区和其它 socket 参数不由程序覆盖，统一交给操作系统或宿主机调优。程序只处理 `SIGINT` 与 `SIGTERM` 后的优雅退出。

## 配置

`config.example.yaml` 包含：

- `inbounds`：多个 SOCKS5 入站和多个 VLESS ENC 入站。
- `outbounds`：多个 `direct` 与 VLESS ENC 出站。
- `routing`：按入站标签、域名后缀、IP 和端口选择出站；未命中时使用该入站的默认出站。
- `dns`：DoH URL、引导地址、超时、重试和缓存。

```sh
cargo build --release
./target/release/socks-vless --config config.example.yaml --check
./target/release/socks-vless --config /etc/socks-vless/config.yaml
```

未指定 `--config` 时，先查找当前目录的 `config.yaml`，再查找 `/etc/socks-vless/config.yaml`。

SOCKS5 支持无认证、用户名/密码认证、`CONNECT` 和 `UDP ASSOCIATE`。`udp: true` 开启 UDP；入站收到的 UDP 按 routing 转发：

- `direct`：解析目标地址后直接收发 UDP，并按来源地址把响应封回 SOCKS5 UDP 包。
- `vless-enc`：建立 VLESS UDP 请求，数据体使用 Xray `LengthPacket`，即每个 UDP payload 前加 2 字节大端长度；同一记录可连续包含多个包。

VLESS ENC 入站同样接受 TCP 与 UDP 命令。UDP 请求按同一 XUDP 格式解包后再交给所选的 `direct` 或下一级 `vless-enc` 出站。当前传输只实现 TCP，`network: ws` 会被配置校验拒绝。

## ENC 入站与分享 URI

密钥格式对齐 Xray `mlkem768x25519plus.<appearance>.<ticket-or-rtt>[.<padding>...].<key>`：

```sh
./target/release/socks-vless generate \
  --auth mlkem768 --appearance xorpub --ticket 600s --rtt 0rtt \
  --host 203.0.113.10 --port 443 --remark node
```

输出包含 `uuid`、服务端 `decryption`、客户端 `encryption` 和 `vless://` URI。可调值与 `script/vless_encryption.sh` 一致：`native`、`xorpub`、`random`，`x25519` 或 `mlkem768`，`0rtt` 或 `1rtt`，票据秒数，以及服务端/客户端 padding。

`deploy.sh generate` 会调用同一命令，把 VLESS ENC 入站追加到配置，并打印 URI：

```sh
sudo ./deploy.sh generate --listen 0.0.0.0 --port 443 \
  --appearance xorpub --auth mlkem768 --rtt 0rtt --ticket 600s \
  --host 203.0.113.10 --remark node
```

不带参数运行 `./deploy.sh` 会进入交互菜单。

## 安装与 systemd

```sh
sudo ./deploy.sh install          # 按本机架构下载 GitHub Release
sudo ./deploy.sh build-install    # 安装当前目录的 release 构建
sudo ./deploy.sh start
sudo ./deploy.sh status
sudo ./deploy.sh logs
sudo ./deploy.sh check
sudo ./deploy.sh update
sudo ./deploy.sh uninstall
```

服务文件是 `/etc/systemd/system/socks-vless.service`，默认配置是 `/etc/socks-vless/config.yaml`。卸载不删除配置。

## 发布

推送 `socks-vless-v*` tag，且变更位于 `socks-vless/**` 时，GitHub Actions 构建：

- `x86_64-unknown-linux-musl`
- `aarch64-unknown-linux-musl`

每个包包含静态二进制、`config.example.yaml`、`deploy.sh`、`README.md` 和 `.sha256` 校验文件。也可以手动运行 `socks-vless release` workflow。

## 协议范围

VLESS Encryption 按 Xray-core 当前实现处理 ML-KEM-768 + X25519、`native`/`xorpub`/`random`、1-RTT 与 0-RTT 票据。记录层使用 BLAKE3 派生密钥后的 AES-256-GCM 或 ChaCha20-Poly1305，握手失败不会降级成明文。UDP 不使用独立传输，而是和 Xray 一样承载在 VLESS TCP 连接上，使用 `command = 2` 与 2 字节大端长度前缀的 XUDP payload。
