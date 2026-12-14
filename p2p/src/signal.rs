use std::{net::IpAddr, sync::Arc};

use base64::{engine::general_purpose::STANDARD, Engine};
use quinn::rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use webrtc_ice::candidate::{candidate_base::unmarshal_candidate, Candidate};
use x509_parser::{
    oid_registry::{OID_EC_P256, OID_KEY_TYPE_EC_PUBLIC_KEY},
    parse_x509_certificate,
};

use crate::{Error, Peer};

pub(crate) const MAX_SIGNAL: usize = 16384;
pub(crate) const MAX_CANDIDATES: usize = 32;
pub(crate) const OFFER: &str = "turntf_p2p_offer";
pub(crate) const ANSWER: &str = "turntf_p2p_answer";
type Remote = Arc<dyn Candidate + Send + Sync>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Signal {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: u8,
    pub id: String,
    pub ufrag: String,
    pub pwd: String,
    pub candidates: Vec<String>,
    pub cert: String,
}

pub(crate) struct RemoteSignal {
    pub id: String,
    pub ufrag: String,
    pub pwd: String,
    pub candidates: Vec<Remote>,
    pub cert: CertificateDer<'static>,
}

pub(crate) fn usable(ip: IpAddr, loopback: bool) -> bool {
    let ip = ip.to_canonical();
    !ip.is_unspecified()
        && !ip.is_multicast()
        && (loopback || !ip.is_loopback())
        && match ip {
            IpAddr::V4(ip) => !ip.is_link_local() && !ip.is_broadcast(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
        }
}

fn candidate(raw: &str, loopback: bool) -> Result<Remote, Error> {
    let parts: Vec<_> = raw.split(' ').collect();
    if !raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        || parts.contains(&"")
        || raw.starts_with("candidate:")
        || raw.len() > 512
        || parts.len() < 8
        || parts[1] != "1"
        || !parts[2].eq_ignore_ascii_case("udp")
        || parts[6] != "typ"
        || !matches!(parts[7], "host" | "srflx")
        || !parts[4].parse().is_ok_and(|ip| usable(ip, loopback))
    {
        return Err(Error::Signal);
    }
    if parts.get(8) == Some(&"raddr")
        && (parts.len() < 12
            || parts[10] != "rport"
            || !parts[9]
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_unspecified() || usable(ip, loopback))
            || !parts[11].parse::<u16>().is_ok_and(|port| port != 0))
    {
        return Err(Error::Signal);
    }
    let c = unmarshal_candidate(raw).map_err(|_| Error::Signal)?;
    if c.port() == 0 {
        return Err(Error::Signal);
    }
    Ok(Arc::new(c))
}

// 信令只允许一张自签 P-256 叶证书，不能把任意 DER 当作 TLS 信任锚。
fn validate_leaf(der: &[u8]) -> Result<(), Error> {
    let (rest, cert) = parse_x509_certificate(der).map_err(|_| Error::Identity)?;
    let key = &cert.public_key().algorithm;
    if !rest.is_empty()
        || cert.is_ca()
        || !cert.validity().is_valid()
        || cert.subject().as_raw() != cert.issuer().as_raw()
        || key.algorithm != OID_KEY_TYPE_EC_PUBLIC_KEY
        || key.parameters.as_ref().and_then(|p| p.as_oid().ok()) != Some(OID_EC_P256)
        || cert.signature_algorithm != cert.tbs_certificate.signature
        || cert.verify_signature(None).is_err()
    {
        return Err(Error::Identity);
    }
    Ok(())
}

impl RemoteSignal {
    pub fn parse(
        body: &[u8],
        sender: Peer,
        expected: Peer,
        answer_to: Option<&str>,
        loopback: bool,
    ) -> Result<Self, Error> {
        if expected.0 <= 0 || expected.1 <= 0 || sender != expected || body.len() > MAX_SIGNAL {
            return Err(Error::Signal);
        }
        // serde 的结构体默认也接受按字段顺序排列的 JSON 数组。
        if body.trim_ascii_start().first() != Some(&b'{') {
            return Err(Error::Signal);
        }
        let s: Signal = serde_json::from_slice(body).map_err(|_| Error::Signal)?;
        let expected_signal = match answer_to {
            Some(id) => s.kind == ANSWER && s.id == id,
            None => {
                s.kind == OFFER
                    && s.id.len() == 32
                    && s.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }
        };
        if !expected_signal
            || s.version != 1
            || !(4..=256).contains(&s.ufrag.len())
            || !(22..=256).contains(&s.pwd.len())
            || !s
                .ufrag
                .bytes()
                .chain(s.pwd.bytes())
                .all(|b| b.is_ascii_graphic() && b != b':')
            || !(1..=MAX_CANDIDATES).contains(&s.candidates.len())
        {
            return Err(Error::Signal);
        }
        let cert = STANDARD.decode(s.cert).map_err(|_| Error::Signal)?;
        if !(1..=4096).contains(&cert.len()) {
            return Err(Error::Signal);
        }
        validate_leaf(&cert)?;
        let candidates = s
            .candidates
            .iter()
            .map(|c| candidate(c, loopback))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            id: s.id,
            ufrag: s.ufrag,
            pwd: s.pwd,
            candidates,
            cert: cert.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_policy() {
        for ip in [
            "::",
            "0.0.0.0",
            "::1",
            "::ffff:127.0.0.1",
            "127.0.0.2",
            "224.1.2.3",
            "fe80::1",
            "169.254.1.1",
            "example.local",
        ] {
            assert!(candidate(&format!("1 1 udp 123 {ip} 31337 typ host"), false).is_err());
        }
        for bad in [
            "1 1 tcp 1 192.0.2.1 22 typ host",
            "1 2 udp 1 192.0.2.1 22 typ host",
            "1 1 udp 1 192.0.2.1 22 typ relay",
            "1 1 udp 1 192.0.2.1 0 typ host",
            "candidate:1 1 udp 1 192.0.2.1 22 typ host",
            "1 1 udp 1 192.0.2.1 22 typ srflx raddr 127.0.0.1 rport 22",
        ] {
            assert!(candidate(bad, false).is_err());
        }
        assert!(candidate("1 1 udp 1 2001:db8::1 5000 typ host", false).is_ok());
        assert!(candidate(
            "1 1 udp 1 192.0.2.1 5000 typ srflx raddr 10.0.0.1 rport 5000",
            false
        )
        .is_ok());
    }
}
