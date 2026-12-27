//! How the program connects to a model or embedding endpoint.
//!
//! A URL with the host `localhost` or a loopback address is **not** automatically local to the network stack: a system proxy
//! (`HTTP_PROXY`, `ALL_PROXY`) would carry the request, text and all, to whatever the proxy is; and a redirect would resend it to
//! another address. So for loopback endpoints no proxy is used and the name `localhost` is pinned to 127.0.0.1, and for every
//! endpoint redirects are refused (these APIs do not redirect; one that does is misconfigured or hostile).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use url::{Host, Url};

/// True only for `localhost`, an IPv4 address in 127.0.0.0/8, or `::1`.
pub fn is_loopback_url(url: &str) -> bool {
    match Url::parse(url).ok().and_then(|u| u.host().map(|h| h.to_owned())) {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Apply the connection rules above to an async client builder.
pub fn harden(builder: reqwest::ClientBuilder, base_url: &str) -> reqwest::ClientBuilder {
    let builder = builder.redirect(reqwest::redirect::Policy::none());
    if is_loopback_url(base_url) {
        builder.no_proxy().resolve("localhost", SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
    } else {
        builder
    }
}

#[cfg(test)]
mod tests {
    use super::is_loopback_url;

    #[test]
    fn only_real_loopback_addresses_count() {
        for yes in [
            "http://localhost:11434/v1",
            "http://LOCALHOST/v1",
            "http://127.0.0.1:8080",
            "http://127.5.5.5/",
            "http://[::1]:9/x",
        ] {
            assert!(is_loopback_url(yes), "{yes}");
        }
        for no in [
            "https://api.openai.com/v1",
            "http://localhost.evil.test/v1",
            "http://127.0.0.1.evil.test/",
            "http://192.168.1.5:8080",
            "http://0.0.0.0:8080",
            "http://evil.localhost/",
            "not a url",
            "",
        ] {
            assert!(!is_loopback_url(no), "{no}");
        }
    }
}
