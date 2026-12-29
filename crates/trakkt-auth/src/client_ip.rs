// SPDX-License-Identifier: AGPL-3.0-or-later

//! Resolve the visitor's address from the configured client IP header.

use std::net::IpAddr;

use axum::http::{HeaderMap, HeaderName};
use trakkt_core::Config;

/// Returned when no address can be determined.
pub const UNKNOWN_CLIENT_IP: &str = "unknown";

/// Resolve the visitor's address for sign-in limits and session records.
///
/// When `config.client_ip_header` is unset this matches the web sign-in
/// behaviour: `X-Real-IP`, then the first entry in `X-Forwarded-For`, trimmed
/// and returned without canonicalising, otherwise "unknown". The connection
/// address is not consulted in that mode.
///
/// When a header is configured only that header is read. It must appear once
/// and its whole trimmed value must parse as one IP address. If it is missing
/// or invalid, `connection_ip` is used when available, otherwise "unknown".
/// Addresses in this mode are canonicalised, so an IPv4-mapped IPv6 address
/// is returned in IPv4 form. No other header is ever consulted.
pub fn resolve_client_ip(
    headers: &HeaderMap,
    config: &Config,
    connection_ip: Option<IpAddr>,
) -> String {
    if let Some(header) = &config.client_ip_header {
        let from_header = configured_header_value(headers, header).and_then(parse_ip);
        let address = from_header.or(connection_ip).map(|ip| ip.to_canonical());
        return address
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| UNKNOWN_CLIENT_IP.to_owned());
    }

    if let Some(value) = headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
    {
        let ip = value.trim();
        if !ip.is_empty() && ip.parse::<IpAddr>().is_ok() {
            return ip.to_owned();
        }
    }

    if let Some(value) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        && let Some(first) = value.split(',').next()
    {
        let ip = first.trim();
        if !ip.is_empty() && ip.parse::<IpAddr>().is_ok() {
            return ip.to_owned();
        }
    }

    UNKNOWN_CLIENT_IP.to_owned()
}

/// A configured header is valid only when it appears exactly once.
fn configured_header_value<'a>(headers: &'a HeaderMap, header: &HeaderName) -> Option<&'a str> {
    let mut values = headers.get_all(header).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

fn parse_ip(value: &str) -> Option<IpAddr> {
    value.trim().parse::<IpAddr>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
                HeaderValue::from_str(value).expect("test header value"),
            );
        }
        headers
    }

    fn config_with_header(header: Option<&str>) -> Config {
        let mut config = Config::test_config();
        config.client_ip_header = header.map(|name| {
            HeaderName::from_bytes(name.as_bytes()).expect("test configured header name")
        });
        config
    }

    #[test]
    fn unset_prefers_real_ip_over_forwarded_for() {
        let h = headers(&[
            ("x-forwarded-for", "198.51.100.1, 203.0.113.2"),
            ("x-real-ip", " 203.0.113.10 "),
        ]);
        assert_eq!(
            resolve_client_ip(
                &h,
                &config_with_header(None),
                Some("192.0.2.1".parse().expect("ip"))
            ),
            "203.0.113.10"
        );
    }

    #[test]
    fn unset_returns_trimmed_input_text_without_canonicalising() {
        let h = headers(&[("x-real-ip", " 2001:0db8:0000::1 ")]);
        assert_eq!(
            resolve_client_ip(&h, &config_with_header(None), None),
            "2001:0db8:0000::1"
        );
    }

    #[test]
    fn unset_falls_back_to_first_forwarded_for_entry() {
        let h = headers(&[("x-forwarded-for", " 203.0.113.20 , 198.51.100.2")]);
        assert_eq!(
            resolve_client_ip(&h, &config_with_header(None), None),
            "203.0.113.20"
        );
    }

    #[test]
    fn unset_rejects_invalid_headers_and_does_not_use_connection() {
        let h = headers(&[
            ("x-real-ip", "not-an-ip"),
            ("x-forwarded-for", "also not an ip, 203.0.113.20"),
        ]);
        assert_eq!(
            resolve_client_ip(
                &h,
                &config_with_header(None),
                Some("192.0.2.1".parse().expect("ip"))
            ),
            UNKNOWN_CLIENT_IP
        );
    }

    #[test]
    fn unset_uses_first_occurrence_of_repeated_header() {
        let h = headers(&[("x-real-ip", "203.0.113.1"), ("x-real-ip", "198.51.100.1")]);
        assert_eq!(
            resolve_client_ip(&h, &config_with_header(None), None),
            "203.0.113.1"
        );
    }

    #[test]
    fn configured_reads_only_the_named_header_and_ignores_others() {
        let h = headers(&[
            ("x-real-ip", "198.51.100.1"),
            ("x-forwarded-for", "198.51.100.2"),
            ("cf-connecting-ip", "203.0.113.30"),
        ]);
        assert_eq!(
            resolve_client_ip(
                &h,
                &config_with_header(Some("CF-Connecting-IP")),
                Some("192.0.2.1".parse().expect("ip"))
            ),
            "203.0.113.30"
        );
    }

    #[test]
    fn configured_missing_or_invalid_uses_connection_then_unknown() {
        let h = headers(&[
            ("x-real-ip", "198.51.100.1"),
            ("x-forwarded-for", "198.51.100.2"),
            ("cf-connecting-ip", "invalid"),
        ]);
        let config = config_with_header(Some("CF-Connecting-IP"));
        assert_eq!(
            resolve_client_ip(&h, &config, Some("192.0.2.7".parse().expect("ip"))),
            "192.0.2.7"
        );
        assert_eq!(resolve_client_ip(&h, &config, None), UNKNOWN_CLIENT_IP);
    }

    #[test]
    fn configured_rejects_comma_separated_list() {
        let h = headers(&[("cf-connecting-ip", "203.0.113.30, 198.51.100.1")]);
        assert_eq!(
            resolve_client_ip(
                &h,
                &config_with_header(Some("CF-Connecting-IP")),
                Some("192.0.2.7".parse().expect("ip"))
            ),
            "192.0.2.7"
        );
    }

    #[test]
    fn configured_rejects_repeated_header() {
        let h = headers(&[
            ("cf-connecting-ip", "203.0.113.30"),
            ("cf-connecting-ip", "203.0.113.31"),
        ]);
        let config = config_with_header(Some("CF-Connecting-IP"));
        assert_eq!(
            resolve_client_ip(&h, &config, Some("192.0.2.7".parse().expect("ip"))),
            "192.0.2.7"
        );
        assert_eq!(resolve_client_ip(&h, &config, None), UNKNOWN_CLIENT_IP);
    }

    #[test]
    fn configured_canonicalises_ipv4_and_ipv6_and_mapped_connection() {
        let config = config_with_header(Some("CF-Connecting-IP"));
        assert_eq!(
            resolve_client_ip(
                &headers(&[("cf-connecting-ip", " 203.0.113.40 ")]),
                &config,
                None
            ),
            "203.0.113.40"
        );
        assert_eq!(
            resolve_client_ip(
                &headers(&[("cf-connecting-ip", "2001:0db8:0000::0001")]),
                &config,
                None
            ),
            "2001:db8::1"
        );
        assert_eq!(
            resolve_client_ip(
                &headers(&[]),
                &config,
                Some("::ffff:192.0.2.7".parse().expect("mapped IPv6 address"))
            ),
            "192.0.2.7"
        );
    }

    #[test]
    fn configured_canonicalises_mapped_ipv6_from_header() {
        let h = headers(&[("cf-connecting-ip", "::ffff:192.0.2.8")]);
        assert_eq!(
            resolve_client_ip(&h, &config_with_header(Some("CF-Connecting-IP")), None),
            "192.0.2.8"
        );
    }
}
