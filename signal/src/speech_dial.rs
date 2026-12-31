//! Host-side `deepseek_speech_v1` and `openai_compatible_v1` ASR and TTS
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
const OPENAI_COMPAT_ASR_MODEL: &str = "whisper-1";
const OPENAI_COMPAT_TTS_MODEL: &str = "tts-1";
const OPENAI_COMPAT_DEFAULT_VOICE: &str = "alloy";
const TTS_HTTP_CHUNK_READ_LIMIT: usize = 64 * 1024;

/// Build the OpenAI-compatible ASR endpoint URL from a validated base URL.
pub(crate) fn openai_asr_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/audio/transcriptions")
    } else {
        format!("{trimmed}/v1/audio/transcriptions")
    }
}

/// Build the OpenAI-compatible TTS endpoint URL from a validated base URL.
pub(crate) fn openai_tts_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/audio/speech")
    } else {
        format!("{trimmed}/v1/audio/speech")
    }
}

fn encode_openai_multipart_wav(boundary: &str, filename: &str, wav_bytes: &[u8]) -> Vec<u8> {
    let safe_name = filename.replace(['"', '\r', '\n', '\\'], "_");
    let mut body = Vec::with_capacity(wav_bytes.len() + 384);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
    body.extend_from_slice(OPENAI_COMPAT_ASR_MODEL.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

pub(crate) fn parse_openai_asr_response(
    body: &str,
    estimated_duration_ms: u64,
) -> Result<DeepseekAsrResponse, &'static str> {
    #[derive(serde::Deserialize)]
    struct OpenAiAsrBody {
        text: String,
        #[serde(default)]
        duration: Option<f64>,
    }
    let parsed: OpenAiAsrBody = serde_json::from_str(body).map_err(|_| "invalid_asr_response")?;
    let duration_ms = parsed
        .duration
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| (d * 1000.0).round() as u64)
        .unwrap_or(estimated_duration_ms);
    Ok(DeepseekAsrResponse {
        request_id: String::new(),
        text: parsed.text,
        duration_ms,
    })
}

pub(crate) fn encode_openai_tts_body(text: &str, voice: Option<&str>) -> String {
    let selected_voice = voice
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(OPENAI_COMPAT_DEFAULT_VOICE);
    serde_json::json!({
        "model": OPENAI_COMPAT_TTS_MODEL,
        "input": text,
        "voice": selected_voice,
        "response_format": "pcm",
    })
    .to_string()
}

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

/// Submit a single WAV utterance using the configured speech wire protocol.
pub async fn transcribe_wav(
    cfg: &SpeechGatewayConfig,
    wav_bytes: &[u8],
    filename: &str,
    cancel: &CancellationToken,
) -> Result<DeepseekAsrResponse, SpeechDialError> {
    if !cfg.enabled || !cfg.asr_enabled {
        return Err(SpeechDialError::Disabled);
    }
    let protocol = cfg
        .speech_wire_protocol
        .ok_or(SpeechDialError::Misconfigured("unsupported_protocol"))?;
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
    let boundary = format!("lad-asr-{}", uuid::Uuid::new_v4().simple());
    let (url, body) = match protocol {
        SpeechWireProtocol::DeepseekSpeechV1 => (
            deepseek_asr_url(base_url),
            encode_multipart_wav(&boundary, filename, wav_bytes),
        ),
        SpeechWireProtocol::OpenaiCompatibleV1 => (
            openai_asr_url(base_url),
            encode_openai_multipart_wav(&boundary, filename, wav_bytes),
        ),
    };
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
    match protocol {
        SpeechWireProtocol::DeepseekSpeechV1 => parse_deepseek_asr_response(&text)
            .map_err(|e| SpeechDialError::PostDispatch(e.to_string())),
        SpeechWireProtocol::OpenaiCompatibleV1 => {
            let est = desk_diagnose_core::desktop_assistance::estimate_wav_duration_ms(wav_bytes)
                .unwrap_or(0);
            parse_openai_asr_response(&text, est)
                .map_err(|e| SpeechDialError::PostDispatch(e.to_string()))
        }
    }
}

/// Stream 24 kHz mono 16-bit PCM chunks using the configured speech wire protocol.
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
    let protocol = cfg
        .speech_wire_protocol
        .ok_or(SpeechDialError::Misconfigured("unsupported_protocol"))?;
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
    let voice = voice_override.or(cfg.voice.as_deref());

    if protocol == SpeechWireProtocol::OpenaiCompatibleV1 {
        let url = openai_tts_url(base_url);
        let body = encode_openai_tts_body(text, voice);
        let send_fut = client
            .post(&url)
            .insert_header(("Authorization", format!("Bearer {api_key}")))
            .insert_header(("Content-Type", "application/json"))
            .send_body(body);
        let mut response = tokio::select! {
            _ = cancel.cancelled() => return Err(SpeechDialError::Cancelled),
            res = send_fut => res.map_err(|e| SpeechDialError::PostDispatch(e.to_string()))?,
        };
        let status = response.status();
        if !status.is_success() {
            let payload = response
                .body()
                .limit(MAX_ASR_RESPONSE_BYTES)
                .await
                .unwrap_or_default();
            let err_text = String::from_utf8_lossy(&payload);
            let msg = serde_json::from_str::<serde_json::Value>(&err_text)
                .ok()
                .and_then(|v| {
                    v.get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "upstream_tts_error".to_string());
            return Err(SpeechDialError::UpstreamHttp {
                status: status.as_u16(),
                message: msg,
            });
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut pcm_bytes: u64 = 0;
        let mut carry: Option<u8> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Err(SpeechDialError::Cancelled),
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(SpeechDialError::PostDispatch("tts_timeout".into()));
                }
                chunk = response.next() => match chunk {
                    Some(Ok(bytes)) => {
                        let mut buf = Vec::with_capacity(bytes.len() + usize::from(carry.is_some()));
                        if let Some(prev) = carry.take() {
                            buf.push(prev);
                        }
                        buf.extend_from_slice(&bytes);
                        if buf.len() % 2 == 1 {
                            carry = buf.pop();
                        }
                        for piece in buf.chunks(TTS_HTTP_CHUNK_READ_LIMIT) {
                            if piece.is_empty() {
                                continue;
                            }
                            pcm_bytes = pcm_bytes.saturating_add(piece.len() as u64);
                            if chunk_tx.send(piece.to_vec()).await.is_err() {
                                return Err(SpeechDialError::Cancelled);
                            }
                        }
                    }
                    Some(Err(e)) => {
                        return Err(SpeechDialError::PostDispatch(e.to_string()));
                    }
                    None => return Ok(pcm_bytes),
                }
            }
        }
    }

    let ws_url = deepseek_tts_ws_url(base_url).map_err(SpeechDialError::Misconfigured)?;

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

    #[test]
    fn openai_compatible_v1_urls_and_codecs_work() {
        assert_eq!(
            openai_asr_url("https://api.example.com"),
            "https://api.example.com/v1/audio/transcriptions"
        );
        assert_eq!(
            openai_asr_url("https://api.example.com/v1/"),
            "https://api.example.com/v1/audio/transcriptions"
        );
        assert_eq!(
            openai_tts_url("https://api.example.com"),
            "https://api.example.com/v1/audio/speech"
        );
        assert_eq!(
            openai_tts_url("https://api.example.com/v1"),
            "https://api.example.com/v1/audio/speech"
        );
        let parsed =
            parse_openai_asr_response(r#"{"text":"hello world","duration":1.25}"#, 999).unwrap();
        assert_eq!(parsed.text, "hello world");
        assert_eq!(parsed.duration_ms, 1250);
        let fallback = parse_openai_asr_response(r#"{"text":"fallback"}"#, 800).unwrap();
        assert_eq!(fallback.duration_ms, 800);
        let body: serde_json::Value =
            serde_json::from_str(&encode_openai_tts_body("hi", None)).unwrap();
        assert_eq!(body["response_format"], "pcm");
        assert_eq!(body["voice"], "alloy");
        assert_eq!(body["input"], "hi");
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
