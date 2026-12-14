# 可恢复双向字节流

`StreamMux` 把应用提供的异步帧传输转换为多个 `StreamConn`。流按字节计数，不保留 `write` 调用的消息边界。两个方向各有独立的 epoch、累计位置和窗口，可以同时读、写或恢复。状态只保存在内存里，不能仅靠复用 ID 跨进程恢复。

## 接入 Client

**一个已认证的对端使用一个 mux**。同一对端的所有流共用一个发送回调；多个对端不能仅按 `StreamId` 混合分发。下面把发送固定到目标会话，也可以按业务约定使用 `None`。

```rust
use turntf::{Client, Result, SessionRef, StreamMux, StreamMuxConfig, UserRef};

fn peer_mux(client: Client, peer: UserRef, session: SessionRef) -> Result<StreamMux> {
    StreamMux::new(
        move |frame| {
            let client = client.clone();
            let peer = peer.clone();
            let session = session.clone();
            async move { client.send_stream_frame(peer, session, frame).await }
        },
        StreamMuxConfig::default(),
    )
}
```

1. 在拨号前订阅 `client.subscribe().await`，用独立任务持续处理事件。从 `ClientEvent::Stream { packet, frame }` 校验 `packet.sender`、接收者等路由信息，找到对应 mux 后执行 `mux.handle_frame(frame).await`。同一流按接收顺序提交，不同流可并行。不要在这个任务里等待 `dial`、`accept`、窗口或 `resume`，否则无法处理它们所需的帧。
2. 主动端调用 `mux.dial().await?`，或用 `mux.dial_id(id).await?` 指定未注册的 ID；收到 OpenAck 后返回。被动端调用 `mux.accept().await?`。重复 Open 会再次应答，但不会重复入队。队列满时新流被关闭。
3. 克隆 `StreamConn` 分给读写任务，所有克隆操作同一条流。`conn.id()` 返回双方共享的标识。发送回调可直接把帧交给对端 mux 并同步回送 ACK，也可使用独立传输。回调返回成功、服务端转发成功和对端累计 ACK 是三个不同的时点。
4. 结束时显式调用 `conn.close().await?`。它先在本地注销，再尽力发送 Close；重复关闭无副作用。`mux.close().await?` 一次性终止本地全部流、唤醒等待者并拒绝新操作，不逐流通知对端。仅丢弃连接句柄不会通知对端或注销流。

## 读写与背压

| `StreamMuxConfig` 字段 | 默认值 | 用途 |
| --- | ---: | --- |
| `window` | 2 MiB | 拨号时 Open 提出的初始窗口。与 Go 一致，被动端采用并回显此值 |
| `max_frame_size` | 128 KiB | 本地分帧和入站负载上限，不能超过 `DEFAULT_STREAM_MAX_FRAME` |
| `accept_backlog` | 16 | 等待 `accept` 的已握手连接上限 |

配置值为零时采用默认值；窗口不能超过 `isize::MAX`。帧大小不会在握手时协商，两端应配置相容的上限。对端提供的初始窗口可能大于本地配置，仅应向可信对端开放，必要时在分发 Open 前限制窗口。

- `conn.write(&bytes).await?` 按帧大小和剩余信用拆分，成功表示全部字节已交给发送回调，不表示已被对端读取。并发写入按调用串行，不交错分片。发送方等待 `window > next - acked` 才能提交新字节。
- `conn.read(&mut buf).await?` 返回当前可用字节数，可能短读。接收 Data 就推进累计 ACK；**应用读取**才释放窗口并补发 ACK。ACK 中的 `window = 0` 表示暂停发送，不是默认值。双方大批量互发时应同时推进读取。
- 远端 Close 后先读完缓存，再返回 `Ok(0)`（EOF）；本地关闭后读完缓存则返回错误。空缓冲区读写直接返回 0。旧 epoch 的 Close 不会关闭当前流。

## 超时、取消和恢复

异步操作没有隐式期限，用 `tokio::time::timeout` 或 `tokio::select!` 控制等待。取消拨号会撤销本地注册，取消等待 `accept` 不会取走流。已经交给传输的帧无法撤回，超时后不要假定对端没收到；建议重新拨号时使用新 ID。

写入在发送回调之前就会保留字节。需要处理部分成功时使用 `write_with_progress`：即使回调失败或 Future 在等待时被取消，计数也包含已进入重传队列的字节。普通 `write` 不返回错误时的进度。下面假定调用者先修复了底层路径，且没有其他任务同时续写该业务数据：

```rust
use std::time::Duration;
use tokio::time::timeout;
use turntf::{Result, StreamConn};

async fn write_with_one_retry(conn: &StreamConn, data: &[u8]) -> Result<()> {
    let mut submitted = 0;
    let first = timeout(
        Duration::from_secs(5),
        conn.write_with_progress(data, &mut submitted),
    ).await;
    if !matches!(first, Ok(Ok(_))) {
        // 实际应用应先判断错误是否可恢复，并为恢复及后续写入设置业务期限。
        conn.resume().await?;
        conn.write(&data[submitted..]).await?;
    }
    Ok(())
}
```

`read_with_progress(&mut buf, &mut n)` 同样会在发送信用更新前写回 `n`。若此时出错或超时，`buf[..n]` 仍有效且已经消费，不能丢弃。读取取消前若没有消费，计数为 0。每次操作使用初始化为 0 的独立计数器。

`resume()` **只恢复本端发送方向**。它提高 epoch，携带最后确认位置发送 Resume，等待同代次 Ack，再重传仍未确认的后缀。旧路径丢失 ACK 时，接收方保留更靠前的实际接收位置，因此无需重复交付。等待窗口的写任务不会阻止恢复。发送 Data 中断或恢复失败后需先成功恢复才能继续写入；再次恢复会使用更高的代次。双向丢帧时两端分别恢复。重连、路径选择、订阅落后处理和重试策略由应用负责。

## 帧格式与单向状态

专用 WebSocket 接口直接传 `StreamFrame`，无需再套二进制头。自定义传输可用 `frame.marshal_binary()` 和 `unmarshal_stream_frame(&bytes)`，与 Go SDK 的独立二进制格式互通。`is_stream_frame` 只探测前四个字节。固定头为 49 字节，多字节整数使用大端序：

| 字节范围（左闭右开） | 内容 |
| --- | --- |
| `0..4` | `54 54 53 01`，即 `TTS` 和版本 1 |
| `4..5` | Open=1、OpenAck=2、Resume=3、Data=4、Ack=5、Close=6 |
| `5..21` | `StreamId = [u8; 16]`，可用 `new_stream_id()` 生成 |
| `21..29`、`29..37`、`37..45` | `epoch`、`offset`、`window`，均为 `u64` |
| `45..49` | 负载长度 `u32`，最大 128 KiB |
| `49..` | 负载，长度必须精确匹配，不允许尾随字节 |

编解码器检查帧结构。`handle_frame` 另行拒绝空 Data、非空控制帧和未知流（未知 Close 幂等）。自建传输状态机时可单独使用以下类型，修改状态需独占访问：

- `StreamSenderState::new(id, epoch, window)`：`data` 保留待确认内容；`acknowledge` 拒绝回退或越界，零窗口保留上次非零值，调用方需像 mux 一样单独执行零窗口背压；`resume(epoch, offset)` 可从一帧中间裁剪重传后缀。
- `StreamReceiverState::new(id, epoch, window)`：`accept(&frame)` 返回新增字节与累计 ACK，拒绝空洞、错代和超额数据；`resume` 不允许对端声明的位置领先于本地。单向状态不管理应用未读缓存，实际剩余窗口由调用者通告。

定向验证：`cargo test --test stream`。
