//! 零外部依赖的网络地址 SSRF 守卫单一事实来源（供 MCP HTTP 与 Server `api_base` 复用）。
//!
//! 面向需要放行本机环回/私网开发服务（如本地 Ollama / MCP 开发服务器），但必须拦截
//! 云元数据端点、链路本地、未指定、多播及 IPv6 隧道封装（IPv4-mapped / IPv4-compatible /
//! NAT64 / 6to4 / Teredo / AWS IMDSv2）的网关校验场景。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 判断主机名是否命中云元数据保留域名（GCP / AWS / 通用元数据主机）。
#[must_use]
pub fn is_cloud_metadata_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    ) || lower.ends_with(".metadata.google.internal")
}

/// 校验 IPv4 地址是否命中云元数据 / 链路本地 / 未指定 / 多播禁区（放行本机回环与私网网关）。
#[must_use]
pub const fn is_blocked_gateway_ipv4(v4: Ipv4Addr) -> bool {
    v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.octets()[0] == 0
}

/// 校验 IPv6 地址（含 IPv4-mapped / IPv4-compatible / NAT64 / 6to4 / Teredo 隧道与 AWS IMDSv2）是否命中禁区。
#[must_use]
pub fn is_blocked_gateway_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_gateway_ipv4(v4);
    }
    let segs = v6.segments();
    // IPv4-compatible IPv6 (`::a.b.c.d`, `::/96` excluding `::` and `::1`)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && segs[7] <= 1) {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_gateway_ipv4(v4);
    }
    // NAT64 (`64:ff9b::/96`)
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_gateway_ipv4(v4);
    }
    // 6to4 (`2002::/16`)
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        return is_blocked_gateway_ipv4(v4);
    }
    // Teredo (`2001::/32`) — embedded client IPv4 is bitwise inverted in segs[6..8]
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let hi = !segs[6];
        let lo = !segs[7];
        let v4 = Ipv4Addr::new(
            (hi >> 8) as u8,
            (hi & 0xff) as u8,
            (lo >> 8) as u8,
            (lo & 0xff) as u8,
        );
        return is_blocked_gateway_ipv4(v4);
    }
    let is_aws_imds_v6 = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
    v6.is_unspecified() || v6.is_multicast() || (segs[0] & 0xffc0) == 0xfe80 || is_aws_imds_v6
}

/// 统一校验网关 IP（支持 IPv4 与 IPv6 隧道封装）。
#[must_use]
pub fn is_blocked_gateway_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_gateway_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_gateway_ipv6(v6),
    }
}
