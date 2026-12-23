//! Safe non-overwriting skill bundle materialization into a unique subdirectory.
use super::publication::{Failure, Receipt};
use super::*;
use desk_agent_protocol::computer_use::{
    ComputerActionOutput, ComputerActionResultClass, ComputerActionStepFact,
    MAX_SKILL_BUNDLE_PREVIEW_PATHS, MaterializedSkillBundleOutput, decode_skill_bundle,
    skill_bundle_sha256,
};

fn valid_skill_dir_prefix(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Decode, verify, and atomically materialize an already-staged `LCXSKB01` skill bundle
/// inside `.skill-bundles/<skill_name>-v<version>-<short_id>` of the approved `directory`.
#[expect(clippy::too_many_arguments)]
pub(crate) fn materialize(
    directory: &ObjectRef,
    skill_name: &str,
    version: u64,
    expected_sha256: &str,
    expected_file_count: u32,
    expected_asset_count: u32,
    expected_total_bytes: u64,
    bundle_bytes: &[u8],
) -> Receipt {
    if directory.object_kind != ObjectKind::Directory {
        return (
            ComputerActionResultClass::DefinitelyNotStarted,
            vec![],
            Some("skill bundle materialization requires a directory reference".into()),
            None,
        );
    }
    if !valid_skill_dir_prefix(skill_name)
        || version == 0
        || bundle_bytes.len() as u64 != expected_total_bytes
        || skill_bundle_sha256(bundle_bytes) != expected_sha256
    {
        return (
            ComputerActionResultClass::DefinitelyNotStarted,
            vec![],
            Some("skill bundle manifest or SHA-256 verification failed".into()),
            None,
        );
    }
    let entries = match decode_skill_bundle(bundle_bytes) {
        Ok(entries) => entries,
        Err(err) => {
            return (
                ComputerActionResultClass::DefinitelyNotStarted,
                vec![],
                Some(format!("invalid skill bundle archive: {err}")),
                None,
            );
        }
    };
    let actual_files = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    let actual_assets =
        u32::try_from(entries.iter().filter(|e| e.is_binary).count()).unwrap_or(u32::MAX);
    if actual_files != expected_file_count || actual_assets != expected_asset_count {
        return (
            ComputerActionResultClass::DefinitelyNotStarted,
            vec![],
            Some("decoded skill bundle entry counts do not match approved manifest".into()),
            None,
        );
    }

    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let leaf_name = format!("{skill_name}-v{version}-{short_id}");
    let subdirectory_name = format!(".skill-bundles/{leaf_name}");
    let mut published = false;

    let dir_result: Result<ObjectRef, AgentError> = {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            super::skill_bundle_unix::materialize_unix(
                directory,
                &leaf_name,
                &entries,
                &mut published,
            )
        }
        #[cfg(windows)]
        {
            super::skill_bundle_windows::materialize_windows(
                directory,
                &leaf_name,
                &entries,
                &mut published,
            )
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let _ = (&entries, &mut published);
            Err(error(
                AgentErrorKind::UnsupportedCapability,
                "skill bundle materialization is unavailable on this platform",
                false,
            ))
        }
    };

    let created_dir = match dir_result {
        Ok(dir_ref) => dir_ref,
        Err(err) => {
            let failure = if published {
                Failure::unknown(err.message)
            } else {
                Failure::from(err)
            };
            return (failure.class, vec![], Some(failure.message), None);
        }
    };

    let sample_paths: Vec<String> = entries
        .iter()
        .take(MAX_SKILL_BUNDLE_PREVIEW_PATHS)
        .map(|entry| entry.path.clone())
        .collect();
    let output = MaterializedSkillBundleOutput {
        directory: created_dir,
        subdirectory_name: subdirectory_name.clone(),
        skill_name: skill_name.to_owned(),
        skill_version: version,
        bundle_sha256: expected_sha256.to_owned(),
        file_count: expected_file_count,
        asset_count: expected_asset_count,
        total_bytes: expected_total_bytes,
        sample_paths,
    };
    if output.validate().is_err() {
        return (
            ComputerActionResultClass::OutcomeUnknown,
            vec![ComputerActionStepFact {
                index: 0,
                changed: true,
                verified: false,
                summary: "skill bundle created but its output receipt failed validation".into(),
            }],
            Some("Materialized skill bundle output receipt failed validation".into()),
            None,
        );
    }

    (
        ComputerActionResultClass::Verified,
        vec![ComputerActionStepFact {
            index: 0,
            changed: true,
            verified: true,
            summary: format!(
                "materialized {} files ({} assets) into {}",
                expected_file_count, expected_asset_count, subdirectory_name
            ),
        }],
        Some("skill bundle materialized into a new subdirectory".into()),
        Some(ComputerActionOutput::SkillBundleMaterialized(output)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::{
        MAX_TEXT_READ_OUTPUT_BYTES, SkillBundleEntryRef, TextReadSelection, encode_skill_bundle,
    };

    #[test]
    fn materialize_writes_non_executable_files_never_overwrites_and_blocks_symlinks() {
        let _guard = file_store_test_lock();
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let outside = tempfile::tempdir().unwrap();
        let root_ref = resolve_directory(&root.path().to_string_lossy())
            .unwrap()
            .directory;

        let font_bytes = b"\x00\x01\x00\x00font-data";
        let md_bytes = b"---\nname: brand-kit\n---\nInstructions";
        let bundle = encode_skill_bundle(&[
            SkillBundleEntryRef {
                path: "SKILL.md",
                is_binary: false,
                bytes: md_bytes,
            },
            SkillBundleEntryRef {
                path: "assets/font.ttf",
                is_binary: true,
                bytes: font_bytes,
            },
        ])
        .unwrap();
        let sha = skill_bundle_sha256(&bundle);

        let (class1, facts1, _, out1) = materialize(
            &root_ref,
            "brand-kit",
            2,
            &sha,
            2,
            1,
            bundle.len() as u64,
            &bundle,
        );
        assert_eq!(class1, ComputerActionResultClass::Verified);
        assert!(facts1[0].changed && facts1[0].verified);
        let Some(ComputerActionOutput::SkillBundleMaterialized(first)) = out1 else {
            panic!("expected SkillBundleMaterialized output");
        };
        assert!(
            first
                .subdirectory_name
                .starts_with(".skill-bundles/brand-kit-v2-")
        );
        assert_eq!(first.directory.object_kind, ObjectKind::Directory);

        let dir1 = root.path().join(&first.subdirectory_name);
        assert_eq!(std::fs::read(dir1.join("SKILL.md")).unwrap(), md_bytes);
        assert_eq!(
            std::fs::read(dir1.join("assets/font.ttf")).unwrap(),
            font_bytes
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir1.join("assets/font.ttf"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o111,
                0,
                "materialized files must never be executable"
            );
        }

        // Returned ObjectRef is a valid Directory usable by file_reference_store reads.
        let read_out = read_text(&FileContentReadParams::for_directory_relative(
            first.directory.clone(),
            "SKILL.md".into(),
            MAX_TEXT_READ_OUTPUT_BYTES,
            TextReadSelection::Whole,
        ))
        .unwrap();
        assert_eq!(read_out.content_utf8, String::from_utf8_lossy(md_bytes));

        // Second materialization creates a distinct directory and does not overwrite the first.
        let (class2, _, _, out2) = materialize(
            &root_ref,
            "brand-kit",
            2,
            &sha,
            2,
            1,
            bundle.len() as u64,
            &bundle,
        );
        assert_eq!(class2, ComputerActionResultClass::Verified);
        let Some(ComputerActionOutput::SkillBundleMaterialized(second)) = out2 else {
            panic!("expected second output");
        };
        assert_ne!(first.subdirectory_name, second.subdirectory_name);
        assert!(dir1.exists());

        // Digest mismatch fails before touching disk.
        let (bad_class, _, _, bad_out) = materialize(
            &root_ref,
            "brand-kit",
            2,
            &"f".repeat(64),
            2,
            1,
            bundle.len() as u64,
            &bundle,
        );
        assert_eq!(bad_class, ComputerActionResultClass::DefinitelyNotStarted);
        assert!(bad_out.is_none());

        // Symlink `.skill-bundles` escape is blocked on Unix.
        #[cfg(unix)]
        {
            let sym_root = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), sym_root.path().join(".skill-bundles"))
                .unwrap();
            let sym_ref = resolve_directory(&sym_root.path().to_string_lossy())
                .unwrap()
                .directory;
            let (sym_class, _, _, sym_out) = materialize(
                &sym_ref,
                "brand-kit",
                2,
                &sha,
                2,
                1,
                bundle.len() as u64,
                &bundle,
            );
            assert_eq!(sym_class, ComputerActionResultClass::Failed);
            assert!(sym_out.is_none());
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        }
    }
}
