//! 枚举当前系统可用网卡 IP 地址（Windows: GetAdaptersAddresses）。

use serde::Serialize;

/// 单个可用本机地址。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalIp {
    pub address: String,
    pub interface: String,
    /// "ipv4" 或 "ipv6"
    pub family: &'static str,
    pub recommended: bool,
}

/// GET /api/local-ips 响应。
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LocalIpsResponse {
    pub ips: Vec<LocalIp>,
    pub recommended: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[cfg(windows)]
mod imp {
    use super::{LocalIp, LocalIpsResponse};
    use std::collections::HashSet;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, NldsDuplicate, NldsInvalid, NldsTentative, SOCKADDR,
        SOCKADDR_IN, SOCKADDR_IN6,
    };

    #[derive(Debug, Clone)]
    struct Candidate {
        address: String,
        interface: String,
        family: &'static str,
        has_gateway: bool,
        is_private: bool,
    }

    fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
        let o = ip.octets();
        o[0] != 0 && o[0] != 127 && o[0] < 224 && !(o[0] == 169 && o[1] == 254)
    }

    fn is_usable_ipv6(ip: Ipv6Addr) -> bool {
        let s = ip.segments();
        if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
            return false;
        }
        if (s[0] & 0xffc0) == 0xfe80 {
            return false;
        }
        if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0xffff {
            return false;
        }
        true
    }

    fn assemble_response(
        mut candidates: Vec<Candidate>,
        default_ipv4: Option<String>,
    ) -> LocalIpsResponse {
        if candidates.is_empty() {
            return LocalIpsResponse::default();
        }
        let rec_idx = default_ipv4
            .as_deref()
            .and_then(|ip| {
                candidates
                    .iter()
                    .position(|c| c.family == "ipv4" && c.address == ip)
            })
            .or_else(|| {
                candidates
                    .iter()
                    .position(|c| c.family == "ipv4" && c.has_gateway && c.is_private)
            })
            .or_else(|| {
                candidates
                    .iter()
                    .position(|c| c.family == "ipv4" && c.has_gateway)
            })
            .or_else(|| {
                candidates
                    .iter()
                    .position(|c| c.family == "ipv4" && c.is_private)
            })
            .or_else(|| candidates.iter().position(|c| c.family == "ipv4"))
            .or(Some(0));
        let recommended = rec_idx.map(|i| candidates[i].address.clone());
        let mut ips: Vec<LocalIp> = Vec::with_capacity(candidates.len());
        if let Some(i) = rec_idx {
            let c = &candidates[i];
            ips.push(LocalIp {
                address: c.address.clone(),
                interface: c.interface.clone(),
                family: c.family,
                recommended: true,
            });
        }
        for (i, c) in candidates.iter().enumerate() {
            if Some(i) == rec_idx || c.family != "ipv4" {
                continue;
            }
            ips.push(LocalIp {
                address: c.address.clone(),
                interface: c.interface.clone(),
                family: c.family,
                recommended: false,
            });
        }
        for (i, c) in candidates.iter().enumerate() {
            if Some(i) == rec_idx || c.family != "ipv6" {
                continue;
            }
            ips.push(LocalIp {
                address: c.address.clone(),
                interface: c.interface.clone(),
                family: c.family,
                recommended: false,
            });
        }
        // 保持编译器对 candidates 可变性的静默（后续如需要可排序）；不改变语义。
        let _ = &mut candidates;
        LocalIpsResponse {
            ips,
            recommended,
            error: None,
        }
    }

    /// 通过一次 UDP connect 探测默认路由使用的本机 IPv4（不发送任何数据包）。
    fn default_route_ipv4() -> Option<String> {
        let socket = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
        socket.connect(("8.8.8.8", 80)).ok()?;
        match socket.local_addr().ok()?.ip() {
            IpAddr::V4(ip) if is_usable_ipv4(ip) => Some(ip.to_string()),
            _ => None,
        }
    }

    unsafe fn pwstr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < 1024 && unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf16_lossy(slice)
    }

    unsafe fn sockaddr_to_ip(sa: *const SOCKADDR, len: i32) -> Option<(&'static str, IpAddr)> {
        if sa.is_null() || len <= 0 {
            return None;
        }
        let family = unsafe { (*sa).sa_family };
        if family == AF_INET {
            if (len as usize) < std::mem::size_of::<SOCKADDR_IN>() {
                return None;
            }
            let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
            let octets = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
            let ip = Ipv4Addr::from(octets);
            if is_usable_ipv4(ip) {
                Some(("ipv4", IpAddr::V4(ip)))
            } else {
                None
            }
        } else if family == AF_INET6 {
            if (len as usize) < std::mem::size_of::<SOCKADDR_IN6>() {
                return None;
            }
            let sin6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
            let bytes = unsafe { sin6.sin6_addr.u.Byte };
            let ip = Ipv6Addr::from(bytes);
            if is_usable_ipv6(ip) {
                Some(("ipv6", IpAddr::V6(ip)))
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn list_local_ips() -> LocalIpsResponse {
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64> = Vec::new();
        let mut ok = false;
        let mut last_err: u32 = 0;
        for _ in 0..8 {
            let words = (size as usize).div_ceil(8).max(1);
            buf = vec![0u64; words];
            let ret = unsafe {
                GetAdaptersAddresses(
                    AF_UNSPEC as u32,
                    GAA_FLAG_SKIP_ANYCAST
                        | GAA_FLAG_SKIP_MULTICAST
                        | GAA_FLAG_SKIP_DNS_SERVER
                        | GAA_FLAG_INCLUDE_GATEWAYS,
                    std::ptr::null(),
                    buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                    &mut size,
                )
            };
            last_err = ret;
            if ret == NO_ERROR {
                ok = true;
                break;
            }
            if ret == ERROR_BUFFER_OVERFLOW {
                if size == 0 {
                    size = 32 * 1024;
                }
                continue;
            }
            break;
        }
        if !ok {
            return LocalIpsResponse {
                ips: Vec::new(),
                recommended: None,
                error: Some(format!(
                    "无法枚举本机网络地址（GetAdaptersAddresses 返回 {}）",
                    last_err
                )),
            };
        }

        let mut candidates: Vec<Candidate> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut adapter_index = 0usize;
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            adapter_index += 1;
            let adapter = unsafe { &*cur };
            if adapter.OperStatus == IfOperStatusUp {
                let friendly = unsafe { pwstr_to_string(adapter.FriendlyName) };
                let interface = if friendly.trim().is_empty() {
                    format!("网卡 {}", adapter_index)
                } else {
                    friendly.trim().to_string()
                };
                let has_gateway = !adapter.FirstGatewayAddress.is_null();
                let mut uni = adapter.FirstUnicastAddress;
                while !uni.is_null() {
                    let unicast = unsafe { &*uni };
                    let dad_ok = unicast.DadState != NldsInvalid
                        && unicast.DadState != NldsTentative
                        && unicast.DadState != NldsDuplicate;
                    if dad_ok {
                        if let Some((family, ip)) = unsafe {
                            sockaddr_to_ip(
                                unicast.Address.lpSockaddr,
                                unicast.Address.iSockaddrLength,
                            )
                        } {
                            let address = ip.to_string();
                            if seen.insert(address.clone()) {
                                let is_private = matches!(ip, IpAddr::V4(v4) if v4.is_private());
                                candidates.push(Candidate {
                                    address,
                                    interface: interface.clone(),
                                    family,
                                    has_gateway,
                                    is_private,
                                });
                            }
                        }
                    }
                    uni = unicast.Next;
                }
            }
            cur = adapter.Next;
        }
        let default_ipv4 = default_route_ipv4();
        assemble_response(candidates, default_ipv4)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ipv4_filtering_skips_loopback_link_local_multicast() {
            assert!(is_usable_ipv4(Ipv4Addr::new(192, 168, 1, 10)));
            assert!(!is_usable_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
            assert!(!is_usable_ipv4(Ipv4Addr::new(169, 254, 1, 2)));
            assert!(!is_usable_ipv4(Ipv4Addr::new(224, 0, 0, 1)));
            assert!(!is_usable_ipv4(Ipv4Addr::new(0, 0, 0, 0)));
        }

        #[test]
        fn ipv6_filtering_skips_link_local_and_mapped() {
            assert!(is_usable_ipv6("2408:8207:1234::1".parse().unwrap()));
            assert!(!is_usable_ipv6("fe80::1".parse().unwrap()));
            assert!(!is_usable_ipv6("::1".parse().unwrap()));
            assert!(!is_usable_ipv6("::ffff:192.168.1.10".parse().unwrap()));
        }

        #[test]
        fn recommendation_prefers_default_route_then_private_gateway() {
            let candidates = vec![
                Candidate {
                    address: "2408:8207::1".into(),
                    interface: "以太网".into(),
                    family: "ipv6",
                    has_gateway: true,
                    is_private: false,
                },
                Candidate {
                    address: "10.0.0.5".into(),
                    interface: "以太网".into(),
                    family: "ipv4",
                    has_gateway: false,
                    is_private: true,
                },
                Candidate {
                    address: "192.168.1.10".into(),
                    interface: "WLAN".into(),
                    family: "ipv4",
                    has_gateway: true,
                    is_private: true,
                },
                Candidate {
                    address: "172.16.0.8".into(),
                    interface: "VPN".into(),
                    family: "ipv4",
                    has_gateway: true,
                    is_private: true,
                },
            ];
            let res = assemble_response(candidates.clone(), Some("172.16.0.8".into()));
            assert_eq!(res.recommended.as_deref(), Some("172.16.0.8"));
            assert_eq!(res.ips[0].address, "172.16.0.8");
            assert!(res.ips[0].recommended);
            assert_eq!(res.ips.iter().filter(|x| x.family == "ipv4").count(), 3);
            assert_eq!(res.ips.last().unwrap().family, "ipv6");

            let res2 = assemble_response(candidates, Some("8.8.8.8".into()));
            assert_eq!(res2.recommended.as_deref(), Some("192.168.1.10"));
            assert!(res2.ips[0].recommended);
        }

        #[test]
        fn empty_candidates_returns_empty_response() {
            let res = assemble_response(Vec::new(), None);
            assert!(res.ips.is_empty());
            assert!(res.recommended.is_none());
            assert!(res.error.is_none());
        }
    }
}

#[cfg(windows)]
pub fn list_local_ips() -> LocalIpsResponse {
    imp::list_local_ips()
}

#[cfg(not(windows))]
pub fn list_local_ips() -> LocalIpsResponse {
    LocalIpsResponse::default()
}
