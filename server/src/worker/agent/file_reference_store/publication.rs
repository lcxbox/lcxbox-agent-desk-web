//! Preserve publication outcome through the dispatcher instead of flattening
//! a possibly-created file into an ordinary retryable failure message.
use super::*;
use desk_agent_protocol::computer_use::{
    ComputerActionOutput, ComputerActionResultClass, ComputerActionStepFact,
    CreatedFileArtifactOutput,
};

#[derive(Debug)]
pub(crate) struct Failure {
    pub class: ComputerActionResultClass,
    pub message: String,
}

pub(crate) type Receipt = (
    ComputerActionResultClass,
    Vec<ComputerActionStepFact>,
    Option<String>,
    Option<ComputerActionOutput>,
);

pub(crate) fn receipt(result: Result<(CreatedTextArtifact, &str), Failure>) -> Receipt {
    let (artifact, media_type) = match result {
        Ok(value) => value,
        Err(failure) => return (failure.class, vec![], Some(failure.message), None),
    };
    let output = CreatedFileArtifactOutput {
        file: artifact.file.clone(),
        file_name: artifact.file_name.clone(),
        media_type: media_type.into(),
        size_bytes: artifact.byte_len,
        digest_sha256: artifact.sha256.clone(),
        content: desk_agent_protocol::data_lineage::ContentRef::Artifact {
            artifact_id: artifact.file.token.clone(),
            sha256: artifact.sha256.clone(),
            size_bytes: artifact.byte_len,
            media_type: media_type.into(),
        },
    };
    if output.validate().is_err() {
        // Publication already returned a created file. A malformed projection
        // must not panic and lose the receipt or imply that retrying is safe.
        return (
            ComputerActionResultClass::OutcomeUnknown,
            vec![ComputerActionStepFact {
                index: 0,
                changed: true,
                verified: false,
                summary: "file created but its artifact receipt could not be validated".into(),
            }],
            Some("Artifact receipt is invalid; check the output directory before retrying".into()),
            None,
        );
    }
    (
        ComputerActionResultClass::Verified,
        vec![ComputerActionStepFact {
            index: 0, changed: true, verified: true,
            summary: format!("created {} ({} bytes, sha256={})", artifact.file_name, artifact.byte_len, artifact.sha256),
        }],
        Some("artifact created with create-new semantics and verified by independent handle read-back".into()),
        Some(ComputerActionOutput::FileArtifact(output)),
    )
}
impl Failure {
    pub fn unknown(message: String) -> Self {
        Self {
            class: ComputerActionResultClass::OutcomeUnknown,
            message,
        }
    }
}
impl From<AgentError> for Failure {
    fn from(error: AgentError) -> Self {
        Self {
            class: ComputerActionResultClass::Failed,
            message: error.message,
        }
    }
}
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            class: ComputerActionResultClass::Failed,
            message,
        }
    }
}

pub(crate) fn create_binary_artifact(
    directory: &ObjectRef,
    name: &str,
    bytes: &[u8],
) -> Result<CreatedTextArtifact, Failure> {
    #[cfg(windows)]
    {
        super::windows_publish::publish_artifact(directory, name, bytes).map_err(|failure| {
            match failure {
                super::windows_publish::PublishFailure::NotCreated(error) => error.into(),
                super::windows_publish::PublishFailure::OutcomeUnknown(error) => {
                    Failure::unknown(error.message)
                }
            }
        })
    }
    #[cfg(target_os = "macos")]
    {
        let mut published = false;
        super::unix_publish::publish(directory, name, bytes, &mut published).map_err(|error| {
            if published {
                Failure::unknown(error.message)
            } else {
                error.into()
            }
        })
    }
    #[cfg(target_os = "linux")]
    {
        let mut publication_attempted = false;
        super::unix_publish::publish(directory, name, bytes, &mut publication_attempted).map_err(
            |error| {
                if publication_attempted {
                    Failure::unknown(error.message)
                } else {
                    error.into()
                }
            },
        )
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    super::create_binary_artifact(directory, name, bytes).map_err(Failure::from)
}

pub(crate) fn create_document_artifact(
    directory: &ObjectRef,
    name: &str,
    bytes: &[u8],
) -> Result<CreatedTextArtifact, Failure> {
    if bytes.len() > 32 * 1024 * 1024 {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "converted document exceeds the 32 MiB output ceiling",
            false,
        )
        .into());
    }
    #[cfg(windows)]
    {
        super::windows_publish::publish_document(directory, name, bytes).map_err(|failure| {
            match failure {
                super::windows_publish::PublishFailure::NotCreated(error) => error.into(),
                super::windows_publish::PublishFailure::OutcomeUnknown(error) => {
                    Failure::unknown(error.message)
                }
            }
        })
    }
    #[cfg(target_os = "macos")]
    {
        let mut published = false;
        super::unix_publish::publish_with_limit(
            directory,
            name,
            bytes,
            32 * 1024 * 1024,
            &mut published,
        )
        .map_err(|error| {
            if published {
                Failure::unknown(error.message)
            } else {
                error.into()
            }
        })
    }
    #[cfg(target_os = "linux")]
    {
        let mut publication_attempted = false;
        super::unix_publish::publish_with_limit(
            directory,
            name,
            bytes,
            32 * 1024 * 1024,
            &mut publication_attempted,
        )
        .map_err(|error| {
            if publication_attempted {
                Failure::unknown(error.message)
            } else {
                error.into()
            }
        })
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = (directory, name, bytes);
        Err(Failure::from(
            "document publication is unavailable on this platform".to_string(),
        ))
    }
}

#[cfg(test)]
pub(super) fn create_text_artifact(
    directory: &ObjectRef,
    name: &str,
    text: &str,
) -> Result<CreatedTextArtifact, Failure> {
    validate_text_content(text)?;
    create_binary_artifact(directory, name, text.as_bytes())
}

fn validate_text_content(text: &str) -> Result<(), Failure> {
    if text.len() > 64 * 1024 {
        return Err(error(
            AgentErrorKind::OutputLimitExceeded,
            "artifact content exceeds the 64 KiB text artifact ceiling",
            false,
        )
        .into());
    }
    crate::redacted_placeholder::refuse_write(text)?;
    Ok(())
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn create_recoverable(
    directory: &ObjectRef,
    name: &str,
    text: &str,
    context: &super::text_recovery_context::RecoveryContext,
    commit_guard: impl Fn() -> Result<(), AgentError>,
) -> Result<Receipt, Failure> {
    use super::text_recovery_context::{RecoveryContext, digest, now_ms};
    use desk_agent_protocol::computer_use::TextCreateOutput;
    use desk_file_recovery::{ChangeState, CreatedFile, MaterialState, RecordKind};

    validate_text_content(text)?;
    let mut vault = context.open_vault()?;
    let existing = vault
        .operation_record(
            &context.scope,
            &context.conversation_id,
            &context.operation_id,
        )
        .map_err(|cause| io_error("read creation record", cause))?;
    let media_type = "text/plain;charset=utf-8";
    let report = |mut receipt: Receipt, record: &desk_file_recovery::Record| {
        let artifact = match receipt.3.take() {
            Some(ComputerActionOutput::FileArtifact(file)) => Some(file),
            _ => None,
        };
        receipt.3 = Some(ComputerActionOutput::TextCreate(TextCreateOutput {
            artifact,
            recovery: RecoveryContext::descriptor(record, false),
        }));
        receipt
    };
    if let Some(record) = existing {
        // A lost success receipt remains replayable even if the selected
        // directory has since been moved or replaced.
        let original_root =
            super::text_recovery_context::directory_identity(&resolve(directory)?.identity);
        let entry = record
            .inline_entry()
            .filter(|entry| {
                record.kind == RecordKind::TextCreate
                    && record.material == MaterialState::Saved
                    && record.expires_at_ms > now_ms()
                    && record.directory_identity == original_root
                    && entry.rel_path == name
                    && entry
                        .after
                        .as_ref()
                        .is_some_and(|object| object.sha256 == digest(text.as_bytes()))
            })
            .ok_or_else(|| {
                error(
                    AgentErrorKind::InvalidInput,
                    "creation record is unavailable for this request",
                    false,
                )
            })?;
        if let Some(created) = &record.creation {
            let artifact = CreatedTextArtifact {
                file: ObjectRef {
                    token: created.token.clone(),
                    snapshot_id: created.snapshot_id.clone(),
                    expires_at: created.expires_at.clone(),
                    object_kind: ObjectKind::File,
                },
                file_name: entry.rel_path.clone(),
                byte_len: created.size_bytes,
                sha256: entry
                    .after
                    .as_ref()
                    .expect("creation content")
                    .sha256
                    .clone(),
            };
            return Ok(report(receipt(Ok((artifact, media_type))), record));
        }
        if matches!(
            record.change,
            ChangeState::CommitIntent | ChangeState::OutcomeUnknown
        ) {
            return Ok(report(
                receipt(Err(Failure::unknown(
                    "Creation outcome is unknown; inspect the directory before any new attempt"
                        .into(),
                ))),
                record,
            ));
        }
        return Err(error(
            AgentErrorKind::InvalidInput,
            "creation operation already settled without a verified artifact",
            false,
        )
        .into());
    }
    let root = super::command_changes::open_reference(directory)?;
    let _writer = context.writer(
        &mut vault,
        &root.path,
        &root.identity,
        &root.handle,
        name,
        false,
    )?;
    let record = context.backup(
        &mut vault,
        RecordKind::TextCreate,
        &root.identity,
        name,
        None,
        Some(text.as_bytes()),
        None,
        None,
    )?;
    if let Err(cause) = commit_guard().and_then(|()| {
        vault
            .transition(&context.scope, &record.id, ChangeState::CommitIntent)
            .map_err(|cause| io_error("save creation commit intent", cause))
    }) {
        context.finish(&mut vault, &record, ChangeState::Aborted);
        return Err(cause.into());
    }
    let published = receipt(
        create_binary_artifact(directory, name, text.as_bytes())
            .map(|artifact| (artifact, media_type)),
    );
    if let Some(ComputerActionOutput::FileArtifact(artifact)) = &published.3 {
        let created = CreatedFile {
            token: artifact.file.token.clone(),
            snapshot_id: artifact.file.snapshot_id.clone(),
            expires_at: artifact.file.expires_at.clone(),
            size_bytes: artifact.size_bytes,
        };
        if let Err(cause) = vault.finish_creation(&context.scope, &record.id, created) {
            context.settle(&mut vault, &record);
            return Ok(report(
                receipt(Err(Failure::unknown(format!(
                    "creation completion was not persisted: {cause}"
                )))),
                &record,
            ));
        }
        context.settle(&mut vault, &record);
        return Ok(report(published, &record));
    }
    let unknown = published.0 == ComputerActionResultClass::OutcomeUnknown;
    context.finish(
        &mut vault,
        &record,
        if unknown {
            ChangeState::OutcomeUnknown
        } else {
            ChangeState::Aborted
        },
    );
    Ok(if unknown {
        report(published, &record)
    } else {
        published
    })
}

#[cfg(all(test, any(windows, target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn completed_creation_replays_the_same_file_and_record_and_can_be_undone() {
        use super::super::text_recovery_context::test_context;

        let _guard = file_store_test_lock();
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("selected");
        let moved = root.path().join("moved");
        std::fs::create_dir(&selected).unwrap();
        let registry = tempfile::tempdir().unwrap();
        configure_durable_artifact_store(Some(registry.path()));
        let directory = resolve_directory(selected.to_str().unwrap())
            .unwrap()
            .directory;
        let mut context = test_context();
        let first = create_recoverable(&directory, "copy.txt", "one", &context, || Ok(())).unwrap();
        assert_eq!(first.0, ComputerActionResultClass::Verified);
        reset_worker_incarnation();
        std::fs::rename(&selected, &moved).unwrap();
        let repeated = create_recoverable(&directory, "copy.txt", "one", &context, || {
            panic!("should replay")
        })
        .unwrap();
        assert_eq!(first.3, repeated.3);
        std::fs::rename(&moved, &selected).unwrap();
        let Some(ComputerActionOutput::TextCreate(output)) = first.3 else {
            panic!("expected creation")
        };
        let artifact = output.artifact.unwrap();
        assert_eq!(artifact.file_name, "copy.txt");
        assert_eq!(
            read_verified_bytes(&artifact.file, artifact.size_bytes)
                .unwrap()
                .bytes,
            b"one"
        );
        let records = context
            .open_vault()
            .unwrap()
            .list(&context.scope, Some(&context.conversation_id));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, output.recovery.recovery_id);
        context.operation_id = "undo".into();
        let undone = super::super::command_changes::restore_one(
            &context,
            &directory,
            &records[0].id,
            Some(artifact.digest_sha256),
        )
        .unwrap();
        assert!(!selected.join("copy.txt").exists());
        assert_eq!(
            undone.file_changes.changes[0].kind,
            desk_agent_protocol::exec::ExecFileChangeKind::Deleted
        );
        assert_eq!(
            context
                .open_vault()
                .unwrap()
                .entry_material(
                    &context.scope,
                    &context.conversation_id,
                    undone.file_changes.recovery_id.as_deref().unwrap(),
                    0,
                    super::super::text_recovery_context::now_ms()
                )
                .unwrap()
                .before
                .as_deref(),
            Some(b"one".as_slice())
        );
        configure_durable_artifact_store(None);
    }

    #[test]
    fn published_but_unverified_creation_is_never_replayed_or_signed() {
        use super::super::text_recovery_context::test_context;
        let _guard = file_store_test_lock();
        let root = tempfile::tempdir().unwrap();
        let directory = issue(root.path()).unwrap();
        let context = test_context();
        let path = root.path().join("changed.txt");
        set_artifact_after_close_hook(Box::new(move || std::fs::write(path, "other").unwrap()));
        for _ in 0..2 {
            let result =
                create_recoverable(&directory, "changed.txt", "one", &context, || Ok(())).unwrap();
            assert_eq!(result.0, ComputerActionResultClass::OutcomeUnknown);
            let Some(ComputerActionOutput::TextCreate(output)) = result.3 else {
                panic!("expected recovery receipt")
            };
            assert!(output.artifact.is_none());
            let vault = context.open_vault().unwrap();
            assert_eq!(
                vault
                    .record(&context.scope, &output.recovery.recovery_id)
                    .unwrap()
                    .change,
                desk_file_recovery::ChangeState::OutcomeUnknown
            );
            assert!(
                vault
                    .restore_targets(
                        &context.scope,
                        &context.conversation_id,
                        &output.recovery.recovery_id,
                        None,
                        super::super::text_recovery_context::now_ms()
                    )
                    .is_err()
            );
        }
        assert_eq!(
            std::fs::read(root.path().join("changed.txt")).unwrap(),
            b"other"
        );
    }

    #[test]
    fn creation_refused_by_quota_never_publishes_or_overwrites_a_target() {
        use super::super::text_recovery_context::test_context;
        use desk_file_recovery::{ChangeState, Policy, RecordKind};
        let _guard = file_store_test_lock();
        let root = tempfile::tempdir().unwrap();
        let directory = issue(root.path()).unwrap();
        let mut context = test_context();
        let mut rng = 13u32;
        let filler: Vec<u8> = (0..2 * 1024 * 1024)
            .map(|_| {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                b'!' + (rng % 93) as u8
            })
            .collect();
        let mut vault = context.open_vault().unwrap();
        let previous = context
            .backup(
                &mut vault,
                RecordKind::TextDelete,
                "root",
                "large.txt",
                Some(&filler),
                None,
                None,
                None,
            )
            .unwrap();
        vault
            .transition(&context.scope, &previous.id, ChangeState::CommitIntent)
            .unwrap();
        vault
            .finish(&context.scope, &previous.id, ChangeState::Succeeded)
            .unwrap();
        assert!(vault.used_bytes() > 1024 * 1024);
        vault
            .set_policy(Policy {
                max_bytes: 1024 * 1024,
                ..Policy::default()
            })
            .unwrap();
        drop(vault);
        context.operation_id = "no-quota".into();
        let error = create_recoverable(&directory, "new.txt", "new", &context, || {
            panic!("quota precedes publication")
        })
        .unwrap_err();
        assert_eq!(error.class, ComputerActionResultClass::Failed);
        assert!(!root.path().join("new.txt").exists());
    }

    #[test]
    fn interrupted_intent_prevents_republication_and_does_not_adopt_a_file() {
        use super::super::text_recovery_context::test_context;
        use desk_file_recovery::{ChangeState, RecordKind};
        let _guard = file_store_test_lock();
        let root = tempfile::tempdir().unwrap();
        let directory = issue(root.path()).unwrap();
        let context = test_context();
        let mut vault = context.open_vault().unwrap();
        let identity = super::super::command_changes::open_reference(&directory)
            .unwrap()
            .identity;
        let record = context
            .backup(
                &mut vault,
                RecordKind::TextCreate,
                &identity,
                "copy.txt",
                None,
                Some(b"same"),
                None,
                None,
            )
            .unwrap();
        vault
            .transition(&context.scope, &record.id, ChangeState::CommitIntent)
            .unwrap();
        drop(vault);
        std::fs::write(root.path().join("copy.txt"), "same").unwrap();
        let result = create_recoverable(&directory, "copy.txt", "same", &context, || {
            panic!("must not create again")
        })
        .unwrap();
        assert_eq!(result.0, ComputerActionResultClass::OutcomeUnknown);
        let Some(ComputerActionOutput::TextCreate(output)) = result.3 else {
            panic!("expected pending creation")
        };
        assert_eq!(record.id, output.recovery.recovery_id);
        assert!(output.artifact.is_none());
    }

    #[test]
    fn ordinary_artifact_preserves_collision_and_post_create_outcomes() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        let created = create_text_artifact(&directory, "copy.txt", "approved").unwrap();
        assert_eq!(
            receipt(Ok((created, "text/plain;charset=utf-8"))).0,
            ComputerActionResultClass::Verified
        );
        let collision = create_text_artifact(&directory, "copy.txt", "replacement");
        assert_eq!(
            receipt(collision.map(|value| (value, "text/plain"))).0,
            ComputerActionResultClass::Failed
        );
        assert_eq!(
            std::fs::read(temp.path().join("copy.txt")).unwrap(),
            b"approved"
        );

        let target = temp.path().join("interrupted.txt");
        set_artifact_after_close_hook(Box::new(move || {
            std::fs::write(target, b"changed before readback").unwrap();
        }));
        let interrupted = create_text_artifact(&directory, "interrupted.txt", "approved");
        let result = receipt(interrupted.map(|value| (value, "text/plain")));
        assert_eq!(result.0, ComputerActionResultClass::OutcomeUnknown);
        assert!(result.3.is_none());
        assert_eq!(
            std::fs::read(temp.path().join("interrupted.txt")).unwrap(),
            b"changed before readback"
        );
    }

    #[test]
    fn text_with_a_redacted_placeholder_creates_no_file() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        let refused =
            create_text_artifact(&directory, "copy.env", "API_TOKEN=<redacted:env_secret>\n");
        let result = receipt(refused.map(|value| (value, "text/plain")));
        assert_eq!(result.0, ComputerActionResultClass::Failed);
        assert!(
            result
                .2
                .as_deref()
                .unwrap()
                .contains("redacted secret placeholder"),
            "{:?}",
            result.2
        );
        assert!(!temp.path().join("copy.env").exists());
    }

    #[test]
    fn invalid_created_receipt_returns_unknown_without_panicking() {
        let _guard = file_store_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let directory = issue(temp.path()).unwrap();
        let mut artifact = create_text_artifact(&directory, "copy.txt", "approved").unwrap();
        artifact.sha256 = "invalid digest".into();
        let result = receipt(Ok((artifact, "text/plain")));
        assert_eq!(result.0, ComputerActionResultClass::OutcomeUnknown);
        assert_eq!(result.1.len(), 1);
        assert!(result.1[0].changed);
        assert!(!result.1[0].verified);
        assert!(result.3.is_none());
        assert_eq!(
            std::fs::read(temp.path().join("copy.txt")).unwrap(),
            b"approved"
        );
    }
}
