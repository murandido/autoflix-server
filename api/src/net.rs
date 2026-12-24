//! Impede que um link importado alcance a rede interna da VPS (SSRF).
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::{sync::Arc, time::Duration};
use url::{Host, Url};

const NOT_HTTP: &str = "só links http e https são aceitos";
const NO_HOST: &str = "link sem servidor";
const INTERNAL: &str = "o link aponta para um endereço interno";
const NOT_PUBLIC: &str = "o servidor do link não existe ou não tem endereço público";
const TOO_MANY_REDIRECTS: &str = "o link redireciona vezes demais";
/// Recusas desta camada, que chegam embrulhadas num erro de rede.
pub const REFUSALS: [&str; 5] = [NOT_HTTP, NO_HOST, INTERNAL, NOT_PUBLIC, TOO_MANY_REDIRECTS];

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public_v4(v4),
            None => is_public_v6(v6),
        },
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Só o espaço global, sem os túneis que embutem um IPv4 (Teredo e 6to4) nem documentação.
    (s[0] & 0xe000) == 0x2000
        && s[0] != 0x2002
        && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
}

pub fn check_url(url: &Url, allow_private: bool) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(NOT_HTTP.into());
    }
    // Um IP escrito no link não passa pelo resolvedor de DNS, então é conferido aqui.
    let ip = match url.host() {
        Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        Some(Host::Domain(_)) => None,
        None => return Err(NO_HOST.into()),
    };
    match ip {
        Some(ip) if !allow_private && !is_public(ip) => {
            Err(INTERNAL.into())
        }
        _ => Ok(()),
    }
}

struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let addrs: Vec<SocketAddr> = found.filter(|a| is_public(a.ip())).collect();
            if addrs.is_empty() {
                return Err(NOT_PUBLIC.into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

pub fn download_client(allow_private: bool) -> reqwest::Result<reqwest::Client> {
    let redirects = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > 5 {
            return attempt.error(TOO_MANY_REDIRECTS);
        }
        match check_url(attempt.url(), allow_private) {
            Ok(()) => attempt.follow(),
            Err(e) => attempt.error(e),
        }
    });
    let mut client = reqwest::Client::builder()
        .redirect(redirects)
        .no_proxy()
        .user_agent("autoflix")
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60));
    if !allow_private {
        client = client.dns_resolver(Arc::new(PublicOnly));
    }
    client.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        for ip in [
            "127.0.0.1", "10.0.0.5", "172.17.0.1", "192.168.1.1", "169.254.169.254", "100.100.1.1",
            "0.0.0.0", "255.255.255.255", "::1", "::", "fe80::1", "fd00::1", "::ffff:127.0.0.1",
            "64:ff9b::7f00:1", "2002:7f00:1::", "2001:db8::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} deveria ser recusado");
        }
        for ip in ["1.1.1.1", "172.32.0.1", "100.128.0.1", "2606:4700::1111"] {
            assert!(is_public(ip.parse().unwrap()), "{ip} deveria passar");
        }
    }

    #[test]
    fn odd_spellings_of_loopback_are_refused() {
        for u in ["http://127.1/", "http://2130706433/", "http://0x7f.0.0.1/", "http://[::1]/", "file:///etc/passwd", "ftp://a.com/x"] {
            assert!(check_url(&Url::parse(u).unwrap(), false).is_err(), "{u}");
        }
        assert!(check_url(&Url::parse("https://example.com/a.mkv").unwrap(), false).is_ok());
    }

    #[tokio::test]
    async fn names_that_resolve_to_this_machine_are_refused() {
        let err = download_client(false).unwrap().get("http://localhost:9/").send().await.unwrap_err();
        assert!(format!("{err:?}").contains("endereço público"), "{err:?}");
    }
}
