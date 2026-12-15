//! Model destinations. A numeric socket address pins the peer without DNS or proxy resolution.
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub(crate) address: SocketAddr,
    pub(crate) prefix: String,
}

impl Endpoint {
    pub fn parse(base: &str) -> io::Result<Self> {
        let bad_url = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an HTTP model URL on loopback or a literal private LAN address, e.g. http://127.0.0.1:8080/v1",
            )
        };
        let raw = base.strip_prefix("http://").ok_or_else(bad_url)?;
        let (host, path) = raw.split_once('/').unwrap_or((raw, ""));
        let address = if host == "localhost" || host.starts_with("localhost:") {
            let port = match host.strip_prefix("localhost:") {
                Some(port) => port.parse().map_err(|_| bad_url())?,
                None => 80,
            };
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
        } else {
            host.parse::<SocketAddr>()
                .or_else(|_| {
                    host.strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(host)
                        .parse::<IpAddr>()
                        .map(|ip| SocketAddr::new(ip, 80))
                })
                .map_err(|_| bad_url())?
        };
        let local = match address.ip() {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        };
        if !local
            || address.port() == 0
            || !path
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/._~-".contains(&c))
            || path.split('/').any(|part| matches!(part, "." | ".."))
        {
            return Err(bad_url());
        }
        Ok(Self {
            address,
            prefix: path.trim_end_matches('/').to_owned(),
        })
    }

    pub fn url(&self) -> String {
        if self.prefix.is_empty() {
            format!("http://{}", self.address)
        } else {
            format!("http://{}/{}", self.address, self.prefix)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_localhost_without_a_resolver() {
        assert_eq!(
            Endpoint::parse("http://localhost:8080/v1/").unwrap().url(),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            Endpoint::parse("http://[::1]/v1").unwrap().url(),
            "http://[::1]:80/v1"
        );
    }

    #[test]
    fn accepts_local_model_servers_on_private_networks() {
        for url in [
            "http://10.123.45.67:8080/v1",
            "http://172.20.30.40:80",
            "http://192.168.123.45:8080",
            "http://[fd00:abcd::123]:8080/v1",
        ] {
            assert!(Endpoint::parse(url).is_ok());
        }
    }

    #[test]
    fn rejects_other_authorities_and_request_syntax() {
        for input in [
            "https://127.0.0.1",
            "http://example.com/v1",
            "http://127.0.0.1@other",
            "http://0.0.0.0",
            "http://8.8.8.8:8000",
            "http://172.32.0.1",
            "http://[2001:db8::1]",
            "http://[::]",
            "http://localhost:0",
            "http://localhost/../v1",
            "http://localhost/%0a",
            "http://localhost/v1?x",
            "http://localhost/v1\r\nx",
        ] {
            assert!(Endpoint::parse(input).is_err(), "{input:?}");
        }
    }
}
