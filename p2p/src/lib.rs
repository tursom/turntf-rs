//! turntf P2P: ICE + QUIC DATAGRAM.
//! 信令必须交给已认证、保密的瞬时包通道传输；本库不连接中转服务器。

mod signal;
mod socket;

use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use quinn::{
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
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

use signal::{RemoteSignal, Signal, ANSWER, MAX_CANDIDATES, MAX_SIGNAL, OFFER};

const NAME: &str = "turntf-p2p.invalid";
const ALPN: &[u8] = b"turntf-p2p/1";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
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

struct Local {
    ice: Ice,
    body: Vec<u8>,
    identity: rcgen::CertifiedKey<rcgen::KeyPair>,
}

impl Local {
    async fn gather(config: &Config, kind: &str, id: &str) -> Result<Self, Error> {
        if config.stun.len() > 4 {
            return Err(Error::Config);
        }
        let mut urls = vec![];
        for raw in &config.stun {
            let url = Url::parse_url(raw).map_err(|_| Error::Config)?;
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
            is_controlling: kind == OFFER,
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
        let body = serde_json::to_vec(&Signal {
            kind: kind.into(),
            version: 1,
            id: id.into(),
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
            body,
            identity,
        })
    }
}

/// 一次性发起端协商；放弃或切网时直接丢弃。
pub struct Offer {
    local: Local,
    expected: Peer,
    id: String,
    loopback: bool,
    expires: Instant,
}

impl Offer {
    /// 收集 host 和可选的 srflx 候选。STUN 超时时仍可使用已收集的地址。
    pub async fn gather(config: Config, expected: Peer) -> Result<Self, Error> {
        if expected.0 <= 0 || expected.1 <= 0 {
            return Err(Error::Config);
        }
        let id = format!("{:032x}", rand::random::<u128>());
        Ok(Self {
            local: Local::gather(&config, OFFER, &id).await?,
            expected,
            id,
            loopback: config.allow_loopback,
            expires: Instant::now() + HANDSHAKE_TIMEOUT,
        })
    }

    /// 交给 turntf 的瞬时包正文。含 ICE 密码，禁止记录或持久化。
    pub fn body(&self) -> &[u8] {
        &self.local.body
    }

    fn answer(&self, sender: Peer, body: &[u8]) -> Result<RemoteSignal, Error> {
        RemoteSignal::parse(body, sender, self.expected, Some(&self.id), self.loopback)
    }

    /// 在共享信令总线上筛选应答；不消耗本次协商。
    pub fn matches(&self, sender: Peer, body: &[u8]) -> bool {
        Instant::now() < self.expires && self.answer(sender, body).is_ok()
    }

    /// 校验应答、执行 ICE 检查并完成双向认证，最长等待 5 秒。
    pub async fn connect(self, sender: Peer, body: &[u8]) -> Result<Session, Error> {
        if Instant::now() >= self.expires {
            return Err(Error::Timeout("answer"));
        }
        let answer = self.answer(sender, body)?;
        let deadline = self.expires.min(Instant::now() + Duration::from_secs(5));
        timeout_at(deadline, self.dial(answer))
            .await
            .map_err(|_| Error::Timeout("ICE/QUIC"))?
    }

    async fn dial(self, answer: RemoteSignal) -> Result<Session, Error> {
        let Local { ice, identity, .. } = self.local;
        let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| Error::Identity)?
            .with_root_certificates(roots(&answer.cert)?)
            .with_client_auth_cert(vec![identity.cert.der().clone()], key.into())
            .map_err(|_| Error::Identity)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut cfg = quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(tls).map_err(|_| Error::Identity)?,
        ));
        cfg.transport_config(transport());
        ice.add_candidates(&answer)?;
        let (_cancel, rx) = mpsc::channel(1);
        let conn = ice.0.dial(rx, answer.ufrag, answer.pwd).await?;
        let (endpoint, remote) = endpoint(conn, None)?;
        let connection = endpoint
            .connect_with(cfg, remote, NAME)
            .map_err(|_| Error::Config)?
            .await?;
        Session::authenticated(connection, endpoint, ice, answer.cert)
    }
}

impl Config {
    /// 应答一次 offer。白名单来自本地配置，sender 必须来自已认证的瞬时包信封。
    /// 回调在同一保密通道发回答复后立即返回。整个协商默认限时 15 秒。
    pub async fn accept<F: Future<Output = Result<(), Error>>>(
        &self,
        allowed_sender: Peer,
        sender: Peer,
        body: &[u8],
        send_answer: impl FnOnce(Vec<u8>) -> F,
    ) -> Result<Session, Error> {
        self.accept_with_timeout(allowed_sender, sender, body, HANDSHAKE_TIMEOUT, send_answer)
            .await
    }

    /// 自定义收集、回调、ICE 和 QUIC 的总时限；零表示默认值。取消会丢弃回调 future。
    pub async fn accept_with_timeout<F: Future<Output = Result<(), Error>>>(
        &self,
        allowed_sender: Peer,
        sender: Peer,
        body: &[u8],
        limit: Duration,
        send_answer: impl FnOnce(Vec<u8>) -> F,
    ) -> Result<Session, Error> {
        let limit = if limit.is_zero() {
            HANDSHAKE_TIMEOUT
        } else {
            limit
        };
        timeout(limit, async {
            let offer =
                RemoteSignal::parse(body, sender, allowed_sender, None, self.allow_loopback)?;
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots(&offer.cert)?),
                provider(),
            )
            .build()
            .map_err(|_| Error::Identity)?;
            let Local {
                ice,
                identity,
                body,
            } = Local::gather(self, ANSWER, &offer.id).await?;
            let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
            let mut tls = rustls::ServerConfig::builder_with_provider(provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|_| Error::Identity)?
                .with_client_cert_verifier(verifier)
                .with_single_cert(vec![identity.cert.der().clone()], key.into())
                .map_err(|_| Error::Identity)?;
            tls.alpn_protocols = vec![ALPN.to_vec()];
            tls.send_tls13_tickets = 0;
            let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(
                QuicServerConfig::try_from(tls).map_err(|_| Error::Identity)?,
            ));
            cfg.transport_config(transport())
                .migration(false)
                .max_incoming(1);
            ice.add_candidates(&offer)?;
            send_answer(body).await?;
            let (_cancel, rx) = mpsc::channel(1);
            let conn = ice.0.accept(rx, offer.ufrag, offer.pwd).await?;
            let (endpoint, _) = endpoint(conn, Some(cfg))?;
            let incoming = endpoint.accept().await.ok_or(Error::Identity)?;
            let connecting = incoming.accept()?;
            endpoint.set_server_config(None);
            Session::authenticated(connecting.await?, endpoint, ice, offer.cert)
        })
        .await
        .map_err(|_| Error::Timeout("accept"))?
    }
}

// 显式使用 quinn/rustls-ring，避免宿主同时启用 aws-lc 时全局 provider 歧义。
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn roots(cert: &CertificateDer<'static>) -> Result<rustls::RootCertStore, Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).map_err(|_| Error::Identity)?;
    Ok(roots)
}

fn transport() -> Arc<quinn::TransportConfig> {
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
    Arc::new(transport)
}

impl Ice {
    fn add_candidates(&self, peer: &RemoteSignal) -> Result<(), Error> {
        for c in &peer.candidates {
            self.0.add_remote_candidate(c)?;
        }
        Ok(())
    }
}

fn endpoint(
    conn: Arc<dyn Conn + Send + Sync>,
    server: Option<quinn::ServerConfig>,
) -> Result<(Endpoint, SocketAddr), Error> {
    let remote = conn.remote_addr().ok_or(Error::NoCandidate)?;
    let socket = Arc::new(socket::IceSocket::new(conn, remote)?);
    let endpoint = Endpoint::new_with_abstract_socket(
        Default::default(),
        server,
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;
    Ok((endpoint, remote))
}

/// 已通过认证的双向数据报通道；最后一个持有者丢弃时关闭。
pub struct Session {
    connection: quinn::Connection,
    _endpoint: Endpoint,
    _ice: Ice,
}

impl Session {
    fn authenticated(
        connection: quinn::Connection,
        endpoint: Endpoint,
        ice: Ice,
        cert: CertificateDer<'static>,
    ) -> Result<Self, Error> {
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
            _ice: ice,
        })
    }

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
