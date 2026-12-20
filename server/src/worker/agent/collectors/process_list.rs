//! `process.list` collector — a sorted, capped process snapshot.
//!
//! Backed by `sysinfo` (no platform branch). Per-process CPU percentages need
//! two samples spaced by [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`]; the
//! collector takes that short sleep on the blocking pool (it runs under
//! `spawn_blocking`).

use desk_agent_protocol::{ProcessEntry, ProcessListOutput, ProcessListParams, ProcessSort};
use sysinfo::{ProcessesToUpdate, System, Users};

/// Cap applied when the caller leaves `limit` at its default (0). Keeps a full
/// process table from flooding a model's context window; a caller that wants
/// more sets an explicit `limit`.
const DEFAULT_LIMIT: usize = 20;

/// Collect the process table, sorted per `params.sort` and truncated to the
/// effective limit. Invalid filters fail before process collection.
pub fn collect(
    params: &ProcessListParams,
) -> Result<ProcessListOutput, desk_agent_protocol::AgentError> {
    let matcher = desk_diagnose_core::search_matcher::SearchMatcher::device(
        params.query.as_deref(),
        params.regex,
        params.case_sensitive,
        params.allow_unfiltered,
    )?;
    let mut sys = System::new_all();
    // The first CPU sample came from `new_all`; a second after the minimum
    // interval is required for a meaningful per-process percentage.
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    sys.refresh_processes(ProcessesToUpdate::All, true);

    // Resolve owner uids to human usernames; far more useful to a model than a
    // raw uid / SID, and portable across platforms.
    let users = Users::new_with_refreshed_list();

    let mut entries: Vec<ProcessEntry> = sys
        .processes()
        .values()
        .filter(|proc| {
            matcher
                .as_ref()
                .is_none_or(|m| m.matches_line(&proc.name().to_string_lossy()))
        })
        .map(|proc| {
            let user = proc
                .user_id()
                .and_then(|uid| users.get_user_by_id(uid))
                .map(|u| u.name().to_string());
            // Raw command lines are never emitted: they require the redaction
            // pipeline that lands in M1b. When the caller asks for them and a
            // command line exists, flag it redacted so the model knows the
            // data was withheld rather than absent.
            let command_line_redacted = params.include_command_line && !proc.cmd().is_empty();
            ProcessEntry {
                pid: proc.pid().as_u32(),
                name: proc.name().to_string_lossy().into_owned(),
                cpu_percent: Some(proc.cpu_usage()),
                memory_bytes: Some(proc.memory()),
                user,
                command_line_redacted,
            }
        })
        .collect();

    match params.sort {
        // `total_cmp` gives a total order over f32 (handles NaN deterministically).
        ProcessSort::CpuDesc => entries.sort_by(|a, b| {
            b.cpu_percent
                .unwrap_or_default()
                .total_cmp(&a.cpu_percent.unwrap_or_default())
        }),
        ProcessSort::MemoryDesc => entries.sort_by_key(|e| std::cmp::Reverse(e.memory_bytes)),
        ProcessSort::Pid => entries.sort_by_key(|e| e.pid),
    }

    let limit = if params.limit == 0 {
        DEFAULT_LIMIT
    } else {
        params.limit as usize
    };
    let truncated = entries.len() > limit;
    entries.truncate(limit);
    if !params.include_details {
        for entry in &mut entries {
            entry.cpu_percent = None;
            entry.memory_bytes = None;
            entry.user = None;
        }
    }

    Ok(ProcessListOutput {
        processes: entries,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(limit: u32, sort: ProcessSort, include_command_line: bool) -> ProcessListParams {
        ProcessListParams {
            allow_unfiltered: false,
            query: None,
            regex: true,
            case_sensitive: false,
            include_details: true,
            limit,
            sort,
            include_command_line,
        }
    }

    #[test]
    fn batch_name_filter_runs_before_limit_and_discovery_omits_details() {
        let full = collect(&params(100_000, ProcessSort::Pid, false)).unwrap();
        let own = full
            .processes
            .iter()
            .find(|p| p.pid == std::process::id())
            .unwrap();
        let query = ProcessListParams {
            allow_unfiltered: false,
            query: Some(format!(
                "no-such-process-1234567890|{}",
                regex::escape(&own.name.to_uppercase())
            )),
            regex: true,
            case_sensitive: false,
            include_details: false,
            limit: 1,
            sort: ProcessSort::Pid,
            include_command_line: false,
        };
        let found = collect(&query).unwrap();
        assert_eq!(found.processes.len(), 1);
        assert_eq!(found.processes[0].name, own.name);
        assert!(found.processes[0].cpu_percent.is_none());
        assert!(found.processes[0].memory_bytes.is_none());
        assert!(
            !serde_json::to_string(&found)
                .unwrap()
                .contains("cpu_percent")
        );
    }

    #[test]
    fn collect_returns_processes_including_self() {
        // The current process is always present, proving real enumeration. A
        // high limit returns the full table so a CPU-sorted default cap can't
        // truncate us out. We assert self-presence rather than "every pid > 0":
        // pid 0 is legitimate on Windows (the System Idle Process), so the
        // latter is a false invariant.
        let out = collect(&params(100_000, ProcessSort::Pid, false)).unwrap();
        assert!(!out.processes.is_empty());
        let self_pid = std::process::id();
        assert!(
            out.processes.iter().any(|p| p.pid == self_pid),
            "the current process (pid {self_pid}) must appear in the snapshot"
        );
    }

    #[test]
    fn cpu_desc_sort_is_monotonic() {
        let out = collect(&params(0, ProcessSort::CpuDesc, false)).unwrap();
        for win in out.processes.windows(2) {
            assert!(win[0].cpu_percent >= win[1].cpu_percent);
        }
    }

    #[test]
    fn memory_desc_sort_is_monotonic() {
        let out = collect(&params(0, ProcessSort::MemoryDesc, false)).unwrap();
        for win in out.processes.windows(2) {
            assert!(win[0].memory_bytes >= win[1].memory_bytes);
        }
    }

    #[test]
    fn pid_sort_is_ascending() {
        let out = collect(&params(0, ProcessSort::Pid, false)).unwrap();
        for win in out.processes.windows(2) {
            assert!(win[0].pid <= win[1].pid);
        }
    }

    #[test]
    fn explicit_limit_truncates_and_flags() {
        let full = collect(&params(0, ProcessSort::Pid, false)).unwrap();
        // Only meaningful when the host has more than one process (it always does).
        let out = collect(&params(1, ProcessSort::Pid, false)).unwrap();
        assert_eq!(out.processes.len(), 1);
        if full.processes.len() > 1 {
            assert!(out.truncated);
        }
    }

    #[test]
    fn command_line_is_redacted_when_requested() {
        // With command lines requested, at least one real process (e.g. the
        // test runner) has a non-empty cmd and must be flagged redacted; the
        // raw line itself is never emitted.
        let out = collect(&params(0, ProcessSort::CpuDesc, true)).unwrap();
        assert!(out.processes.iter().any(|p| p.command_line_redacted));

        // Without the request, nothing is flagged redacted.
        let plain = collect(&params(0, ProcessSort::CpuDesc, false)).unwrap();
        assert!(plain.processes.iter().all(|p| !p.command_line_redacted));
    }
}
