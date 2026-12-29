//! Host-side `deepseek_speech_v1` ASR (HTTPS multipart) and TTS (`wss://` PCM)
//! dialing for the OSS signal server.
//!
//! Reuses `model_dial::SsrfResolver`, `shared_tls_config()`, and
//! `disable_redirects()` so credentials never cross redirects or unguarded
//! addresses.

use std::time::Duration;

use desk_agent_protocol::speech::SpeechWireProtocol;
use desk_diagnose_core::desktop_assistance::{
    DeepseekAsrResponse, DeepseekTtsEvent, deepseek_asr_url, deepseek_tts_ws_url,
    encode_deepseek_tts_finish_text, encode_deepseek_tts_text, parse_deepseek_asr_response,
    parse_deepseek_tts_event,
};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::model_dial::{
    SsrfResolver, configured_enforce_public_tls, configured_ssrf_mode, shared_tls_config,
};
use crate::speech_gateway::SpeechGatewayConfig;

const MAX_ASR_RESPONSE_BYTES: usize = 256 * 1024;
const CONNECT_TIMEOUT_SECS: u64 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechDialError {
    Disabled,
    Misconfigured(&'static str),
    PolicyRejected(String),
    Cancelled,
    /// Failed before bytes left this host (safe to release hold without fencing).
    PreDispatch(String),
    /// Failed or timed out after request dispatch (outcome may be unknown).
    PostDispatch(String),
    UpstreamHttp {
        status: u16,
        message: String,
    },
}

impl std::fmt::Display for SpeechDialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("speech gateway disabled"),
            Self::Misconfigured(reason) => write!(f, "speech gateway misconfigured: {reason}"),
            Self::PolicyRejected(msg) => write!(f, "speech transport policy rejected: {msg}"),
            Self::Cancelled => f.write_str("speech call cancelled"),
            Self::PreDispatch(msg) => write!(f, "speech pre-dispatch error: {msg}"),
            Self::PostDispatch(msg) => write!(f, "speech post-dispatch error: {msg}"),
            Self::UpstreamHttp { status, message } => {
                write!(f, "speech upstream HTTP {status}: {message}")
            }
        }
    }
}

fn build_client(base_url: &str, timeout: Duration) -> Result<awc::Client, SpeechDialError> {
    let scheme_is_tls = base_url.trim_start().starts_with("https://");
    let mode = configured_ssrf_mode();
    let enforce_public_tls = configured_enforce_public_tls();
    desk_utils::ssrf::check_transport_for_url(
        base_url,
        mode == desk_utils::ssrf::ProviderSsrfMode::Relaxed,
        scheme_is_tls,
        enforce_public_tls,
    )
    .map_err(|e| SpeechDialError::PolicyRejected(e.to_string()))?;

    let tcp =
        actix_tls::connect::Connector::new(actix_tls::connect::Resolver::custom(SsrfResolver {
            mode,
            scheme_is_tls,
            enforce_public_tls,
        }))
        .service();
    let mut connector = awc::Connector::new()
        .connector(tcp)
        .timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS));
    if scheme_is_tls {
        connector = connector.rustls_0_23(shared_tls_config());
    }
    Ok(awc::Client::builder()
        .disable_redirects()
        .connector(connector)
        .timeout(timeout)
        .finish())
}

fn encode_multipart_wav(boundary: &str, filename: &str, wav_bytes: &[u8]) -> Vec<u8> {
    let safe_name = filename.replace(['"', '\r', '\n', '\\'], "_");
    let mut body = Vec::with_capacity(wav_bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Submit a single WAV utterance to `<base_url>/v1/tools/asr`.
pub async fn transcribe_wav(
    cfg: &SpeechGatewayConfig,
    wav_bytes: &[u8],
    filename: &str,
    cancel: &CancellationToken,
) -> Result<DeepseekAsrResponse, SpeechDialError> {
    if !cfg.enabled || !cfg.asr_enabled {
        return Err(SpeechDialError::Disabled);
    }
    if cfg.speech_wire_protocol != Some(SpeechWireProtocol::DeepseekSpeechV1) {
        return Err(SpeechDialError::Misconfigured("unsupported_protocol"));
    }
    let base_url = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or(SpeechDialError::Misconfigured("missing_base_url"))?;
    let api_key = cfg
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or(SpeechDialError::Misconfigured("missing_api_key"))?;
    if cancel.is_cancelled() {
        return Err(SpeechDialError::Cancelled);
    }

    let timeout = Duration::from_millis(u64::from(cfg.request_timeout_ms));
    let client = build_client(base_url, timeout)?;
    let url = deepseek_asr_url(base_url);
    let boundary = format!("lad-asr-{}", uuid::Uuid::new_v4().simple());
    let body = encode_multipart_wav(&boundary, filename, wav_bytes);
    let content_type = format!("multipart/form-data; boundary={boundary}");

    let send_fut = client
        .post(&url)
        .insert_header(("Authorization", format!("Bearer {api_key}")))
        .insert_header(("Content-Type", content_type))
        .send_body(body);

    let mut response = tokio::select! {
        _ = cancel.cancelled() => return Err(SpeechDialError::Cancelled),
        res = send_fut => res.map_err(|e| SpeechDialError::PostDispatch(e.to_string()))?,
    };
    let status = response.status();
    let payload = tokio::select! {
        _ = cancel.cancelled() => return Err(SpeechDialError::Cancelled),
        res = response.body().limit(MAX_ASR_RESPONSE_BYTES) => {
            res.map_err(|e| SpeechDialError::PostDispatch(e.to_string()))?
        }
    };
    let text = String::from_utf8_lossy(&payload);
    if !status.is_success() {
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "upstream_asr_error".to_string());
        return Err(SpeechDialError::UpstreamHttp {
            status: status.as_u16(),
            message: msg,
        });
    }
    parse_deepseek_asr_response(&text).map_err(|e| SpeechDialError::PostDispatch(e.to_string()))
}

/// Stream 24 kHz mono 16-bit PCM chunks from `wss://<host>/v1/tools/tts?format=pcm`.
pub async fn stream_tts_pcm(
    cfg: &SpeechGatewayConfig,
    text: &str,
    voice_override: Option<&str>,
    cancel: &CancellationToken,
    chunk_tx: mpsc::Sender<Vec<u8>>,
) -> Result<u64, SpeechDialError> {
    if !cfg.enabled || !cfg.tts_enabled {
        return Err(SpeechDialError::Disabled);
    }
    if cfg.speech_wire_protocol != Some(SpeechWireProtocol::DeepseekSpeechV1) {
        return Err(SpeechDialError::Misconfigured("unsupported_protocol"));
    }
    let base_url = cfg
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or(SpeechDialError::Misconfigured("missing_base_url"))?;
    let api_key = cfg
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or(SpeechDialError::Misconfigured("missing_api_key"))?;
    if cancel.is_cancelled() {
        return Err(SpeechDialError::Cancelled);
    }

    let ws_url = deepseek_tts_ws_url(base_url).map_err(SpeechDialError::Misconfigured)?;
    let timeout = Duration::from_millis(u64::from(cfg.request_timeout_ms));
    let client = build_client(base_url, timeout)?;
    let voice = voice_override.or(cfg.voice.as_deref());

    let connect_fut = client
        .ws(&ws_url)
        .set_header("Authorization", format!("Bearer {api_key}"))
        .connect();

    let (_resp, mut framed) = tokio::select! {
        _ = cancel.cancelled() => return Err(SpeechDialError::Cancelled),
        res = connect_fut => res.map_err(|e| SpeechDialError::PreDispatch(e.to_string()))?,
    };

    framed
        .send(awc::ws::Message::Text(
            encode_deepseek_tts_text(text, voice).into(),
        ))
        .await
        .map_err(|e| SpeechDialError::PostDispatch(e.to_string()))?;
    framed
        .send(awc::ws::Message::Text(
            encode_deepseek_tts_finish_text().into(),
        ))
        .await
        .map_err(|e| SpeechDialError::PostDispatch(e.to_string()))?;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut pcm_bytes: u64 = 0;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = framed.close().await;
                return Err(SpeechDialError::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = framed.close().await;
                return Err(SpeechDialError::PostDispatch("tts_timeout".into()));
            }
            frame = framed.next() => {
                match frame {
                    Some(Ok(awc::ws::Frame::Binary(bytes))) => {
                        pcm_bytes = pcm_bytes.saturating_add(bytes.len() as u64);
                        if chunk_tx.send(bytes.to_vec()).await.is_err() {
                            let _ = framed.close().await;
                            return Err(SpeechDialError::Cancelled);
                        }
                    }
                    Some(Ok(awc::ws::Frame::Text(msg))) => {
                        let s = String::from_utf8_lossy(&msg);
                        match parse_deepseek_tts_event(&s) {
                            Ok(DeepseekTtsEvent::Finish) => {
                                let _ = framed.close().await;
                                return Ok(pcm_bytes);
                            }
                            Ok(DeepseekTtsEvent::Error(err)) => {
                                let _ = framed.close().await;
                                return Err(SpeechDialError::PostDispatch(err));
                            }
                            Ok(DeepseekTtsEvent::Other) => {}
                            Err(err) => {
                                let _ = framed.close().await;
                                return Err(SpeechDialError::PostDispatch(err.into()));
                            }
                        }
                    }
                    Some(Ok(awc::ws::Frame::Ping(data))) => {
                        let _ = framed.send(awc::ws::Message::Pong(data)).await;
                    }
                    Some(Ok(awc::ws::Frame::Close(_))) | None => {
                        return Err(SpeechDialError::PostDispatch("tts_stream_closed_early".into()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        return Err(SpeechDialError::PostDispatch(e.to_string()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_payload_contains_sanitized_filename_and_wav_bytes() {
        let wav = b"RIFF\x24\x00\x00\x00WAVE";
        let body = encode_multipart_wav("bnd", "clip\"1\r\n.wav", wav);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("filename=\"clip_1__.wav\""));
        assert!(text.contains("Content-Type: audio/wav"));
        assert!(body.windows(wav.len()).any(|w| w == wav));
    }

    #[actix_web::test]
    async fn public_plaintext_or_metadata_url_rejected_before_dial() {
        let mut cfg = SpeechGatewayConfig {
            enabled: true,
            asr_enabled: true,
            speech_wire_protocol: Some(SpeechWireProtocol::DeepseekSpeechV1),
            base_url: Some("http://169.254.169.254".into()),
            api_key: Some("test-key".into()),
            ..SpeechGatewayConfig::default()
        };
        let cancel = CancellationToken::new();
        let err = transcribe_wav(&cfg, b"RIFF", "a.wav", &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, SpeechDialError::PolicyRejected(_)));

        cfg.base_url = Some("http://8.8.8.8".into());
        let err = transcribe_wav(&cfg, b"RIFF", "a.wav", &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, SpeechDialError::PolicyRejected(_)));
    }
}
