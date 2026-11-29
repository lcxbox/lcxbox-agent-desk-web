//! Input-to-display latency sampling on the daemon side.
//!
//! The daemon stamps each browser input with its own process clock when the
//! DataChannel message arrives. The worker echoes that stamp, together with
//! the browser's own timestamp, on the first eligible video frame captured
//! after the input. When that frame's first RTP packet is submitted, the
//! frame-timing interceptor records the host span on the same daemon clock
//! and queues a record for the downstream-only `frame_stats` DataChannel.
//! The browser pairs the record with the displayed frame by RTP timestamp
//! and computes everything else on its own clock, so no clock is compared
//! across machines or processes.

use std::cell::Cell;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::Instant;

use async_trait::async_trait;
use desk_ipc_protocol::message::InputEcho;
use serde::Serialize;
use tokio::sync::mpsc;
use webrtc::data_channel::RTCDataChannel;
use webrtc::interceptor::stream_info::StreamInfo;
use webrtc::interceptor::{
    Attributes, Interceptor, InterceptorBuilder, RTCPReader, RTCPWriter, RTPReader, RTPWriter,
};

static CLOCK_BASE: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Monotonic daemon process clock in microseconds. Only meaningful inside
/// this process; the worker carries it back opaquely.
pub(crate) fn daemon_clock_us() -> u64 {
    u64::try_from(CLOCK_BASE.elapsed().as_micros()).unwrap_or(u64::MAX)
}

tokio::task_local! {
    static FRAME_ECHO: Cell<Option<InputEcho>>;
}

/// Runs one `write_sample` with `echo` visible to the frame-timing
/// interceptor of the same task. The first video packet the write submits
/// takes it; a write that submits no packet or is cancelled leaves nothing
/// behind, and retransmissions run on other tasks and never see it.
pub(super) async fn with_frame_echo<F: Future>(echo: Option<InputEcho>, write: F) -> F::Output {
    match echo {
        Some(echo) => FRAME_ECHO.scope(Cell::new(Some(echo)), write).await,
        None => write.await,
    }
}

fn take_frame_echo() -> Option<InputEcho> {
    FRAME_ECHO.try_with(Cell::take).ok().flatten()
}

/// One sample sent to the browser on the `frame_stats` channel.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(super) struct FrameStatsRecord {
    /// RTP timestamp of the video frame that answers the input.
    pub rtp_ts: u32,
    /// The browser's own timestamp of that input, echoed unchanged.
    pub client_time: f64,
    /// Daemon receipt of the input → first RTP packet of the frame.
    pub host_us: u64,
}

const FRAME_STATS_QUEUE_CAP: usize = 64;

/// Per-PC outlet for [`FrameStatsRecord`]s. Records are offered without
/// waiting and dropped when the queue is full or no `frame_stats` channel is
/// attached, so telemetry can never hold up a video write. Records exist
/// only while the browser stamps its inputs, which it does only while its
/// stats panel (and so the channel) is open.
pub struct FrameStatsSink {
    tx: mpsc::Sender<FrameStatsRecord>,
    channel: Arc<StdMutex<Option<Arc<RTCDataChannel>>>>,
}

impl FrameStatsSink {
    /// Creates the sink and its writer task. The task exits once the PC
    /// context and the interceptor have both dropped their handles.
    pub fn spawn(connection_id: String) -> Arc<Self> {
        let (sink, mut rx) = Self::new();
        let channel = Arc::clone(&sink.channel);
        tokio::spawn(async move {
            while let Some(record) = rx.recv().await {
                let Some(dc) = lock(&channel).clone() else {
                    continue;
                };
                let Ok(text) = serde_json::to_string(&record) else {
                    continue;
                };
                if let Err(error) = dc.send_text(text).await {
                    log::debug!("[FrameStats] {connection_id}: dropped a record: {error}");
                }
            }
        });
        sink
    }

    fn new() -> (Arc<Self>, mpsc::Receiver<FrameStatsRecord>) {
        let (tx, rx) = mpsc::channel(FRAME_STATS_QUEUE_CAP);
        let sink = Arc::new(Self {
            tx,
            channel: Arc::new(StdMutex::new(None)),
        });
        (sink, rx)
    }

    /// Makes `dc` the channel records are sent on, replacing any earlier one.
    /// Closing a replaced channel later does not detach the current one.
    pub(super) fn attach(&self, dc: Arc<RTCDataChannel>) {
        let token = Arc::as_ptr(&dc) as usize;
        let slot = Arc::clone(&self.channel);
        dc.on_close(Box::new(move || {
            detach_if_current(&slot, token);
            Box::pin(async {})
        }));
        *lock(&self.channel) = Some(dc);
    }

    fn offer(&self, record: FrameStatsRecord) {
        let _ = self.tx.try_send(record);
    }
}

/// Clears the channel slot only if it still holds the channel identified by
/// `token`, so a replaced channel closing late cannot detach its successor.
fn detach_if_current(slot: &StdMutex<Option<Arc<RTCDataChannel>>>, token: usize) {
    let mut current = lock(slot);
    if current
        .as_ref()
        .is_some_and(|dc| Arc::as_ptr(dc) as usize == token)
    {
        *current = None;
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers the frame-timing interceptor. Must be added after the default
/// interceptors so it wraps them: the NACK responder then retransmits
/// through the inner writer and retransmissions never reach this one.
pub(super) struct FrameTimingInterceptorBuilder {
    pub sink: Arc<FrameStatsSink>,
}

impl InterceptorBuilder for FrameTimingInterceptorBuilder {
    fn build(
        &self,
        _id: &str,
    ) -> Result<Arc<dyn Interceptor + Send + Sync>, webrtc::interceptor::Error> {
        Ok(Arc::new(FrameTimingInterceptor {
            sink: Arc::clone(&self.sink),
        }))
    }
}

struct FrameTimingInterceptor {
    sink: Arc<FrameStatsSink>,
}

#[async_trait]
impl Interceptor for FrameTimingInterceptor {
    async fn bind_rtcp_reader(
        &self,
        reader: Arc<dyn RTCPReader + Send + Sync>,
    ) -> Arc<dyn RTCPReader + Send + Sync> {
        reader
    }

    async fn bind_rtcp_writer(
        &self,
        writer: Arc<dyn RTCPWriter + Send + Sync>,
    ) -> Arc<dyn RTCPWriter + Send + Sync> {
        writer
    }

    async fn bind_local_stream(
        &self,
        info: &StreamInfo,
        writer: Arc<dyn RTPWriter + Send + Sync>,
    ) -> Arc<dyn RTPWriter + Send + Sync> {
        if !info.mime_type.to_ascii_lowercase().starts_with("video/") {
            return writer;
        }
        Arc::new(FrameTimingWriter {
            next: writer,
            sink: Arc::clone(&self.sink),
        })
    }

    async fn unbind_local_stream(&self, _info: &StreamInfo) {}

    async fn bind_remote_stream(
        &self,
        _info: &StreamInfo,
        reader: Arc<dyn RTPReader + Send + Sync>,
    ) -> Arc<dyn RTPReader + Send + Sync> {
        reader
    }

    async fn unbind_remote_stream(&self, _info: &StreamInfo) {}

    async fn close(&self) -> Result<(), webrtc::interceptor::Error> {
        Ok(())
    }
}

struct FrameTimingWriter {
    next: Arc<dyn RTPWriter + Send + Sync>,
    sink: Arc<FrameStatsSink>,
}

#[async_trait]
impl RTPWriter for FrameTimingWriter {
    async fn write(
        &self,
        pkt: &webrtc::rtp::packet::Packet,
        attributes: &Attributes,
    ) -> Result<usize, webrtc::interceptor::Error> {
        if let Some(echo) = take_frame_echo() {
            self.sink.offer(FrameStatsRecord {
                rtp_ts: pkt.header.timestamp,
                client_time: echo.client_time,
                host_us: daemon_clock_us().saturating_sub(echo.daemon_rx_us),
            });
        }
        self.next.write(pkt, attributes).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use webrtc::api::media_engine::MIME_TYPE_H264;
    use webrtc::media::Sample;
    use webrtc::peer_connection::RTCPeerConnection;
    use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
    use webrtc::rtp::packet::Packet;
    use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
    use webrtc::track::track_local::TrackLocal;
    use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

    use super::*;
    use crate::daemon::pc_manager::build_peer_connection;
    use crate::model::settings::Settings;

    #[derive(Default)]
    struct CountingWriter {
        writes: AtomicUsize,
    }

    #[async_trait]
    impl RTPWriter for CountingWriter {
        async fn write(
            &self,
            _pkt: &Packet,
            _attributes: &Attributes,
        ) -> Result<usize, webrtc::interceptor::Error> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(0)
        }
    }

    fn echo(client_time: f64) -> InputEcho {
        InputEcho {
            client_time,
            daemon_rx_us: daemon_clock_us(),
        }
    }

    fn packet(timestamp: u32) -> Packet {
        let mut pkt = Packet::default();
        pkt.header.timestamp = timestamp;
        pkt
    }

    async fn bind(
        sink: &Arc<FrameStatsSink>,
        mime_type: &str,
        next: Arc<dyn RTPWriter + Send + Sync>,
    ) -> Arc<dyn RTPWriter + Send + Sync> {
        let interceptor = FrameTimingInterceptorBuilder {
            sink: Arc::clone(sink),
        }
        .build("")
        .expect("build interceptor");
        let info = StreamInfo {
            mime_type: mime_type.to_owned(),
            ..Default::default()
        };
        interceptor.bind_local_stream(&info, next).await
    }

    #[tokio::test]
    async fn the_first_packet_of_a_scoped_write_records_the_frame_once() {
        let (sink, mut rx) = FrameStatsSink::new();
        let next = Arc::new(CountingWriter::default());
        let writer = bind(&sink, "video/H264", next.clone()).await;
        let attributes = Attributes::new();

        with_frame_echo(Some(echo(12.5)), async {
            writer.write(&packet(900), &attributes).await.unwrap();
            writer.write(&packet(900), &attributes).await.unwrap();
        })
        .await;

        assert_eq!(
            next.writes.load(Ordering::Relaxed),
            2,
            "packets pass through"
        );
        let record = rx.try_recv().expect("one record");
        assert_eq!(record.rtp_ts, 900);
        assert_eq!(record.client_time, 12.5);
        assert!(rx.try_recv().is_err(), "the second packet records nothing");
    }

    #[tokio::test]
    async fn audio_streams_are_left_unwrapped() {
        let (sink, _rx) = FrameStatsSink::new();
        let next: Arc<dyn RTPWriter + Send + Sync> = Arc::new(CountingWriter::default());
        let writer = bind(&sink, "audio/opus", Arc::clone(&next)).await;
        assert!(Arc::ptr_eq(&writer, &next));
    }

    /// The NACK responder retransmits from its own task; neither it nor a
    /// write outside any scope may claim the echo of the frame being written.
    #[tokio::test]
    async fn writes_from_other_tasks_or_outside_a_scope_record_nothing() {
        let (sink, mut rx) = FrameStatsSink::new();
        let writer = bind(&sink, "video/H264", Arc::new(CountingWriter::default())).await;
        let attributes = Attributes::new();

        writer.write(&packet(1), &attributes).await.unwrap();
        with_frame_echo(Some(echo(1.0)), async {
            let retransmit = Arc::clone(&writer);
            tokio::spawn(async move {
                retransmit
                    .write(&packet(2), &Attributes::new())
                    .await
                    .unwrap();
            })
            .await
            .unwrap();
            assert!(rx.try_recv().is_err(), "retransmission recorded nothing");
            writer.write(&packet(3), &attributes).await.unwrap();
        })
        .await;

        assert_eq!(rx.try_recv().map(|r| r.rtp_ts).ok(), Some(3));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_cancelled_write_leaves_nothing_for_the_next_frame() {
        let (sink, mut rx) = FrameStatsSink::new();
        let writer = bind(&sink, "video/H264", Arc::new(CountingWriter::default())).await;

        let stalled = with_frame_echo(Some(echo(1.0)), std::future::pending::<()>());
        assert!(
            tokio::time::timeout(Duration::from_millis(5), stalled)
                .await
                .is_err()
        );
        with_frame_echo(None, writer.write(&packet(5), &Attributes::new()))
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_full_queue_drops_records_instead_of_waiting() {
        let (sink, mut rx) = FrameStatsSink::new();
        let record = FrameStatsRecord {
            rtp_ts: 0,
            client_time: 0.0,
            host_us: 0,
        };
        for _ in 0..FRAME_STATS_QUEUE_CAP + 5 {
            sink.offer(record);
        }
        let mut queued = 0;
        while rx.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, FRAME_STATS_QUEUE_CAP);
    }

    #[tokio::test]
    async fn a_replaced_channel_closing_late_keeps_its_successor_attached() {
        let pc = build_peer_connection(
            vec![],
            &Settings::default(),
            FrameStatsSink::spawn("t".into()),
        )
        .await
        .expect("pc");
        let first = pc
            .create_data_channel("frame_stats", None)
            .await
            .expect("dc");
        let second = pc
            .create_data_channel("frame_stats", None)
            .await
            .expect("dc");
        let (sink, _rx) = FrameStatsSink::new();

        sink.attach(Arc::clone(&first));
        sink.attach(Arc::clone(&second));
        detach_if_current(&sink.channel, Arc::as_ptr(&first) as usize);
        assert!(
            lock(&sink.channel)
                .as_ref()
                .is_some_and(|dc| Arc::ptr_eq(dc, &second)),
            "the late close of the replaced channel left the new one attached"
        );
        detach_if_current(&sink.channel, Arc::as_ptr(&second) as usize);
        assert!(lock(&sink.channel).is_none());
        let _ = pc.close().await;
    }

    async fn connect(offerer: &RTCPeerConnection, answerer: &RTCPeerConnection) {
        let offer = offerer.create_offer(None).await.expect("offer");
        let mut gathered = offerer.gathering_complete_promise().await;
        offerer
            .set_local_description(offer)
            .await
            .expect("set offer");
        let _ = gathered.recv().await;
        answerer
            .set_remote_description(offerer.local_description().await.expect("offer sdp"))
            .await
            .expect("remote offer");
        let answer = answerer.create_answer(None).await.expect("answer");
        let mut gathered = answerer.gathering_complete_promise().await;
        answerer
            .set_local_description(answer)
            .await
            .expect("set answer");
        let _ = gathered.recv().await;
        offerer
            .set_remote_description(answerer.local_description().await.expect("answer sdp"))
            .await
            .expect("remote answer");
    }

    fn h264_sample(marker: u8) -> Sample {
        Sample {
            data: bytes::Bytes::from(vec![0, 0, 0, 1, 0x41, marker, 0x9a, 0x9a]),
            duration: Duration::from_millis(33),
            ..Default::default()
        }
    }

    /// End to end through two real peer connections: each record names the
    /// RTP timestamp the browser side actually receives for the frame that
    /// was written with that echo.
    #[tokio::test]
    async fn records_pair_with_the_received_frame_of_the_same_write() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let settings = Settings::default();
        let (sink, mut records) = FrameStatsSink::new();
        let host = build_peer_connection(vec![], &settings, Arc::clone(&sink))
            .await
            .expect("host pc");
        let browser = build_peer_connection(vec![], &settings, FrameStatsSink::spawn("b".into()))
            .await
            .expect("browser pc");

        let track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                ..Default::default()
            },
            "video".to_owned(),
            "test".to_owned(),
        ));
        host.add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .expect("add track");
        browser
            .add_transceiver_from_kind(RTPCodecType::Video, None)
            .await
            .expect("recv transceiver");

        let (received_tx, mut received) = mpsc::unbounded_channel::<(u32, u8)>();
        browser.on_track(Box::new(move |remote, _, _| {
            let received_tx = received_tx.clone();
            Box::pin(async move {
                while let Ok((pkt, _)) = remote.read_rtp().await {
                    if let Some(&marker) = pkt.payload.get(1) {
                        let _ = received_tx.send((pkt.header.timestamp, marker));
                    }
                }
            })
        }));
        let (connected_tx, mut connected) = mpsc::unbounded_channel::<()>();
        host.on_peer_connection_state_change(Box::new(move |state| {
            if state == RTCPeerConnectionState::Connected {
                let _ = connected_tx.send(());
            }
            Box::pin(async {})
        }));
        connect(&browser, &host).await;
        tokio::time::timeout(Duration::from_secs(10), connected.recv())
            .await
            .expect("peers connect");

        // Warm up until the browser side receives packets, then write three
        // frames that each carry their own echo.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            track
                .write_sample(&h264_sample(0x00))
                .await
                .expect("warm-up");
            if tokio::time::timeout(Duration::from_millis(50), received.recv())
                .await
                .is_ok()
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "no media arrived");
        }
        let frames = [(0xA1u8, 101.0), (0xB2, 202.0), (0xC3, 303.0)];
        for (marker, client_time) in frames {
            with_frame_echo(
                Some(echo(client_time)),
                track.write_sample(&h264_sample(marker)),
            )
            .await
            .expect("write frame");
        }

        let mut timestamp_of = std::collections::HashMap::new();
        while timestamp_of.len() < frames.len() {
            let (ts, marker) = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .expect("frame arrives")
                .expect("track open");
            if frames.iter().any(|(m, _)| *m == marker) {
                timestamp_of.insert(marker, ts);
            }
        }
        for (marker, client_time) in frames {
            let record = records.recv().await.expect("record");
            assert_eq!(record.client_time, client_time);
            assert_eq!(
                Some(&record.rtp_ts),
                timestamp_of.get(&marker),
                "record for frame {marker:#x} names its received RTP timestamp"
            );
        }
        let distinct: std::collections::HashSet<_> = timestamp_of.values().collect();
        assert_eq!(
            distinct.len(),
            frames.len(),
            "frames have distinct timestamps"
        );

        let _ = host.close().await;
        let _ = browser.close().await;
    }
}
