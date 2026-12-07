//! Deliver worker replies and notifications to the browser's current upstream.

use super::*;

pub(super) fn send_browser_frame(
    upstreams: &crate::daemon::upstreams::Upstreams,
    frame: &SignalingModel,
) {
    if let Some(browser) = &frame.to_connection_id {
        match serde_json::to_string(frame) {
            Ok(text) => upstreams.to_browser(browser, text),
            Err(error) => warn!(
                "[SignalingProxy] Failed to encode {:?}: {error}",
                frame.signaling_type
            ),
        }
    } else {
        debug!(
            "[SignalingProxy] Dropping {:?} without a browser destination",
            frame.signaling_type
        );
    }
}

/// Deliver a worker response to the browser named in the original request.
pub(super) fn send_browser_response<T>(
    upstreams: &crate::daemon::upstreams::Upstreams,
    type_name: &'static str,
    request_id: &str,
    connection_id: &Option<String>,
    signaling_type: SignalingType,
    data: Option<&T>,
) where
    T: serde::Serialize + ?Sized,
{
    match SignalingModel::success_response(
        request_id,
        signaling_type,
        None,
        connection_id.clone(),
        data,
    ) {
        Ok(model) => send_browser_frame(upstreams, &model),
        Err(e) => warn!(
            "[SignalingProxy] Failed to build {type_name} response model for {connection_id:?}: \
             {e} (request_id={request_id})"
        ),
    }
}

/// Deliver a host notification with its own event id.
pub(super) fn send_terminal_notification<T>(
    upstreams: &crate::daemon::upstreams::Upstreams,
    type_name: &'static str,
    connection_id: &str,
    signaling_type: SignalingType,
    data: Option<&T>,
) where
    T: serde::Serialize + ?Sized,
{
    match SignalingModel::new_request(signaling_type, Some(connection_id.to_string()), data) {
        Ok(model) => send_browser_frame(upstreams, &model),
        Err(e) => warn!(
            "[SignalingProxy] Failed to build {type_name} notification model for \
             {connection_id}: {e}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::upstreams::TestUpstream;
    use crate::daemon::worker_manager::WorkerMessage;
    use desk_ipc_protocol::message::{
        FilesListedPayload, ServiceToWorker, TerminalOutputProducedPayload,
    };
    use desk_signal_facade::model::files::{FileListParams, FileListResponse};
    use desk_signal_facade::model::terminal::TerminalOutputData;

    #[tokio::test]
    async fn media_capability_changes_reach_each_browser_on_its_own_link() {
        let (ctx, mut third) = super::super::tests::make_router_ctx().await;
        let mut first = TestUpstream::new(&ctx.upstreams, "first");
        let mut second = TestUpstream::new(&ctx.upstreams, "second");
        let settings = crate::model::settings::Settings::default();
        for (id, center) in [("browser-a", "first"), ("browser-b", "second")] {
            assert!(ctx.upstreams.claim(id, center));
            ctx.pc_registry
                .create_for_request_remote(id, &Default::default(), &settings)
                .await
                .unwrap();
        }
        let (worker, _ipc) = tokio::sync::mpsc::unbounded_channel();
        let incarnation = ctx.worker_mgr.install_active_for_test(worker).await;
        let mut capabilities = desk_ipc_protocol::message::MediaCapabilities::default();
        capabilities
            .video_device_list
            .insert("marker-device".into(), vec![]);
        handle_worker_message(
            &ctx,
            &crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry::new(),
            &mut WorkerOutputState::default(),
            WorkerMessage {
                worker_key: None,
                incarnation,
                message: WorkerToService::Capabilities(capabilities),
            },
        )
        .await;
        for (socket, id) in [(&mut first, "browser-a"), (&mut second, "browser-b")] {
            let frame: SignalingModel = serde_json::from_str(&socket.try_recv().unwrap()).unwrap();
            assert_eq!(
                frame.signaling_type,
                SignalingType::MediaCapabilitiesStateChanged
            );
            assert_eq!(frame.to_connection_id.as_deref(), Some(id));
            assert!(frame.get_data::<desk_signal_facade::model::signal::MediaCapabilitiesStateChangedData>()
                .unwrap().video_device_list.contains_key("marker-device"));
            assert!(socket.try_recv().is_err());
        }
        assert!(third.try_recv().is_err());
    }

    #[tokio::test]
    async fn file_replies_and_terminal_output_follow_only_the_live_browser_owner() {
        let (base, mut local) = super::super::tests::make_router_ctx().await;
        let mut remote = TestUpstream::new(&base.upstreams, "remote");
        let mut manager = TestUpstream::new(&base.upstreams, "manager");
        let on = |identity: &str| RouterContext {
            file_recovery_authority: Some(identity.into()),
            ..base.clone()
        };
        let inbound = |source: &str, kind| {
            serde_json::to_vec(&SignalingModel::new(
                "browser-request",
                kind,
                Some(source.into()),
                None,
                None,
                None,
            ))
            .unwrap()
        };
        let request = SignalingModel::new(
            "file-request",
            SignalingType::ListFiles,
            Some("browser".into()),
            None,
            Some(
                serde_json::to_value(FileListParams {
                    path: "/file-output-marker".into(),
                    ..Default::default()
                })
                .unwrap(),
            ),
            None,
        );
        let request = serde_json::to_string(&request).unwrap();
        let remote_context = RouterContext {
            connection_tx: Some(remote.sender.clone()),
            ..on("remote")
        };
        base.host_control_hub
            .remote_access_gate()
            .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::unlocked(1));
        base.pc_registry
            .record_admission("browser", crate::daemon::pc_manager::Admission::OwnerFull)
            .await;
        let (worker, mut ipc) = tokio::sync::mpsc::unbounded_channel();
        let incarnation = base.worker_mgr.install_active_for_test(worker).await;
        let mut state = WorkerOutputState::default();
        let carriers = crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry::new();
        let output = |message| WorkerMessage {
            worker_key: None,
            incarnation,
            message,
        };
        let terminal = || {
            WorkerToService::TerminalOutputProduced(TerminalOutputProducedPayload {
                connection_id: "browser".into(),
                data: TerminalOutputData {
                    content: "terminal-output-marker".into(),
                    agent_object_ref: None,
                },
            })
        };
        handle_inbound_signaling_text(request.clone(), &remote_context, false).await;
        let ServiceToWorker::ListFiles(file) = ipc.try_recv().expect("file request reached worker")
        else {
            panic!("expected a typed file listing request");
        };
        let listing = WorkerToService::FilesListed(FilesListedPayload {
            request_id: file.request_id,
            connection_id: Some(file.connection_id),
            response: FileListResponse {
                path: file.params.path,
                file_info_list: vec![],
                total_count: 0,
                can_write: false,
                trash_available: false,
            },
        });
        handle_worker_message(&base, &carriers, &mut state, output(listing)).await;
        let frame: SignalingModel = serde_json::from_str(&remote.try_recv().unwrap()).unwrap();
        assert_eq!(frame.signaling_type, SignalingType::FilesListed);
        assert_eq!(frame.request_id, "file-request");
        assert_eq!(
            frame.get_data::<FileListResponse>().unwrap().path,
            "/file-output-marker"
        );
        assert!(remote.try_recv().is_err());

        // A late worker notification follows the current socket of the original center.
        let mut reconnected = TestUpstream::new(&base.upstreams, "remote");
        handle_worker_message(&base, &carriers, &mut state, output(terminal())).await;
        let frame: SignalingModel = serde_json::from_str(&reconnected.try_recv().unwrap()).unwrap();
        assert_eq!(frame.signaling_type, SignalingType::TerminalOutputProduced);
        assert_eq!(frame.to_connection_id.as_deref(), Some("browser"));
        assert_eq!(
            frame.get_data::<TerminalOutputData>().unwrap().content,
            "terminal-output-marker"
        );

        let disconnect = inbound("browser", SignalingType::ConnectionRemoved);
        assert!(parse_inbound(&disconnect, &on("remote")).is_some());
        for n in 0..1024 {
            let id = format!("other-{n}");
            assert!(base.upstreams.claim(&id, "manager"));
            assert!(base.upstreams.end(&id, "manager"));
        }
        assert!(parse_inbound(request.as_bytes(), &on("manager")).is_none());
        handle_worker_message(&base, &carriers, &mut state, output(terminal())).await;
        for socket in [&mut local, &mut remote, &mut manager, &mut reconnected] {
            assert!(socket.try_recv().is_err());
        }
    }
}
