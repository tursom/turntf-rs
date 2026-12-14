# turntf-p2p 发起端与应答端

独立的可选 Rust crate，支持 Rust 双端直连，发起端也可与 `sdk/turntf-go/p2p` 应答端互通。不依赖 turntf SDK 的具体版本，不改变 WebSocket、protobuf 或现有中转协议。依赖方直接在 `Cargo.toml` 中用 `path` 引用本目录。需要运行中的 Tokio runtime。

## 发起端

1. 在已有 `/ws/realtime` 连接上，订阅 **Packet 瞬时包** 后再发送 offer。只使用有认证和保密性的通道（公网使用 WSS）。多会话请用专用账号或 `send_packet_to_session`，不要把一个用户的多个设备当成同一个会话。
2. `Offer::gather` 生成一次性 offer。默认只用 host；IPv4 NAT 穿透请两端配置可信 UDP STUN 地址。候选可能包含本机私网 IP；信令含临时 ICE 密码，禁止持久化或记录正文。
3. 由已有的事件分发器把候选应答传给 `matches`，不要在共享事件循环内等待 ICE、TLS 或阻塞音频采集。发送者必须取自 SDK 解出的 `Packet.sender`，不能取自 JSON。`connect` 再次校验，消费 offer 并返回 `Session`。

```rust
// client、target 为 turntf SDK 的 Client、UserRef；在单独的协商任务内执行。
let peer = (target.node_id, target.user_id);
let cfg = turntf_p2p::Config { stun: vec![stun_url], ..Default::default() };
let offer = turntf_p2p::Offer::gather(cfg, peer).await?;
client.send_packet(target, offer.body().to_vec(), turntf::DeliveryMode::RouteRetry).await?;

// packet 来自已订阅的瞬时包分发器。外层为等待 answer 设置超时并丢弃过期 offer。
let sender = (packet.sender.node_id, packet.sender.user_id);
if offer.matches(sender, &packet.body) {
    let session = offer.connect(sender, &packet.body).await?;
    session.send(&rtp)?; // 一包一报，不重新编码
    // 路由层持有 session；监视 session.closed()，读取 session.rtt()/remote_addr()。
}
```

Rust 等待候选收集最多 3 秒；offer 生成后 15 秒过期，收到应答后 ICE + QUIC 最多再使用剩余时间中的 5 秒。每次重试生成新的 offer 和密钥。超时、网卡改变、账号切换或取消时丢弃旧任务与会话。在 Tokio 运行期间释放最后一个持有者，异步关闭 ICE。

## 应答端

在独立协商任务中调用 `Config::accept`。`allowed` 必须取自本地白名单，`sender` 必须取自已认证的 `Packet.sender`。两项 ID 均须为正且逐项相等，否则在解析 offer 前拒绝。不要把同一个来包身份同时传作白名单和发送者。

```rust
let allowed = (trusted.node_id, trusted.user_id);
let sender = (packet.sender.node_id, packet.sender.user_id);
let session = cfg.accept(allowed, sender, &packet.body, |answer| async move {
    client.send_packet(trusted, answer, turntf::DeliveryMode::RouteRetry).await
        .map(|_| ())
        .map_err(|_| turntf_p2p::Error::Signal)
}).await?;
let data = session.recv().await?;
```

回调只通过同一认证、保密通道返回一次 answer，发送后立即返回，不等待对端建链。`accept` 默认总限时 15 秒，包含候选收集、异步回调、ICE 和 QUIC；可用 `accept_with_timeout(allowed, sender, body, limit, send_answer)` 指定 `Duration`，零使用默认值。回调须可取消且不能阻塞运行时。回调失败、超时或取消时丢弃协商并异步关闭 ICE；成功后的 `Session` 不受协商时限影响。

## 线协议 v1

* 一次 offer/answer，无 trickle。JSON UTF-8，至多 16 KiB。`type` 为 `turntf_p2p_offer` 或 `turntf_p2p_answer`，`version` 为整数 1，`id` 为 16 随机字节的小写 hex，应答原样回显。
* `ufrag`、`pwd` 为 ICE 凭据；`candidates` 为 1 至 32 个不带 `candidate:` 前缀的 ICE 字符串。仅 UDP component 1、host/srflx、数字 IPv4/IPv6；不使用 TURN、mDNS。`allow_loopback` 仅用于本机测试。
* `cert` 为本次会话自签 P-256 叶证书 DER 的标准 base64。信令可信是前提：双方按信令固定证书，TLS 1.3 双向验证私钥持有者；不防被攻陷的信令服务替换双方证书。应答端必须校验白名单，按账号限制并发和重复 offer。
* 发起端为 ICE controlling + QUIC client，应答端为 controlled + server。复用选中的 ICE 连接，ALPN `turntf-p2p/1`，服务器 DNS SAN `turntf-p2p.invalid`。不启用 0-RTT、流、路径 MTU 探测。初始 MTU 1200，空闲超时 5 秒，保活间隔 1 秒。
* QUIC DATAGRAM 原样承载 **1 至 1100 字节** 的业务包，不提供应用层重传、排序、分片。发送成功表示入队，不表示对端收到。拥塞时使用有界队列并允许丢包。

## speaker 路由约定（需业务侧接入）

`LAN UDP > P2P > turntf Relay`。保持 Relay 可用，后台建链；普通 LAN 可用时取消 P2P。只在认证完成且链路健康时切到 P2P。旧手机无应答、UDP 不可达、会话关闭或持续丢包时保留或恢复中转。`closed()` 检测静默断链有空闲超时，低延迟回退可另外定义业务反馈。切换保留 SSRC、序列号、时间戳，不重启采集。高码率或长帧可能超过上限；发生 `Error::Size` 时将完整包交给可用的其他路径，不得截断，持续超长应停用该流的 P2P。

手机由 `notifyd` 在白名单校验后应答，把验证后的 RTP 投给 `127.0.0.1:5000`（或配置的音频端口）。不要把播放器端口直接映射到公网。本库不处理播放器唤醒、音频格式或自动选路。

## 测试

在本目录执行。默认运行 Rust 双端 UDP 互通、身份校验及超时清理测试。可选跨语言测试仅通过子进程管道交换信令，数据报走真实 UDP，STUN 测试仅使用本机响应器。不会接入线上账号。

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
tmp=$(mktemp -d)
GOWORK=off go -C ../../turntf-go/p2p build -o "$tmp/interop" ./cmd/interop
TURNTF_P2P_GO="$tmp/interop" cargo test --locked --test interop -- --ignored
```

quic-go 可能提示无法设置 UDP 接收缓冲区：它看到的是 ICE `PacketConn`，底层 UDP 由 Pion 管理。反射候选测试仅交换 srflx，不模拟运营商 NAT 或真实公网丢包；上线前需跨 Wi-Fi/蜂窝网络验证建链、时延与回退。
