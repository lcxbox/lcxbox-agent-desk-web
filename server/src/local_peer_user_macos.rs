//! macOS connection owner: the TCP sockets of this server's UID, read with
//! `proc_pidfdinfo(PROC_PIDFDSOCKETINFO)` (the data source of `lsof` and of
//! the `network.ports` collector). Processes of other users are not listed,
//! so a connection opened by another user is not found.
use super::{Endpoints, Socket, client_owner};
use libproc::bsd_info::BSDInfo;
use libproc::file_info::{ListFDs, ProcFDType, pidfdinfo};
use libproc::net_info::{InSockInfo, SocketFDInfo, SocketInfoKind, TcpSIState};
use libproc::proc_pid::{listpidinfo, pidinfo};
use libproc::processes::{ProcFilter, pids_by_type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `insi_vflag` bit set for an IPv4 socket.
const INI_IPV4: u8 = 0x1;
/// `insi_vflag` bit set for an IPv6 socket.
const INI_IPV6: u8 = 0x2;

pub(super) fn peer_uid(endpoints: Endpoints) -> io::Result<u32> {
    let uid = unsafe { libc::geteuid() };
    let pids = pids_by_type(ProcFilter::ByUID { uid }).map_err(io::Error::other)?;
    let sockets = pids
        .into_iter()
        .filter(|&pid| pid != 0)
        .flat_map(|pid| tcp_sockets(pid as i32));
    client_owner(sockets, endpoints)
        .map(|()| uid)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "local connection owner not found",
            )
        })
}

/// The TCP sockets of `pid` whose endpoints are readable; a process that
/// exited or cannot be inspected has none.
fn tcp_sockets(pid: i32) -> Vec<Socket<()>> {
    let Ok(info) = pidinfo::<BSDInfo>(pid, 0) else {
        return Vec::new();
    };
    let Ok(fds) = listpidinfo::<ListFDs>(pid, info.pbi_nfiles as usize) else {
        return Vec::new();
    };
    fds.into_iter()
        .filter(|fd| matches!(ProcFDType::from(fd.proc_fdtype), ProcFDType::Socket))
        .filter_map(|fd| pidfdinfo::<SocketFDInfo>(pid, fd.proc_fd).ok())
        .filter(|socket| {
            matches!(
                SocketInfoKind::from(socket.psi.soi_kind),
                SocketInfoKind::Tcp
            )
        })
        .filter_map(|socket| {
            // SAFETY: `soi_kind == Tcp` selects the `pri_tcp` union arm.
            let tcp = unsafe { socket.psi.soi_proto.pri_tcp };
            let (local, remote) = endpoints_of(&tcp.tcpsi_ini)?;
            Some(Socket {
                local,
                remote,
                established: matches!(TcpSIState::from(tcp.tcpsi_state), TcpSIState::Established),
                owner: (),
            })
        })
        .collect()
}

/// Local and foreign endpoints of an internet socket. Ports are in network
/// byte order; addresses are network-order words or arrays.
fn endpoints_of(ini: &InSockInfo) -> Option<(SocketAddr, SocketAddr)> {
    let lport = u16::from_be(ini.insi_lport as u16);
    let fport = u16::from_be(ini.insi_fport as u16);
    if ini.insi_vflag & INI_IPV4 != 0 {
        // SAFETY: the IPv4 flag selects the `ina_46` (v4-in-v6) union arm.
        let (local, foreign) = unsafe {
            (
                ini.insi_laddr.ina_46.i46a_addr4.s_addr,
                ini.insi_faddr.ina_46.i46a_addr4.s_addr,
            )
        };
        let v4 = |s_addr: u32| IpAddr::V4(Ipv4Addr::from(s_addr.to_ne_bytes()));
        Some(((v4(local), lport).into(), (v4(foreign), fport).into()))
    } else if ini.insi_vflag & INI_IPV6 != 0 {
        // SAFETY: the IPv6 flag selects the `ina_6` union arm.
        let (local, foreign) = unsafe { (ini.insi_laddr.ina_6, ini.insi_faddr.ina_6) };
        Some((
            (IpAddr::V6(Ipv6Addr::from(local.s6_addr)), lport).into(),
            (IpAddr::V6(Ipv6Addr::from(foreign.s6_addr)), fport).into(),
        ))
    } else {
        None
    }
}
