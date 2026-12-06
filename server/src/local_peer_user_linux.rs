//! Linux connection owner: the `uid` column of `/proc/net/tcp{,6}`, which the
//! kernel records as the creator of each socket.
use super::{Endpoints, Socket, client_owner};
#[cfg(target_os = "linux")]
use std::io;

/// TCP state code for ESTABLISHED in `/proc/net/tcp`.
const TCP_ESTABLISHED: &str = "01";

/// One data line of `/proc/net/tcp` or `/proc/net/tcp6`; `None` for the
/// header and malformed lines.
fn parse_line(line: &str, is_v6: bool) -> Option<Socket<u32>> {
    use crate::worker::agent::collectors::network_ports::parse_hex_addr_port;
    let mut fields = line.split_whitespace();
    if !fields.next()?.ends_with(':') {
        return None;
    }
    let (local_ip, local_port) = parse_hex_addr_port(fields.next()?, is_v6)?;
    let (remote_ip, remote_port) = parse_hex_addr_port(fields.next()?, is_v6)?;
    let state = fields.next()?;
    // tx_queue:rx_queue, tr:tm->when, retrnsmt, then uid.
    let uid = fields.nth(3)?.parse().ok()?;
    Some(Socket {
        local: (local_ip, local_port).into(),
        remote: (remote_ip, remote_port).into(),
        established: state.eq_ignore_ascii_case(TCP_ESTABLISHED),
        owner: uid,
    })
}

/// The UID owning the client end of `endpoints` in these table contents.
fn owner_in(tables: &[(&str, bool)], endpoints: Endpoints) -> Option<u32> {
    client_owner(
        tables.iter().flat_map(|(contents, is_v6)| {
            contents
                .lines()
                .filter_map(move |line| parse_line(line, *is_v6))
        }),
        endpoints,
    )
}

#[cfg(target_os = "linux")]
pub(super) fn peer_uid(endpoints: Endpoints) -> io::Result<u32> {
    let read = |path: &str| match std::fs::read_to_string(path) {
        // A family without a procfs entry (IPv6 disabled) has no sockets.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    };
    let (tcp, tcp6) = (read("/proc/net/tcp")?, read("/proc/net/tcp6")?);
    owner_in(&[(&tcp, false), (&tcp6, true)], endpoints).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local connection owner not found",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode";

    fn endpoints(peer: &str, local: &str) -> Endpoints {
        Endpoints {
            peer: peer.parse().unwrap(),
            local: local.parse().unwrap(),
        }
    }

    #[test]
    fn the_established_client_row_gives_its_uid() {
        // 127.0.0.1:50000 -> 127.0.0.1:8080 (0xC350 -> 0x1F90).
        let tcp = format!(
            "{HEADER}\n\
             \x20  0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 11 1 0\n\
             \x20  1: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 12 1 0\n\
             \x20  2: 0100007F:C350 0100007F:1F90 06 00000000:00000000 00:00000000 00000000  1002        0 13 1 0\n\
             \x20  3: 0100007F:C351 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1003        0 14 1 0\n\
             \x20  4: 0100007F:C350 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1001        0 15 1 0\n"
        );
        assert_eq!(
            owner_in(
                &[(&tcp, false)],
                endpoints("127.0.0.1:50000", "127.0.0.1:8080")
            ),
            Some(1001)
        );
        // Only the listener, the server's accepted socket (opposite
        // direction, uid 1000) and a TIME_WAIT row match these ports.
        let without_client = tcp
            .lines()
            .filter(|line| !line.contains(" 15 "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            owner_in(
                &[(&without_client, false)],
                endpoints("127.0.0.1:50000", "127.0.0.1:8080")
            ),
            None
        );
    }

    #[test]
    fn ipv6_and_ipv4_mapped_rows_match_normalized_endpoints() {
        // ::1 is three zero words and 0x01000000 in host order.
        let loopback6 = "00000000000000000000000001000000";
        // ::ffff:127.0.0.1 as /proc prints it.
        let mapped = "0000000000000000FFFF00000100007F";
        let tcp6 = format!(
            "{HEADER}\n\
             \x20  0: {loopback6}:C350 {loopback6}:1F90 01 00000000:00000000 00:00000000 00000000   501        0 21 1 0\n\
             \x20  1: {mapped}:C352 {mapped}:1F90 01 00000000:00000000 00:00000000 00000000   502        0 22 1 0\n"
        );
        assert_eq!(
            owner_in(&[(&tcp6, true)], endpoints("[::1]:50000", "[::1]:8080")),
            Some(501)
        );
        assert_eq!(
            owner_in(
                &[("", false), (&tcp6, true)],
                endpoints("127.0.0.1:50002", "127.0.0.1:8080")
            ),
            Some(502)
        );
        assert_eq!(
            owner_in(&[(&tcp6, true)], endpoints("[::1]:50001", "[::1]:8080")),
            None
        );
    }
}
