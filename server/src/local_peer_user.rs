//! Identify the OS user of the process that opened a local HTTP connection.
//!
//! The accepted connection's own endpoints are recorded before any request is
//! parsed; HTTP headers and claimed addresses are never identity sources.
//! Windows resolves the owning process from its TCP table
//! (`windows_local_user`). Linux reads the socket creator's UID from
//! `/proc/net/tcp{,6}`; macOS finds the client socket among the processes of
//! this server's UID through libproc. Both match only the client direction
//! of the connection: a socket whose local end is the request's peer and
//! whose remote end is this server.
use actix_web::dev::Extensions;
use std::any::Any;
#[cfg(unix)]
use std::io;
use std::net::{IpAddr, SocketAddr};

#[cfg(any(target_os = "linux", test))]
#[path = "local_peer_user_linux.rs"]
mod linux;
#[cfg(target_os = "macos")]
#[path = "local_peer_user_macos.rs"]
mod macos;

/// Both ends of an accepted loopback TCP connection, as the server saw them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Endpoints {
    pub peer: SocketAddr,
    pub local: SocketAddr,
}

/// An IPv4-mapped IPv6 address as plain IPv4, so both families compare.
pub(crate) fn normalize(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V6(v6) => v6
            .ip()
            .to_ipv4_mapped()
            .map(|ip| SocketAddr::new(IpAddr::V4(ip), v6.port()))
            .unwrap_or(address),
        SocketAddr::V4(_) => address,
    }
}

/// Called by HttpServer for every accepted connection. Non-TCP transports
/// and non-loopback connections get no local identity.
pub(crate) fn on_connect(stream: &dyn Any, extensions: &mut Extensions) {
    #[cfg(windows)]
    crate::windows_local_user::on_connect(stream, extensions);
    #[cfg(not(windows))]
    {
        let Some(stream) = stream.downcast_ref::<actix_web::rt::net::TcpStream>() else {
            return;
        };
        let (Ok(peer), Ok(local)) = (stream.peer_addr(), stream.local_addr()) else {
            return;
        };
        let (peer, local) = (normalize(peer), normalize(local));
        if peer.ip().is_loopback() && local.ip().is_loopback() {
            extensions.insert(Endpoints { peer, local });
        }
    }
}

/// One TCP socket of a socket table and whoever owns it.
#[cfg_attr(not(any(unix, test)), allow(dead_code))]
pub(crate) struct Socket<T> {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub established: bool,
    pub owner: T,
}

/// The owner of the client end of `endpoints`: an established socket whose
/// local end is the request's peer and whose remote end is this server. The
/// server's accepted socket has the opposite direction and never matches.
/// `None` when nothing matches or matching sockets disagree.
#[cfg_attr(not(any(unix, test)), allow(dead_code))]
pub(crate) fn client_owner<T: PartialEq>(
    sockets: impl IntoIterator<Item = Socket<T>>,
    endpoints: Endpoints,
) -> Option<T> {
    let mut found = None;
    for socket in sockets {
        if socket.established
            && normalize(socket.local) == endpoints.peer
            && normalize(socket.remote) == endpoints.local
        {
            match &found {
                Some(owner) if *owner != socket.owner => return None,
                _ => found = Some(socket.owner),
            }
        }
    }
    found
}

/// UID of the process that opened the connection with `endpoints`.
/// Blocking.
#[cfg(target_os = "linux")]
pub(crate) fn peer_uid(endpoints: Endpoints) -> io::Result<u32> {
    linux::peer_uid(endpoints)
}

/// UID of the process that opened the connection with `endpoints`; only
/// processes of this server's UID are searched, so a connection from any
/// other user is not found. Blocking.
#[cfg(target_os = "macos")]
pub(crate) fn peer_uid(endpoints: Endpoints) -> io::Result<u32> {
    macos::peer_uid(endpoints)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn peer_uid(_: Endpoints) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "local connection owner unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoints() -> Endpoints {
        Endpoints {
            peer: "127.0.0.1:50000".parse().unwrap(),
            local: "127.0.0.1:8080".parse().unwrap(),
        }
    }

    fn socket(local: &str, remote: &str, established: bool, owner: u32) -> Socket<u32> {
        Socket {
            local: local.parse().unwrap(),
            remote: remote.parse().unwrap(),
            established,
            owner,
        }
    }

    #[test]
    fn only_the_established_client_direction_identifies_the_owner() {
        // The server's own accepted socket: opposite direction.
        let accepted = || socket("127.0.0.1:8080", "127.0.0.1:50000", true, 1);
        assert_eq!(client_owner([accepted()], endpoints()), None);
        // A client socket that is not established.
        assert_eq!(
            client_owner(
                [socket("127.0.0.1:50000", "127.0.0.1:8080", false, 2)],
                endpoints()
            ),
            None
        );
        // Another port on either side.
        assert_eq!(
            client_owner(
                [
                    socket("127.0.0.1:50001", "127.0.0.1:8080", true, 2),
                    socket("127.0.0.1:50000", "127.0.0.1:8081", true, 2),
                ],
                endpoints()
            ),
            None
        );
        assert_eq!(
            client_owner(
                [
                    accepted(),
                    socket("127.0.0.1:50000", "127.0.0.1:8080", true, 501)
                ],
                endpoints()
            ),
            Some(501)
        );
        // An IPv4-mapped client socket of a dual-stack process.
        assert_eq!(
            client_owner(
                [socket(
                    "[::ffff:127.0.0.1]:50000",
                    "[::ffff:127.0.0.1]:8080",
                    true,
                    502
                )],
                endpoints()
            ),
            Some(502)
        );
        // Disagreeing owners fail closed.
        assert_eq!(
            client_owner(
                [
                    socket("127.0.0.1:50000", "127.0.0.1:8080", true, 501),
                    socket("127.0.0.1:50000", "127.0.0.1:8080", true, 502),
                ],
                endpoints()
            ),
            None
        );
    }

    /// A real loopback connection opened by this process is attributed to
    /// this process's UID on both families; once the client closed, only the
    /// server's accepted socket is left and nothing is found.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_real_loopback_connection_of_this_process_has_this_uid() {
        let uid = unsafe { libc::geteuid() };
        for host in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(listener) = std::net::TcpListener::bind(host) else {
                // No IPv6 loopback on this host.
                continue;
            };
            let server = listener.local_addr().unwrap();
            let client = std::net::TcpStream::connect(server).unwrap();
            let (_accepted, peer) = listener.accept().unwrap();
            assert_eq!(peer, client.local_addr().unwrap());
            let endpoints = Endpoints {
                peer: normalize(peer),
                local: normalize(server),
            };
            assert_eq!(peer_uid(endpoints).unwrap(), uid, "{host}");
            drop(client);
            assert!(peer_uid(endpoints).is_err(), "{host}");
        }
    }
}
