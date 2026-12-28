use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};

use log::warn;
use socket2::{Domain, Protocol, Socket, Type};

/// One listener socket directive with explicit `IPV6_V6ONLY` control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenTarget {
    pub addr: SocketAddr,
    pub v6_only: Option<bool>,
}

/// Resolved bind plan for an HTTP/signaling listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenPlan {
    pub targets: Vec<ListenTarget>,
    /// Fallback IPv4 wildcard address used when a dual-stack `[::]` bind
    /// (`IPV6_V6ONLY = false`) is rejected by the platform.
    pub dual_stack_v4_fallback: Option<SocketAddr>,
}

pub fn check_ipv6_available() -> bool {
    let sender_socket_result = UdpSocket::bind("[::]:0");
    match sender_socket_result {
        Ok(_) => true,
        Err(err) => {
            warn!("Error binding to IPv6 socket: {}", err);
            false
        }
    }
}

fn parse_ipv4_addr(raw: &str) -> Result<Ipv4Addr, String> {
    raw.trim()
        .parse::<Ipv4Addr>()
        .map_err(|err| format!("invalid IPv4 listen address '{raw}': {err}"))
}

fn parse_ipv6_addr(raw: &str) -> Result<Ipv6Addr, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    stripped
        .parse::<Ipv6Addr>()
        .map_err(|err| format!("invalid IPv6 listen address '{raw}': {err}"))
}

/// Compute an explicit listener plan covering all IPv4/IPv6 combinations
/// without relying on OS-default `bindv6only` behavior or widening loopback /
/// explicit binds into wildcard exposure.
pub fn resolve_listen_plan(
    enable_ipv6: bool,
    ipv6_available: bool,
    listen_addr_ipv4: &str,
    listen_addr_ipv6: &str,
    port: u16,
) -> Result<ListenPlan, String> {
    let v4 = parse_ipv4_addr(listen_addr_ipv4)?;
    let v6 = parse_ipv6_addr(listen_addr_ipv6)?;

    if !enable_ipv6 {
        return Ok(ListenPlan {
            targets: vec![ListenTarget {
                addr: SocketAddr::new(IpAddr::V4(v4), port),
                v6_only: None,
            }],
            dual_stack_v4_fallback: None,
        });
    }

    if ipv6_available {
        return Ok(match (v4.is_unspecified(), v6.is_unspecified()) {
            (true, true) => ListenPlan {
                targets: vec![ListenTarget {
                    addr: SocketAddr::new(IpAddr::V6(v6), port),
                    v6_only: Some(false),
                }],
                dual_stack_v4_fallback: Some(SocketAddr::new(IpAddr::V4(v4), port)),
            },
            (false, true) if v4.is_loopback() => ListenPlan {
                targets: vec![
                    ListenTarget {
                        addr: SocketAddr::new(IpAddr::V4(v4), port),
                        v6_only: None,
                    },
                    ListenTarget {
                        addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
                        v6_only: Some(true),
                    },
                ],
                dual_stack_v4_fallback: None,
            },
            (false, true) => ListenPlan {
                targets: vec![ListenTarget {
                    addr: SocketAddr::new(IpAddr::V4(v4), port),
                    v6_only: None,
                }],
                dual_stack_v4_fallback: None,
            },
            (true, false) => ListenPlan {
                targets: vec![ListenTarget {
                    addr: SocketAddr::new(IpAddr::V6(v6), port),
                    v6_only: Some(true),
                }],
                dual_stack_v4_fallback: None,
            },
            (false, false) => ListenPlan {
                targets: vec![
                    ListenTarget {
                        addr: SocketAddr::new(IpAddr::V4(v4), port),
                        v6_only: None,
                    },
                    ListenTarget {
                        addr: SocketAddr::new(IpAddr::V6(v6), port),
                        v6_only: Some(true),
                    },
                ],
                dual_stack_v4_fallback: None,
            },
        });
    }

    // IPv6 was enabled but unavailable at runtime probe time.
    if v6.is_unspecified() {
        return Ok(ListenPlan {
            targets: vec![ListenTarget {
                addr: SocketAddr::new(IpAddr::V4(v4), port),
                v6_only: None,
            }],
            dual_stack_v4_fallback: None,
        });
    }
    if v4.is_unspecified() {
        if v6.is_loopback() {
            return Ok(ListenPlan {
                targets: vec![ListenTarget {
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                    v6_only: None,
                }],
                dual_stack_v4_fallback: None,
            });
        }
        return Err(format!(
            "IPv6 is unavailable for explicit non-loopback address '{v6}', \
             and falling back to wildcard IPv4 '{v4}' would widen exposure"
        ));
    }
    Ok(ListenPlan {
        targets: vec![ListenTarget {
            addr: SocketAddr::new(IpAddr::V4(v4), port),
            v6_only: None,
        }],
        dual_stack_v4_fallback: None,
    })
}

/// Derive the host literal (bracketed for IPv6) that local proxies and embedded
/// clients should dial for the given [`ListenPlan`].
pub fn resolve_local_connect_host(plan: &ListenPlan) -> String {
    let pick = plan
        .targets
        .iter()
        .find(|t| t.addr.is_ipv6() && (t.addr.ip().is_loopback() || t.addr.ip().is_unspecified()))
        .or_else(|| {
            plan.targets
                .iter()
                .find(|t| t.addr.ip().is_loopback() || t.addr.ip().is_unspecified())
        })
        .or_else(|| plan.targets.first());

    match pick.map(|t| t.addr.ip()) {
        Some(IpAddr::V6(v6)) if v6.is_loopback() || v6.is_unspecified() => "[::1]".to_string(),
        Some(IpAddr::V4(v4)) if v4.is_loopback() || v4.is_unspecified() => "127.0.0.1".to_string(),
        Some(IpAddr::V6(v6)) => format!("[{v6}]"),
        Some(IpAddr::V4(v4)) => v4.to_string(),
        None => "127.0.0.1".to_string(),
    }
}

fn bind_one(addr: SocketAddr, v6_only: Option<bool>) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    if let Some(only_v6) = v6_only {
        socket.set_only_v6(only_v6)?;
    }
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

/// Bind every socket in `plan` with explicit `IPV6_V6ONLY` control, falling back
/// to separate `v6_only = true` + IPv4 wildcard sockets when the OS rejects a
/// dual-stack `[::]` bind.
pub fn bind_listen_plan(plan: &ListenPlan) -> io::Result<Vec<(SocketAddr, TcpListener)>> {
    let mut listeners = Vec::with_capacity(plan.targets.len() + 1);
    for target in &plan.targets {
        match bind_one(target.addr, target.v6_only) {
            Ok(listener) => listeners.push((target.addr, listener)),
            Err(err) if target.v6_only == Some(false) => {
                let Some(v4_addr) = plan.dual_stack_v4_fallback else {
                    return Err(err);
                };
                warn!(
                    "Dual-stack bind on {} failed ({}); falling back to separate IPv6-only and IPv4 listeners",
                    target.addr, err
                );
                let v6_listener = bind_one(target.addr, Some(true))?;
                let v4_listener = bind_one(v4_addr, None)?;
                listeners.push((target.addr, v6_listener));
                listeners.push((v4_addr, v4_listener));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    fn plan(en: bool, avail: bool, v4: &str, v6: &str) -> Result<ListenPlan, String> {
        resolve_listen_plan(en, avail, v4, v6, 8080)
    }

    #[test]
    fn disabled_ipv6_binds_v4_only() {
        let p = plan(false, true, "0.0.0.0", "::").unwrap();
        assert_eq!(
            p.targets,
            vec![ListenTarget {
                addr: "0.0.0.0:8080".parse().unwrap(),
                v6_only: None,
            }]
        );
        assert_eq!(p.dual_stack_v4_fallback, None);
        assert_eq!(resolve_local_connect_host(&p), "127.0.0.1");
    }

    #[test]
    fn wildcard_both_uses_dual_stack_with_v4_fallback() {
        let p = plan(true, true, "0.0.0.0", "::").unwrap();
        assert_eq!(
            p.targets,
            vec![ListenTarget {
                addr: "[::]:8080".parse().unwrap(),
                v6_only: Some(false),
            }]
        );
        assert_eq!(
            p.dual_stack_v4_fallback,
            Some("0.0.0.0:8080".parse().unwrap())
        );
        assert_eq!(resolve_local_connect_host(&p), "[::1]");
    }

    #[test]
    fn loopback_v4_with_wildcard_v6_binds_both_loopbacks_only() {
        let p = plan(true, true, "127.0.0.1", "::").unwrap();
        assert_eq!(
            p.targets,
            vec![
                ListenTarget {
                    addr: "127.0.0.1:8080".parse().unwrap(),
                    v6_only: None,
                },
                ListenTarget {
                    addr: "[::1]:8080".parse().unwrap(),
                    v6_only: Some(true),
                },
            ]
        );
        assert_eq!(p.dual_stack_v4_fallback, None);
        assert_eq!(resolve_local_connect_host(&p), "[::1]");
    }

    #[test]
    fn explicit_unicast_v4_with_wildcard_v6_does_not_expose_wildcard_v6() {
        let p = plan(true, true, "192.168.1.10", "::").unwrap();
        assert_eq!(
            p.targets,
            vec![ListenTarget {
                addr: "192.168.1.10:8080".parse().unwrap(),
                v6_only: None,
            }]
        );
        assert_eq!(resolve_local_connect_host(&p), "192.168.1.10");
    }

    #[test]
    fn wildcard_v4_with_explicit_v6_binds_only_explicit_v6() {
        let p_loop = plan(true, true, "0.0.0.0", "[::1]").unwrap();
        assert_eq!(
            p_loop.targets,
            vec![ListenTarget {
                addr: "[::1]:8080".parse().unwrap(),
                v6_only: Some(true),
            }]
        );
        assert_eq!(resolve_local_connect_host(&p_loop), "[::1]");

        let p_uni = plan(true, true, "0.0.0.0", "fd00::2").unwrap();
        assert_eq!(
            p_uni.targets,
            vec![ListenTarget {
                addr: "[fd00::2]:8080".parse().unwrap(),
                v6_only: Some(true),
            }]
        );
        assert_eq!(resolve_local_connect_host(&p_uni), "[fd00::2]");
    }

    #[test]
    fn explicit_both_binds_both_separately() {
        let p = plan(true, true, "127.0.0.1", "fd00::2").unwrap();
        assert_eq!(
            p.targets,
            vec![
                ListenTarget {
                    addr: "127.0.0.1:8080".parse().unwrap(),
                    v6_only: None,
                },
                ListenTarget {
                    addr: "[fd00::2]:8080".parse().unwrap(),
                    v6_only: Some(true),
                },
            ]
        );
        assert_eq!(resolve_local_connect_host(&p), "127.0.0.1");
    }

    #[test]
    fn ipv6_probe_failure_handles_wildcard_loopback_and_unicast_safely() {
        let p_wild = plan(true, false, "0.0.0.0", "::").unwrap();
        assert_eq!(
            p_wild.targets,
            vec![ListenTarget {
                addr: "0.0.0.0:8080".parse().unwrap(),
                v6_only: None,
            }]
        );
        assert_eq!(resolve_local_connect_host(&p_wild), "127.0.0.1");

        let p_loop = plan(true, false, "0.0.0.0", "::1").unwrap();
        assert_eq!(
            p_loop.targets,
            vec![ListenTarget {
                addr: "127.0.0.1:8080".parse().unwrap(),
                v6_only: None,
            }]
        );
        assert_eq!(resolve_local_connect_host(&p_loop), "127.0.0.1");

        assert!(plan(true, false, "0.0.0.0", "fd00::2").is_err());

        let p_explicit_v4 = plan(true, false, "127.0.0.1", "fd00::2").unwrap();
        assert_eq!(
            p_explicit_v4.targets,
            vec![ListenTarget {
                addr: "127.0.0.1:8080".parse().unwrap(),
                v6_only: None,
            }]
        );
    }

    #[test]
    fn invalid_addresses_are_rejected() {
        assert!(plan(true, true, "not-v4", "::").is_err());
        assert!(plan(true, true, "0.0.0.0", "not-v6").is_err());
    }

    #[test]
    fn bind_listen_plan_accepts_real_loopback_connection() {
        let ipv6_avail = check_ipv6_available();
        let p = resolve_listen_plan(true, ipv6_avail, "127.0.0.1", "::", 0).unwrap();
        let bound = bind_listen_plan(&p).unwrap();
        assert!(!bound.is_empty());
        for (configured, listener) in &bound {
            let local = listener.local_addr().unwrap();
            assert_eq!(local.ip(), configured.ip());
            let _client = TcpStream::connect(local).unwrap();
            let (_accepted, _) = listener.accept().unwrap();
        }
    }
}
