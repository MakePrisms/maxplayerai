//! How a community's address is reached. An operator may add one on their own network. An invite
//! comes from a stranger, so it must never make the seller connect to a machine only it can see:
//! the name is looked up once and the connection goes to exactly the addresses that were checked.
use super::{Address, Result, identity};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::net::TcpStream;

const PRIVATE: &str = "an invite cannot lead to a private network address; if this is your own \
                       community, add it with seller buzz add";
const PROXY: &str = "the seller's proxy hides where an invite leads; if you trust this community, \
                     add it with seller buzz add";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reach {
    /// Added by the operator, or hosted by Buzz: like any other relay.
    Any,
    /// Known only from an invite: public addresses, dialled directly.
    Public,
}

impl Reach {
    pub(super) async fn client(self, at: &Address) -> Result<reqwest::Client> {
        let builder = identity::builder();
        match self {
            Self::Any => builder,
            Self::Public => builder
                .no_proxy()
                .resolve_to_addrs(at.host(), &public_addrs(at).await?),
        }
        .build()
        .map_err(|_| "could not prepare the connection")
    }

    /// The connection to use, or None for the ordinary one.
    pub(super) async fn dial(self, at: &Address) -> Result<Option<TcpStream>> {
        match self {
            Self::Any => Ok(None),
            Self::Public => TcpStream::connect(&public_addrs(at).await?[..])
                .await
                .map(Some)
                .map_err(|_| "relay connection failed"),
        }
    }
}

async fn public_addrs(at: &Address) -> Result<Vec<SocketAddr>> {
    if crate::relay_transport::proxied(&at.url()) {
        return Err(PROXY);
    }
    let found = tokio::net::lookup_host((at.host(), 443))
        .await
        .map_err(|_| "this community's address does not exist")?;
    only_public(found)
}

fn only_public(found: impl Iterator<Item = SocketAddr>) -> Result<Vec<SocketAddr>> {
    let public: Vec<_> = found.filter(|a| is_public(a.ip())).collect();
    if public.is_empty() {
        return Err(PRIVATE);
    }
    Ok(public)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => public_v4(ip),
            None => public_v6(ip),
        },
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        // Carrier-grade NAT, which private overlay networks such as Tailscale also use.
        || a == 100 && b & 0xc0 == 64
        || (a, b, c) == (192, 0, 0)
        || (a, b, c) == (192, 88, 99)
        || a == 198 && b & 0xfe == 18
        // Multicast, reserved and broadcast.
        || a >= 224)
}

/// Only global unicast, without the parts that are reserved or carry an IPv4 address inside.
fn public_v6(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    a & 0xe000 == 0x2000
        && !(a == 0x2001 && (b < 0x200 || b == 0xdb8) || a == 0x2002 || a == 0x3fff && b < 0x1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_everyone_can_reach_are_public() {
        for ok in [
            "1.1.1.1",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "198.20.0.1",
            "223.255.255.1",
            "2606:4700::1111",
            "2001:4860::8888",
            "::ffff:1.1.1.1",
        ] {
            assert!(is_public(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.17.0.1",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.19.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:1",
            "2001::1",
            "2001:db8::1",
            "2002:a00:1::1",
            "fc00::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn a_name_with_both_kinds_uses_only_the_public_ones() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        let (inside, outside) = (at("10.0.0.1:443"), at("1.1.1.1:443"));
        assert_eq!(
            only_public([inside, outside].into_iter()),
            Ok(vec![outside])
        );
        assert_eq!(only_public([inside].into_iter()), Err(PRIVATE));
        assert_eq!(only_public([].into_iter()), Err(PRIVATE));
    }
}
