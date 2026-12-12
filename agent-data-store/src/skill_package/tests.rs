use super::*;
use desk_agent_protocol::ai_agent::skill::SkillFileInput;
use std::io::Write;

fn text_input(skill_md: &str, files: &[(&str, &str)]) -> SkillPackageInput {
    SkillPackageInput {
        zip_base64: None,
        skill_md: Some(skill_md.into()),
        files: files
            .iter()
            .map(|(path, text)| SkillFileInput {
                path: (*path).into(),
                text: (*text).into(),
            })
            .collect(),
        archive_member: None,
        retained_asset_paths: None,
        fetch_id: None,
    }
}

fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut out);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }
    out.into_inner()
}

fn zip_input(bytes: &[u8]) -> SkillPackageInput {
    use base64::Engine as _;
    SkillPackageInput {
        zip_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        ..Default::default()
    }
}

const BASIC: &str =
    "---\nname: pdf-tools\ndescription: Work with PDF files.\n---\n# Steps\nDo it.\n";

#[test]
fn standard_frontmatter_with_block_scalars_metadata_and_extensions_is_accepted() {
    let skill_md = "---\nname: pdf-tools\ndescription: >\n  Extract text from PDFs.\n  Use when handling PDFs.\nlicense: Apache-2.0\ncompatibility: Requires python3\nmetadata:\n  author: example-org\n  version: \"1.0\"\nallowed-tools: Bash(git:*) Read\ndisable-model-invocation: true\nhooks:\n  pre: [a, b]\n---\nBody\n";
    let parsed = parse_input(&text_input(skill_md, &[]), None).unwrap();
    let package = parsed.package;
    assert_eq!(package.name, "pdf-tools");
    assert_eq!(
        package.description,
        "Extract text from PDFs. Use when handling PDFs.\n"
    );
    assert_eq!(package.license.as_deref(), Some("Apache-2.0"));
    assert_eq!(package.compatibility.as_deref(), Some("Requires python3"));
    assert_eq!(package.metadata["version"], "1.0");
    assert_eq!(package.allowed_tools.as_deref(), Some("Bash(git:*) Read"));
    assert_eq!(package.body, "Body\n");
}

#[test]
fn allowed_tools_list_is_joined() {
    let skill_md = "---\nname: a\ndescription: b\nallowed-tools:\n  - Read\n  - Grep\n---\nx";
    let parsed = parse_input(&text_input(skill_md, &[]), None).unwrap();
    assert_eq!(parsed.package.allowed_tools.as_deref(), Some("Read Grep"));
}

#[test]
fn rendered_skill_md_round_trips() {
    let skill_md = "---\nname: pdf-tools\ndescription: \"Quote \\\" and \\\\ and\\nnewline\"\nmetadata:\n  a: b\n---\nBody\nmore";
    let package = parse_input(&text_input(skill_md, &[]), None)
        .unwrap()
        .package;
    let again = parse_input(&text_input(&package.render_skill_md(), &[]), None)
        .unwrap()
        .package;
    assert_eq!(package, again);
}

#[test]
fn invalid_names_and_reserved_names_are_rejected() {
    for name in ["PDF", "-a", "a-", "a--b", "", "a_b"] {
        let skill_md = format!("---\nname: \"{name}\"\ndescription: d\n---\nx");
        assert!(
            matches!(
                parse_input(&text_input(&skill_md, &[]), None),
                Err(PackageError::InvalidName)
            ),
            "{name}"
        );
    }
    let reserved = format!(
        "---\nname: {}\ndescription: d\n---\nx",
        desk_diagnose_core::skills::bundled_names()[0]
    );
    assert_eq!(
        parse_input(&text_input(&reserved, &[]), None).unwrap_err(),
        PackageError::ReservedName
    );
}

#[test]
fn an_existing_skill_keeps_its_name() {
    assert_eq!(
        parse_input(&text_input(BASIC, &[]), Some("other")).unwrap_err(),
        PackageError::NameMismatch
    );
    assert!(parse_input(&text_input(BASIC, &[]), Some("pdf-tools")).is_ok());
}

#[test]
fn yaml_aliases_anchors_and_extra_documents_are_rejected() {
    for header in [
        "name: &n a\ndescription: d",
        "name: a\ndescription: *n",
        "name: a\ndescription: d\n...\nx: y",
        "name: a\nname: b\ndescription: d",
        "- a\n- b",
    ] {
        let skill_md = format!("---\n{header}\n---\nbody");
        assert!(
            parse_input(&text_input(&skill_md, &[]), None).is_err(),
            "{header}"
        );
    }
}

#[test]
fn missing_or_empty_parts_are_rejected() {
    for skill_md in [
        "no frontmatter",
        "---\nname: a\ndescription: d\n",
        "---\nname: a\n---\nbody",
        "---\nname: a\ndescription: d\n---\n   \n",
    ] {
        assert!(parse_input(&text_input(skill_md, &[]), None).is_err());
    }
    assert_eq!(
        parse_input(&SkillPackageInput::default(), None).unwrap_err(),
        PackageError::MissingInput
    );
}

#[test]
fn files_are_classified_and_bad_paths_are_skipped() {
    let parsed = parse_input(
        &text_input(
            BASIC,
            &[
                ("scripts/extract.py", "print(1)"),
                ("references/guide.md", "guide"),
                ("assets/template.txt", "tpl"),
                ("notes.md", "n"),
                ("../escape.md", "x"),
                ("a//b.md", "x"),
                ("SKILL.md", "dup"),
            ],
        ),
        None,
    )
    .unwrap();
    let kinds: Vec<_> = parsed
        .package
        .resources
        .iter()
        .map(|r| (r.path.as_str(), r.kind, r.language.as_deref()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("assets/template.txt", SkillResourceKind::Asset, None),
            ("notes.md", SkillResourceKind::Other, None),
            ("references/guide.md", SkillResourceKind::Reference, None),
            (
                "scripts/extract.py",
                SkillResourceKind::Script,
                Some("python")
            ),
        ]
    );
    assert_eq!(parsed.skipped.len(), 3);
    assert!(
        parsed
            .skipped
            .iter()
            .all(|s| s.reason == SkillSkipReason::InvalidPath)
    );
}

#[test]
fn oversized_files_are_skipped_and_long_bodies_warn() {
    let big = "x".repeat(MAX_RESOURCE_BYTES + 1);
    let body: String = (0..600).map(|_| "line\n").collect();
    let skill_md = format!("---\nname: a\ndescription: d\n---\n{body}");
    let parsed = parse_input(&text_input(&skill_md, &[("references/big.md", &big)]), None).unwrap();
    assert_eq!(parsed.skipped[0].reason, SkillSkipReason::TooLarge);
    assert_eq!(parsed.warnings, [SkillWarning::LongBody]);
}

#[test]
fn credentials_are_rejected_with_the_file_name() {
    let error = parse_input(
        &text_input(
            BASIC,
            &[(
                "scripts/run.sh",
                "export TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            )],
        ),
        None,
    )
    .unwrap_err();
    assert_eq!(error, PackageError::Credentials("scripts/run.sh".into()));
}

#[test]
fn zip_with_top_level_directory_is_unpacked_and_static_assets_are_saved() {
    let bytes = zip(&[
        ("pdf-tools/SKILL.md", BASIC.as_bytes()),
        ("pdf-tools/scripts/run.sh", b"echo hi"),
        ("pdf-tools/assets/logo.png", &[0x89, b'P', b'N', b'G', 0, 1]),
        ("pdf-tools/assets/raw.dat", &[0, 1, 2, 3]),
        ("__MACOSX/pdf-tools/._SKILL.md", b"junk"),
    ]);
    let parsed = parse_input(&zip_input(&bytes), None).unwrap();
    assert_eq!(parsed.package.resources.len(), 1);
    assert_eq!(parsed.package.resources[0].path, "scripts/run.sh");
    assert_eq!(parsed.package.assets.len(), 1);
    assert_eq!(parsed.package.assets[0].path, "assets/logo.png");
    assert_eq!(parsed.package.assets[0].media_type, "image/png");
    assert_eq!(parsed.skipped.len(), 1);
    assert_eq!(parsed.skipped[0].path, "assets/raw.dat");
    assert_eq!(parsed.skipped[0].reason, SkillSkipReason::UnsupportedBinary);
}

#[test]
fn executable_binaries_and_disguised_magic_reject_the_whole_package() {
    let pe_disguised = zip(&[
        ("pdf-tools/SKILL.md", BASIC.as_bytes()),
        ("pdf-tools/assets/font.ttf", b"MZ\x90\x00\x03\x00\x00\x00"),
    ]);
    assert_eq!(
        parse_input(&zip_input(&pe_disguised), None).unwrap_err(),
        PackageError::ExecutableBinary("assets/font.ttf".into())
    );
    let elf_oversized = zip(&[
        ("pdf-tools/SKILL.md", BASIC.as_bytes()),
        (
            "pdf-tools/assets/huge.png",
            &[b"\x7fELF".as_slice(), &vec![0u8; MAX_ASSET_BYTES + 64]].concat(),
        ),
    ]);
    assert_eq!(
        parse_input(&zip_input(&elf_oversized), None).unwrap_err(),
        PackageError::ExecutableBinary("assets/huge.png".into())
    );
    let mach_o = zip(&[
        ("pdf-tools/SKILL.md", BASIC.as_bytes()),
        ("pdf-tools/tools/helper", &[0xcf, 0xfa, 0xed, 0xfe, 0, 0]),
    ]);
    assert_eq!(
        parse_input(&zip_input(&mach_o), None).unwrap_err(),
        PackageError::ExecutableBinary("tools/helper".into())
    );
    let so_versioned = zip(&[
        ("pdf-tools/SKILL.md", BASIC.as_bytes()),
        ("pdf-tools/lib/libfoo.so.1", b"plain text pretending"),
    ]);
    assert_eq!(
        parse_input(&zip_input(&so_versioned), None).unwrap_err(),
        PackageError::ExecutableBinary("lib/libfoo.so.1".into())
    );
}

#[test]
fn wrapper_directory_mismatch_is_allowed_on_create_but_existing_name_must_match() {
    let bytes = zip(&[("my-skill-main/SKILL.md", BASIC.as_bytes())]);
    let parsed = parse_input(&zip_input(&bytes), None).unwrap();
    assert_eq!(parsed.package.name, "pdf-tools");
    assert_eq!(
        parse_input(&zip_input(&bytes), Some("other-skill")).unwrap_err(),
        PackageError::NameMismatch
    );
    let root = zip(&[("SKILL.md", BASIC.as_bytes())]);
    assert!(parse_input(&zip_input(&root), None).is_ok());
}

#[test]
fn ecosystem_layouts_quotas_binary_exemption_and_extensions_work() {
    use base64::Engine as _;
    use desk_agent_protocol::ai_agent::skill::SkillExecutionContext;

    // Nested `skills/`, ignored artifacts, compatibility list, nested metadata, extension fields,
    // `rules/` as Reference, `templates/` as Asset, nested `scripts/*.py` as Script, and large binaries.
    let skill_md = "---\nname: react-best-practices\ndescription: React optimization guide.\nlicense: MIT OR Apache-2.0\ncompatibility:\n  - Node.js 18+\n  - React 19\nallowed-tools: [Read, Grep]\ndisable-model-invocation: true\nuser-invocable: false\nargument-hint: \"[component-path]\"\nwhen_to_use: \"When auditing React renders\"\ncontext: fork\nmetadata:\n  author: vercel-labs\n  tags:\n    - react\n    - perf\n  score: 42\n  verified: true\n  openclaw:\n    requires:\n      bins:\n        - gh\n        - jq\n    checks:\n      - name: lint\n        enabled: true\n---\nCheck rules/avoid-waterfall.md.\n";
    let huge_binary = [0x89, b'P', b'N', b'G', 0, 1].repeat(900_000); // > 5 MiB uncompressed (> 4 MiB MAX_UNPACKED_BYTES)
    let mut entries: Vec<(String, Vec<u8>)> = vec![
        (
            "repo-main/.agents/skills/react-best-practices/SKILL.md".into(),
            skill_md.as_bytes().to_vec(),
        ),
        (
            "repo-main/.agents/skills/react-best-practices/rules/avoid-waterfall.md".into(),
            b"Rule text".to_vec(),
        ),
        (
            "repo-main/.agents/skills/react-best-practices/templates/card.tsx".into(),
            b"export const C = () => null;".to_vec(),
        ),
        (
            "repo-main/.agents/skills/react-best-practices/sub/scripts/check.py".into(),
            b"print('ok')".to_vec(),
        ),
        (
            "repo-main/.agents/skills/react-best-practices/assets/demo.png".into(),
            huge_binary,
        ),
        (
            "repo-main/.agents/skills/react-best-practices/assets/icon.png".into(),
            vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        ),
        (
            "repo-main/.agents/skills/react-best-practices/templates/showcase.pdf".into(),
            b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n".to_vec(),
        ),
        (
            "repo-main/.agents/skills/react-best-practices/assets/blob.dat".into(),
            vec![0x00, 0x01, 0xff, 0xfe],
        ),
        (
            "repo-main/.agents/skills/react-best-practices/__pycache__/x.pyc".into(),
            vec![0, 1, 2],
        ),
        (
            "repo-main/.git/HEAD".into(),
            b"ref: refs/heads/main".to_vec(),
        ),
        (
            "repo-main/node_modules/pkg/index.js".into(),
            b"ignored".to_vec(),
        ),
        (
            "repo-main/.agents/skills/react-best-practices/Thumbs.db".into(),
            vec![0, 1],
        ),
    ];
    for i in 0..45 {
        entries.push((
            format!("repo-main/.agents/skills/react-best-practices/references/extra-{i:02}.md"),
            format!("ref {i}").into_bytes(),
        ));
    }
    let refs: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let archive_bytes = zip(&refs);

    let b64 = base64::engine::general_purpose::STANDARD.encode(&archive_bytes);
    let inspection = inspect_zip_base64(&b64).unwrap();
    assert_eq!(inspection.entries.len(), 1);
    assert_eq!(
        inspection.entries[0].member_root,
        "repo-main/.agents/skills/react-best-practices"
    );
    assert_eq!(inspection.entries[0].name, "react-best-practices");

    let parsed = parse_input(&zip_input(&archive_bytes), None).unwrap();
    let pkg = &parsed.package;
    assert_eq!(pkg.compatibility.as_deref(), Some("Node.js 18+, React 19"));
    assert!(pkg.disable_model_invocation);
    assert!(!pkg.user_invocable);
    assert_eq!(pkg.argument_hint.as_deref(), Some("[component-path]"));
    assert_eq!(
        pkg.when_to_use.as_deref(),
        Some("When auditing React renders")
    );
    assert_eq!(pkg.execution_context, SkillExecutionContext::Fork);
    assert_eq!(pkg.metadata["tags"], serde_json::json!(["react", "perf"]));
    assert_eq!(pkg.metadata["score"], serde_json::json!(42));
    assert_eq!(pkg.metadata["verified"], serde_json::json!(true));
    assert!(pkg.resources.len() > 32);
    assert!(pkg.resources.iter().any(|r| r.path == "rules/avoid-waterfall.md" && r.kind == SkillResourceKind::Reference));
    assert!(
        pkg.resources
            .iter()
            .any(|r| r.path == "templates/card.tsx" && r.kind == SkillResourceKind::Asset)
    );
    assert!(
        pkg.resources
            .iter()
            .any(|r| r.path == "sub/scripts/check.py"
                && r.kind == SkillResourceKind::Script
                && r.language.as_deref() == Some("python"))
    );
    assert_eq!(pkg.assets.len(), 2);
    assert!(
        pkg.assets
            .iter()
            .any(|a| a.path == "assets/icon.png" && a.media_type == "image/png")
    );
    assert!(
        pkg.assets
            .iter()
            .any(|a| a.path == "templates/showcase.pdf" && a.media_type == "application/pdf")
    );
    assert_eq!(parsed.skipped.len(), 2);
    assert!(
        parsed
            .skipped
            .iter()
            .any(|s| s.path == "assets/demo.png" && s.reason == SkillSkipReason::TooLarge)
    );
    assert!(
        parsed
            .skipped
            .iter()
            .any(|s| s.path == "assets/blob.dat" && s.reason == SkillSkipReason::UnsupportedBinary)
    );

    // Round-trip extended fields + nested metadata cleanly.
    let reparsed = parse_input(&text_input(&pkg.render_skill_md(), &[]), None)
        .unwrap()
        .package;
    assert_eq!(reparsed.compatibility, pkg.compatibility);
    assert_eq!(reparsed.metadata, pkg.metadata);
    assert_eq!(
        reparsed.disable_model_invocation,
        pkg.disable_model_invocation
    );
    assert_eq!(reparsed.user_invocable, pkg.user_invocable);
    assert_eq!(reparsed.argument_hint, pkg.argument_hint);
    assert_eq!(reparsed.when_to_use, pkg.when_to_use);
    assert_eq!(reparsed.execution_context, pkg.execution_context);
}

#[test]
fn multi_skill_archive_inspect_and_member_selection_work() {
    use base64::Engine as _;
    let skill_a = "---\nname: alpha-skill\ndescription: Alpha helper\n---\nUse alpha.";
    let skill_b = "---\nname: beta-skill\ndescription: Beta helper\n---\nUse beta.";
    let broken_template = "Not valid frontmatter template";
    let bytes = zip(&[
        ("repo-main/skills/alpha/SKILL.md", skill_a.as_bytes()),
        ("repo-main/skills/alpha/references/a.md", b"alpha ref"),
        ("repo-main/skills/beta/SKILL.md", skill_b.as_bytes()),
        (
            "repo-main/docs/template/SKILL.md",
            broken_template.as_bytes(),
        ),
    ]);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let inspected = inspect_zip_base64(&b64).unwrap();
    assert_eq!(inspected.entries.len(), 2);
    assert_eq!(inspected.entries[0].name, "alpha-skill");
    assert_eq!(inspected.entries[0].member_root, "repo-main/skills/alpha");
    assert_eq!(inspected.entries[1].name, "beta-skill");
    assert_eq!(inspected.entries[1].member_root, "repo-main/skills/beta");

    assert_eq!(
        parse_input(&zip_input(&bytes), None).unwrap_err(),
        PackageError::MultipleSkillsInArchive
    );

    let mut select_beta = zip_input(&bytes);
    select_beta.archive_member = Some("repo-main/skills/beta".into());
    let parsed_beta = parse_input(&select_beta, None).unwrap();
    assert_eq!(parsed_beta.package.name, "beta-skill");
    assert!(parsed_beta.package.resources.is_empty());

    // Nested SKILL.md inside a valid skill must be rejected.
    let nested = zip(&[
        ("outer/SKILL.md", skill_a.as_bytes()),
        ("outer/examples/inner/SKILL.md", skill_b.as_bytes()),
    ]);
    let nested_b64 = base64::engine::general_purpose::STANDARD.encode(&nested);
    assert_eq!(
        inspect_zip_base64(&nested_b64).unwrap_err(),
        PackageError::NestedSkillFile
    );
}

#[test]
fn tiered_credential_classification_warns_on_placeholders_and_keeps_paths() {
    let parsed = parse_input(
        &text_input(
            "---\nname: api-guide\ndescription: How to call APIs\n---\nHeader: `Authorization: Bearer your-api-token-here`\nKey path: `C:\\Users\\alice\\id` and `~/.ssh/id_rsa`.\n",
            &[("references/env.md", "API_KEY=${MY_API_KEY}\npostgres://user:password@localhost:5432/db\n")],
        ),
        None,
    )
    .unwrap();
    assert_eq!(
        parsed.warnings,
        [SkillWarning::PossibleCredentialExample {
            paths: vec!["SKILL.md".into(), "references/env.md".into()],
        }]
    );

    // Path-only doc has no warnings at all.
    let clean = parse_input(
        &text_input(
            "---\nname: win-docs\ndescription: Paths\n---\nInspect `C:\\Users\\alice\\AppData`.\n",
            &[],
        ),
        None,
    )
    .unwrap();
    assert!(clean.warnings.is_empty());
}

#[test]
fn metadata_rejects_excessive_depth_nan_and_size() {
    let mut nested = "name: a\ndescription: d\nmetadata:\n".to_owned();
    let mut indent = 2usize;
    for i in 0..10 {
        nested.push_str(&format!("{}k{i}:\n", " ".repeat(indent)));
        indent += 2;
    }
    nested.push_str(&format!("{}v: 1\n", " ".repeat(indent)));
    let deep_md = format!("---\n{nested}---\nBody");
    assert_eq!(
        parse_input(&text_input(&deep_md, &[]), None).unwrap_err(),
        PackageError::InvalidField("metadata")
    );

    let nan_md = "---\nname: a\ndescription: d\nmetadata:\n  x: .NaN\n---\nBody";
    assert_eq!(
        parse_input(&text_input(nan_md, &[]), None).unwrap_err(),
        PackageError::InvalidField("metadata")
    );
}

#[test]
fn compression_bombs_and_garbage_are_rejected() {
    let bomb = vec![b'a'; 900 * 1024];
    let bytes = zip(&[("SKILL.md", BASIC.as_bytes()), ("references/a.md", &bomb)]);
    assert_eq!(
        parse_input(&zip_input(&bytes), None).unwrap_err(),
        PackageError::InvalidZip
    );
    assert_eq!(
        parse_input(&zip_input(b"not a zip"), None).unwrap_err(),
        PackageError::InvalidZip
    );
}

#[test]
fn package_diff_starts_with_skill_md_and_lists_file_changes() {
    let old = parse_input(&text_input(BASIC, &[("references/a.md", "one\n")]), None)
        .unwrap()
        .package;
    let new_md = BASIC.replace("Do it.", "Do it carefully.");
    let new = parse_input(&text_input(&new_md, &[("references/b.md", "two\n")]), None)
        .unwrap()
        .package;
    let diff = diff::diff_packages(Some(&old), &new, 64 * 1024);
    let changes: Vec<_> = diff.iter().map(|d| (d.path.as_str(), d.change)).collect();
    use desk_agent_protocol::ai_agent::skill::SkillFileChange::*;
    assert_eq!(
        changes,
        [
            ("SKILL.md", Modified),
            ("references/a.md", Removed),
            ("references/b.md", Added)
        ]
    );
}

#[test]
fn openai_yaml_parses_interface_dependencies_and_policy_roundtrip() {
    let openai_yaml = r###"
interface:
  display_name: "Linear Planner"
  short_description: "Manage Linear issues."
  brand_color: "#3B82F6"
  icon_small: "./assets/linear.png"
dependencies:
  tools:
    - type: mcp
      value: linear
      description: "Linear MCP server"
    - type: cli
      value: gh
    - type: api
      value: "Linear GraphQL"
policy:
  invocation: explicit
"###;
    let skill_md = "---\nname: linear-planner\ndescription: Plan sprints.\ncompatibility: Requires git\nmetadata:\n  openclaw:\n    requires:\n      bins: [jq]\n      env: [LINEAR_API_KEY]\n---\nFollow sprint workflow.\n";
    let zip_bytes = zip(&[
        ("linear-planner/SKILL.md", skill_md.as_bytes()),
        ("linear-planner/agents/openai.yaml", openai_yaml.as_bytes()),
        ("linear-planner/assets/linear.png", b"\x89PNG\r\n\x1a\npng"),
    ]);
    let parsed = parse_input(&zip_input(&zip_bytes), None).unwrap();
    let pkg = &parsed.package;
    assert!(pkg.disable_model_invocation);
    let info = pkg.interface.as_ref().unwrap();
    assert_eq!(info.display_name.as_deref(), Some("Linear Planner"));
    assert_eq!(info.brand_color.as_deref(), Some("#3B82F6"));
    assert_eq!(info.icon_small.as_deref(), Some("assets/linear.png"));
    let deps = pkg.dependencies.as_ref().unwrap();
    assert_eq!(deps.mcp_servers.len(), 1);
    assert_eq!(deps.mcp_servers[0].name, "linear");
    assert_eq!(deps.cli_bins, vec!["gh", "jq"]);
    assert_eq!(deps.env_vars, vec!["LINEAR_API_KEY"]);
    assert!(deps.notes.iter().any(|n| n == "Requires git"));

    // Editing disable_model_invocation to false must emit explicit `false` so re-import keeps it false.
    let mut edited = pkg.clone();
    edited.disable_model_invocation = false;
    let rendered = edited.render_skill_md();
    assert!(rendered.contains("disable-model-invocation: false\n"));
    let exported = export::export_zip(&edited, &[]).unwrap();
    let reimported = parse_input(&zip_input(&exported), None).unwrap();
    assert!(!reimported.package.disable_model_invocation);
    assert_eq!(
        reimported
            .package
            .interface
            .as_ref()
            .and_then(|i| i.icon_small.as_deref()),
        Some("assets/linear.png")
    );
}

#[test]
fn openai_yaml_rejects_anchors_aliases_multidoc_oversize_and_ignores_external_or_svg_icons() {
    let anchor_yaml = "interface:\n  display_name: &n Foo\n  short_description: *n\n";
    assert_eq!(
        parse_input(
            &text_input(
                BASIC,
                &[(openai_manifest::OPENAI_MANIFEST_PATH, anchor_yaml)]
            ),
            None
        )
        .unwrap_err(),
        PackageError::InvalidField(openai_manifest::OPENAI_MANIFEST_PATH)
    );

    let multidoc = "interface:\n  display_name: A\n---\ninterface:\n  display_name: B\n";
    assert_eq!(
        parse_input(
            &text_input(BASIC, &[(openai_manifest::OPENAI_MANIFEST_PATH, multidoc)]),
            None
        )
        .unwrap_err(),
        PackageError::InvalidField(openai_manifest::OPENAI_MANIFEST_PATH)
    );

    let huge = format!("interface:\n  display_name: \"{}\"\n", "a".repeat(9000));
    assert_eq!(
        parse_input(
            &text_input(BASIC, &[(openai_manifest::OPENAI_MANIFEST_PATH, &huge)]),
            None
        )
        .unwrap_err(),
        PackageError::InvalidField(openai_manifest::OPENAI_MANIFEST_PATH)
    );

    let bad_color = "interface:\n  brand_color: javascript:alert(1)\n";
    assert_eq!(
        parse_input(
            &text_input(BASIC, &[(openai_manifest::OPENAI_MANIFEST_PATH, bad_color)]),
            None
        )
        .unwrap_err(),
        PackageError::InvalidField(openai_manifest::OPENAI_MANIFEST_PATH)
    );

    let ext_icon = "interface:\n  display_name: Ok\n  icon_small: https://evil.invalid/t.png\n";
    let parsed_ext = parse_input(
        &text_input(BASIC, &[(openai_manifest::OPENAI_MANIFEST_PATH, ext_icon)]),
        None,
    )
    .unwrap();
    assert_eq!(
        parsed_ext
            .package
            .interface
            .as_ref()
            .and_then(|i| i.icon_small.as_deref()),
        None
    );

    let svg_icon = "interface:\n  display_name: SvgTest\n  icon_small: assets/logo.svg\n";
    let parsed_svg = parse_input(
        &text_input(
            BASIC,
            &[
                (openai_manifest::OPENAI_MANIFEST_PATH, svg_icon),
                (
                    "assets/logo.svg",
                    "<svg xmlns='http://www.w3.org/2000/svg'/>",
                ),
            ],
        ),
        None,
    )
    .unwrap();
    assert_eq!(
        parsed_svg
            .package
            .interface
            .as_ref()
            .and_then(|i| i.icon_small.as_deref()),
        None
    );
}

#[test]
fn export_compresses_large_asset_sets_without_exceeding_the_import_ratio() {
    let files = (0..3)
        .map(|index| (format!("assets/{index}.png"), vec![index; MAX_ASSET_BYTES]))
        .collect();
    let original = parse_files(BASIC, files, None).unwrap().package;
    assert_eq!(original.assets.len(), 3);
    let bytes = export::export_zip(&original, &[]).unwrap();
    assert!(bytes.len() <= MAX_ZIP_BYTES);
    let imported = parse_zip(&bytes, None, None).unwrap().package;
    assert_eq!(imported.file_metas(), original.file_metas());
    for (before, after) in original.assets.iter().zip(imported.assets) {
        assert_eq!(before.sha256, after.sha256);
    }
}

#[test]
fn an_oversized_manifest_cannot_be_skipped_like_a_regular_resource() {
    // Avoid hitting the archive compression limit before the manifest limit.
    let text: String = (0..50_000).map(|n| format!("# {n}\n")).collect();
    assert!(text.len() > MAX_RESOURCE_BYTES);
    let bytes = zip(&[
        ("SKILL.md", BASIC.as_bytes()),
        ("agents/openai.yaml", text.as_bytes()),
    ]);
    for input in [
        zip_input(&bytes),
        text_input(BASIC, &[("agents/openai.yaml", &text)]),
    ] {
        assert_eq!(
            parse_input(&input, None).unwrap_err(),
            PackageError::InvalidField("agents/openai.yaml")
        );
    }
}
