//! Where a flow's direct requests may land: only addresses of the class the
//! flow was recorded against, checked at connect time so the address that
//! was checked is the address that is used.

use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use std::str::FromStr;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// Which addresses a flow may send to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// Public addresses only.
    Public,
    /// Loopback and private addresses only, never link-local or a cloud
    /// metadata address: the flow was recorded against a local target.
    Local,
    /// Loopback addresses only: the flow was recorded against this machine.
    Loopback,
}

impl Reach {
    /// A start URL on `localhost` or `*.localhost` was recorded against this
    /// machine, one on a non-public IP literal against a local target;
    /// anything else is public.
    pub fn of_start(start_url: &str) -> Reach {
        let Some(url) = url::Url::parse(start_url).ok() else {
            return Reach::Public;
        };
        let local = match url.host() {
            Some(url::Host::Domain(d)) => {
                let d = d.trim_end_matches('.').to_ascii_lowercase();
                if d == "localhost" || d.ends_with(".localhost") {
                    return Reach::Loopback;
                }
                false
            }
            Some(url::Host::Ipv4(ip)) => is_non_public(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => is_non_public(IpAddr::V6(ip)),
            None => false,
        };
        if local {
            Reach::Local
        } else {
            Reach::Public
        }
    }

    /// The reach of a saved flow: the one its recording found, else the
    /// one its start URL names.
    pub fn of_flow(flow: &super::Flow) -> Reach {
        flow.reach
            .unwrap_or_else(|| Reach::of_start(&flow.start_url))
    }

    fn admits(self, ip: IpAddr, non_public: fn(IpAddr) -> bool) -> bool {
        match self {
            Reach::Public => !non_public(ip),
            Reach::Local => non_public(ip) && !is_link_local_or_metadata(ip),
            Reach::Loopback => is_loopback(ip),
        }
    }

    fn refusal(self, host: &str, ip: IpAddr) -> String {
        match self {
            Reach::Public => format!(
                "{host} resolved to a non-public address ({ip}); flow run does not send requests there"
            ),
            _ if is_link_local_or_metadata(ip) => format!(
                "{host} resolved to a link-local or cloud metadata address ({ip}); flow run never sends requests there"
            ),
            Reach::Local => format!(
                "{host} resolved to a public address ({ip}); a flow recorded against a local target runs only against local addresses"
            ),
            Reach::Loopback => format!(
                "{host} resolved to {ip}; a flow recorded against this machine runs only against loopback addresses"
            ),
        }
    }
}

/// Loopback, including IPv4 loopback carried in IPv6.
pub fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// Link-local addresses, where cloud instance metadata lives
/// (169.254.169.254), and the metadata addresses outside that range: AWS
/// IMDS over IPv6 (`fd00:ec2::254`) and Alibaba Cloud (`100.100.100.200`).
pub fn is_link_local_or_metadata(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_link_local() || v4 == Ipv4Addr::new(100, 100, 100, 200),
        IpAddr::V6(v6) => {
            (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

/// True for every address a public site has no business resolving to.
pub fn is_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => non_public_v4(v4),
        IpAddr::V6(v6) => non_public_v6(v6),
    }
}

fn non_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        // 0.0.0.0/8 "this network"
        || a == 0
        // 100.64.0.0/10 carrier-grade NAT
        || (a == 100 && (b & 0xc0) == 64)
        // 192.0.0.0/24 IETF protocol assignments
        || (a == 192 && b == 0 && c == 0)
        // documentation ranges
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        // 198.18.0.0/15 benchmarking
        || (a == 198 && (b & 0xfe) == 18)
        // 240.0.0.0/4 reserved
        || a >= 240
}

fn non_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let v4 = |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
    // IPv4 carried inside the address: mapped, SIIT, compatible (and `::`,
    // `::1`), NAT64, 6to4.
    let low_v4 = (s[..5] == [0; 5] && s[5] == 0xffff)
        || (s[..4] == [0; 4] && s[4] == 0xffff && s[5] == 0)
        || s[..6] == [0; 6]
        || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0];
    let embedded = if low_v4 {
        Some(v4(s[6], s[7]))
    } else if s[0] == 0x2002 {
        Some(v4(s[1], s[2]))
    } else {
        None
    };
    if let Some(v4) = embedded {
        return non_public_v4(v4);
    }
    ip.is_multicast()
        // fc00::/7 unique local
        || (s[0] & 0xfe00) == 0xfc00
        // fe80::/10 link-local, fec0::/10 site-local (deprecated)
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] & 0xffc0) == 0xfec0
        // 2001:db8::/32 documentation
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        // 64:ff9b:1::/48 local-use NAT64 (RFC 8215)
        || s[..3] == [0x64, 0xff9b, 1]
        // 100::/64 discard
        || (s[0] == 0x100 && s[1..4] == [0; 3])
}

pub fn is_non_public_ip(ip: IpAddr) -> bool {
    is_non_public(ip.to_canonical())
}

/// `host` when the browser reached it only at non-public addresses that the
/// name still resolves to now, on the URL's own port, and the name resolves
/// to nothing else. Through any proxy (launch flag, system setting, an
/// external Chrome) the browser records the proxy's address and port, so a
/// host reached through one is never local.
pub async fn recorded_local_host(host: &str, port: u16, recorded: &[SocketAddr]) -> RecordedReach {
    let looked = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::lookup_host((host, 0)),
    )
    .await;
    let resolved: Vec<IpAddr> = match looked {
        Ok(Ok(addrs)) => addrs.map(|a| a.ip()).collect(),
        _ => Vec::new(),
    };
    recorded_reach_of(host, port, recorded, &resolved)
}

/// What a save learns about a start host's reach.
#[derive(Debug, PartialEq)]
pub enum RecordedReach {
    /// Reached directly at the local addresses it resolves to: `Loopback`
    /// when every one is loopback, else `Local`.
    Local(Reach),
    /// Public, or local by name: the start URL decides.
    Unknown,
    /// The name resolves only to local addresses but the recording does not
    /// show a direct connection to them (a proxy, a cached page, or a
    /// link-local address): not recorded, and the save report says why.
    Unconfirmed(String),
}

/// Whether a start host is local by its name: `localhost` and `*.localhost`
/// reach only this machine, so a flow recorded against one runs against
/// loopback addresses whatever the recording shows.
pub fn is_local_by_name(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost")
}

pub fn recorded_reach_of(
    host: &str,
    port: u16,
    recorded: &[SocketAddr],
    resolved: &[IpAddr],
) -> RecordedReach {
    let local_by_name = is_local_by_name(host);
    let resolves_locally =
        !resolved.is_empty() && resolved.iter().all(|ip| is_non_public(ip.to_canonical()));
    if local_by_name || !resolves_locally {
        return RecordedReach::Unknown;
    }
    let mut names: Vec<String> = resolved.iter().map(|ip| ip.to_string()).collect();
    names.sort();
    names.dedup();
    let names = names.join(", ");
    let not_local = "so the flow is not marked local and a direct `flow run` refuses it";
    if let Some(ip) = resolved
        .iter()
        .map(|ip| ip.to_canonical())
        .find(|ip| is_link_local_or_metadata(*ip))
    {
        return RecordedReach::Unconfirmed(format!(
            "{host} resolves to {names}, and {ip} is a link-local or cloud metadata address, {not_local}"
        ));
    }
    if local_recording(recorded, port, resolved) {
        let all_loopback = recorded.iter().all(|a| is_loopback(a.ip()));
        return RecordedReach::Local(if all_loopback {
            Reach::Loopback
        } else {
            Reach::Local
        });
    }
    let mut seen: Vec<String> = recorded.iter().map(|a| a.to_string()).collect();
    seen.sort();
    seen.dedup();
    let reached = if seen.is_empty() {
        "the recording has no direct connection to it (a cached page records none)".to_string()
    } else {
        format!(
            "the browser reached it at {}, as through a proxy",
            seen.join(", ")
        )
    };
    RecordedReach::Unconfirmed(format!(
        "{host} resolves to {names} on port {port}, but {reached}, {not_local}; save it again with the browser connecting directly and the page loaded fresh"
    ))
}

/// Every recorded address is non-public, among `resolved` and on `port`, and
/// every resolved address is non-public.
pub fn local_recording(recorded: &[SocketAddr], port: u16, resolved: &[IpAddr]) -> bool {
    !recorded.is_empty()
        && !resolved.is_empty()
        && resolved.iter().all(|ip| is_non_public(*ip))
        && recorded.iter().all(|a| {
            let ip = a.ip().to_canonical();
            a.port() == port && is_non_public(ip) && resolved.contains(&ip)
        })
}

/// Proxy hostnames the resolver treats apart from targets.
#[derive(Debug, Default)]
pub struct ProxyNames {
    /// Proxies from the user's configuration: trusted, never filtered.
    pub trusted: Vec<String>,
    /// `http://` proxies named by a hostname, as (stand-in name, real
    /// name). The proxy URL carries the stand-in, so the real name is looked
    /// up only when a request goes through the proxy, and a target never
    /// shares the stand-in.
    pub stand_ins: Vec<(String, String)>,
}

/// The reqwest proxies for the environment, honoring `NO_PROXY` for which
/// targets use them, and the proxy hostnames the resolver handles apart.
pub fn client_proxies(
    env: impl Fn(&str) -> Option<String>,
    no_proxy: Option<reqwest::NoProxy>,
) -> Result<(Vec<reqwest::Proxy>, ProxyNames), String> {
    let mut proxies = Vec::new();
    let mut names = ProxyNames::default();
    let run = uuid::Uuid::new_v4().simple().to_string();
    for (i, p) in env_proxies(env)?.into_iter().enumerate() {
        let (url, kept) = stand_in_proxy(p.url, &format!("p{i}-{run}"));
        match kept {
            Some(ProxyName::Trusted(name)) => names.trusted.push(name),
            Some(ProxyName::StandIn(stand_in, real)) => names.stand_ins.push((stand_in, real)),
            None => {}
        }
        let proxy = if p.for_https {
            reqwest::Proxy::https(url.as_str())
        } else {
            reqwest::Proxy::http(url.as_str())
        }
        .map_err(|e| format!("invalid proxy {}: {}", url, e))?;
        proxies.push(proxy.no_proxy(no_proxy.clone()));
    }
    Ok((proxies, names))
}

/// A destination the resolver refused.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Refused {}

/// The refusal inside a request error, if the resolver caused it.
pub fn refusal_in(err: &(dyn Error + 'static)) -> Option<String> {
    let mut cur: Option<&(dyn Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(r) = e.downcast_ref::<Refused>() {
            return Some(r.0.clone());
        }
        cur = e.source();
    }
    None
}

/// The addresses a flow may use out of what a name resolved to.
pub fn admit(
    host: &str,
    addrs: Vec<SocketAddr>,
    reach: Reach,
    non_public: fn(IpAddr) -> bool,
) -> Result<Vec<SocketAddr>, Refused> {
    let first_refused = addrs
        .iter()
        .find(|a| !reach.admits(a.ip(), non_public))
        .map(|a| a.ip());
    let kept: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| reach.admits(a.ip(), non_public))
        .collect();
    match (kept.is_empty(), first_refused) {
        (true, Some(ip)) => Err(Refused(reach.refusal(host, ip))),
        (true, None) => Err(Refused(format!("{host} did not resolve to any address"))),
        _ => Ok(kept),
    }
}

/// Resolves with `inner` and hands reqwest only the admitted addresses, so
/// the connection goes to an address that was checked.
pub struct ReachResolver {
    pub inner: Arc<dyn Resolve>,
    pub reach: Reach,
    pub non_public: fn(IpAddr) -> bool,
    /// Proxy hosts from the user's configuration: trusted, never filtered.
    pub trusted: Vec<String>,
    /// See `ProxyNames::stand_ins`.
    pub stand_ins: Vec<(String, String)>,
    /// The flow has no recorded reach, so a refusal says how to record one.
    pub no_recorded_reach: bool,
}

impl ReachResolver {
    pub fn system(reach: Reach) -> ReachResolver {
        ReachResolver {
            inner: Arc::new(SystemResolver),
            reach,
            non_public: is_non_public,
            trusted: Vec::new(),
            stand_ins: Vec::new(),
            no_recorded_reach: false,
        }
    }
}

/// A proxy the environment configures, for http or https targets.
#[derive(Debug, PartialEq)]
pub struct EnvProxy {
    pub for_https: bool,
    pub url: url::Url,
}

/// The proxies `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` configure, as
/// reqwest reads them: `ALL_PROXY` covers a scheme with no proxy of its own.
pub fn env_proxies(env: impl Fn(&str) -> Option<String>) -> Result<Vec<EnvProxy>, String> {
    // httpoxy: a CGI request can set HTTP_PROXY, so none is read there.
    if env("REQUEST_METHOD").is_some() {
        return Ok(Vec::new());
    }
    // As hyper-util reads them: the first variable set wins, even if empty.
    let get = |name: &str| {
        [name.to_ascii_uppercase(), name.to_ascii_lowercase()]
            .iter()
            .find_map(|k| env(k))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let all = get("ALL_PROXY");
    let mut out = Vec::new();
    for (for_https, own) in [(false, get("HTTP_PROXY")), (true, get("HTTPS_PROXY"))] {
        let Some(raw) = own.or_else(|| all.clone()) else {
            continue;
        };
        let full = if raw.contains("://") {
            raw.clone()
        } else {
            format!("http://{raw}")
        };
        let url = url::Url::parse(&full).map_err(|e| format!("invalid proxy '{raw}': {e}"))?;
        out.push(EnvProxy { for_https, url });
    }
    Ok(out)
}

/// How the resolver treats a proxy's hostname.
#[derive(Debug, PartialEq)]
pub enum ProxyName {
    /// An `https://` proxy keeps its name for TLS: trusted, never filtered.
    Trusted(String),
    /// (stand-in, real name) of an `http://` proxy.
    StandIn(String, String),
}

/// An `http://` proxy named by a hostname gets a stand-in name, unique to
/// the run under `.invalid`, that the resolver maps back to the real name
/// without the filter, so no exception exists that a target could share,
/// and the name is looked up only when a request uses the proxy. Proxies
/// given by address are returned unchanged.
pub fn stand_in_proxy(mut url: url::Url, tag: &str) -> (url::Url, Option<ProxyName>) {
    let Some(url::Host::Domain(name)) = url.host().map(|h| h.to_owned()) else {
        return (url, None);
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if url.scheme() != "http" {
        return (url, Some(ProxyName::Trusted(name)));
    }
    let stand_in = format!("{tag}.proxy.invalid");
    if url.set_host(Some(&stand_in)).is_err() {
        return (url, None);
    }
    (url, Some(ProxyName::StandIn(stand_in, name)))
}

impl Resolve for ReachResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let (reach, non_public) = (self.reach, self.non_public);
        let trusted = self
            .trusted
            .iter()
            .any(|t| t.eq_ignore_ascii_case(host.trim_end_matches('.')));
        if let Some((_, real)) = self
            .stand_ins
            .iter()
            .find(|(s, _)| s.eq_ignore_ascii_case(host.trim_end_matches('.')))
        {
            let real = real.clone();
            let inner = Name::from_str(&real).map(|n| self.inner.resolve(n));
            return Box::pin(async move {
                let could_not = |e: &dyn std::fmt::Display| {
                    Box::new(Refused(format!("could not resolve proxy {real}: {e}")))
                        as Box<dyn Error + Send + Sync>
                };
                let addrs: Vec<SocketAddr> = match inner {
                    Ok(inner) => inner.await.map_err(|e| could_not(&e))?.collect(),
                    Err(e) => return Err(could_not(&e)),
                };
                if addrs.is_empty() {
                    return Err(could_not(&"no addresses"));
                }
                Ok(Box::new(addrs.into_iter()) as Addrs)
            });
        }
        let hint = self.no_recorded_reach && reach == Reach::Public;
        let inner = self.inner.resolve(name);
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = inner.await?.collect();
            if trusted {
                return Ok(Box::new(addrs.into_iter()) as Addrs);
            }
            let kept = admit(&host, addrs, reach, non_public).map_err(|r| match hint {
                true => Refused(format!("{}; {}", r.0, RESAVE_FOR_LOCAL)),
                false => r,
            })?;
            Ok(Box::new(kept.into_iter()) as Addrs)
        })
    }
}

/// Added to a refusal when a flow without a recorded `reach` hits a local
/// address: the file may predate the field.
pub const RESAVE_FOR_LOCAL: &str = "if this flow was recorded against a local host, record it again with `flow save`, with the browser connecting directly rather than through a proxy, so the file gets `\"reach\": \"local\"`";

struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            Ok(Box::new(addrs.collect::<Vec<_>>().into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests;
