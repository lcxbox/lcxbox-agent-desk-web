use desk_agent_protocol::computer_use::*;
use serde_json::json;

#[test]
fn ui_retirement_wire_preserves_distinct_process_and_window_instances() {
    let mut params: UiInspectParams = serde_json::from_value(json!({
        "allow_unfiltered":true, "max_nodes":20, "max_bytes":8192, "max_depth":6
    }))
    .unwrap();
    assert!(
        serde_json::to_value(&params)
            .unwrap()
            .get("retirement_candidates")
            .is_none()
    );
    params.retirement_candidates = vec![
        UiRetirementTarget {
            application: "app".into(),
            window: None,
        },
        UiRetirementTarget {
            application: "app".into(),
            window: Some("window".into()),
        },
    ];
    params.validate_selection().unwrap();
    let bytes = wincode::serialize(&params).unwrap();
    assert_eq!(
        wincode::deserialize::<UiInspectParams>(&bytes).unwrap(),
        params
    );
    let out = UiInspectOutput {
        retirements: params.retirement_candidates.clone(),
        application_token: None,
        snapshot_id: "next".into(),
        wait: None,
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::MacosAccessibility,
            version: "1".into(),
        },
        nodes: vec![],
        owner_selectable_windows: vec![],
        truncated: false,
    };
    let bytes = wincode::serialize(&out).unwrap();
    assert_eq!(
        wincode::deserialize::<UiInspectOutput>(&bytes).unwrap(),
        out
    );
    let check = params.retirement_candidates[0].clone();
    params
        .retirement_candidates
        .resize(MAX_UI_RETIREMENT_CANDIDATES + 1, check);
    assert!(params.validate_selection().is_err());
    params.retirement_candidates.truncate(1);
    params.retirement_candidates[0].application.clear();
    assert!(params.validate_selection().is_err());
}
