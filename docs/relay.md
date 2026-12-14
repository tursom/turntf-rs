# Relay 会话连接

Relay 在定向瞬时 Packet 上提供双向帧传输。它不持久化数据，也不跨 WebSocket 重连恢复。每个 `Client` 使用一个 `Relay` 管理器。`client.relay().await` 自动启动并在客户端克隆间共享管理器；需要在启动前设置入站策略时，改用下方的 `Relay::new`，并保留管理器直到连接使用完毕。不要混用两种入口。

## 建立连接

假设 `client` 已登录，`target` 是对端 `UserRef`。两端应使用相同的可靠性等级，并在对端发起 OPEN 前设置好入站配置。协议不会协商这些参数。

```rust
use turntf::{Client, Relay, RelayConfig, RelayError, UserRef};

async fn exchange(client: Client, target: UserRef) -> Result<(), RelayError> {
    let relay = Relay::new(client);
    let cfg = RelayConfig::builder()
        .window_size(16)
        .send_buffer_size(65536)
        .receive_timeout_ms(5000)
        .close_timeout_ms(5000)
        .build();
    relay.set_incoming_config(cfg.clone()).await;
    relay.on_orphan(|event| {
        eprintln!("无主帧 {} {}", event.relay_id, event.kind);
    }).await;
    relay.on_connection(|conn| {
        tokio::spawn(async move {
            while let Ok(data) = conn.receive_timeout(Some(0)).await {
                if conn.send(data).await.is_err() { break; }
            }
        });
    }).await;
    relay.start().await;

    let conn = relay.connect(target, Some(cfg)).await?;
    conn.send(b"hello".to_vec()).await?;
    conn.flush().await?;
    let reply = conn.receive_timeout(None).await?;
    assert_eq!(reply, b"hello");
    conn.close_with_result().await
}
```

`start()` 可重复调用，主动连接会自动启动。`connect` 选取解析结果中的首个可用瞬时会话；指定设备时使用 `connect_to_session(target, session, config)`。OPEN 默认等待 10 秒。`remote_peer()` 来自 Packet 的发送者；`local_session()` 和 `remote_session().await` 在连接期间固定。重复 OPEN 只补发 OPEN_ACK，不重新通知应用；同 ID 但身份或会话不同的帧不能接管连接。`on_orphan` 只报告无主的有效非 OPEN 帧，事件仅含 ID 和类型。

## 发送与确认

`send` 成功只表示入队，空数据不发送。队列容量为 `max(1, send_buffer_size / 1024)` 帧，默认 64 帧，不是严格字节限制。`send_timeout_ms` 限制等待空位的时间。`flush()` 只等待调用时已入队的前缀，可用 `tokio::time::timeout` 取消等待，不会撤回 DATA。

| 可靠性 | 交付 | `flush` 等待 |
| --- | --- | --- |
| `BestEffort` | 不排序、不重传 | 服务端受理 |
| `AtLeastOnce` | 允许乱序和重复，应用需幂等 | 受理与对端累计 ACK |
| `ReliableOrdered`（默认） | 从序号 1 开始，按序去重 | 受理与对端累计 ACK |

可靠模式的发送窗口默认 16，限制在 1～256。首发和重传共享最多 `min(window_size, 64)` 个在途 DATA 请求。服务端受理不等于对端 ACK；ACK 也不代表业务已处理或持久化。默认每 3000 毫秒未确认重传一次，最多 5 次。只有可靠 DATA 和 ACK 的 `service_unavailable` 可重试，其他服务端错误保留原错误码。底层投递模式默认 `RouteRetry`，显式 `Unspecified` 按 Go 兼容行为使用 `BestEffort`。

## 接收和关闭

- 需要背压时使用 `receive_timeout(None)` 或 `into_stream()`。两者从同一队列取帧，建议固定一个读取者。`None` 使用 `receive_timeout_ms`，`Some(0)` 和流无限等待；单次读取超时不会断开连接。
- 兼容接口 `receive()` 返回 Tokio 广播接收端。只用广播时，发布到广播队列即视为交付，慢订阅者可能收到 `Lagged`。不要在同一连接上交替使用广播和队列来读取同一份数据。
- 可读队列最多 64 帧，连同等待交付和乱序缓存，总预算为 `64 + 2 * window_size` 帧。有序模式超窗帧不确认，等待重传；其他模式超预算仅该连接报 `receive_overflow`。接收背压不阻塞其他连接或反向 ACK。
- `close_with_result()` 拒绝新发送，等待已入队 DATA、双向 ACK 和 CLOSE 受理，总时限默认 5000 毫秒（配置为 0 恢复默认）。超时返回 `close_timeout`。旧 `close()` 等待同一过程但不返回错误。`wait_closed()` 和 `on_close` 可取得首次关闭原因，晚注册也有效。
- 正常远端 CLOSE 后，队列读完已交付前缀再返回 `remote_close`。`abort(reason)` 和 `relay.close_all(reason)` 立即终止，不排空队列。断线或重新登录后需新建连接。`idle_timeout_ms`、`send_timeout_ms` 和 `receive_timeout_ms` 默认 0，表示不限时。

定向测试：`cargo test --lib relay::tests`，使用本地 WebSocket 模拟服务端，无需启动 turntf。
