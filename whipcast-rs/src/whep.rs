//! WHEP client: one HTTP POST to exchange SDP, then a sans-IO str0m loop over a UDP socket.
//!
//! Depacketized H.264 access units (Annex B) are handed to the decoder thread over a channel.
//! The decoder asks for a keyframe through `keyframe_wanted` when it loses sync.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::crypto::from_feature_flags;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

pub type AccessUnit = Arc<[u8]>;

/// Where received media goes: video access units and Opus packets, each to its own thread.
#[derive(Clone)]
pub struct Sinks {
    pub video: SyncSender<AccessUnit>,
    pub audio: SyncSender<crate::audio::Packet>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Connecting,
    Live,
    Offline,
}

/// State shared between the network, decoder, audio and UI threads.
pub struct Shared {
    pub keyframe_wanted: AtomicBool,
    pub connected: AtomicBool,
    state: AtomicU8,
    url: Mutex<String>,
    /// Set by the UI; the network thread drops the session and reconnects to `url`.
    restart: AtomicBool,
    pub paused: AtomicBool,
    pub muted: AtomicBool,
    volume: AtomicU32,
}

impl Shared {
    pub fn new(url: String) -> Self {
        Self {
            keyframe_wanted: AtomicBool::new(true),
            connected: AtomicBool::new(false),
            state: AtomicU8::new(StreamState::Connecting as u8),
            url: Mutex::new(url),
            restart: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            // Every launch starts muted; the user unmutes from the player bar (or M).
            muted: AtomicBool::new(true),
            volume: AtomicU32::new(1.0f32.to_bits()),
        }
    }

    pub fn state(&self) -> StreamState {
        match self.state.load(Ordering::Relaxed) {
            1 => StreamState::Live,
            2 => StreamState::Offline,
            _ => StreamState::Connecting,
        }
    }

    pub fn set_state(&self, state: StreamState) {
        self.state.store(state as u8, Ordering::Relaxed);
    }

    pub fn url(&self) -> String {
        self.url.lock().unwrap().clone()
    }

    /// Reconnect, to a new URL if it changed.
    pub fn restart(&self, url: String) {
        *self.url.lock().unwrap() = url;
        self.set_state(StreamState::Connecting);
        self.restart.store(true, Ordering::Release);
    }

    pub fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::Acquire)
    }

    pub fn take_restart(&self) -> bool {
        self.restart.swap(false, Ordering::AcqRel)
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Gain the audio callback should apply right now.
    pub fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) || self.paused.load(Ordering::Relaxed) {
            0.0
        } else {
            self.volume()
        }
    }
}

/// Connects and pumps media until the peer goes away or an error occurs.
pub fn run(shared: &Shared, sinks: Sinks) -> Result<(), Box<dyn std::error::Error>> {
    from_feature_flags().install_process_default();
    let stream_url = &shared.url();

    let whep_url = format!("{}/whep", stream_url.trim_end_matches('/'));
    let server = server_addr(stream_url)?;

    // Bind to the interface that routes to the server, so our host candidate is reachable.
    let local_ip = local_ip_towards(server)?;
    let socket = UdpSocket::bind(SocketAddr::new(local_ip, 0))?;
    let local_addr = socket.local_addr()?;
    // Windows defaults to a 64 KiB receive buffer; one 1080p keyframe arrives as a burst of
    // a few hundred KiB, so the default silently drops packets and corrupts the picture.
    let sock = socket2::SockRef::from(&socket);
    sock.set_recv_buffer_size(8 << 20)?;
    eprintln!("[whep] UDP receive buffer {} KiB", sock.recv_buffer_size()? / 1024);

    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local_addr, "udp")?)
        .ok_or("local candidate rejected")?;

    let mut api = rtc.sdp_api();
    let video_mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let audio_mid = api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
    let (offer, pending): (_, SdpPendingOffer) = api.apply().ok_or("no SDP changes to offer")?;

    eprintln!("[whep] POST {whep_url} (local {local_addr})");
    let t0 = Instant::now();
    let mut resp = match ureq::post(&whep_url)
        .header("Content-Type", "application/sdp")
        .send(offer.to_sdp_string())
    {
        Ok(r) => r,
        // MediaMTX answers 404 when nobody is publishing on that path.
        Err(ureq::Error::StatusCode(404)) => {
            shared.set_state(StreamState::Offline);
            return Err("stream is offline (404)".into());
        }
        Err(e) => {
            shared.set_state(StreamState::Offline);
            return Err(e.into());
        }
    };
    let session_url = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(|loc| absolutize(&whep_url, loc));
    let answer = SdpAnswer::from_sdp_string(&resp.body_mut().read_to_string()?)?;
    rtc.sdp_api().accept_answer(pending, answer)?;
    eprintln!("[whep] answer in {} ms", t0.elapsed().as_millis());

    let result = pump(&mut rtc, &socket, video_mid, audio_mid, shared, &sinks);

    // Tell the server we are gone so it frees the session at once instead of timing out.
    if let Some(url) = session_url {
        let _ = ureq::delete(&url).call();
    }
    result
}

fn pump(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    video_mid: Mid,
    audio_mid: Mid,
    shared: &Shared,
    sinks: &Sinks,
) -> Result<(), Box<dyn std::error::Error>> {
    let destination = socket.local_addr()?;
    let mut buf = vec![0u8; 2000];
    let mut last_keyframe_request = Instant::now() - Duration::from_secs(10);

    loop {
        if shared.restart_requested() {
            return Ok(());
        }
        if shared.keyframe_wanted.load(Ordering::Relaxed)
            && last_keyframe_request.elapsed() > Duration::from_millis(500)
        {
            if let Some(mut w) = rtc.writer(video_mid) {
                if w.request_keyframe(None, KeyframeRequestKind::Pli).is_ok() {
                    last_keyframe_request = Instant::now();
                    shared.keyframe_wanted.store(false, Ordering::Relaxed);
                    eprintln!("[whep] PLI sent");
                }
            }
        }

        let timeout = match rtc.poll_output()? {
            Output::Timeout(t) => t,
            Output::Transmit(t) => {
                // ICE probes every remote candidate, including ones this socket cannot reach
                // (MediaMTX advertises 127.0.0.1). A failed send is just a dead candidate pair.
                if let Err(e) = socket.send_to(&t.contents, t.destination) {
                    if !matches!(
                        e.kind(),
                        ErrorKind::AddrNotAvailable
                            | ErrorKind::NetworkUnreachable
                            | ErrorKind::HostUnreachable
                            | ErrorKind::ConnectionReset
                    ) {
                        return Err(e.into());
                    }
                }
                continue;
            }
            Output::Event(e) => {
                match e {
                    Event::IceConnectionStateChange(state) => {
                        eprintln!("[whep] ICE {state:?}");
                        if state == IceConnectionState::Disconnected {
                            shared.connected.store(false, Ordering::Relaxed);
                            shared.set_state(StreamState::Connecting);
                            return Ok(());
                        }
                    }
                    Event::Connected => {
                        eprintln!("[whep] connected (DTLS up)");
                        shared.connected.store(true, Ordering::Relaxed);
                        shared.keyframe_wanted.store(true, Ordering::Relaxed);
                    }
                    Event::MediaData(data) if data.mid == audio_mid => {
                        let packet = crate::audio::Packet { data: data.data.clone(), after_gap: !data.contiguous };
                        // A full queue means the audio thread is stuck; losing a packet is fine.
                        let _ = sinks.audio.try_send(packet);
                    }
                    Event::MediaData(data) if data.mid == video_mid => {
                        if !data.contiguous {
                            // A gap in the sequence: the decoder will need a fresh keyframe.
                            shared.keyframe_wanted.store(true, Ordering::Relaxed);
                        }
                        // Never block the network loop; if the decoder is behind, drop the frame.
                        if sinks.video.try_send(data.data.clone()).is_err() {
                            shared.keyframe_wanted.store(true, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
                continue;
            }
        };

        // Cap the wait so a keyframe request from the decoder goes out promptly.
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        if wait.is_zero() {
            rtc.handle_input(Input::Timeout(Instant::now()))?;
            continue;
        }
        socket.set_read_timeout(Some(wait))?;

        let input = match socket.recv_from(&mut buf) {
            Ok((n, source)) => Input::Receive(
                Instant::now(),
                Receive {
                    proto: Protocol::Udp,
                    source,
                    destination,
                    contents: buf[..n].try_into()?,
                },
            ),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Input::Timeout(Instant::now())
            }
            // Windows reports ICMP port-unreachable from an earlier send as a recv error.
            Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
            Err(e) => return Err(e.into()),
        };
        rtc.handle_input(input)?;
    }
}

/// `http://host:port/path` → resolved socket address of host:port.
fn server_addr(url: &str) -> Result<SocketAddr, Box<dyn std::error::Error>> {
    let (scheme, rest) = url.split_once("://").ok_or("stream URL lacks a scheme")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let default_port = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    let with_port = if authority.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        authority.to_string()
    } else {
        format!("{authority}:{default_port}")
    };
    Ok(with_port
        .to_socket_addrs()?
        .find(|a| a.is_ipv4())
        .ok_or("stream host did not resolve to IPv4")?)
}

/// The local IP the OS would use to reach `server` (no packet is sent by `connect` on UDP).
fn local_ip_towards(server: SocketAddr) -> std::io::Result<IpAddr> {
    let probe = UdpSocket::bind("0.0.0.0:0")?;
    probe.connect(server)?;
    Ok(probe.local_addr()?.ip())
}

fn absolutize(base: &str, location: &str) -> String {
    if location.contains("://") {
        return location.to_string();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let authority = rest.split('/').next().unwrap_or(rest);
    format!("{scheme}://{authority}{location}")
}
