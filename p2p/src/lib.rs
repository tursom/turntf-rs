//! turntf P2P: ICE + QUIC DATAGRAM.
//! 信令必须交给已认证、保密的瞬时包通道传输；本库不连接中转服务器。

mod signal;
mod socket;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use quinn::{
    crypto::rustls::QuicClientConfig,
    rustls::{
        self,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    },
    Endpoint,
};
use tokio::{
    sync::mpsc,
    time::{timeout, timeout_at, Instant},
};
use webrtc_ice::{
    agent::{agent_config::AgentConfig, Agent},
    candidate::CandidateType,
    mdns::MulticastDnsMode,
    network_type::NetworkType,
    url::{SchemeType, Url},
};
use webrtc_util::Conn;

use signal::{Answer, Signal, MAX_CANDIDATES, MAX_SIGNAL};

const NAME: &str = "turntf-p2p.invalid";
/// 单个业务数据报上限，不分片。
pub const MAX_DATAGRAM: usize = 1100;

/// 来自 turntf 瞬时包信封的 (node_id, user_id)，不能使用业务 JSON 自报的身份。
pub type Peer = (i64, i64);

/// 不包含 ICE 密码、证书或信令正文的错误。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 非法参数。
    #[error("invalid peer or STUN configuration")]
    Config,
    /// 非预期对端、会话不匹配、信令非法。
    #[error("invalid or unexpected P2P signal")]
    Signal,
    /// 没有可供直连的候选地址。
    #[error("no usable ICE candidate")]
    NoCandidate,
    /// 协商超时。
    #[error("P2P timeout during {0}")]
    Timeout(&'static str),
    /// ICE 初始化、收集或建链失败。
    #[error("ICE failed")]
    Ice(#[from] webrtc_ice::Error),
    /// 证书生成、验证或协议不匹配。
    #[error("invalid P2P identity or transport parameters")]
    Identity,
    /// 底层套接字错误。
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// QUIC 连接异常或已关闭。
    #[error(transparent)]
    Connection(#[from] quinn::ConnectionError),
    /// 业务包为空或过长。
    #[error("invalid datagram length")]
    Size,
    /// 数据报发送失败。
    #[error(transparent)]
    Send(#[from] quinn::SendDatagramError),
}

/// 默认不向第三方 STUN 服务发送请求。
#[derive(Default)]
pub struct Config {
    /// 最多四个 `stun:host:port` 地址，仅 UDP。
    pub stun: Vec<String>,
    /// 仅本机互通测试启用。
    pub allow_loopback: bool,
}

// ICE 需要异步关闭。握手任务被取消或尚未收到 answer 时也要释放套接字。
struct Ice(Arc<Agent>, tokio::runtime::Handle);
impl Drop for Ice {
    fn drop(&mut self) {
        let agent = self.0.clone();
        self.1.spawn(async move {
            let _ = agent.close().await;
        });
    }
}

/// 一次性发起端协商；放弃或切网时直接丢弃。
pub struct Offer {
    ice: Ice,
    expected: Peer,
    id: String,
    body: Vec<u8>,
    identity: rcgen::CertifiedKey<rcgen::KeyPair>,
    loopback: bool,
    expires: Instant,
}

impl Offer {
    /// 收集 host 和可选的 srflx 候选。STUN 超时时仍可使用已收集的地址。
    pub async fn gather(config: Config, expected: Peer) -> Result<Self, Error> {
        if expected.0 <= 0 || expected.1 <= 0 || config.stun.len() > 4 {
            return Err(Error::Config);
        }
        let mut urls = vec![];
        for raw in config.stun {
            let url = Url::parse_url(&raw).map_err(|_| Error::Config)?;
            if url.scheme != SchemeType::Stun || url.port == 0 {
                return Err(Error::Config);
            }
            urls.push(url);
        }
        let loopback = config.allow_loopback;
        let agent = Agent::new(AgentConfig {
            urls,
            candidate_types: vec![CandidateType::Host, CandidateType::ServerReflexive],
            network_types: vec![NetworkType::Udp4, NetworkType::Udp6],
            multicast_dns_mode: MulticastDnsMode::Disabled,
            include_loopback: loopback,
            is_controlling: true,
            ..Default::default()
        })
        .await?;
        let ice = Ice(Arc::new(agent), tokio::runtime::Handle::current());
        let (done, mut wait) = mpsc::channel(1);
        ice.0.on_candidate(Box::new(move |candidate| {
            if candidate.is_none() {
                let _ = done.try_send(());
            }
            Box::pin(async {})
        }));
        ice.0.gather_candidates()?;
        let _ = timeout(Duration::from_secs(3), wait.recv()).await;
        let candidates: Vec<_> = ice
            .0
            .get_local_candidates()
            .await?
            .into_iter()
            .filter(|c| signal::usable(c.addr().ip(), loopback))
            .take(MAX_CANDIDATES)
            .map(|c| c.marshal())
            .collect();
        if candidates.is_empty() {
            return Err(Error::NoCandidate);
        }
        let (ufrag, pwd) = ice.0.get_local_user_credentials().await;
        let signing_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|_| Error::Identity)?;
        let mut params =
            rcgen::CertificateParams::new(vec![NAME.into()]).map_err(|_| Error::Identity)?;
        let now = std::time::SystemTime::now();
        params.not_before = (now - Duration::from_secs(300)).into();
        params.not_after = (now + Duration::from_secs(3600)).into();
        let cert = params
            .self_signed(&signing_key)
            .map_err(|_| Error::Identity)?;
        let identity = rcgen::CertifiedKey { cert, signing_key };
        let id = format!("{:032x}", rand::random::<u128>());
        let body = serde_json::to_vec(&Signal {
            kind: "turntf_p2p_offer".into(),
            version: 1,
            id: id.clone(),
            ufrag,
            pwd,
            candidates,
            cert: STANDARD.encode(identity.cert.der()),
        })
        .map_err(|_| Error::Signal)?;
        if body.len() > MAX_SIGNAL {
            return Err(Error::Signal);
        }
        Ok(Self {
            ice,
            expected,
            id,
            body,
            identity,
            loopback,
            expires: Instant::now() + Duration::from_secs(15),
        })
    }

    /// 交给 turntf 的瞬时包正文。含 ICE 密码，禁止记录或持久化。
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// 在共享信令总线上筛选应答；不消耗本次协商。
    pub fn matches(&self, sender: Peer, body: &[u8]) -> bool {
        Instant::now() < self.expires
            && Answer::parse(body, sender, self.expected, &self.id, self.loopback).is_ok()
    }

    /// 校验应答、执行 ICE 检查并完成双向认证，最长等待 5 秒。
    pub async fn connect(self, sender: Peer, body: &[u8]) -> Result<Session, Error> {
        if Instant::now() >= self.expires {
            return Err(Error::Timeout("answer"));
        }
        let answer = Answer::parse(body, sender, self.expected, &self.id, self.loopback)?;
        let deadline = self.expires.min(Instant::now() + Duration::from_secs(5));
        timeout_at(deadline, self.dial(answer))
            .await
            .map_err(|_| Error::Timeout("ICE/QUIC"))?
    }

    async fn dial(self, answer: Answer) -> Result<Session, Error> {
        let cert = CertificateDer::from(answer.cert);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.clone()).map_err(|_| Error::Identity)?;
        let key = PrivatePkcs8KeyDer::from(self.identity.signing_key.serialize_der());
        // 与 quinn/rustls-ring 统一后端，避免宿主同时启用 aws-lc 时全局 provider 歧义。
        #[allow(deprecated)]
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| Error::Identity)?
        .with_root_certificates(roots)
        .with_client_auth_cert(vec![self.identity.cert.der().clone()], key.into())
        .map_err(|_| Error::Identity)?;
        tls.alpn_protocols = vec![b"turntf-p2p/1".to_vec()];
        let mut cfg = quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(tls).map_err(|_| Error::Identity)?,
        ));
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_idle_timeout(Some(quinn::VarInt::from_u32(5000).into()))
            .keep_alive_interval(Some(Duration::from_secs(1)))
            .mtu_discovery_config(None)
            .initial_mtu(1200)
            .max_concurrent_bidi_streams(0u32.into())
            .max_concurrent_uni_streams(0u32.into())
            .datagram_receive_buffer_size(Some(32 * MAX_DATAGRAM))
            .datagram_send_buffer_size(8 * MAX_DATAGRAM);
        cfg.transport_config(Arc::new(transport));
        for c in answer.candidates {
            self.ice.0.add_remote_candidate(&c)?;
        }
        let (_cancel, rx) = mpsc::channel(1);
        let conn = self.ice.0.dial(rx, answer.ufrag, answer.pwd).await?;
        let remote = conn.remote_addr().ok_or(Error::NoCandidate)?;
        let socket = Arc::new(socket::IceSocket::new(conn, remote)?);
        let endpoint = Endpoint::new_with_abstract_socket(
            Default::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        let connection = endpoint
            .connect_with(cfg, remote, NAME)
            .map_err(|_| Error::Config)?
            .await?;
        let chain = connection
            .peer_identity()
            .and_then(|v| v.downcast::<Vec<CertificateDer<'static>>>().ok())
            .ok_or(Error::Identity)?;
        if chain.as_slice() != [cert] || connection.max_datagram_size().unwrap_or(0) < MAX_DATAGRAM
        {
            return Err(Error::Identity);
        }
        Ok(Session {
            connection,
            _endpoint: endpoint,
            _ice: self.ice,
        })
    }
}

/// 已通过认证的双向数据报通道；最后一个持有者丢弃时关闭。
pub struct Session {
    connection: quinn::Connection,
    _endpoint: Endpoint,
    _ice: Ice,
}

impl Session {
    /// 非阻塞发送一个数据报；成功不代表对端收到，拥塞时可能丢包。
    pub fn send(&self, data: &[u8]) -> Result<(), Error> {
        if !(1..=MAX_DATAGRAM).contains(&data.len()) {
            return Err(Error::Size);
        }
        self.connection.send_datagram(data.to_vec().into())?;
        Ok(())
    }

    /// 等待一个数据报，保留原始包边界。
    pub async fn recv(&self) -> Result<Vec<u8>, Error> {
        let data = self.connection.read_datagram().await?;
        if !(1..=MAX_DATAGRAM).contains(&data.len()) {
            return Err(Error::Size);
        }
        Ok(data.to_vec())
    }

    /// 当前 QUIC 平滑往返时间。
    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }

    /// 建链时 ICE 选定的对端地址。
    pub fn remote_addr(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    /// 路由层可据此立即切换至备用链路。
    pub async fn closed(&self) -> quinn::ConnectionError {
        self.connection.closed().await
    }
}
