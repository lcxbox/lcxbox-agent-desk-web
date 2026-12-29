//! Windows backend for `network.ports`: enumerate via the IpHelper extended
//! tables with owning-PID resolution.
//!
//! TCP is filtered to listening sockets (the diagnostic intent of "what is
//! occupying a port"); UDP returns every bound socket (UDP has no listen
//! state). Each table is fetched with the documented two-call sizing dance:
//! a first call with a null buffer reports the required size, the second
//! fills it.

use std::mem::{offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use desk_agent_protocol::{AgentError, AgentErrorKind};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID,
    MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, MIB_UDP6ROW_OWNER_PID,
    MIB_UDP6TABLE_OWNER_PID, MIB_UDPROW_OWNER_PID, MIB_UDPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    UDP_TABLE_OWNER_PID,
};

use super::{Protocol, RawPort};

/// `AF_INET` / `AF_INET6` address families (from WinSock); declared locally to
/// avoid pulling the whole WinSock feature in for two constants.
const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const MAX_TABLE_FETCH_ATTEMPTS: usize = 5;

pub(super) fn enumerate() -> Result<Vec<RawPort>, AgentError> {
    let mut ports = Vec::new();
    tcp4(&mut ports)?;
    tcp6(&mut ports)?;
    udp4(&mut ports)?;
    udp6(&mut ports)?;
    Ok(ports)
}

/// Convert a `dw*Port` field (port number in network byte order, in the low
/// 16 bits) to host order.
fn ntohs(dw_port: u32) -> u16 {
    u16::from_be_bytes([(dw_port & 0xff) as u8, ((dw_port >> 8) & 0xff) as u8])
}

fn table_query_err(code: u32) -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: format!("IpHelper table query failed (code {code})"),
        retryable: true,
        safe_for_model: true,
        error_code: None,
    }
}

/// Run the two-call sizing dance with bounded retries on
/// `ERROR_INSUFFICIENT_BUFFER` (122) when sockets churn between sizing and
/// filling. Returns the filled table buffer as a `Vec<u32>` (4-byte aligned).
fn fetch_table(
    mut call: impl FnMut(Option<*mut core::ffi::c_void>, *mut u32) -> u32,
) -> Result<Vec<u32>, AgentError> {
    let mut size: u32 = 0;
    // Sizing call: expected to fail with ERROR_INSUFFICIENT_BUFFER and set size.
    let _ = call(None, &mut size);
    if size == 0 {
        return Ok(Vec::new());
    }
    for _ in 0..MAX_TABLE_FETCH_ATTEMPTS {
        let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
        let ret = call(Some(buffer.as_mut_ptr().cast()), &mut size);
        if ret == 0 {
            return Ok(buffer);
        }
        if ret != ERROR_INSUFFICIENT_BUFFER || size == 0 {
            return Err(table_query_err(ret));
        }
    }
    Err(table_query_err(ERROR_INSUFFICIENT_BUFFER))
}

/// Read the row slice from a `MIB_*TABLE_OWNER_PID` buffer without forming a
/// reference to the table struct itself, because an empty table can be only
/// 4 bytes (`dwNumEntries == 0`) while the struct includes a 1-row array.
///
/// # Safety
/// `buffer` must contain a valid table header at offset 0 followed by
/// `dwNumEntries` initialized `Row` elements aligned to `align_of::<Row>()`.
unsafe fn table_rows<Row>(buffer: &[u32], rows_offset: usize) -> Result<&[Row], AgentError> {
    let Some(&count) = buffer.first() else {
        return Ok(&[]);
    };
    let count = count as usize;
    if count == 0 {
        return Ok(&[]);
    }
    let byte_len = buffer.len() * size_of::<u32>();
    let required = count
        .checked_mul(size_of::<Row>())
        .and_then(|rows_bytes| rows_offset.checked_add(rows_bytes))
        .ok_or_else(|| table_query_err(ERROR_INSUFFICIENT_BUFFER))?;
    if required > byte_len {
        return Err(table_query_err(ERROR_INSUFFICIENT_BUFFER));
    }
    let ptr = unsafe {
        (buffer.as_ptr() as *const u8)
            .add(rows_offset)
            .cast::<Row>()
    };
    Ok(unsafe { std::slice::from_raw_parts(ptr, count) })
}

fn tcp4(out: &mut Vec<RawPort>) -> Result<(), AgentError> {
    let buffer = fetch_table(|ptr, size| unsafe {
        GetExtendedTcpTable(ptr, size, false, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0)
    })?;
    let rows: &[MIB_TCPROW_OWNER_PID] =
        unsafe { table_rows(&buffer, offset_of!(MIB_TCPTABLE_OWNER_PID, table))? };
    for row in rows {
        if row.dwState != MIB_TCP_STATE_LISTEN.0 as u32 {
            continue;
        }
        out.push(RawPort {
            protocol: Protocol::Tcp,
            local_addr: IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())),
            local_port: ntohs(row.dwLocalPort),
            pid: Some(row.dwOwningPid),
        });
    }
    Ok(())
}

fn tcp6(out: &mut Vec<RawPort>) -> Result<(), AgentError> {
    let buffer = fetch_table(|ptr, size| unsafe {
        GetExtendedTcpTable(ptr, size, false, AF_INET6, TCP_TABLE_OWNER_PID_ALL, 0)
    })?;
    let rows: &[MIB_TCP6ROW_OWNER_PID] =
        unsafe { table_rows(&buffer, offset_of!(MIB_TCP6TABLE_OWNER_PID, table))? };
    for row in rows {
        if row.dwState != MIB_TCP_STATE_LISTEN.0 as u32 {
            continue;
        }
        out.push(RawPort {
            protocol: Protocol::Tcp,
            local_addr: IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr)),
            local_port: ntohs(row.dwLocalPort),
            pid: Some(row.dwOwningPid),
        });
    }
    Ok(())
}

fn udp4(out: &mut Vec<RawPort>) -> Result<(), AgentError> {
    let buffer = fetch_table(|ptr, size| unsafe {
        GetExtendedUdpTable(ptr, size, false, AF_INET, UDP_TABLE_OWNER_PID, 0)
    })?;
    let rows: &[MIB_UDPROW_OWNER_PID] =
        unsafe { table_rows(&buffer, offset_of!(MIB_UDPTABLE_OWNER_PID, table))? };
    for row in rows {
        out.push(RawPort {
            protocol: Protocol::Udp,
            local_addr: IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())),
            local_port: ntohs(row.dwLocalPort),
            pid: Some(row.dwOwningPid),
        });
    }
    Ok(())
}

fn udp6(out: &mut Vec<RawPort>) -> Result<(), AgentError> {
    let buffer = fetch_table(|ptr, size| unsafe {
        GetExtendedUdpTable(ptr, size, false, AF_INET6, UDP_TABLE_OWNER_PID, 0)
    })?;
    let rows: &[MIB_UDP6ROW_OWNER_PID] =
        unsafe { table_rows(&buffer, offset_of!(MIB_UDP6TABLE_OWNER_PID, table))? };
    for row in rows {
        out.push(RawPort {
            protocol: Protocol::Udp,
            local_addr: IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr)),
            local_port: ntohs(row.dwLocalPort),
            pid: Some(row.dwOwningPid),
        });
    }
    Ok(())
}
