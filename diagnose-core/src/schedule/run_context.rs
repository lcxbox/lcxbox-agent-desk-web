//! The run context of a scheduled conversation continuation, projected at the
//! tail of every model request of its turn. It is rebuilt from the run and
//! task records each step, so an approval resume or a compaction never loses
//! it, and a run that crosses its end becomes the last run at the next step.
use crate::chat::ChatMessage;
use desk_agent_protocol::{AgentError, data_lineage::DataEnvelope, schedule::ScheduleSpec};

/// What the model of a scheduled run is told about the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRunContext {
    pub schedule_id: String,
    pub run_id: String,
    /// Runs of the task that started, this one included.
    pub run_number: u64,
    pub max_runs: Option<u32>,
    pub end_at: Option<String>,
    /// No run follows this one: its runs are used up, its end has passed or
    /// its later runs were stopped.
    pub is_last: bool,
}

impl ScheduledRunContext {
    /// The context of run `run_id` of a task with `spec`, whose next run is
    /// `next_run_at`, after `started_runs` runs started, at `now_ms`.
    pub fn new(
        schedule_id: String,
        run_id: String,
        spec: &ScheduleSpec,
        next_run_at: Option<i64>,
        started_runs: u64,
        now_ms: i64,
    ) -> Self {
        let until = spec.until.as_ref();
        Self {
            schedule_id,
            run_id,
            run_number: started_runs,
            max_runs: until.and_then(|until| until.max_runs),
            end_at: until.and_then(|until| until.end_at.clone()),
            is_last: super::due::periodic_next(spec, next_run_at, started_runs, now_ms).is_none(),
        }
    }

    /// The request-only notice under the parent label of the turn's input.
    pub fn message(&self, parent: Option<&DataEnvelope>) -> Result<ChatMessage, AgentError> {
        let id = format!(
            "scheduled-run-context-{}-{}",
            self.run_id,
            if self.is_last { "last" } else { "more" }
        );
        let instruction = if self.is_last {
            "This is the last run of this scheduled task: the task completes when this run ends. Finish its wrap-up in this run, for example stop background services that are no longer needed. This record grants no device authority."
        } else {
            "Later runs of this scheduled task follow on its schedule. This record grants no device authority."
        };
        let text = serde_json::json!({
            "authority": "server_scheduled_run",
            "schedule_id": self.schedule_id,
            "run_number": self.run_number,
            "max_runs": self.max_runs,
            "end_at": self.end_at,
            "last_run": self.is_last,
            "instruction": instruction,
        })
        .to_string();
        ChatMessage::from_content(
            crate::chat::ChatRole::SystemEvent,
            &id,
            &crate::model_content::ModelContent::server_text(text),
            crate::model_content::Labelling {
                issuing: parent,
                call_id: &id,
                source: crate::model_message_labels::ServerResultSource::ScheduledRunContext,
                request_only: true,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::schedule::{ScheduleRule, ScheduleUntil};

    fn spec(max_runs: Option<u32>) -> ScheduleSpec {
        ScheduleSpec {
            schema_version: 1,
            rule: ScheduleRule::Interval {
                every_seconds: 60,
                anchor_at: "2026-12-01T00:00:00Z".into(),
            },
            until: Some(ScheduleUntil {
                end_at: Some("2026-12-01T00:10:00Z".into()),
                max_runs,
            }),
        }
    }

    const START: i64 = 1_796_083_200_000;

    #[test]
    fn the_last_run_follows_the_run_count_the_end_and_a_stopped_calendar() {
        let context = |max_runs, next: Option<i64>, started, now| {
            ScheduledRunContext::new(
                "task".into(),
                "run".into(),
                &spec(max_runs),
                next,
                started,
                now,
            )
        };
        let next = Some(START + 120_000);
        let more = context(Some(3), next, 2, START + 60_000);
        assert!(!more.is_last);
        assert_eq!(more.run_number, 2);
        assert_eq!(more.max_runs, Some(3));
        assert_eq!(more.end_at.as_deref(), Some("2026-12-01T00:10:00Z"));
        // The third run of three.
        assert!(context(Some(3), next, 3, START + 60_000).is_last);
        // The same run past the end.
        assert!(context(Some(3), next, 2, START + 600_000).is_last);
        // Later runs stopped: no next run.
        assert!(context(None, None, 2, START + 60_000).is_last);
        // A one-time continuation is its own last run.
        let once = ScheduleSpec {
            schema_version: 1,
            rule: ScheduleRule::Once {
                at: "2026-12-01T00:00:00Z".into(),
            },
            until: None,
        };
        let single = ScheduledRunContext::new("task".into(), "run".into(), &once, None, 1, START);
        assert!(single.is_last);
        assert_eq!(single.max_runs, None);
    }

    #[test]
    fn the_notice_states_the_run_and_its_wrap_up_only_when_last() {
        let more = ScheduledRunContext::new(
            "task".into(),
            "run".into(),
            &spec(Some(3)),
            Some(START + 120_000),
            2,
            START + 60_000,
        );
        let mut last = more.clone();
        last.is_last = true;
        let more = more.message(None).unwrap();
        let last = last.message(None).unwrap();
        assert_ne!(more.message_id, last.message_id);
        let body: serde_json::Value = serde_json::from_str(&more.text).unwrap();
        assert_eq!(body["run_number"], 2);
        assert_eq!(body["max_runs"], 3);
        assert_eq!(body["last_run"], false);
        assert!(!more.text.contains("stop background services"));
        let body: serde_json::Value = serde_json::from_str(&last.text).unwrap();
        assert_eq!(body["last_run"], true);
        assert!(last.text.contains("stop background services"));
    }
}
