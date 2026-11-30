//! Outbound network safety checks (SSRF protection) for webhook receivers,
//! native integrations, and carrier label URLs. Always rejects cloud metadata,
//! link-local, multicast, broadcast, and unspecified addresses; rejects private
//! RFC1918 / ULA addresses unless `WMS_ALLOW_PRIVATE_NETWORK=true`.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn allow_private() -> bool {
    std::env::var("WMS_ALLOW_PRIVATE_NETWORK")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

fn is_always_blocked_v4(ip: Ipv4Addr) -> bool {
    ip.is_link_local() // 169.254.0.0/16 (includes AWS/GCP/Azure metadata 169.254.169.254)
        || ip.is_unspecified() // 0.0.0.0
        || ip.is_broadcast() // 255.255.255.255
        || ip.is_multicast() // 224.0.0.0/4
        || ip.octets()[0] == 0 // 0.0.0.0/8
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private() // 10/8, 172.16/12, 192.168/16
        || (a == 100 && (64..=127).contains(&b)) // RFC 6598 CGNAT 100.64/10
}

fn is_always_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_always_blocked_v4(v4);
    }
    let segments = ip.segments();
    ip.is_unspecified() || ip.is_multicast() || (segments[0] & 0xffc0) == 0xfe80
    // fe80::/10 link-local
}

fn is_private_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_v4(v4);
    }
    (ip.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
}

pub fn check_ip(ip: IpAddr, allow_loopback: bool, allow_private_net: bool) -> Result<(), String> {
    match ip {
        IpAddr::V4(v4) => {
            if is_always_blocked_v4(v4) {
                return Err(format!("Blocked non-routable or metadata IP address: {v4}"));
            }
            if v4.is_loopback() && !allow_loopback && !allow_private_net {
                return Err(format!("Loopback target is not permitted: {v4}"));
            }
            if is_private_v4(v4) && !allow_private_net {
                return Err(format!(
                    "Private network address {v4} requires WMS_ALLOW_PRIVATE_NETWORK=true"
                ));
            }
        }
        IpAddr::V6(v6) => {
            if is_always_blocked_v6(v6) {
                return Err(format!("Blocked non-routable or metadata IP address: {v6}"));
            }
            let is_v4_loopback = v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback());
            if (v6.is_loopback() || is_v4_loopback) && !allow_loopback && !allow_private_net {
                return Err(format!("Loopback target is not permitted: {v6}"));
            }
            if is_private_v6(v6) && !allow_private_net {
                return Err(format!(
                    "Private network address {v6} requires WMS_ALLOW_PRIVATE_NETWORK=true"
                ));
            }
        }
    }
    Ok(())
}

/// Synchronously validate URL host literals against SSRF/metadata targets.
pub fn validate_url_host(url: &reqwest::Url, allow_loopback: bool) -> Result<(), String> {
    let private_ok = allow_private();
    let Some(host) = url.host_str() else {
        return Err("URL requires a host".into());
    };
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return check_ip(ip, allow_loopback, private_ok);
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "metadata.google.internal" || lower.ends_with(".internal.cloudapp.net") {
        return Err(format!("Blocked cloud metadata hostname: {host}"));
    }
    Ok(())
}

/// Asynchronously verify all resolved DNS addresses for an outbound URL before sending.
pub async fn check_resolved_target(url: &reqwest::Url, allow_loopback: bool) -> Result<(), String> {
    validate_url_host(url, allow_loopback)?;
    let Some(host) = url.host_str() else {
        return Err("URL requires a host".into());
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let private_ok = allow_private();
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "Outbound target host could not be resolved".to_string())?;
    let mut count = 0usize;
    for addr in addrs {
        count += 1;
        check_ip(addr.ip(), allow_loopback, private_ok)?;
    }
    if count == 0 {
        return Err("Outbound target host resolved to no addresses".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_metadata_link_local_and_private_ips_by_default() {
        for bad in [
            "https://169.254.169.254/latest/meta-data/",
            "https://[::ffff:169.254.169.254]/",
            "https://[fe80::1]/",
            "https://0.0.0.0/",
            "https://10.0.0.1/hook",
            "https://192.168.1.50/hook",
            "https://172.16.0.5/hook",
            "https://100.64.0.1/hook",
            "https://metadata.google.internal/computeMetadata/v1/",
        ] {
            let url = reqwest::Url::parse(bad).expect("url");
            assert!(
                validate_url_host(&url, true).is_err(),
                "should reject {bad}"
            );
        }
        let public_url = reqwest::Url::parse("https://carrier.example/label.pdf").expect("url");
        assert!(validate_url_host(&public_url, false).is_ok());
        let loop_url = reqwest::Url::parse("http://127.0.0.1:8088/hook").expect("url");
        assert!(validate_url_host(&loop_url, true).is_ok());
        assert!(validate_url_host(&loop_url, false).is_err());
    }
}
