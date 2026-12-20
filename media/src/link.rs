//! One WebRTC connection to one peer, on `webrtc` 0.21 (the `rtc` core).
//!
//! Descriptions are complete: each side waits for ICE gathering to finish
//! before handing its description over.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender as StdSender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use rtc::data_channel::RTCDataChannelInit;
use rtc::interceptor::{BandwidthEstimator, EstimatorStats, Gcc, PacketReport, Registry};
use rtc::media::Sample;
use rtc::media::io::sample_builder::SampleBuilder;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::RTCIceTransportPolicy;
use rtc::peer_connection::configuration::interceptor_registry::{
    CongestionFeedback, configure_congestion_control, register_default_interceptors,
};
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine,
};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::RTCIceServer;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::rtp_transceiver::{PayloadType, RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use telinhas_protocol::{PeerId, Value};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::Track;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState,
    RTCPeerConnectionState,
};
use webrtc::rtp_transceiver::RtpSender;
use webrtc::runtime::{Runtime, default_runtime};

use crate::audio::AudioUnit;
use crate::picture::Picture;
use crate::stamp;
use crate::stats::{Stats, smooth};

const H264_FMTP: &str = "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f";
const H264_PAYLOAD_TYPE: PayloadType = 102;

// Starting low made the first seconds blocky and the climb slow (GCC adds a
// few percent per second), so start where a home connection usually is and
// let the estimator pull down if the path cannot take it.
pub(crate) const BWE_INITIAL: f64 = 6_000_000.0;
const BWE_MIN: f64 = 150_000.0;
const BWE_MAX: f64 = 50_000_000.0;

#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// Local address to bind UDP on, such as `127.0.0.1:0` or `0.0.0.0:0`.
    pub udp_addr: String,
    /// STUN URLs, such as `stun:stun.l.google.com:19302`.
    pub stun: Vec<String>,
    /// Relays (TURN) from the signaling server, for when the two networks
    /// cannot reach each other directly. They are only used then: a direct
    /// path is preferred when there is one.
    pub relays: Vec<telinhas_protocol::IceServer>,
    /// Use only the relay, never a direct path. For testing the relay, and for
    /// a network where direct connections are known not to work
    /// (`TELINHAS_FORCE_RELAY=1`).
    pub force_relay: bool,
}

impl LinkConfig {
    pub fn loopback() -> Self {
        Self {
            udp_addr: "127.0.0.1:0".into(),
            stun: Vec::new(),
            relays: Vec::new(),
            force_relay: false,
        }
    }

    /// The first non-loopback interface, with public STUN.
    pub fn internet() -> Self {
        Self {
            udp_addr: format!("{}:0", rtc_signal::get_local_ip()),
            stun: vec!["stun:stun.l.google.com:19302".into()],
            relays: Vec::new(),
            force_relay: std::env::var_os("TELINHAS_FORCE_RELAY").is_some_and(|v| v == "1"),
        }
    }
}

/// Wraps the GCC estimator to publish its target where the encoder can read it.
struct ReportingEstimator<E: BandwidthEstimator> {
    inner: E,
    target: Arc<AtomicU64>,
}

impl<E: BandwidthEstimator> ReportingEstimator<E> {
    fn publish(&self) {
        self.target
            .store(self.inner.target_bitrate().to_bits(), Ordering::Relaxed);
    }
}

impl<E: BandwidthEstimator> BandwidthEstimator for ReportingEstimator<E> {
    fn on_reports(&mut self, now: Instant, reports: &[PacketReport]) {
        self.inner.on_reports(now, reports);
        self.publish();
    }

    fn target_bitrate(&self) -> f64 {
        self.inner.target_bitrate()
    }

    fn handle_timeout(&mut self, now: Instant) {
        self.inner.handle_timeout(now);
        self.publish();
    }

    fn poll_timeout(&self) -> Option<Instant> {
        self.inner.poll_timeout()
    }

    fn stats(&self) -> EstimatorStats {
        self.inner.stats()
    }
}

/// An access unit and when it was complete, on its way to the decoder.
pub(crate) type Unit = (Vec<u8>, Instant);

/// Where a viewer's access units go to be decoded, and how it talks back.
struct RxContext {
    runtime: Arc<dyn Runtime>,
    units: StdSender<Unit>,
    backlog: Arc<AtomicUsize>,
    /// Confirmations of shown pictures, to send to the broadcaster.
    acks: Mutex<Option<UnboundedReceiver<String>>>,
    /// Where to ask the broadcaster for a new keyframe (the same path as the
    /// confirmations).
    requests: UnboundedSender<String>,
    audio: StdSender<AudioUnit>,
    stats: Arc<Mutex<Stats>>,
    peer: PeerId,
}

struct Handler {
    gathered: watch::Sender<bool>,
    state: watch::Sender<RTCPeerConnectionState>,
    rx: Option<RxContext>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.send(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.state.send(state);
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let Some(rx) = &self.rx else { return };
        let Some(mut acks) = rx.acks.lock().unwrap().take() else {
            return;
        };
        let stats = Arc::clone(&rx.stats);
        let peer = rx.peer;
        rx.runtime.spawn(Box::pin(async move {
            let mut open = false;
            loop {
                tokio::select! {
                    event = channel.poll() => match event {
                        Some(DataChannelEvent::OnOpen) => open = true,
                        Some(DataChannelEvent::OnMessage(message)) => {
                            // "L,total,encode,network,viewer,estimate" from the broadcaster.
                            let text = String::from_utf8_lossy(&message.data).into_owned();
                            if let Some(path) = parse_path(&text)
                                && let Some(entry) = stats.lock().unwrap().receiving.get_mut(&peer)
                            {
                                entry.path = path;
                            }
                        }
                        Some(DataChannelEvent::OnClose) | None => break,
                        _ => {}
                    },
                    ack = acks.recv() => {
                        let Some(ack) = ack else { break };
                        if open {
                            let _ = channel.send_text(&ack).await;
                        }
                    }
                }
            }
        }));
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let Some(rx) = &self.rx else { return };
        if track.kind().await == RtpCodecKind::Audio {
            let audio = rx.audio.clone();
            rx.runtime.spawn(Box::pin(async move {
                // One RTP packet is one Opus frame. A hole in the sequence
                // numbers is told to the decoder, which conceals it.
                let mut last: Option<u16> = None;
                while let Some(event) = track.poll().await {
                    let TrackRemoteEvent::OnRtpPacket(packet) = event else {
                        continue;
                    };
                    let seq = packet.header.sequence_number;
                    if let Some(last) = last {
                        let step = seq.wrapping_sub(last);
                        if step == 0 || step >= 0x8000 {
                            continue; // repeated or late
                        }
                        if step > 1 {
                            let _ = audio.send(AudioUnit::Lost((step - 1).min(5)));
                        }
                    }
                    last = Some(seq);
                    if audio
                        .send(AudioUnit::Packet(packet.payload.to_vec()))
                        .is_err()
                    {
                        return;
                    }
                }
            }));
            return;
        }
        let units = rx.units.clone();
        let backlog = Arc::clone(&rx.backlog);
        let requests = rx.requests.clone();
        rx.runtime.spawn(Box::pin(async move {
            let mut watch = GapWatch::default();
            // A 1080p keyframe is hundreds of packets: the builder must be
            // willing to wait for all of them before it gives up on a unit.
            let mut builder = SampleBuilder::new(1024, H264Packet::default(), 90_000);
            while let Some(event) = track.poll().await {
                let TrackRemoteEvent::OnRtpPacket(packet) = event else {
                    continue;
                };
                // A missing packet leaves a hole the decoder cannot see: ask for
                // a picture to start over from (retransmission may still fill it).
                if watch.lost(packet.header.sequence_number) {
                    let _ = requests.send("K".to_owned());
                }
                builder.push(Instant::now(), packet);
                while let Some(sample) = builder.pop(Instant::now()) {
                    backlog.fetch_add(1, Ordering::Relaxed);
                    if units.send((sample.data.to_vec(), Instant::now())).is_err() {
                        return;
                    }
                }
            }
        }));
    }
}

/// Notices missing RTP packets, and asks for a keyframe at most once a second.
#[derive(Default)]
pub(crate) struct GapWatch {
    last: Option<u16>,
    asked: Option<Instant>,
}

impl GapWatch {
    /// Whether a keyframe should be requested after packet `seq` arrived.
    pub(crate) fn lost(&mut self, seq: u16) -> bool {
        let gap = self.last.is_some_and(|last| {
            let step = seq.wrapping_sub(last);
            // 1 is in order; a small backward step is a late or repeated packet.
            step > 1 && step < 0x8000
        });
        if self.last.is_none_or(|last| seq.wrapping_sub(last) < 0x8000) {
            self.last = Some(seq);
        }
        if gap
            && self
                .asked
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.asked = Some(Instant::now());
            return true;
        }
        false
    }
}

pub(crate) fn parse_path(text: &str) -> Option<crate::stats::Path> {
    let mut parts = text.strip_prefix("L,")?.split(',');
    let mut next = || parts.next()?.parse::<f32>().ok();
    Some(crate::stats::Path {
        total_ms: next()?,
        encode_ms: next()?,
        network_ms: next()?,
        viewer_ms: next()?,
        estimate_kbps: next()?,
        ..crate::stats::Path::default()
    })
}

const OPUS_PAYLOAD_TYPE: PayloadType = 111;

fn opus_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            // In-band FEC lets the decoder conceal a lost packet from the next.
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: OPUS_PAYLOAD_TYPE,
    }
}

fn h264_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: H264_FMTP.to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: H264_PAYLOAD_TYPE,
    }
}

struct Built {
    pc: Arc<dyn PeerConnection>,
    gathered: watch::Receiver<bool>,
    state: watch::Receiver<RTCPeerConnectionState>,
}

async fn build(
    link: &LinkConfig,
    runtime: Arc<dyn Runtime>,
    rx: Option<RxContext>,
    target: Arc<AtomicU64>,
) -> Result<Built> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_codec(h264_codec(), RtpCodecKind::Video)?;
    media_engine.register_codec(opus_codec(), RtpCodecKind::Audio)?;

    let estimator = ReportingEstimator {
        inner: Gcc::new(BWE_INITIAL, BWE_MIN, BWE_MAX),
        target,
    };
    let registry = configure_congestion_control(
        Registry::new(),
        estimator,
        CongestionFeedback::Twcc,
        &mut media_engine,
    )?;
    let registry = register_default_interceptors(registry, &mut media_engine)?;

    let mut config = RTCConfigurationBuilder::new();
    let mut servers = Vec::new();
    if !link.stun.is_empty() {
        servers.push(RTCIceServer {
            urls: link.stun.clone(),
            ..Default::default()
        });
    }
    for relay in &link.relays {
        servers.push(RTCIceServer {
            urls: relay.urls.clone(),
            username: relay.username.clone(),
            credential: relay.credential.clone(),
        });
    }
    if !servers.is_empty() {
        config = config.with_ice_servers(servers);
    }
    if link.force_relay {
        config = config.with_ice_transport_policy(RTCIceTransportPolicy::Relay);
    }

    let (gathered_tx, gathered) = watch::channel(false);
    let (state_tx, state) = watch::channel(RTCPeerConnectionState::New);
    let handler = Arc::new(Handler {
        gathered: gathered_tx,
        state: state_tx,
        rx,
    });

    let pc = PeerConnectionBuilder::new()
        .with_configuration(config.build())
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_runtime(runtime)
        .with_udp_addrs(vec![link.udp_addr.clone()])
        .build()
        .await?;
    Ok(Built {
        pc: Arc::new(pc),
        gathered,
        state,
    })
}

/// Waits for the gathering of addresses. A server that does not answer (a relay
/// on a blocked port, say) must not sink the connection: after ten seconds
/// the addresses found so far are used.
async fn wait_gathered(gathered: &mut watch::Receiver<bool>) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(10), gathered.wait_for(|done| *done)).await {
        Ok(result) => {
            result?;
        }
        Err(_) => {
            crate::log::line("ICE gathering did not finish in 10 s: going on with what was found")
        }
    }
    Ok(())
}

async fn wait_connected(state: &mut watch::Receiver<RTCPeerConnectionState>) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(30),
        state.wait_for(|s| *s == RTCPeerConnectionState::Connected),
    )
    .await
    .context("peer connection did not reach Connected in 30 s")??;
    Ok(())
}

/// The kinds of address in a session description, such as
/// `host 192.168.0.5, srflx 203.0.113.9`. No `srflx` means the STUN server was
/// not reached; no candidates at all means no usable network interface.
pub(crate) fn candidate_summary(description: &Value) -> String {
    let Some(sdp) = description.get("sdp").and_then(Value::as_str) else {
        return "sem descrição".to_owned();
    };
    let found: Vec<String> = sdp
        .lines()
        .filter_map(|line| line.trim().strip_prefix("a=candidate:"))
        .filter_map(|rest| {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            let kind = fields.iter().position(|f| *f == "typ")?;
            Some(format!("{} {}", fields.get(kind + 1)?, fields.get(4)?))
        })
        .collect();
    if found.is_empty() {
        "nenhum".to_owned()
    } else {
        found.join(", ")
    }
}

async fn local_description(pc: &Arc<dyn PeerConnection>) -> Result<Value> {
    let description = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow!("no local description"))?;
    Ok(serde_json::to_value(&description)?)
}

/// The broadcaster's side of one viewer: owns the track and the congestion
/// estimate for this path.
pub(crate) struct SendLink {
    pc: Arc<dyn PeerConnection>,
    gathered: watch::Receiver<bool>,
    state: watch::Receiver<RTCPeerConnectionState>,
    track: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    /// Confirmations come back on it, and measurements go out on it.
    pub channel: Arc<dyn DataChannel>,
    audio_track: Arc<TrackLocalStaticSample>,
    audio_sender: Arc<dyn RtpSender>,
    audio_writer: Option<(u32, PayloadType)>,
    /// The congestion controller's target for this path, in bits per second
    /// (as `f64` bits).
    pub estimate: Arc<AtomicU64>,
    writer: Option<(u32, PayloadType)>,
}

impl SendLink {
    pub async fn new(link: &LinkConfig) -> Result<Self> {
        let runtime = default_runtime().context("no runtime")?;
        let estimate = Arc::new(AtomicU64::new(BWE_INITIAL.to_bits()));
        let built = build(link, runtime, None, Arc::clone(&estimate)).await?;
        let ssrc = rand::random::<u32>();
        let track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "telinhas-screen".to_owned(),
                "telinhas-screen-video".to_owned(),
                "screen".to_owned(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: h264_codec().rtp_codec,
                    ..Default::default()
                }],
            ),
        )?);
        let sender = built
            .pc
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await?;
        // The sound track is in every offer, so turning sound on later does
        // not need a new negotiation: it only starts writing to it.
        let audio_ssrc = rand::random::<u32>();
        let audio_track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "telinhas-screen".to_owned(),
                "telinhas-screen-audio".to_owned(),
                "screen-audio".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(audio_ssrc),
                        ..Default::default()
                    },
                    codec: opus_codec().rtp_codec,
                    ..Default::default()
                }],
            ),
        )?);
        let audio_sender = built
            .pc
            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal>)
            .await?;
        // Confirmations must not wait behind a retransmission: unordered and
        // unreliable, so a late one never holds back the ones after it.
        let channel = built
            .pc
            .create_data_channel(
                "acks",
                Some(RTCDataChannelInit {
                    ordered: false,
                    max_retransmits: Some(0),
                    ..Default::default()
                }),
            )
            .await?;
        Ok(Self {
            pc: built.pc,
            gathered: built.gathered,
            state: built.state,
            track,
            sender,
            channel,
            audio_track,
            audio_sender,
            audio_writer: None,
            estimate,
            writer: None,
        })
    }

    /// The offer, once ICE gathering is done.
    pub async fn create_offer(&mut self) -> Result<Value> {
        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer).await?;
        wait_gathered(&mut self.gathered).await?;
        local_description(&self.pc).await
    }

    pub async fn accept_answer(&self, answer: Value) -> Result<()> {
        let answer: RTCSessionDescription = serde_json::from_value(answer)?;
        self.pc.set_remote_description(answer).await?;
        Ok(())
    }

    /// Waits for the connection, then readies the track for writing.
    pub async fn wait_connected(&mut self) -> Result<()> {
        wait_connected(&mut self.state).await?;
        let ssrc = *self
            .track
            .ssrcs()
            .await
            .first()
            .ok_or_else(|| anyhow!("track has no SSRC"))?;
        let payload_type = self
            .sender
            .get_parameters()
            .await?
            .rtp_parameters
            .codecs
            .first()
            .map(|codec| codec.payload_type)
            .ok_or_else(|| anyhow!("no negotiated codec"))?;
        self.writer = Some((ssrc, payload_type));
        let audio_ssrc = *self
            .audio_track
            .ssrcs()
            .await
            .first()
            .ok_or_else(|| anyhow!("audio track has no SSRC"))?;
        let audio_payload_type = self
            .audio_sender
            .get_parameters()
            .await?
            .rtp_parameters
            .codecs
            .first()
            .map(|codec| codec.payload_type)
            .ok_or_else(|| anyhow!("no negotiated audio codec"))?;
        self.audio_writer = Some((audio_ssrc, audio_payload_type));
        Ok(())
    }

    /// Where the connection stands now.
    pub fn state(&self) -> RTCPeerConnectionState {
        *self.state.borrow()
    }

    pub async fn write(&self, data: Bytes, duration: Duration) -> Result<()> {
        let (ssrc, payload_type) = self.writer.ok_or_else(|| anyhow!("not connected"))?;
        self.track
            .sample_writer(ssrc, payload_type)
            .write_sample(&Sample {
                data,
                duration,
                ..Sample::new(Instant::now())
            })
            .await?;
        Ok(())
    }

    pub async fn write_audio(&self, data: Bytes, duration: Duration) -> Result<()> {
        let (ssrc, payload_type) = self.audio_writer.ok_or_else(|| anyhow!("not connected"))?;
        self.audio_track
            .sample_writer(ssrc, payload_type)
            .write_sample(&Sample {
                data,
                duration,
                ..Sample::new(Instant::now())
            })
            .await?;
        Ok(())
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

/// The viewer's side: access units go to `units` for the decoder.
pub(crate) struct RecvLink {
    pc: Arc<dyn PeerConnection>,
    gathered: watch::Receiver<bool>,
    state: watch::Receiver<RTCPeerConnectionState>,
}

impl RecvLink {
    pub async fn new(
        link: &LinkConfig,
        peer: PeerId,
        stats: Arc<Mutex<Stats>>,
        feed: DecoderFeed,
    ) -> Result<Self> {
        let runtime = default_runtime().context("no runtime")?;
        let rx = RxContext {
            runtime: Arc::clone(&runtime),
            units: feed.units,
            backlog: feed.backlog,
            acks: Mutex::new(Some(feed.acks)),
            requests: feed.requests,
            audio: feed.audio,
            stats,
            peer,
        };
        // The viewer runs the same interceptors so congestion feedback flows
        // back to the broadcaster.
        let built = build(link, runtime, Some(rx), Arc::new(AtomicU64::new(0))).await?;
        for kind in [RtpCodecKind::Video, RtpCodecKind::Audio] {
            built
                .pc
                .add_transceiver_from_kind(
                    kind,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        ..Default::default()
                    }),
                )
                .await?;
        }
        Ok(Self {
            pc: built.pc,
            gathered: built.gathered,
            state: built.state,
        })
    }

    /// Follows the connection's state, such as `connecting` or `failed`.
    pub fn watch_state(&self) -> watch::Receiver<RTCPeerConnectionState> {
        self.state.clone()
    }

    /// Takes the offer, returns the answer.
    pub async fn accept_offer(&mut self, offer: Value) -> Result<Value> {
        let offer: RTCSessionDescription = serde_json::from_value(offer)?;
        self.pc.set_remote_description(offer).await?;
        let answer = self.pc.create_answer(None).await?;
        self.pc.set_local_description(answer).await?;
        wait_gathered(&mut self.gathered).await?;
        local_description(&self.pc).await
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

/// What the receive path hands to the decoder thread.
pub(crate) struct DecoderFeed {
    pub units: StdSender<Unit>,
    pub backlog: Arc<AtomicUsize>,
    pub acks: UnboundedReceiver<String>,
    pub requests: UnboundedSender<String>,
    pub audio: StdSender<AudioUnit>,
}

/// The decoder thread's side of a `DecoderFeed`.
pub(crate) struct DecoderInput {
    pub units: std::sync::mpsc::Receiver<Unit>,
    pub backlog: Arc<AtomicUsize>,
    pub acks: UnboundedSender<String>,
}

pub(crate) fn decoder_channels() -> (
    DecoderFeed,
    DecoderInput,
    std::sync::mpsc::Receiver<AudioUnit>,
) {
    let (units_tx, units_rx) = std::sync::mpsc::channel();
    let (acks_tx, acks_rx) = tokio::sync::mpsc::unbounded_channel();
    let backlog = Arc::new(AtomicUsize::new(0));
    let (audio_tx, audio_rx) = std::sync::mpsc::channel();
    (
        DecoderFeed {
            units: units_tx,
            backlog: Arc::clone(&backlog),
            acks: acks_rx,
            requests: acks_tx.clone(),
            audio: audio_tx,
        },
        DecoderInput {
            units: units_rx,
            backlog,
            acks: acks_tx,
        },
        audio_rx,
    )
}

/// Decodes access units into pictures on its own thread, publishes the newest
/// one and confirms each to the broadcaster. Ends when the feed is dropped.
pub(crate) fn spawn_decoder(
    input: DecoderInput,
    peer: PeerId,
    stats: Arc<Mutex<Stats>>,
    publish: impl Fn(Arc<Picture>) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;
    std::thread::spawn(move || {
        let Ok(mut decoder) = Decoder::new() else {
            return;
        };
        let mut seq = 0u64;
        let mut asked: Option<Instant> = None;
        let (mut window, mut frames, mut bytes) = (Instant::now(), 0u32, 0usize);
        // For the log: how the picture has been arriving, so that a frozen
        // picture on the viewer's side shows up there too.
        let mut watch = ReceiveWatch::new(peer);
        loop {
            let (data, ready_at) = match input.units.recv_timeout(Duration::from_secs(1)) {
                Ok(unit) => unit,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    watch.tick();
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            input.backlog.fetch_sub(1, Ordering::Relaxed);
            watch.unit();
            let started = Instant::now();
            // The first units may fail until a keyframe arrives.
            let yuv = match decoder.decode(&data) {
                Ok(Some(yuv)) => yuv,
                Ok(None) => continue,
                Err(_) => {
                    watch.failed();
                    // Corrupt or missing references: ask for a fresh start.
                    if asked.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(1)) {
                        asked = Some(Instant::now());
                        let _ = input.acks.send("K".to_owned());
                    }
                    continue;
                }
            };
            let decode_ms = started.elapsed().as_secs_f32() * 1000.0;
            let (width, height) = yuv.dimensions();
            let (ys, us, vs) = yuv.strides();
            let copy = |plane: &[u8], stride: usize, w: usize, h: usize| -> Vec<u8> {
                let mut out = Vec::with_capacity(w * h);
                for row in plane.chunks(stride).take(h) {
                    out.extend_from_slice(&row[..w.min(row.len())]);
                }
                out
            };
            seq += 1;
            watch.picture();
            publish(Arc::new(Picture {
                seq,
                width: width as u32,
                height: height as u32,
                y: copy(yuv.y(), ys, width, height),
                u: copy(yuv.u(), us, width / 2, height / 2),
                v: copy(yuv.v(), vs, width / 2, height / 2),
            }));
            if let Some(counter) = stamp::read(&data) {
                let hold = ready_at.elapsed().as_secs_f32() * 1000.0;
                let _ = input.acks.send(format!("{counter},{hold:.1}"));
            }
            frames += 1;
            bytes += data.len();
            let backlog = input.backlog.load(Ordering::Relaxed);
            let mut stats = stats.lock().unwrap();
            let entry = stats.receiving.entry(peer).or_default();
            entry.width = width as u32;
            entry.height = height as u32;
            entry.decode_ms = smooth(entry.decode_ms, decode_ms);
            entry.backlog = backlog;
            let elapsed = window.elapsed().as_secs_f32();
            if elapsed >= 1.0 {
                entry.fps = frames as f32 / elapsed;
                entry.kbps = bytes as f32 * 8.0 / 1000.0 / elapsed;
                (window, frames, bytes) = (Instant::now(), 0, 0);
            }
            let summary = (entry.fps, entry.kbps, entry.decode_ms, backlog);
            drop(stats);
            watch.summary(summary);
            watch.tick();
        }
        watch.ended();
    })
}

/// After this long without a new picture, the viewer's log says so.
const PICTURE_STALE: Duration = Duration::from_secs(3);
/// How often the viewer's log notes how the picture is arriving.
const RECEIVE_SUMMARY_EVERY: Duration = Duration::from_secs(60);

/// Notes in the viewer's log when the picture stops and comes back, why (no
/// data, or data that does not decode), and once a minute how it arrives.
struct ReceiveWatch {
    peer: PeerId,
    last_picture: Option<Instant>,
    last_unit: Option<Instant>,
    /// Units that failed to decode since the last picture.
    failures: u32,
    /// When the stall now going on was noted.
    stalled: Option<Instant>,
    last_summary: Instant,
}

impl ReceiveWatch {
    fn new(peer: PeerId) -> Self {
        Self {
            peer,
            last_picture: None,
            last_unit: None,
            failures: 0,
            stalled: None,
            last_summary: Instant::now(),
        }
    }

    fn unit(&mut self) {
        self.last_unit = Some(Instant::now());
    }

    fn failed(&mut self) {
        self.failures += 1;
    }

    fn picture(&mut self) {
        self.last_picture = Some(Instant::now());
        self.failures = 0;
        if let Some(since) = self.stalled.take() {
            crate::log::line(&format!(
                "recebimento {:?}: a imagem voltou depois de {:.0} s",
                self.peer,
                since.elapsed().as_secs_f32() + PICTURE_STALE.as_secs_f32()
            ));
        }
    }

    fn summary(&mut self, (fps, kbps, decode_ms, backlog): (f32, f32, f32, usize)) {
        if self.last_summary.elapsed() >= RECEIVE_SUMMARY_EVERY {
            self.last_summary = Instant::now();
            crate::log::line(&format!(
                "recebimento {:?}: {fps:.0} fps, {kbps:.0} kbps, decodifica {decode_ms:.1} ms, fila {backlog}",
                self.peer
            ));
        }
    }

    /// Called at least once a second.
    fn tick(&mut self) {
        let Some(last) = self.last_picture else {
            return;
        };
        if self.stalled.is_some() || last.elapsed() < PICTURE_STALE {
            return;
        }
        self.stalled = Some(Instant::now());
        let why = match self.last_unit {
            Some(unit) if unit.elapsed() < Duration::from_secs(1) && self.failures > 0 => {
                format!("chegam dados, mas {} não decodificaram", self.failures)
            }
            Some(unit) if unit.elapsed() < Duration::from_secs(1) => {
                "chegam dados, mas nenhuma imagem completa".to_owned()
            }
            Some(unit) => format!("não chega nada há {:.0} s", unit.elapsed().as_secs_f32()),
            None => "não chegou nada".to_owned(),
        };
        crate::log::line(&format!(
            "recebimento {:?}: imagem parada há {} s ({why})",
            self.peer,
            PICTURE_STALE.as_secs()
        ));
    }

    fn ended(&mut self) {
        if self.last_picture.is_some() {
            crate::log::line(&format!("recebimento {:?}: o vídeo terminou", self.peer));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_asks_for_a_keyframe_once_a_second() {
        let mut watch = GapWatch::default();
        assert!(!watch.lost(10));
        assert!(!watch.lost(11));
        assert!(watch.lost(13), "packet 12 is missing");
        assert!(!watch.lost(15), "asked a moment ago");
        assert!(!watch.lost(16));
    }

    #[test]
    fn late_and_wrapped_packets_are_not_gaps() {
        let mut watch = GapWatch::default();
        assert!(!watch.lost(65534));
        assert!(!watch.lost(65535));
        assert!(!watch.lost(0), "the counter wraps around");
        assert!(!watch.lost(1));
        assert!(!watch.lost(0), "a repeated packet");
    }
}

#[cfg(test)]
mod candidate_tests {
    use super::*;

    #[test]
    fn candidates_are_summed_up_by_kind_and_address() {
        let sdp = "v=0\r\na=candidate:1 1 udp 2130706431 192.168.0.5 50000 typ host\r\na=candidate:2 1 udp 1694498815 203.0.113.9 50000 typ srflx raddr 0.0.0.0 rport 0\r\n";
        let description = serde_json::json!({ "type": "offer", "sdp": sdp });
        assert_eq!(
            candidate_summary(&description),
            "host 192.168.0.5, srflx 203.0.113.9"
        );
        assert_eq!(
            candidate_summary(&serde_json::json!({ "sdp": "v=0\r\n" })),
            "nenhum"
        );
        assert_eq!(candidate_summary(&serde_json::json!({})), "sem descrição");
    }
}
