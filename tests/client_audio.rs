//! Playback and record channels against the mock server.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::*;
use spice::client::Client;
use spice::handler::{AudioData, AudioHandler, AudioParams, AudioSource, Event, RecordData};
use spice::wire::consts::{
    AudioDataMode, AudioFmt, ChannelType, PlaybackCap, PlaybackMsg, RecordCap, RecordMsg,
    RecordMsgc,
};
use spice::wire::writer::Writer;

// ---------------------------------------------------------------------------
// Recording audio handler and fake source
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum A {
    PlayStart(AudioParams, u32),
    Pcm(Vec<i16>, u32),
    Opus(Vec<u8>, u32),
    PlayStop,
    PlayVolume(Vec<u16>),
    PlayMute(bool),
    Latency(u32),
    RecStart(AudioParams),
    RecStop,
    RecVolume(Vec<u16>),
    RecMute(bool),
}

/// What the fake source yields.
#[derive(Clone, Copy)]
enum Kind {
    Pcm,
    Opus,
    /// A 48 kHz stereo 1 kHz tone, in uneven fragments.
    #[cfg(feature = "opus")]
    Tone,
}

/// Sample `i` (per channel) of the [`Kind::Tone`] signal.
#[cfg(feature = "opus")]
fn tone(i: usize) -> i16 {
    let t = i as f64 / 48_000.0;
    ((t * 2.0 * std::f64::consts::PI * 1000.0).sin() * 8000.0) as i16
}

#[derive(Default)]
struct Audio {
    log: Mutex<Vec<A>>,
    cv: Condvar,
    opus_playback: bool,
    opus_record: bool,
    /// Hand out a source on `record_start`.
    source: Option<Kind>,
    /// Frames produced by sources.
    produced: Arc<AtomicU32>,
    /// Set when a source is dropped.
    dropped: Arc<AtomicBool>,
}

impl Audio {
    fn push(&self, a: A) {
        self.log.lock().unwrap().push(a);
        self.cv.notify_all();
    }

    fn all(&self) -> Vec<A> {
        self.log.lock().unwrap().clone()
    }

    fn wait_for(&self, pred: impl Fn(&A) -> bool) -> A {
        let deadline = Instant::now() + TIMEOUT;
        let mut g = self.log.lock().unwrap();
        loop {
            if let Some(a) = g.iter().find(|a| pred(a)) {
                return a.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "audio: timed out; have {:#?}", *g);
            g = self.cv.wait_timeout(g, left).unwrap().0;
        }
    }
}

struct Source {
    kind: Kind,
    n: u32,
    produced: Arc<AtomicU32>,
    dropped: Arc<AtomicBool>,
}

impl AudioSource for Source {
    fn next(&mut self) -> Option<RecordData> {
        thread::sleep(Duration::from_millis(5));
        self.n += 1;
        self.produced.fetch_add(1, Ordering::SeqCst);
        let n = self.n as i16;
        Some(match self.kind {
            Kind::Pcm => RecordData::Pcm(vec![n, -n]),
            Kind::Opus => RecordData::Opus(vec![0xfc, n as u8]),
            #[cfg(feature = "opus")]
            Kind::Tone => {
                // 200 or 280 frames: 480 every two calls, never aligned.
                let start = (self.n as usize - 1) / 2 * 480 + (self.n as usize - 1) % 2 * 200;
                let len = if self.n % 2 == 1 { 200 } else { 280 };
                RecordData::Pcm((start..start + len).flat_map(|i| [tone(i); 2]).collect())
            }
        })
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl AudioHandler for Audio {
    fn opus_playback(&self) -> bool {
        self.opus_playback
    }
    fn opus_record(&self) -> bool {
        self.opus_record
    }
    fn playback_start(&self, params: &AudioParams, mm_time: u32) {
        self.push(A::PlayStart(*params, mm_time));
    }
    fn playback_data(&self, data: AudioData<'_>, mm_time: u32) {
        self.push(match data {
            AudioData::Pcm(s) => A::Pcm(s.to_vec(), mm_time),
            AudioData::Opus(p) => A::Opus(p.to_vec(), mm_time),
            _ => unreachable!(),
        });
    }
    fn playback_stop(&self) {
        self.push(A::PlayStop);
    }
    fn playback_volume(&self, volume: &[u16]) {
        self.push(A::PlayVolume(volume.to_vec()));
    }
    fn playback_mute(&self, mute: bool) {
        self.push(A::PlayMute(mute));
    }
    fn playback_latency(&self, latency_ms: u32) {
        self.push(A::Latency(latency_ms));
    }
    fn record_start(&self, params: &AudioParams) -> Option<Box<dyn AudioSource>> {
        self.push(A::RecStart(*params));
        let kind = self.source?;
        self.dropped.store(false, Ordering::SeqCst);
        Some(Box::new(Source {
            kind,
            n: 0,
            produced: self.produced.clone(),
            dropped: self.dropped.clone(),
        }))
    }
    fn record_stop(&self) {
        self.push(A::RecStop);
    }
    fn record_volume(&self, volume: &[u16]) {
        self.push(A::RecVolume(volume.to_vec()));
    }
    fn record_mute(&self, mute: bool) {
        self.push(A::RecMute(mute));
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Connects with one sub-channel `ty`/0 listed; returns the client, the
/// server side of main and of the sub-channel.
fn connect(
    srv: &MockServer,
    rec: &Arc<Recorder>,
    audio: &Arc<Audio>,
    ty: ChannelType,
) -> (Client, ServerChannel, ServerChannel) {
    let script = srv.spawn(move |srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(7, false), &[chan(ty, 0)]);
        let sub = srv.accept();
        assert_eq!(sub.channel_type, ty);
        (main, sub)
    });
    let handlers = rec.handlers().with_audio(audio.clone());
    let client = Client::connect(srv.connector(), PASSWORD, handlers).unwrap();
    let (main, sub) = script.join().unwrap();
    rec.wait_event(|e| matches!(e, Event::ChannelConnected { channel, .. } if *channel == ty));
    (client, main, sub)
}

fn caps(bits: &[u32]) -> Vec<u32> {
    vec![bits.iter().fold(0, |w, b| w | (1 << b))]
}

fn pb_mode(time: u32, mode: AudioDataMode) -> (u16, Vec<u8>) {
    let mut w = Writer::new();
    w.u32(time).u16(mode.0);
    (PlaybackMsg::MODE.0, w.into_vec())
}

fn pb_start(channels: u32, freq: u32, time: u32) -> (u16, Vec<u8>) {
    let mut w = Writer::new();
    w.u32(channels).u16(AudioFmt::S16.0).u32(freq).u32(time);
    (PlaybackMsg::START.0, w.into_vec())
}

fn pb_data(time: u32, data: &[u8]) -> (u16, Vec<u8>) {
    let mut w = Writer::new();
    w.u32(time).bytes(data);
    (PlaybackMsg::DATA.0, w.into_vec())
}

fn send(ch: &mut ServerChannel, m: (u16, Vec<u8>)) {
    ch.send_raw(m.0, &m.1);
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn rec_start(ch: &mut ServerChannel, channels: u32, freq: u32) {
    let mut w = Writer::new();
    w.u32(channels).u16(AudioFmt::S16.0).u32(freq);
    ch.send_raw(RecordMsg::START.0, &w.into_vec());
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

// ---------------------------------------------------------------------------
// Playback
// ---------------------------------------------------------------------------

#[test]
fn playback_raw_flow() {
    let srv = MockServer::new().with_channel_caps(
        ChannelType::PLAYBACK,
        caps(&[
            PlaybackCap::VOLUME.0,
            PlaybackCap::LATENCY.0,
            PlaybackCap::OPUS.0,
        ]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio::default());
    let (client, _main, mut pb) = connect(&srv, &rec, &audio, ChannelType::PLAYBACK);
    assert!(pb.client_has_cap(PlaybackCap::VOLUME.0));
    assert!(pb.client_has_cap(PlaybackCap::LATENCY.0));
    // Offered when the client decodes Opus itself.
    assert_eq!(
        pb.client_has_cap(PlaybackCap::OPUS.0),
        cfg!(feature = "opus")
    );

    // DATA before START is dropped.
    send(&mut pb, pb_data(1, &[1, 0]));
    send(&mut pb, pb_mode(1000, AudioDataMode::RAW));
    send(&mut pb, pb_start(2, 48000, 1234));
    send(
        &mut pb,
        pb_data(1300, &[1, 0, 0xff, 0xff, 0x00, 0x80, 0x7f]),
    );
    let mut w = Writer::new();
    w.u8(2).u16(0xffff).u16(0x8000);
    pb.send_raw(PlaybackMsg::VOLUME.0, &w.into_vec());
    pb.send_raw(PlaybackMsg::MUTE.0, &[1]);
    pb.send_raw(PlaybackMsg::LATENCY.0, &100u32.to_le_bytes());
    pb.send_raw(PlaybackMsg::STOP.0, &[]);
    audio.wait_for(|a| *a == A::PlayStop);
    assert_eq!(
        audio.all(),
        vec![
            A::PlayStart(
                AudioParams {
                    channels: 2,
                    format: AudioFmt::S16,
                    frequency: 48000,
                    mode: AudioDataMode::RAW
                },
                1234
            ),
            A::Pcm(vec![1, -1, i16::MIN], 1300),
            A::PlayVolume(vec![0xffff, 0x8000]),
            A::PlayMute(true),
            A::Latency(100),
            A::PlayStop,
        ]
    );

    // Hostile input: truncated messages are reported, not fatal.
    pb.send_raw(PlaybackMsg::START.0, &[1, 2, 3]);
    rec.wait_event(|e| matches!(e, Event::MessageError { msg_type: 103, .. }));
    // Data after STOP is dropped.
    send(&mut pb, pb_data(2000, &[5, 0]));
    pb.send_raw(PlaybackMsg::MUTE.0, &[0]);
    audio.wait_for(|a| *a == A::PlayMute(false));
    assert!(!audio.all().iter().any(|a| matches!(a, A::Pcm(_, 2000))));
    assert!(client.channels().contains(&(ChannelType::PLAYBACK, 0)));
    client.close();
}

#[test]
fn playback_opus_passthrough_when_opted_in() {
    let srv = MockServer::new().with_channel_caps(
        ChannelType::PLAYBACK,
        caps(&[PlaybackCap::VOLUME.0, PlaybackCap::OPUS.0]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        opus_playback: true,
        ..Audio::default()
    });
    let (client, _main, mut pb) = connect(&srv, &rec, &audio, ChannelType::PLAYBACK);
    assert!(pb.client_has_cap(PlaybackCap::OPUS.0));
    send(&mut pb, pb_mode(1, AudioDataMode::OPUS));
    send(&mut pb, pb_start(2, 48000, 10));
    send(&mut pb, pb_data(20, &[0xfc, 0xff, 0xfe]));
    audio.wait_for(|a| matches!(a, A::Opus(..)));
    assert_eq!(
        audio.all(),
        vec![
            A::PlayStart(
                AudioParams {
                    channels: 2,
                    format: AudioFmt::S16,
                    frequency: 48000,
                    mode: AudioDataMode::OPUS
                },
                10
            ),
            A::Opus(vec![0xfc, 0xff, 0xfe], 20),
        ]
    );
    // Closing the channel ends the stream for the handler.
    client.close();
    audio.wait_for(|a| *a == A::PlayStop);
}

#[cfg(not(feature = "opus"))]
#[test]
fn playback_opus_refused_without_opt_in() {
    // The server supports Opus but neither the client (no `opus` feature)
    // nor the handler decodes it: the cap is not offered, and a server
    // that sends Opus anyway gets its data dropped.
    let srv = MockServer::new().with_channel_caps(
        ChannelType::PLAYBACK,
        caps(&[PlaybackCap::VOLUME.0, PlaybackCap::OPUS.0]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio::default());
    let (client, _main, mut pb) = connect(&srv, &rec, &audio, ChannelType::PLAYBACK);
    assert!(!pb.client_has_cap(PlaybackCap::OPUS.0));
    send(&mut pb, pb_mode(1, AudioDataMode::OPUS));
    rec.wait_event(|e| matches!(e, Event::MessageError { msg_type: 102, .. }));
    send(&mut pb, pb_start(2, 48000, 10));
    send(&mut pb, pb_data(20, &[0xfc, 0xff]));
    pb.send_raw(PlaybackMsg::MUTE.0, &[1]);
    audio.wait_for(|a| *a == A::PlayMute(true));
    assert_eq!(audio.all(), vec![A::PlayMute(true)]);
    client.close();
}

/// Packets and libopus' decode of `testdata/opus/NAME` (see `gen.py`).
#[cfg(feature = "opus")]
fn opus_vector(name: &str) -> (Vec<Vec<u8>>, Vec<i16>) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/opus/");
    let data = std::fs::read(format!("{dir}{name}.pkts")).unwrap();
    let mut rest = &data[..];
    let mut packets = Vec::new();
    while let [a, b, tail @ ..] = rest {
        let (p, tail) = tail.split_at(usize::from(u16::from_le_bytes([*a, *b])));
        packets.push(p.to_vec());
        rest = tail;
    }
    let pcm = std::fs::read(format!("{dir}{name}.pcm")).unwrap();
    let pcm = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    (packets, pcm)
}

#[cfg(feature = "opus")]
#[test]
fn playback_opus_decoded_by_default() {
    let srv = MockServer::new().with_channel_caps(
        ChannelType::PLAYBACK,
        caps(&[PlaybackCap::VOLUME.0, PlaybackCap::OPUS.0]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio::default());
    let (client, _main, mut pb) = connect(&srv, &rec, &audio, ChannelType::PLAYBACK);
    assert!(pb.client_has_cap(PlaybackCap::OPUS.0));
    let (packets, want) = opus_vector("music_celt");

    // A rate Opus cannot output is refused at START.
    send(&mut pb, pb_mode(1, AudioDataMode::OPUS));
    send(&mut pb, pb_start(2, 44100, 5));
    rec.wait_event(|e| matches!(e, Event::MessageError { msg_type: 103, .. }));
    send(&mut pb, pb_data(6, &packets[0]));

    // The handler gets PCM, matching libopus' decode.
    send(&mut pb, pb_start(2, 48000, 10));
    for (i, p) in packets.iter().enumerate() {
        send(&mut pb, pb_data(100 + 10 * i as u32, p));
    }
    audio.wait_for(|a| matches!(a, A::Pcm(_, t) if *t == 100 + 10 * (packets.len() as u32 - 1)));
    let log = audio.all();
    assert_eq!(
        log[0],
        A::PlayStart(
            AudioParams {
                channels: 2,
                format: AudioFmt::S16,
                frequency: 48000,
                mode: AudioDataMode::RAW
            },
            10
        )
    );
    let mut got = Vec::new();
    for (i, a) in log[1..].iter().enumerate() {
        let A::Pcm(s, t) = a else { panic!("{a:?}") };
        assert_eq!(*t, 100 + 10 * i as u32);
        assert_eq!(s.len(), 960);
        got.extend_from_slice(s);
    }
    assert_eq!(got.len(), want.len());
    assert!(got.iter().zip(&want).all(|(a, b)| (a - b).abs() <= 2));

    // A bad packet is reported and replaced by 10 ms of concealment;
    // the next one decodes normally.
    send(&mut pb, pb_data(1000, &[0x1b, 0x30]));
    send(&mut pb, pb_data(1010, &packets[0]));
    audio.wait_for(|a| matches!(a, A::Pcm(_, 1010)));
    assert!(rec.events().iter().any(
        |e| matches!(e, Event::MessageError { msg_type: 101, error, .. } if error.contains("120 ms"))
    ));
    let pcm_at = |t: u32| {
        audio.all().into_iter().find_map(|a| match a {
            A::Pcm(s, x) if x == t => Some(s.len()),
            _ => None,
        })
    };
    assert_eq!(pcm_at(1000), Some(960));
    assert_eq!(pcm_at(1010), Some(960));

    // Muted: still decoded (state kept), but not delivered.
    client.set_playback_mute(true);
    send(&mut pb, pb_data(1020, &packets[1]));
    pb.send_raw(PlaybackMsg::MUTE.0, &[1]);
    audio.wait_for(|a| *a == A::PlayMute(true));
    client.set_playback_mute(false);
    pb.send_raw(PlaybackMsg::STOP.0, &[]);
    audio.wait_for(|a| *a == A::PlayStop);
    assert_eq!(pcm_at(1020), None);
    client.close();
}

#[test]
fn playback_client_mute_drops_data() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let audio = Arc::new(Audio::default());
    let (client, _main, mut pb) = connect(&srv, &rec, &audio, ChannelType::PLAYBACK);
    assert!(!client.playback_muted());
    send(&mut pb, pb_start(1, 22050, 0));
    assert!(client.set_playback_mute(true));
    assert!(client.playback_muted());
    send(&mut pb, pb_data(1, &[1, 0]));
    pb.send_raw(PlaybackMsg::MUTE.0, &[1]);
    audio.wait_for(|a| *a == A::PlayMute(true));
    assert!(!client.toggle_playback_mute());
    assert!(!client.playback_muted());
    send(&mut pb, pb_data(2, &[2, 0]));
    audio.wait_for(|a| matches!(a, A::Pcm(..)));
    let pcm: Vec<_> = audio
        .all()
        .into_iter()
        .filter(|a| matches!(a, A::Pcm(..)))
        .collect();
    assert_eq!(pcm, vec![A::Pcm(vec![2], 2)]);
    client.close();
    // No playback channel left, but the setting is kept.
    assert!(!client.set_playback_mute(true));
    assert!(client.playback_muted());
}

#[test]
fn playback_mute_is_session_wide() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let audio = Arc::new(Audio::default());
    // No playback channel at first.
    let script = srv.spawn(|srv| {
        let mut main = srv.accept();
        serve_main(&mut main, &init(7, false), &[]);
        main
    });
    let handlers = rec.handlers().with_audio(audio.clone());
    let client = Client::connect(srv.connector(), PASSWORD, handlers).unwrap();
    let mut main = script.join().unwrap();
    assert!(!client.set_playback_mute(true));
    assert!(client.playback_muted());

    // The channel appears later: the mute applies from its START on.
    let script = srv.spawn(|srv| srv.accept());
    main.send(&spice::wire::msg::main::channels_list(&[chan(
        ChannelType::PLAYBACK,
        0,
    )]));
    let mut pb = script.join().unwrap();
    rec.wait_event(|e| {
        matches!(e, Event::ChannelConnected { channel, .. } if *channel == ChannelType::PLAYBACK)
    });
    send(&mut pb, pb_start(1, 22050, 0));
    send(&mut pb, pb_data(1, &[1, 0]));
    pb.send_raw(PlaybackMsg::MUTE.0, &[0]);
    audio.wait_for(|a| *a == A::PlayMute(false));
    assert!(audio.all().iter().all(|a| !matches!(a, A::Pcm(..))));
    assert!(audio.all().contains(&A::PlayStart(
        AudioParams {
            channels: 1,
            format: AudioFmt::S16,
            frequency: 22050,
            mode: AudioDataMode::RAW,
        },
        0
    )));

    assert!(!client.toggle_playback_mute());
    send(&mut pb, pb_data(2, &[2, 0]));
    audio.wait_for(|a| *a == A::Pcm(vec![2], 2));
    client.close();
}

// ---------------------------------------------------------------------------
// Record
// ---------------------------------------------------------------------------

/// Receives `n` record DATA messages, returning their (time, payload).
fn recv_data(ch: &mut ServerChannel, n: usize) -> Vec<(u32, Vec<u8>)> {
    (0..n)
        .map(|_| {
            let d = ch.expect(RecordMsgc::DATA);
            (u32_at(&d, 0), d[4..].to_vec())
        })
        .collect()
}

#[test]
fn record_raw_flow_and_stop() {
    let srv = MockServer::new().with_channel_caps(
        ChannelType::RECORD,
        caps(&[RecordCap::VOLUME.0, RecordCap::OPUS.0]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        source: Some(Kind::Pcm),
        ..Audio::default()
    });
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    assert!(rc.client_has_cap(RecordCap::VOLUME.0));
    assert_eq!(rc.client_has_cap(RecordCap::OPUS.0), cfg!(feature = "opus"));
    let mm0 = client.mm_time();

    rec_start(&mut rc, 1, 44100);
    let mode = rc.expect(RecordMsgc::MODE);
    assert_eq!(mode.len(), 6);
    assert!(u32_at(&mode, 0) >= mm0);
    assert_eq!(&mode[4..], &AudioDataMode::RAW.0.to_le_bytes());
    let mark = rc.expect(RecordMsgc::START_MARK);
    assert_eq!(u32_at(&mark, 0), u32_at(&mode, 0));
    let data = recv_data(&mut rc, 4);
    for (i, (t, d)) in data.iter().enumerate() {
        let n = i as i16 + 1;
        let mut want = n.to_le_bytes().to_vec();
        want.extend_from_slice(&(-n).to_le_bytes());
        assert_eq!(d, &want);
        assert!(*t >= u32_at(&mark, 0));
    }
    assert!(data.windows(2).all(|w| w[0].0 < w[1].0), "{data:?}");
    assert_eq!(
        audio.wait_for(|a| matches!(a, A::RecStart(_))),
        A::RecStart(AudioParams {
            channels: 1,
            format: AudioFmt::S16,
            frequency: 44100,
            mode: AudioDataMode::RAW
        })
    );

    // Volume and mute go to the handler.
    rc.send_raw(RecordMsg::VOLUME.0, &[1, 0x34, 0x12]);
    rc.send_raw(RecordMsg::MUTE.0, &[1]);
    audio.wait_for(|a| *a == A::RecMute(true));
    assert!(audio.all().contains(&A::RecVolume(vec![0x1234])));

    // STOP halts the pump: after the handler saw it, nothing more is sent.
    rc.send_raw(RecordMsg::STOP.0, &[]);
    audio.wait_for(|a| *a == A::RecStop);
    while let Some((t, _)) = rc.recv_timeout(Duration::from_millis(30)) {
        assert_eq!(t, RecordMsgc::DATA.0);
    }
    wait_until("source drop", || audio.dropped.load(Ordering::SeqCst));
    rc.expect_silence(Duration::from_millis(100), &[]);

    // A new START restarts capture with a fresh MODE / START_MARK (raw
    // again: the client only encodes 48 kHz).
    rec_start(&mut rc, 2, 32000);
    let mode = rc.expect(RecordMsgc::MODE);
    assert_eq!(&mode[4..], &AudioDataMode::RAW.0.to_le_bytes());
    rc.expect(RecordMsgc::START_MARK);
    recv_data(&mut rc, 1);
    client.close();
    assert!(audio.dropped.load(Ordering::SeqCst));
}

#[test]
fn record_opus_when_opted_in() {
    let srv = MockServer::new().with_channel_caps(
        ChannelType::RECORD,
        caps(&[RecordCap::VOLUME.0, RecordCap::OPUS.0]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        opus_record: true,
        source: Some(Kind::Opus),
        ..Audio::default()
    });
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    assert!(rc.client_has_cap(RecordCap::OPUS.0));
    rec_start(&mut rc, 2, 48000);
    let mode = rc.expect(RecordMsgc::MODE);
    assert_eq!(&mode[4..], &AudioDataMode::OPUS.0.to_le_bytes());
    rc.expect(RecordMsgc::START_MARK);
    let data = recv_data(&mut rc, 2);
    assert_eq!(data[0].1, [0xfc, 1]);
    assert_eq!(data[1].1, [0xfc, 2]);
    client.close();
}

#[cfg(feature = "opus")]
#[test]
fn record_pcm_encoded_to_opus() {
    use spice::codec::opus::OpusDecoder;

    let srv = MockServer::new().with_channel_caps(
        ChannelType::RECORD,
        caps(&[RecordCap::VOLUME.0, RecordCap::OPUS.0]),
    );
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        source: Some(Kind::Tone),
        ..Audio::default()
    });
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    assert!(rc.client_has_cap(RecordCap::OPUS.0));
    rec_start(&mut rc, 2, 48000);
    // Opus on the wire, PCM from the source.
    let mode = rc.expect(RecordMsgc::MODE);
    assert_eq!(&mode[4..], &AudioDataMode::OPUS.0.to_le_bytes());
    rc.expect(RecordMsgc::START_MARK);
    assert_eq!(
        audio.wait_for(|a| matches!(a, A::RecStart(_))),
        A::RecStart(AudioParams {
            channels: 2,
            format: AudioFmt::S16,
            frequency: 48000,
            mode: AudioDataMode::RAW
        })
    );
    // One 10 ms packet per 480 frames, decodable back to the tone.
    let mut dec = OpusDecoder::new(48000, 2).unwrap();
    let mut got = Vec::new();
    for (_, p) in recv_data(&mut rc, 20) {
        assert!(!p.is_empty() && p.len() <= 480, "{}", p.len());
        assert_eq!(p[0] >> 3 & 3, 2, "10 ms CELT frame: TOC {:#04x}", p[0]);
        let pcm = dec.decode(&p).unwrap();
        assert_eq!(pcm.len(), 960);
        got.extend(pcm);
    }
    client.close();
    let energy = |s: &mut dyn Iterator<Item = i16>| s.map(|v| f64::from(v).powi(2)).sum::<f64>();
    let ratio = energy(&mut got[1920..].iter().copied())
        / energy(&mut (960..got.len() / 2).flat_map(|i| [tone(i); 2]));
    assert!((0.8..1.25).contains(&ratio), "{ratio}");
}

#[test]
fn record_mode_mismatch_is_reported() {
    // The handler offers Opus but the server does not support it: the
    // stream is RAW, so the source's Opus packets cannot be sent.
    let srv = MockServer::new();
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        opus_record: true,
        source: Some(Kind::Opus),
        ..Audio::default()
    });
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    assert!(rc.client_has_cap(RecordCap::OPUS.0));
    rec_start(&mut rc, 2, 48000);
    let mode = rc.expect(RecordMsgc::MODE);
    assert_eq!(&mode[4..], &AudioDataMode::RAW.0.to_le_bytes());
    rc.expect(RecordMsgc::START_MARK);
    rec.wait_event(|e| matches!(e, Event::MessageError { msg_type: 101, .. }));
    rc.expect_silence(Duration::from_millis(50), &[]);
    client.close();
}

#[test]
fn record_without_source_sends_nothing() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let audio = Arc::new(Audio::default());
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    assert_eq!(rc.client_has_cap(RecordCap::OPUS.0), cfg!(feature = "opus"));
    rec_start(&mut rc, 1, 8000);
    audio.wait_for(|a| matches!(a, A::RecStart(_)));
    rc.expect_silence(Duration::from_millis(50), &[]);
    // Bad format: not passed to the handler.
    let mut w = Writer::new();
    w.u32(1).u16(9).u32(8000);
    rc.send_raw(RecordMsg::START.0, &w.into_vec());
    rec.wait_event(|e| matches!(e, Event::MessageError { msg_type: 101, .. }));
    assert_eq!(
        audio
            .all()
            .iter()
            .filter(|a| matches!(a, A::RecStart(_)))
            .count(),
        1
    );
    client.close();
}

#[test]
fn record_close_joins_pump() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        source: Some(Kind::Pcm),
        ..Audio::default()
    });
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    rec_start(&mut rc, 1, 8000);
    rc.expect(RecordMsgc::MODE);
    rc.expect(RecordMsgc::START_MARK);
    recv_data(&mut rc, 2);
    let t = Instant::now();
    client.close();
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(client.wait_closed(Some(Duration::ZERO)));
    // The pump thread has ended: the source is gone and produces no more.
    assert!(audio.dropped.load(Ordering::SeqCst));
    let n = audio.produced.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(audio.produced.load(Ordering::SeqCst), n);
    assert!(audio.all().contains(&A::RecStop));
}

#[test]
fn record_server_close_stops_pump() {
    let srv = MockServer::new();
    let rec = Recorder::new();
    let audio = Arc::new(Audio {
        source: Some(Kind::Pcm),
        ..Audio::default()
    });
    let (client, _main, mut rc) = connect(&srv, &rec, &audio, ChannelType::RECORD);
    rec_start(&mut rc, 1, 8000);
    rc.expect(RecordMsgc::MODE);
    rc.expect(RecordMsgc::START_MARK);
    rc.close();
    rec.wait_event(
        |e| matches!(e, Event::ChannelClosed { channel, .. } if *channel == ChannelType::RECORD),
    );
    audio.wait_for(|a| *a == A::RecStop);
    wait_until("source drop", || audio.dropped.load(Ordering::SeqCst));
    assert!(!client.is_closed());
    client.close();
}
