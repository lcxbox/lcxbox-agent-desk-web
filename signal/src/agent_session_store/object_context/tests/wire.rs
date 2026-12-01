//! Real loopback transport through the OSS authorizer and object orchestrator.
//! Cookie validation and device reference issuance use synthetic fixture inputs.

use super::*;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};
mod live_context;
use crate::{control_authorizer::SignalControlAuthorizer, entity::model_probe_observation};
use desk_agent_protocol::ai_agent::AiAgentObjectContextUpdated;
use desk_diagnose_core::model_profile::WireProtocol;
use desk_signal_facade::{
    model::{
        auth_context::AuthContext,
        connection::{ConnectionModel, ConnectionState, SharedConnectionMap},
        signal::{RemoteDeskTypeEnum, SignalingModel, SignalingType},
        version::VersionInfo,
    },
    service::{ControlFrameAuthorizer, ControlFrameOutcome},
};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;

#[actix_web::test]
async fn object_wire_replays_first_receipts_after_reconnect_and_model_removal() {
    let store = memory().await;
    let schema = Schema::new(store.db.get_database_backend());
    for table in [schema.entity_table(model_probe_observation::Entity)] {
        store.db.execute(&table).await.unwrap();
    }
    crate::model_provider::save(
        &store.db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(WireProtocol::OpenAiChatCompletions),
            model: Some("synthetic".into()),
            base_url: Some("https://example.invalid/v1".into()),
            api_key: Some("synthetic-not-a-secret".into()),
            max_context_bytes: Some(65536),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let map = actix_web::web::Data::new(SharedConnectionMap::new());
    let authorizer = Arc::new(SignalControlAuthorizer::new(
        store.db.clone(),
        map.clone(),
        Arc::new(crate::ai_agent_gate::AiAgentGate::new(
            desk_agent_protocol::ai_agent::AiAgentSettings {
                revision: 1,
                enabled: true,
            },
        )),
    ));
    let server_map = map.clone();
    let server_authorizer = authorizer.clone();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = actix_web::HttpServer::new(move || {
        let map = server_map.clone();
        let authorizer = server_authorizer.clone();
        actix_web::App::new().route(
            "/controller",
            actix_web::web::get().to(
                move |request: actix_web::HttpRequest, payload: actix_web::web::Payload| {
                    let map = map.clone();
                    let authorizer = authorizer.clone();
                    async move {
                        let (response, socket, mut stream) = actix_ws::handle(&request, payload)?;
                        let actor = {
                            let (client_id, model) = (SignalingPeer {
                                version_info: Some(VersionInfo {
                                    api_version: 1,
                                    build_number: 1,
                                    commit_hash: "fixture".into(),
                                    debug_build: cfg!(debug_assertions),
                                }),
                                peer: PeerInfo {
                                    remote_desk_type: RemoteDeskTypeEnum::Browser,
                                    operation_system: Default::default(),
                                    display_name: None,
                                },
                                server: None,
                            })
                            .into_connection_model("controller".into(), None);
                            ConnectionState {
                                lifecycle: Default::default(),
                                client_id,
                                model: (ConnectionModel {
                                    device_id: None,
                                    owner_node_id: None,
                                    requester_is_owner: false,
                                    ..model
                                })
                                .into(),
                                session: Arc::new(tokio::sync::RwLock::new(socket)),
                                terminal_connection_ids: Default::default(),
                                request_callback_map: Default::default(),
                                device_code: None,
                                auth_context: AuthContext::cookie(7, RemoteDeskTypeEnum::Browser),
                            }
                        };
                        // The object update is central metadata, not an edge call.
                        // A synthetic registered peer supplies the bound audience.
                        let mut target = actor.clone();
                        target.lifecycle = Default::default();
                        std::sync::Arc::make_mut(&mut target.model).connection_id = "host".into();
                        let (client_id, model) = (SignalingPeer {
                            version_info: Some(VersionInfo {
                                api_version: 1,
                                build_number: 1,
                                commit_hash: "fixture".into(),
                                debug_build: cfg!(debug_assertions),
                            }),
                            peer: PeerInfo {
                                remote_desk_type: RemoteDeskTypeEnum::Server,
                                operation_system: Default::default(),
                                display_name: None,
                            },
                            server: (Some("device".into())).map(|client_id| ServerRegistration {
                                client_id,
                                exec_capabilities: HostExecCapabilities {
                                    available_exec_shells: Vec::new(),
                                    exec_pty: false,
                                    exec_pty_elevation: false,
                                    max_ai_command_runtime_ms: None,
                                    receives_secrets: false,
                                },
                                ai_agent_settings: desk_agent_protocol::ai_agent::AiAgentSettings {
                                    revision: 0,
                                    enabled: false,
                                },
                            }),
                        })
                        .into_connection_model(
                            target.model.connection_id.clone(),
                            target.model.ip.clone(),
                        );
                        target.client_id = client_id;
                        target.model = model.into();
                        target.auth_context =
                            AuthContext::token_auth(7, 1, RemoteDeskTypeEnum::Server);
                        {
                            let mut entries = map.write().await;
                            entries.insert("host".into(), target);
                            entries.insert("controller".into(), actor.clone());
                        }
                        actix_web::rt::spawn(async move {
                            while let Some(Ok(message)) = stream.next().await {
                                match message {
                                    actix_ws::Message::Text(text) => {
                                        let frame: SignalingModel =
                                            serde_json::from_str(&text).unwrap();
                                        assert_eq!(
                                            frame.signaling_type,
                                            SignalingType::UpdateAiAgentObjectContext
                                        );
                                        assert!(matches!(
                                            authorizer.authorize(&actor, &map, &frame, None).await,
                                            ControlFrameOutcome::Handled
                                        ));
                                    }
                                    actix_ws::Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                        });
                        Ok::<_, actix_web::Error>(response)
                    }
                },
            ),
        )
    })
    .workers(1)
    .disable_signals()
    .shutdown_timeout(1)
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    let server_task = actix_web::rt::spawn(server);
    let client = awc::Client::default();
    let (_, mut socket) = client
        .ws(format!("http://{address}/controller"))
        .connect()
        .await
        .unwrap();
    let original = params();

    macro_rules! exchange {
        ($request:expr, $transport_id:expr) => {{
            let update: &AiAgentObjectContextUpdate = $request;
            let frame = SignalingModel::new(
                $transport_id,
                SignalingType::UpdateAiAgentObjectContext,
                Some("untrusted-sender-is-ignored".into()),
                Some("host".into()),
                Some(serde_json::to_value(update).unwrap()),
                None,
            );
            socket
                .send(awc::ws::Message::Text(
                    serde_json::to_string(&frame).unwrap().into(),
                ))
                .await
                .unwrap();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let awc::ws::Frame::Text(text) = reply else {
                panic!("expected response frame")
            };
            let reply: SignalingModel = serde_json::from_slice(&text).unwrap();
            assert_eq!(reply.request_id, $transport_id);
            assert_eq!(
                reply.signaling_type,
                SignalingType::AiAgentObjectContextUpdated
            );
            assert_eq!(reply.to_connection_id.as_deref(), Some("controller"));
            let ack: AiAgentObjectContextUpdated = reply.get_data().unwrap();
            assert_eq!(ack.conversation_id, update.conversation_id);
            assert_eq!(ack.client_request_id, update.client_request_id);
            ack
        }};
    }
    let first = exchange!(&original.update, "first-transport");
    assert!(first.changed && first.error.is_none());
    let saved = row(&store).await;
    let attachment = state(&store).await.context_attachments[0].clone();
    socket.send(awc::ws::Message::Close(None)).await.unwrap();
    let (_, new_socket) = client
        .ws(format!("http://{address}/controller"))
        .connect()
        .await
        .unwrap();
    socket = new_socket;
    use crate::config::ConfigConnection;
    store
        .db
        .config_context()
        .update::<_, sea_orm::DbErr, _>(|config| {
            config.ai_gateway = crate::model_provider::ModelProviderConfig::default();
            Ok(Some(()))
        })
        .await
        .unwrap();
    let retry = exchange!(&original.update, "after-reconnect");
    assert!(retry.changed && retry.error.is_none());
    assert_eq!(row(&store).await, saved);

    let mut conflicting = original.update.clone();
    if let AiAgentObjectContextOperation::AttachTerminalOutput {
        display_summary, ..
    } = &mut conflicting.operation
    {
        *display_summary = "changed-body".into();
    }
    let rejected = exchange!(&conflicting, "conflict");
    assert!(!rejected.changed && rejected.error.is_some());
    assert_eq!(row(&store).await, saved);

    let mut new_attach = original.update.clone();
    new_attach.client_request_id = "new-unconfigured-selection".into();
    let rejected = exchange!(&new_attach, "no-model");
    assert!(!rejected.changed && rejected.error.is_some());
    assert_eq!(row(&store).await, saved);

    let detach = AiAgentObjectContextUpdate {
        client_request_id: "detach".into(),
        operation: AiAgentObjectContextOperation::Detach {
            attachment_id: attachment.attachment_id.clone(),
        },
        ..original.update.clone()
    };
    let detached = exchange!(&detach, "detach-without-model");
    assert!(detached.changed && detached.error.is_none());
    let saved = row(&store).await;
    let retry = exchange!(&detach, "detach-retry");
    assert!(retry.changed && retry.error.is_none());
    let retry = exchange!(&original.update, "attach-retry-after-detach");
    assert!(retry.changed && retry.error.is_none());
    assert_eq!(row(&store).await, saved);
    assert_eq!(events(&store).await.len(), 2);
    let session = state(&store).await;
    assert_eq!(session.input_revision, 0);
    assert!(session.scope_snapshot.granted.is_empty());
    assert_eq!(
        session.context_attachments[0].expires_at_unix_ms,
        attachment.expires_at_unix_ms
    );
    assert!(
        !session.context_attachments[0]
            .is_active_at(jiff::Timestamp::now().as_millisecond() as u64)
    );

    // A historical receipt is not authority: the owner gate still runs first.
    let mut anonymous = map.read().await.get("controller").unwrap().clone();
    anonymous.auth_context = AuthContext::anonymous(RemoteDeskTypeEnum::Browser);
    let frame = SignalingModel::new(
        "anonymous-retry",
        SignalingType::UpdateAiAgentObjectContext,
        None,
        Some("host".into()),
        Some(serde_json::to_value(&original.update).unwrap()),
        None,
    );
    // Refused like the manager refuses it: an error ack that echoes the
    // correlation fields, so the browser settles the update.
    assert!(matches!(
        authorizer.authorize(&anonymous, &map, &frame, None).await,
        ControlFrameOutcome::Handled
    ));
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let awc::ws::Frame::Text(text) = reply else {
        panic!("expected the refusal")
    };
    let reply: SignalingModel = serde_json::from_slice(&text).unwrap();
    assert_eq!(reply.request_id, "anonymous-retry");
    assert_eq!(
        reply.signaling_type,
        SignalingType::AiAgentObjectContextUpdated
    );
    let ack: AiAgentObjectContextUpdated = reply.get_data().unwrap();
    assert!(!ack.changed && ack.error.is_some());
    assert_eq!(ack.conversation_id, original.update.conversation_id);
    assert_eq!(ack.client_request_id, original.update.client_request_id);
    assert_eq!(row(&store).await, saved);
    socket.send(awc::ws::Message::Close(None)).await.unwrap();
    drop(socket);
    drop(anonymous);
    map.write().await.clear();
    crate::test_server::stop_and_join(&handle, server_task).await;
}
