//! Live documents are bound by approved reads only, and the on-demand input
//! monitor neither changes readiness nor drops identity-checked references.

use super::*;

fn all_switches_on() -> ComputerUseSettings {
    ComputerUseSettings {
        enabled: true,
        observe: true,
        office_semantic: true,
        iwork_semantic: true,
        browser_semantic: true,
        communication_handoff: true,
        communication_send: true,
        generic_semantic_ui: true,
        raw_input_fallback: true,
        ..ComputerUseSettings::default()
    }
}

fn placeholder(broker: &ComputerUseBroker, application: FrontDocumentApplication) -> ObjectRef {
    let object_kind = match application {
        FrontDocumentApplication::Excel => ObjectKind::OfficeDocument,
        FrontDocumentApplication::Numbers => ObjectKind::Range,
        FrontDocumentApplication::Pages => ObjectKind::Document,
        FrontDocumentApplication::Keynote => ObjectKind::Slide,
    };
    broker.issue_ref_for_tests(object_kind, ResolvedObject::FrontDocument { application })
}

fn numbers_cell(before: &str) -> ResolvedObject {
    ResolvedObject::IworkNumbersCell {
        document_identity_sha256: "document-a".into(),
        sheet_name: "Sheet 1".into(),
        table_name: "Table 1".into(),
        cell_address: "A1".into(),
        before_sha256: before.into(),
    }
}

fn office_params(document: Option<ObjectRef>) -> OfficeInspectParams {
    OfficeInspectParams {
        document,
        selection_only: true,
        max_objects: 4,
        max_bytes: 4096,
    }
}

#[test]
fn readiness_with_every_switch_on_observes_no_user_document() {
    let broker = ComputerUseBroker::new();
    let ceiling = all_switches_on();
    let before = user_document_accesses();
    let placeholders = broker.document_placeholders(&ceiling, true, "test-incarnation", true);
    let readiness = broker.readiness(&ceiling, true, true);
    readiness.validate().unwrap();
    assert_eq!(user_document_accesses(), before);
    // Whatever readiness issues for a live document is an unbound placeholder.
    for reference in placeholders
        .office
        .iter()
        .chain(placeholders.numbers.0.iter())
        .chain(placeholders.pages.0.iter())
        .chain(placeholders.keynote.0.iter())
    {
        assert!(matches!(
            broker.resolve_stored(reference).unwrap(),
            ResolvedObject::FrontDocument { .. }
        ));
    }
}

#[test]
fn the_access_counter_sees_a_read_that_binds_a_placeholder() {
    // Reverse check for the test above: the counted entry points are the ones
    // a real document read goes through.
    let broker = ComputerUseBroker::new();
    let ceiling = all_switches_on();
    let excel = placeholder(&broker, FrontDocumentApplication::Excel);
    let before = user_document_accesses();
    let error = broker
        .office_document_filter(&office_params(Some(excel)), &ceiling)
        .expect_err("no Excel add-in is paired in tests");
    assert_eq!(error.kind, AgentErrorKind::SessionUnavailable);
    assert_eq!(user_document_accesses(), before + 1);
    #[cfg(target_os = "macos")]
    {
        let numbers = placeholder(&broker, FrontDocumentApplication::Numbers);
        let _ = broker.inspect_iwork(
            super::super::macos_iwork_adapter::IworkApplication::Numbers,
            &LiveDocumentInspectParams {
                target: Some(numbers),
                batch_file: None,
                max_bytes: 4096,
            },
            &ceiling,
        );
        assert_eq!(user_document_accesses(), before + 2);
    }
}

#[test]
fn excel_placeholders_are_issued_only_where_the_office_bridge_runs() {
    let broker = ComputerUseBroker::new();
    let placeholders =
        broker.document_placeholders(&all_switches_on(), true, "test-incarnation", true);
    assert_eq!(placeholders.office.is_some(), cfg!(windows));
    let unconfigured =
        broker.document_placeholders(&all_switches_on(), true, "test-incarnation", false);
    assert!(unconfigured.office.is_none());
    let readiness = broker.readiness(&all_switches_on(), true, true);
    readiness.validate().unwrap();
    if !cfg!(windows) {
        assert!(
            !readiness
                .context_references
                .iter()
                .any(|reference| reference.capability == Capability::OfficeDocumentInspect)
        );
    }
}

#[test]
fn a_front_document_placeholder_freezes_on_first_read() {
    let broker = ComputerUseBroker::new();
    let reference = placeholder(&broker, FrontDocumentApplication::Numbers);
    let unread = placeholder(&broker, FrontDocumentApplication::Pages);
    // Writes never bind a placeholder.
    let error = broker.resolve_ref(&reference).unwrap_err();
    assert_eq!(error.kind, AgentErrorKind::InvalidInput);
    assert!(error.message.contains("read this document"));

    let mut observations = 0;
    let bound = broker
        .resolve_front_document(&reference, |application| {
            observations += 1;
            assert_eq!(application, FrontDocumentApplication::Numbers);
            Ok(numbers_cell("before"))
        })
        .unwrap();
    assert_eq!(bound, numbers_cell("before"));
    let again = broker
        .resolve_front_document(&reference, |_| {
            observations += 1;
            Ok(numbers_cell("another document"))
        })
        .unwrap();
    assert_eq!(again, numbers_cell("before"));
    assert_eq!(observations, 1);
    assert_eq!(
        broker.resolve_ref(&reference).unwrap(),
        numbers_cell("before")
    );

    // An unread placeholder holds no content and survives a person's input.
    broker.note_external_input();
    assert!(
        broker
            .resolve_front_document(&unread, |_| Ok(numbers_cell("pages")))
            .is_ok()
    );
}

#[test]
fn frozen_iwork_references_are_invalidated_by_human_input() {
    let broker = ComputerUseBroker::new();
    let reference = placeholder(&broker, FrontDocumentApplication::Numbers);
    broker
        .resolve_front_document(&reference, |_| Ok(numbers_cell("before")))
        .unwrap();
    broker.note_external_input();
    assert!(broker.resolve_ref(&reference).is_err());
}

#[test]
fn a_frozen_excel_document_survives_input_but_rejects_a_changed_workbook() {
    let broker = ComputerUseBroker::new();
    let ceiling = all_switches_on();
    let reference = placeholder(&broker, FrontDocumentApplication::Excel);
    let bound = broker
        .resolve_front_document(&reference, |_| {
            Ok(ResolvedObject::OfficeDocument {
                document_url_hash: "workbook-a".into(),
            })
        })
        .unwrap();
    assert_eq!(
        bound,
        ResolvedObject::OfficeDocument {
            document_url_hash: "workbook-a".into(),
        }
    );
    broker.note_external_input();
    assert_eq!(broker.resolve_ref(&reference).unwrap(), bound);
    let before = user_document_accesses();
    assert_eq!(
        broker
            .office_document_filter(&office_params(Some(reference.clone())), &ceiling)
            .unwrap()
            .as_deref(),
        Some("workbook-a"),
        "a bound document asks the bridge nothing"
    );
    assert_eq!(user_document_accesses(), before);
    let error = broker
        .project_excel_selection(
            &office_params(Some(reference)),
            &ceiling,
            super::super::office_bridge_observer::ExcelSelectionObservation {
                document_url_hash: "workbook-b".into(),
                address: "Sheet1!A1".into(),
                row_count: 1,
                column_count: 1,
                cells: Vec::new(),
            },
        )
        .unwrap_err();
    assert!(error.message.contains("changed during observation"));
}

#[cfg(target_os = "macos")]
#[test]
fn a_write_without_a_read_does_nothing() {
    let broker = ComputerUseBroker::new();
    let ceiling = all_switches_on();
    let reference = placeholder(&broker, FrontDocumentApplication::Numbers);
    let action = ComputerActionKind::SpreadsheetLive(
        desk_agent_protocol::computer_use::SpreadsheetLivePatchAction::SetCellNumber {
            value: "1".into(),
        },
    );
    let before = user_document_accesses();
    let preflight = broker
        .preflight_iwork_action(&reference, &action, &ceiling)
        .unwrap_err();
    assert!(preflight.message.contains("read this document"));
    let execute = broker
        .execute_iwork_action(&reference, &action, &ceiling, &|| Ok(()))
        .err()
        .unwrap();
    assert!(execute.message.contains("read this document"));
    assert_eq!(user_document_accesses(), before);
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn input_ownership_flag_does_not_change_readiness() {
    let broker = ComputerUseBroker::new();
    let ceiling = all_switches_on();
    broker.set_input_ownership_ready(false);
    let stopped = broker.readiness(&ceiling, true, true);
    broker.set_input_ownership_ready(true);
    let running = broker.readiness(&ceiling, true, true);
    assert_eq!(stopped.capabilities, running.capabilities);
    assert_eq!(stopped.revision, running.revision);
}

#[test]
fn a_cold_start_preempts_only_interactive_leases() {
    for scope in [
        WriterLeaseScope::InteractiveSession,
        WriterLeaseScope::BackgroundApplication,
        WriterLeaseScope::FileWorker,
    ] {
        let outcome = |cold_start: bool| {
            let broker = ComputerUseBroker::new();
            let incarnation = broker.activate_session_for_tests();
            broker
                .acquire_writer_lease(WriterLeaseRequest {
                    scope,
                    work_id: "work".into(),
                    action_request_id: "action".into(),
                    execution_generation: "generation".into(),
                    interactive_session_incarnation: incarnation,
                    approved_actor_id: "actor".into(),
                    expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(30),
                })
                .unwrap();
            if cold_start {
                broker.note_monitor_started();
            } else {
                broker.note_external_input();
            }
            broker
                .require_writer_lease("generation")
                .map(|_| ())
                .map_err(|error| error.kind)
        };
        let cold = outcome(true);
        assert_eq!(cold, outcome(false), "{scope:?}");
        assert_eq!(
            cold.is_ok(),
            scope != WriterLeaseScope::InteractiveSession,
            "{scope:?}"
        );
    }
}

#[test]
fn a_cold_start_keeps_the_mail_handler_reference_but_input_does_not() {
    let broker = ComputerUseBroker::new();
    let handler = broker.issue_ref_for_tests(
        ObjectKind::Application,
        ResolvedObject::Application {
            window_handle: 0,
            process_id: 0,
            image_path: "/Applications/Mail.app".into(),
            process_started_at: None,
        },
    );
    let range = broker.issue_ref_for_tests(
        ObjectKind::Range,
        ResolvedObject::Range {
            document_url_hash: "workbook".into(),
            address: "Sheet1!A1".into(),
        },
    );
    broker.note_monitor_started();
    assert!(broker.resolve_ref(&handler).is_ok());
    assert!(broker.resolve_ref(&range).is_err());
    broker.note_external_input();
    assert!(broker.resolve_ref(&handler).is_err());
}

#[cfg(windows)]
#[test]
fn a_cold_start_keeps_an_in_flight_file_batch() {
    let broker = ComputerUseBroker::new();
    let batch = broker.issue_ref_for_tests(
        ObjectKind::Range,
        ResolvedObject::ExcelBatch {
            source_file: ObjectRef {
                token: "file".into(),
                snapshot_id: "snapshot".into(),
                object_kind: ObjectKind::File,
                expires_at: "2099-01-01T00:00:00Z".into(),
            },
            source_sha256: "a".repeat(64),
            source_byte_len: 10,
            sheet_name: "Sheet1".into(),
            cell_address: "A1".into(),
        },
    );
    broker.note_monitor_started();
    assert!(broker.resolve_ref(&batch).is_ok());
    broker.note_external_input();
    assert!(broker.resolve_ref(&batch).is_err());
}
