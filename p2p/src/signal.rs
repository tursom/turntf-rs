use std::{net::IpAddr, sync::Arc};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use webrtc_ice::candidate::{candidate_base::unmarshal_candidate, Candidate};

use crate::{Error, Peer};

pub(crate) const MAX_SIGNAL: usize = 16384;
pub(crate) const MAX_CANDIDATES: usize = 32;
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

pub(crate) struct Answer {
    pub ufrag: String,
    pub pwd: String,
    pub candidates: Vec<Remote>,
    pub cert: Vec<u8>,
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
    let parts: Vec<_> = raw.split_ascii_whitespace().collect();
    if !raw.is_ascii()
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
    let c = unmarshal_candidate(raw).map_err(|_| Error::Signal)?;
    if c.port() == 0 {
        return Err(Error::Signal);
    }
    Ok(Arc::new(c))
}

impl Answer {
    pub fn parse(
        body: &[u8],
        sender: Peer,
        expected: Peer,
        id: &str,
        loopback: bool,
    ) -> Result<Self, Error> {
        if sender != expected || body.len() > MAX_SIGNAL {
            return Err(Error::Signal);
        }
        let s: Signal = serde_json::from_slice(body).map_err(|_| Error::Signal)?;
        if s.kind != "turntf_p2p_answer"
            || s.version != 1
            || s.id != id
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
        let candidates = s
            .candidates
            .iter()
            .map(|c| candidate(c, loopback))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            ufrag: s.ufrag,
            pwd: s.pwd,
            candidates,
            cert,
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
