use std::{
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{ready, Context, Poll},
};

use quinn::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, UdpPoller,
};
use tokio::{sync::mpsc, task::JoinHandle};
use webrtc_util::Conn;

// Quinn 轮询 UDP 就绪状态，ICE 则提供异步收发。每方向独立驱动，
// 保留包边界，避免在 select 中取消一个进行中的 ICE read。
#[derive(Debug)]
pub(crate) struct IceSocket {
    local: SocketAddr,
    remote: SocketAddr,
    outgoing: mpsc::Sender<Vec<u8>>,
    incoming: Mutex<mpsc::Receiver<Vec<u8>>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl IceSocket {
    pub(crate) fn new(conn: Arc<dyn Conn + Send + Sync>, remote: SocketAddr) -> io::Result<Self> {
        let local = conn.local_addr().map_err(io::Error::other)?;
        let (outgoing, mut tx) = mpsc::channel::<Vec<u8>>(16);
        let (rx, incoming) = mpsc::channel(32);
        let read_conn = conn.clone();
        let reader = tokio::spawn(async move {
            let mut buf = [0; 8192];
            while let Ok(n) = read_conn.recv(&mut buf).await {
                if n != 0 && rx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(data) = tx.recv().await {
                if conn.send(&data).await.is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            local,
            remote,
            outgoing,
            incoming: Mutex::new(incoming),
            reader,
            writer,
        })
    }
}

impl Drop for IceSocket {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

impl AsyncUdpSocket for IceSocket {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn try_send(&self, tx: &Transmit<'_>) -> io::Result<()> {
        if tx.destination != self.remote || tx.segment_size.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // 队列满等价于 UDP 丢包，不能阻塞音频线程或无限积压过期帧。
        match self.outgoing.try_send(tx.contents.to_vec()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut incoming = self.incoming.lock().unwrap();
        loop {
            let Some(data) = ready!(incoming.poll_recv(cx)) else {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            };
            let len = data.len();
            if len > bufs[0].len() {
                continue;
            }
            bufs[0][..len].copy_from_slice(&data);
            meta[0] = RecvMeta {
                addr: self.remote,
                len,
                stride: len,
                ..Default::default()
            };
            return Poll::Ready(Ok(1));
        }
    }

    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable)
    }
}

#[derive(Debug)]
struct Writable;

impl UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
