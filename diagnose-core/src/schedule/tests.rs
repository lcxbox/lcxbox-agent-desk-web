use super::*;

#[test]
fn publication_and_preview_share_strict_future_semantics() {
    let rule = spec(ScheduleRule::Once {
        at: "2026-09-07T06:00:00Z".into(),
    });
    let at = ms("2026-09-07T06:00:00Z");
    assert!(validate_publication(&rule, at - 1, true).is_ok());
    assert!(validate_publication(&rule, at, true).is_err());
    assert_eq!(preview(&rule, at - 1, 5), Ok(vec![at]));
    assert!(preview(&rule, at - 1, 6).is_err());
    let daily = spec(ScheduleRule::Daily {
        utc_time: "06:00:00".into(),
    });
    assert!(validate_publication(&daily, at, true).is_err());
    assert!(validate_publication(&daily, at, false).is_ok());
    assert_eq!(
        preview(&daily, at - 1, 3),
        Ok(vec![at, at + 86_400_000, at + 172_800_000])
    );
}

fn ms(value: &str) -> i64 {
    millis(absolute(value).unwrap())
}
fn spec(rule: ScheduleRule) -> ScheduleSpec {
    ScheduleSpec {
        until: None,
        schema_version: 1,
        rule,
    }
}

#[test]
fn utc_daily_is_strictly_future_at_and_inside_the_due_second() {
    let rule = spec(ScheduleRule::Daily {
        utc_time: "06:00:00".into(),
    });
    let due = ms("2026-09-07T06:00:00Z");
    assert_eq!(next_after(&rule, due - 1), Ok(Some(due)));
    assert_eq!(next_after(&rule, due), Ok(Some(due + 86_400_000)));
    assert_eq!(next_after(&rule, due + 999), Ok(Some(due + 86_400_000)));
}

#[test]
fn weekly_uses_utc_weekdays_and_crosses_year_boundary() {
    let rule = spec(ScheduleRule::Weekly {
        weekdays: vec![1],
        utc_time: "01:00:00".into(),
    });
    assert_eq!(
        next_after(&rule, ms("2026-12-31T23:59:59Z")),
        Ok(Some(ms("2027-01-04T01:00:00Z")))
    );
}

#[test]
fn interval_is_anchored_and_never_based_on_completion() {
    let anchor = ms("2026-09-07T00:00:00Z");
    let rule = spec(ScheduleRule::Interval {
        every_seconds: 7200,
        anchor_at: "2026-09-07T00:00:00Z".into(),
    });
    assert_eq!(next_after(&rule, anchor - 1), Ok(Some(anchor)));
    assert_eq!(next_after(&rule, anchor), Ok(Some(anchor + 7_200_000)));
    assert_eq!(
        next_after(&rule, anchor + 7_200_001),
        Ok(Some(anchor + 14_400_000))
    );
}

#[test]
fn once_normalizes_offset_and_exhausts_without_repeating() {
    let rule = normalize(&spec(ScheduleRule::Once {
        at: "2026-09-07T14:00:00+08:00".into(),
    }))
    .unwrap();
    assert_eq!(
        rule.rule,
        ScheduleRule::Once {
            at: "2026-09-07T06:00:00Z".into()
        }
    );
    assert_eq!(next_after(&rule, ms("2026-09-07T06:00:00Z")), Ok(None));
}

#[test]
fn invalid_or_ambiguous_wire_rules_are_rejected() {
    for raw in [
        r#"{"schema_version":1,"rule":{"kind":"daily","local_time":"14:00:00","timezone":"Asia/Shanghai"}}"#,
        r#"{"schema_version":1,"rule":{"kind":"daily","utc_time":"14:00:00","timezone":"UTC"}}"#,
        r#"{"schema_version":1,"rule":{"kind":"cron","expression":"* * * * *"}}"#,
        r#"{"schema_version":1,"schema_version":1,"rule":{"kind":"daily","utc_time":"14:00:00"}}"#,
    ] {
        assert!(parse_json(raw).is_err(), "{raw}");
    }
    assert_eq!(
        normalize(&ScheduleSpec {
            until: None,
            schema_version: 2,
            rule: ScheduleRule::Daily {
                utc_time: "00:00:00".into()
            }
        }),
        Err(ScheduleError::UnsupportedVersion)
    );
    for time in ["1:00:00", "24:00:00", "23:59:60", "06:00:00Z", "é:00:00"] {
        assert!(
            normalize(&spec(ScheduleRule::Daily {
                utc_time: time.into()
            }))
            .is_err()
        );
    }
    for at in [
        "2026-09-07T14:00:00",
        "2026-09-07T14:00:00.000Z",
        "2016-12-31T23:59:60Z",
        "2026-09-07T14:00:00+24:00",
    ] {
        assert!(normalize(&spec(ScheduleRule::Once { at: at.into() })).is_err());
    }
}

#[test]
fn limits_sorting_and_overflow_fail_closed() {
    for weekdays in [vec![], vec![0], vec![8], vec![1, 1]] {
        assert_eq!(
            normalize(&spec(ScheduleRule::Weekly {
                weekdays,
                utc_time: "00:00:00".into()
            })),
            Err(ScheduleError::InvalidWeekdays)
        );
    }
    let rule = spec(ScheduleRule::Weekly {
        weekdays: vec![5, 1, 3],
        utc_time: "00:00:00".into(),
    });
    assert_eq!(
        normalize(&rule).unwrap().rule,
        ScheduleRule::Weekly {
            weekdays: vec![1, 3, 5],
            utc_time: "00:00:00".into()
        }
    );
    let rule = spec(ScheduleRule::Daily {
        utc_time: "00:00:00".into(),
    });
    assert_eq!(
        next_after(&rule, ms("9999-12-31T23:59:59Z")),
        Err(ScheduleError::OutOfRange)
    );
    assert_eq!(next_after(&rule, i64::MAX), Err(ScheduleError::OutOfRange));
    assert!(parse_json(&" ".repeat(MAX_SCHEDULE_SPEC_BYTES + 1)).is_err());
}

#[test]
fn task_requirement_limit_matches_unicode_character_input() {
    use desk_agent_protocol::schedule::*;
    let mut draft = ScheduleCreation {
        time_confirmation: None,
        client_create_key: "key".into(),
        kind: ScheduledTaskKind::FreshTask,
        target_device_id: "device".into(),
        title: "Task".into(),
        prompt: "x".repeat(MAX_SCHEDULE_PROMPT_CHARS),
        locale: None,
        model_id: None,
        spec: spec(ScheduleRule::Daily {
            utc_time: "06:00:00".into(),
        }),
        source_conversation_id: None,
        requirement_revision: None,
        creation_source: ScheduleCreationSource::Manual,
    };
    assert!(normalize_creation(&draft).is_ok());
    draft.prompt.push('x');
    assert_eq!(
        normalize_creation(&draft),
        Err(ScheduleError::InvalidCreation)
    );
    draft.prompt = "中".repeat(MAX_SCHEDULE_PROMPT_CHARS);
    assert!(normalize_creation(&draft).is_ok());
    draft.prompt.push('中');
    assert_eq!(
        normalize_creation(&draft),
        Err(ScheduleError::InvalidCreation)
    );
}

mod periodic {
    use super::*;
    use desk_agent_protocol::schedule::{
        LocalScheduleRule, ScheduleCreation, ScheduleCreationSource, ScheduleTimeConfirmation,
        ScheduleTimeConversion, ScheduleUntil, ScheduledTaskKind,
    };

    fn until(end_at: Option<&str>, max_runs: Option<u32>) -> Option<ScheduleUntil> {
        Some(ScheduleUntil {
            end_at: end_at.map(Into::into),
            max_runs,
        })
    }

    fn bounded(rule: ScheduleRule, bound: Option<ScheduleUntil>) -> ScheduleSpec {
        ScheduleSpec {
            schema_version: 1,
            rule,
            until: bound,
        }
    }

    fn every_minute_from(anchor_at: &str) -> ScheduleRule {
        ScheduleRule::Interval {
            every_seconds: 60,
            anchor_at: anchor_at.into(),
        }
    }

    fn relative(every_seconds: Option<u32>) -> ScheduleRule {
        ScheduleRule::AfterConfirmation {
            delay_seconds: 300,
            every_seconds,
        }
    }

    fn resume(spec: ScheduleSpec, creation_source: ScheduleCreationSource) -> ScheduleCreation {
        ScheduleCreation {
            time_confirmation: None,
            client_create_key: "key".into(),
            kind: ScheduledTaskKind::ConversationResume,
            target_device_id: "device".into(),
            title: "Sample".into(),
            prompt: "Sample the service".into(),
            locale: None,
            model_id: None,
            spec,
            source_conversation_id: Some("chat".into()),
            requirement_revision: Some(1),
            creation_source,
        }
    }

    #[test]
    fn until_must_bound_a_recurring_rule_with_at_least_one_limit() {
        let interval = every_minute_from("2026-09-07T06:00:00Z");
        for bad in [
            until(None, None),
            until(None, Some(0)),
            until(Some("2026-09-07"), None),
        ] {
            assert!(normalize(&bounded(interval.clone(), bad)).is_err());
        }
        for rule in [
            ScheduleRule::Once {
                at: "2026-09-07T06:00:00Z".into(),
            },
            relative(None),
            ScheduleRule::Daily {
                utc_time: "06:00:00".into(),
            },
        ] {
            assert_eq!(
                normalize(&bounded(rule, until(None, Some(3)))),
                Err(ScheduleError::InvalidUntil)
            );
        }
        // An explicit offset is normalized to a whole-second UTC instant.
        let normalized = normalize(&bounded(
            interval,
            until(Some("2026-09-07T14:00:00+08:00"), Some(3)),
        ))
        .unwrap();
        assert_eq!(
            normalized.until,
            until(Some("2026-09-07T06:00:00Z"), Some(3))
        );
        assert!(normalize(&bounded(relative(Some(59)), until(None, Some(1)))).is_err());
        assert!(normalize(&bounded(relative(Some(60)), until(None, Some(1)))).is_ok());
        // A recurring draft without until is not a valid publication.
        assert!(validate_publication(&spec(relative(Some(60))), 1_000_000, true).is_err());
    }

    #[test]
    fn only_an_ai_proposal_creates_a_recurring_continuation() {
        let periodic = [
            bounded(relative(Some(600)), until(None, Some(3))),
            bounded(
                every_minute_from("2099-01-01T00:00:00Z"),
                until(Some("2099-01-02T00:00:00Z"), None),
            ),
        ];
        for spec in periodic {
            assert!(
                normalize_creation(&resume(spec.clone(), ScheduleCreationSource::AiProposal))
                    .is_ok()
            );
            assert_eq!(
                normalize_creation(&resume(spec.clone(), ScheduleCreationSource::Manual)),
                Err(ScheduleError::InvalidCreation)
            );
            // A fresh task never carries until.
            let mut fresh = resume(spec, ScheduleCreationSource::AiProposal);
            fresh.kind = ScheduledTaskKind::FreshTask;
            fresh.source_conversation_id = None;
            fresh.requirement_revision = None;
            fresh.spec.rule = every_minute_from("2099-01-01T00:00:00Z");
            assert_eq!(
                normalize_creation(&fresh),
                Err(ScheduleError::InvalidCreation)
            );
            fresh.spec.until = None;
            assert!(normalize_creation(&fresh).is_ok());
        }
        // One-time continuations stay available to both sources; a recurring
        // rule without until is not one.
        for source in [
            ScheduleCreationSource::Manual,
            ScheduleCreationSource::AiProposal,
        ] {
            assert!(normalize_creation(&resume(spec(relative(None)), source)).is_ok());
            assert!(normalize_creation(&resume(spec(relative(Some(600))), source)).is_err());
            assert!(
                normalize_creation(&resume(
                    spec(every_minute_from("2099-01-01T00:00:00Z")),
                    source
                ))
                .is_err()
            );
        }
        assert!(one_time_resume(&spec(relative(None))));
        assert!(!one_time_resume(&spec(relative(Some(600)))));
        assert!(!one_time_resume(&bounded(
            every_minute_from("2099-01-01T00:00:00Z"),
            until(None, Some(1))
        )));
    }

    #[test]
    fn a_relative_recurring_draft_anchors_at_each_publication_clock() {
        let draft = bounded(relative(Some(600)), until(None, Some(3)));
        for now in [1_000_000, 9_000_123] {
            let published = validate_publication(&draft, now, true).unwrap();
            let first = (now + 300_000 + 999) / 1000 * 1000;
            assert_eq!(
                published.rule,
                ScheduleRule::Interval {
                    every_seconds: 600,
                    anchor_at: format!("{}Z", utc_at(first).unwrap()),
                }
            );
            assert_eq!(published.until, until(None, Some(3)));
            assert_eq!(next_after(&published, now), Ok(Some(first)));
            assert_eq!(next_after(&published, first), Ok(Some(first + 600_000)));
        }
        // A fresh task cannot use the relative draft.
        assert!(validate_publication(&draft, 1_000_000, false).is_err());
    }

    #[test]
    fn a_published_continuation_needs_a_future_slot_before_its_end() {
        let at = ms("2026-09-07T06:00:00Z");
        let ended = bounded(
            every_minute_from("2026-09-07T06:00:00Z"),
            until(Some("2026-09-07T06:00:00Z"), None),
        );
        assert!(validate_publication(&ended, at - 1, true).is_err());
        let one_slot = bounded(
            every_minute_from("2026-09-07T06:00:00Z"),
            until(Some("2026-09-07T06:00:01Z"), None),
        );
        assert_eq!(
            validate_publication(&one_slot, at - 1, true),
            Ok(one_slot.clone())
        );
        assert!(validate_publication(&one_slot, at, true).is_err());
        // Out-of-range intervals stay invalid.
        assert!(
            validate_publication(
                &bounded(
                    ScheduleRule::Interval {
                        every_seconds: MAX_INTERVAL_SECONDS + 1,
                        anchor_at: "2026-09-07T06:00:00Z".into()
                    },
                    until(None, Some(1))
                ),
                at - 1,
                true
            )
            .is_err()
        );
    }

    #[test]
    fn the_calendar_stops_before_end_at() {
        let anchor = ms("2026-09-07T06:00:00Z");
        let rule = bounded(
            every_minute_from("2026-09-07T06:00:00Z"),
            until(Some("2026-09-07T06:03:00Z"), None),
        );
        assert_eq!(
            next_after(&rule, anchor + 60_000),
            Ok(Some(anchor + 120_000))
        );
        // The slot at end_at itself is excluded.
        assert_eq!(next_after(&rule, anchor + 120_000), Ok(None));
        assert_eq!(
            preview(&rule, anchor - 1, 5),
            Ok(vec![anchor, anchor + 60_000, anchor + 120_000])
        );
        assert_eq!(
            timezone::upcoming_runs(&rule, anchor + 60_000),
            Ok(vec!["2026-09-07T06:02:00Z".to_string()])
        );
        // Offline catch-up long after the end counts only the legal slots and
        // reports the last one as the newest.
        let window = due::due_window(&rule, anchor - 1, anchor + 3_600_000).unwrap();
        assert_eq!(window.due_count, 3);
        assert_eq!(window.latest_at, Some(anchor + 120_000));
        assert_eq!(window.next_at, None);
        let window = due::due_window(&rule, anchor + 60_000, anchor + 150_000).unwrap();
        assert_eq!(window.due_count, 1);
        assert_eq!(window.latest_at, Some(anchor + 120_000));
        assert_eq!(window.next_at, None);
        // Before the end, next_at follows the real clock.
        let window = due::due_window(&rule, anchor - 1, anchor + 30_000).unwrap();
        assert_eq!(window.due_count, 1);
        assert_eq!(window.next_at, Some(anchor + 60_000));
        // Nothing is due once the cursor passed the last legal slot.
        let window = due::due_window(&rule, anchor + 120_000, anchor + 600_000).unwrap();
        assert_eq!(window.due_count, 0);
        assert_eq!(window.latest_at, None);
    }

    #[test]
    fn periodic_next_ends_on_started_runs_or_end_at() {
        let end = ms("2026-09-07T06:03:00Z");
        let rule = bounded(
            every_minute_from("2026-09-07T06:00:00Z"),
            until(Some("2026-09-07T06:03:00Z"), Some(2)),
        );
        let next = Some(end - 60_000);
        assert!(!due::runs_exhausted(&rule, 1));
        assert!(due::runs_exhausted(&rule, 2));
        assert!(!due::past_end(&rule, end - 1));
        assert!(due::past_end(&rule, end));
        assert_eq!(due::periodic_next(&rule, next, 1, end - 1), next);
        assert_eq!(due::periodic_next(&rule, next, 2, end - 1), None);
        assert_eq!(due::periodic_next(&rule, next, 1, end), None);
        assert_eq!(due::periodic_next(&rule, None, 0, end - 1), None);
        // Without until only the calendar decides.
        let once = spec(ScheduleRule::Once {
            at: "2026-09-07T06:00:00Z".into(),
        });
        assert!(!due::runs_exhausted(&once, u64::MAX));
        assert!(!due::past_end(&once, i64::MAX));
        assert_eq!(due::periodic_next(&once, next, 9, end), next);
    }

    #[test]
    fn a_local_interval_with_until_keeps_its_confirmation_checked() {
        let input = ScheduleTimeConversion {
            timezone: "Asia/Shanghai".into(),
            reference_date: "2099-09-07".into(),
            local_time: "14:00:00".into(),
            fold: None,
            rule: LocalScheduleRule::Interval { every_seconds: 600 },
        };
        let converted = timezone::convert(&input).unwrap();
        let confirmation = ScheduleTimeConfirmation {
            input,
            conversion_version: converted.conversion_version.clone(),
        };
        let mut draft = resume(
            bounded(converted.spec.rule.clone(), until(None, Some(3))),
            ScheduleCreationSource::AiProposal,
        );
        draft.time_confirmation = Some(confirmation.clone());
        assert_eq!(
            normalize_creation(&draft).unwrap().spec.until,
            until(None, Some(3))
        );
        let mut stale = confirmation;
        stale.conversion_version.push_str("-stale");
        draft.time_confirmation = Some(stale);
        assert_eq!(normalize_creation(&draft), Err(ScheduleError::InvalidTime));
    }
}
