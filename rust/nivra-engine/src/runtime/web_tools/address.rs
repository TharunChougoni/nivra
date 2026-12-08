//! Public-target policy for the web tools.
//!
//! `web_fetch` reads untrusted public pages, so a URL is admitted only when
//! its scheme, authority and every address it resolves to are public. The
//! HTTP agent receives the checked addresses directly ([`Pinned`]) and never
//! asks DNS again, so a hostname cannot re-resolve to a private address
//! between the check and the connect.
//!
//! Every refusal is a snake_case code that names the reason and never repeats
//! the URL or its query string.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use serde_json::json;
use ureq::{
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{ResolvedSocketAddrs, Resolver},
        transport::NextTimeout,
    },
};

use super::{MAX_URL_BYTES, transcript};

/// A shape-checked absolute HTTPS target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// Request URL rebuilt from the checked parts.
    pub(crate) url: String,
    /// Host name or IP literal without brackets, lower case, no trailing dot.
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Target {
    fn authority(&self) -> String {
        with_brackets(&self.host)
    }
}

/// The authority to write in a URL. `check_url` admits only the default HTTPS
/// port, so a port is never written back into a canonical URL.
fn with_brackets(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// Refuse a URL that is not an absolute public HTTPS target.
///
/// Shape only: a host name is resolved and checked by [`resolve_verified`],
/// which is the resolution the connection then uses.
pub(crate) fn check_url(url: &str) -> std::result::Result<Target, &'static str> {
    if url.is_empty()
        || url.len() > MAX_URL_BYTES
        || url.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
        || url.contains('\\')
        || transcript::redact(&json!(url)).as_str() != Some(url)
    {
        return Err("web_fetch_url_invalid");
    }
    // A fragment is never sent to the server, and `https://host#@other/`
    // reads as a different authority in a parser that keeps it. Refuse it
    // instead of guessing which parser the reader used.
    if url.contains('#') {
        return Err("web_fetch_fragment_refused");
    }
    let Some(separator) = url.find("://") else {
        return Err("web_fetch_scheme_unsupported");
    };
    if !url[..separator].eq_ignore_ascii_case("https") {
        return Err("web_fetch_scheme_unsupported");
    }
    let rest = &url[separator + 3..];
    let (authority, path) = match rest.find(['/', '?']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err("web_fetch_credentials_refused");
    }
    if authority.is_empty() {
        return Err("web_fetch_host_invalid");
    }
    let (host, port) = split_authority(authority)?;
    if port != 443 {
        return Err("web_fetch_port_refused");
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = host.parse::<IpAddr>() {
        if let Some(code) = refusal(ip) {
            return Err(code);
        }
    } else if local_name(&host) {
        return Err("web_fetch_private_address");
    } else if !host_name(&host) {
        return Err("web_fetch_host_invalid");
    }
    let path = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_owned()
    };
    Ok(Target {
        url: format!("https://{}{path}", with_brackets(&host)),
        host,
        port,
    })
}

/// Split an authority into its host and port. IPv6 literals carry brackets.
fn split_authority(authority: &str) -> std::result::Result<(String, u16), &'static str> {
    if let Some(inner) = authority.strip_prefix('[') {
        let Some(end) = inner.find(']') else {
            return Err("web_fetch_host_invalid");
        };
        let host = &inner[..end];
        let after = &inner[end + 1..];
        let port = if after.is_empty() {
            443
        } else {
            let digits = after.strip_prefix(':').ok_or("web_fetch_host_invalid")?;
            digits.parse().map_err(|_| "web_fetch_host_invalid")?
        };
        return Ok((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        // More than one colon without brackets is not a host and port pair.
        Some((host, port)) if !host.contains(':') => {
            let port = port.parse().map_err(|_| "web_fetch_host_invalid")?;
            Ok((host.to_owned(), port))
        }
        _ if authority.contains(':') => Err("web_fetch_host_invalid"),
        _ => Ok((authority.to_owned(), 443)),
    }
}

/// Names that never leave the host: they are private whatever they resolve to.
fn local_name(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
}

/// A syntactically valid DNS name.
fn host_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.is_ascii()
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

/// Why an address is not a public internet address, if it is not.
pub(crate) fn refusal(ip: IpAddr) -> Option<&'static str> {
    if metadata(ip) {
        return Some("web_fetch_metadata_address");
    }
    let private = match ip {
        IpAddr::V4(ip) => private_v4(ip),
        IpAddr::V6(ip) => private_v6(ip),
    };
    private.then_some("web_fetch_private_address")
}

/// Instance-metadata endpoints. Refused by name so the record shows that a
/// model tried to read instance credentials.
fn metadata(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => matches!(
            ip.octets(),
            [169, 254, 169, 254]
                | [169, 254, 169, 253]
                | [169, 254, 170, 2]
                | [100, 100, 100, 200]
                | [192, 0, 0, 192]
                | [168, 63, 129, 16]
        ),
        // AWS instance metadata over IPv6.
        IpAddr::V6(ip) => ip == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
    }
}

fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0 // "this network", including 0.0.0.0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b)) // carrier-grade NAT
        || (a == 169 && b == 254) // link local
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // TEST-NET-1
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || (a == 198 && b == 51 && c == 100) // TEST-NET-2
        || (a == 203 && b == 0 && c == 113) // TEST-NET-3
        || a >= 224 // multicast, reserved and broadcast
}

fn private_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = embedded_v4(ip) {
        return private_v4(mapped);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segments[0] & 0xffc0) == 0xfe80 // link local
        || (segments[0] & 0xffc0) == 0xfec0 // deprecated site local
        || (segments[0] & 0xfe00) == 0xfc00 // unique local
        || (segments[0] == 0x2001 && segments[1] == 0x0db8) // documentation
        || (segments[0] == 0x0100 && segments[1..4].iter().all(|segment| *segment == 0))
}

/// The IPv4 address an IPv6 form carries or embeds, when it carries one.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();
    let tail = || {
        Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        )
    };
    if segments[..5].iter().all(|segment| *segment == 0)
        && (segments[5] == 0 || segments[5] == 0xffff)
    {
        // IPv4-compatible and IPv4-mapped forms.
        return Some(tail());
    }
    if segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2..6].iter().all(|segment| *segment == 0)
    {
        // NAT64 well-known prefix.
        return Some(tail());
    }
    if segments[0] == 0x2002 {
        // 6to4 carries the IPv4 address in its second and third segment.
        return Some(Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            segments[1] as u8,
            (segments[2] >> 8) as u8,
            segments[2] as u8,
        ));
    }
    None
}

/// Resolve a checked target and refuse it unless every resolved address is
/// public. The returned addresses are the ones the caller must connect to.
///
/// `resolve` is the only DNS call: production passes the system resolver and
/// tests pass a table, so no test opens a socket.
pub(crate) fn resolve_verified(
    target: &Target,
    resolve: impl FnOnce(&str, u16) -> io::Result<Vec<SocketAddr>>,
) -> std::result::Result<Vec<SocketAddr>, &'static str> {
    if let Ok(ip) = target.host.parse::<IpAddr>() {
        if let Some(code) = refusal(ip) {
            return Err(code);
        }
        return Ok(vec![SocketAddr::new(ip, target.port)]);
    }
    let addrs = resolve(&target.host, target.port).map_err(|_| "web_fetch_dns_failed")?;
    if addrs.is_empty() {
        return Err("web_fetch_dns_failed");
    }
    if let Some(code) = addrs.iter().find_map(|addr| refusal(addr.ip())) {
        return Err(code);
    }
    Ok(addrs)
}

/// Join a redirect `Location` onto the URL that carried it.
///
/// A fragment travels after the authority, is never sent to the server and is
/// dropped here, so it can neither hide a different authority nor break an
/// ordinary redirect that names a section.
pub(crate) fn redirect_url(
    current: &Target,
    location: &str,
) -> std::result::Result<String, &'static str> {
    let location = location.split('#').next().unwrap_or_default().trim();
    if location.is_empty() {
        return Err("web_fetch_redirect_missing_location");
    }
    if location.starts_with('/') && !location.starts_with("//") {
        return Ok(format!("https://{}{location}", current.authority()));
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("https://{rest}"));
    }
    if location.contains("://") {
        return Ok(location.to_owned());
    }
    Err("web_fetch_redirect_refused")
}

/// Whether a failure code is a refusal of the target rather than of the
/// transport, so a redirect hop can report itself as a redirect refusal.
pub(crate) fn target_refused(code: &str) -> bool {
    matches!(
        code,
        "web_fetch_url_invalid"
            | "web_fetch_scheme_unsupported"
            | "web_fetch_credentials_refused"
            | "web_fetch_fragment_refused"
            | "web_fetch_host_invalid"
            | "web_fetch_port_refused"
            | "web_fetch_private_address"
            | "web_fetch_metadata_address"
            | "web_fetch_dns_failed"
    )
}

/// The checked addresses of one target, handed to the HTTP agent so it
/// connects to exactly those addresses and never re-resolves the host.
#[derive(Debug)]
pub(crate) struct Pinned {
    host: String,
    addrs: ResolvedSocketAddrs,
}

impl Pinned {
    pub(crate) fn new(host: &str, addrs: &[SocketAddr]) -> Self {
        let mut pinned = ResolvedSocketAddrs::from_fn(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        for addr in addrs {
            if pinned.try_push(*addr).is_err() {
                break;
            }
        }
        Self {
            host: host.to_owned(),
            addrs: pinned,
        }
    }
}

impl Resolver for Pinned {
    fn resolve(
        &self,
        uri: &Uri,
        _config: &Config,
        _timeout: NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().map(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        });
        if host.as_deref() != Some(self.host.as_str()) {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(self.addrs.clone())
    }
}
