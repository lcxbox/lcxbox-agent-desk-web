use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, get, rt, web};
use actix_ws::AggregatedMessage;
use desk_agent_protocol::exec_pty::{PtyCarrierPrepare, PtyCarrierServerMessage, PtyCloseReason};
use desk_agent_protocol::exec_pty_wire::MAX_PTY_WIRE_FRAME_BYTES;
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::controller::signaling::resolve_browser_identity;
use crate::exec_pty_carrier::{BROWSER_OUTPUT_QUEUE_CAP, global_exec_pty_carriers};
use crate::model::SharedConnectionMap;

pub const TAG: &str = "Exec PTY";

#[utoipa::path(
    tag = TAG,
    summary = "Open a one-shot AI execution PTY carrier",
    responses((status = 200, description = "WebSocket stream")),
)]
#[get("/api/desk/exec-pty")]
pub async fn open_exec_pty_carrier(
    req: HttpRequest,
    connection_map: web::Data<SharedConnectionMap>,
    session: Session,
    stream: web::Payload,
) -> Result<HttpResponse, actix_web::Error> {
    let Some((_user, code_session)) = resolve_browser_identity(&session)? else {
        return Err(actix_web::error::ErrorUnauthorized("User not logged in"));
    };
    if code_session.is_some() {
        return Err(actix_web::error::ErrorForbidden(
            "Interactive execution requires the device owner",
        ));
    }
    if !same_origin(&req) {
        return Err(actix_web::error::ErrorForbidden(
            "WebSocket Origin does not match this server",
        ));
    }

    let (response, mut browser_session, browser_stream) = actix_ws::handle(&req, stream)?;
    let mut browser_stream = browser_stream
        .max_frame_size(MAX_PTY_WIRE_FRAME_BYTES)
        .aggregate_continuations()
        .max_continuation_size(MAX_PTY_WIRE_FRAME_BYTES);
    let connections = connection_map.into_inner();
    rt::spawn(async move {
        let first =
            tokio::time::timeout(std::time::Duration::from_secs(10), browser_stream.next()).await;
        let prepare = match first {
            Ok(Some(Ok(AggregatedMessage::Text(text)))) => {
                serde_json::from_str::<PtyCarrierPrepare>(&text).ok()
            }
            _ => None,
        };
        let Some(prepare) = prepare else {
            send_error(
                &mut browser_session,
                "invalid_prepare",
                "A bounded prepare message is required",
            )
            .await;
            let _ = browser_session.close(None).await;
            return;
        };
        let (output_tx, mut output_rx) = mpsc::channel(BROWSER_OUTPUT_QUEUE_CAP);
        let registry = global_exec_pty_carriers();
        let carrier_id = match registry
            .prepare(&prepare, connections.as_ref(), output_tx)
            .await
        {
            Ok(carrier_id) => carrier_id,
            Err(error) => {
                send_error(&mut browser_session, "prepare_rejected", &error.to_string()).await;
                let _ = browser_session.close(None).await;
                return;
            }
        };
        let ready = PtyCarrierServerMessage::Ready {
            carrier_id: carrier_id.clone(),
            exec_request_id: prepare.exec_request_id,
        };
        let ready = serde_json::to_string(&ready).unwrap_or_else(|_| {
            "{\"type\":\"error\",\"code\":\"encode_failed\",\"message\":\"Carrier setup failed\"}".into()
        });
        if browser_session.text(ready).await.is_err() {
            registry
                .disconnect(
                    &carrier_id,
                    connections.as_ref(),
                    PtyCloseReason::CarrierDisconnected,
                )
                .await;
            return;
        }

        let ended = loop {
            tokio::select! {
                incoming = browser_stream.next() => match incoming {
                    Some(Ok(AggregatedMessage::Binary(bytes))) => {
                        if let Err(error) = registry
                            .forward_browser_binary(&carrier_id, bytes, connections.as_ref())
                            .await
                        {
                            break format!("browser frame refused: {error:?}");
                        }
                    }
                    Some(Ok(AggregatedMessage::Ping(bytes))) => {
                        if browser_session.pong(&bytes).await.is_err() {
                            break "browser pong failed".to_string();
                        }
                    }
                    Some(Ok(AggregatedMessage::Pong(_))) => {}
                    Some(Ok(AggregatedMessage::Close(_))) => break "browser closed".to_string(),
                    Some(Err(error)) => break format!("browser stream failed: {error}"),
                    None => break "browser stream ended".to_string(),
                    Some(Ok(AggregatedMessage::Text(_))) => {
                        break "browser sent a text frame".to_string();
                    }
                },
                output = output_rx.recv() => match output {
                    Some(bytes) => {
                        if browser_session.binary(bytes).await.is_err() {
                            break "browser send failed".to_string();
                        }
                    }
                    None => break "carrier output ended".to_string(),
                }
            }
        };
        log::info!("[exec-pty] carrier {carrier_id} ended: {ended}");
        registry
            .disconnect(
                &carrier_id,
                connections.as_ref(),
                PtyCloseReason::CarrierDisconnected,
            )
            .await;
        let _ = browser_session.close(None).await;
    });
    Ok(response)
}

async fn send_error(session: &mut actix_ws::Session, code: &str, message: &str) {
    let payload = PtyCarrierServerMessage::Error {
        code: code.to_string(),
        message: message.to_string(),
    };
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = session.text(text).await;
    }
}

fn same_origin(req: &HttpRequest) -> bool {
    let Some(origin) = req
        .headers()
        .get(actix_web::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let info = req.connection_info();
    // A proxy forwarding the upgrade may report the WebSocket scheme
    // (`X-Forwarded-Proto: ws`), while the page origin is HTTP(S).
    let scheme = match info.scheme() {
        "ws" => "http",
        "wss" => "https",
        scheme => scheme,
    };
    let Ok(expected) = url::Url::parse(&format!("{scheme}://{}", info.host())) else {
        return false;
    };
    let Ok(actual) = url::Url::parse(origin) else {
        return false;
    };
    actual.origin() == expected.origin()
}

#[cfg(test)]
mod tests {
    use super::same_origin;
    use actix_web::test::TestRequest;

    fn request(origin: &str, headers: &[(&str, &str)]) -> actix_web::HttpRequest {
        let mut request = TestRequest::get()
            .uri("/api/desk/exec-pty")
            .insert_header(("Host", "localhost:5174"))
            .insert_header(("Origin", origin));
        for header in headers {
            request = request.insert_header(*header);
        }
        request.to_http_request()
    }

    #[test]
    fn a_page_of_this_server_is_same_origin() {
        assert!(same_origin(&request("http://localhost:5174", &[])));
    }

    #[test]
    fn a_proxied_upgrade_reporting_the_websocket_scheme_is_same_origin() {
        assert!(same_origin(&request(
            "http://localhost:5174",
            &[("X-Forwarded-Proto", "ws")]
        )));
        assert!(same_origin(&request(
            "https://localhost:5174",
            &[("X-Forwarded-Proto", "wss")]
        )));
    }

    #[test]
    fn other_origins_are_refused() {
        assert!(!same_origin(&request("http://evil.example", &[])));
        assert!(!same_origin(&request("http://localhost:5175", &[])));
        assert!(!same_origin(&request(
            "https://localhost:5174",
            &[("X-Forwarded-Proto", "ws")]
        )));
        assert!(!same_origin(&request(
            "http://localhost:5174",
            &[("X-Forwarded-Proto", "wss")]
        )));
    }
}
