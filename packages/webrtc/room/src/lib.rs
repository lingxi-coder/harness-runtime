//! Audio bridge for authenticated, jitter-aligned, mono Opus streams.
//! The host owns admission, RTP sequencing and a monotonic 20 ms clock.
//! No microphone, files, history, task handles or network access here.
#![forbid(unsafe_code)]

use opus::{Application, Channels, Decoder, Encoder};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

pub const RATE: u32 = 48_000;
pub const SAMPLES: usize = 960;
pub const MAX_PACKET: usize = 1275;
pub const MAX_MEMBERS: usize = 32;
pub type Frame = [i16; SAMPLES];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Stream(u64);

fn fresh() -> Stream {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    Stream(
        NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("stream ids exhausted"),
    )
}

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    UnknownStream,
    StaleFrame,
    InvalidOpus,
    Codec,
}

struct Listener {
    decoder: Decoder,
    encoder: Encoder,
    pending: Option<Box<Frame>>,
    muted: bool,
}

impl Listener {
    fn new() -> Result<Self, Error> {
        Ok(Self {
            decoder: Decoder::new(RATE, Channels::Mono).map_err(|_| Error::Codec)?,
            encoder: Encoder::new(RATE, Channels::Mono, Application::Voip)
                .map_err(|_| Error::Codec)?,
            pending: None,
            muted: false,
        })
    }
}

/// One bounded frame per input. Stream handles are process-local and must
/// never be accepted as identity claims from a client.
#[derive(Default)]
pub struct Room {
    members: BTreeMap<Stream, Listener>,
    floor: Option<(Stream, Option<Box<Frame>>)>,
    window: u64,
    reset_encoders: bool,
}

impl Room {
    pub fn join(&mut self) -> Result<Stream, Error> {
        if self.members.len() >= MAX_MEMBERS {
            return Err(Error::Capacity);
        }
        let listener = Listener::new()?;
        self.reset_audience()?;
        let key = fresh();
        self.members.insert(key, listener);
        Ok(key)
    }

    pub fn leave(&mut self, stream: Stream) -> Result<(), Error> {
        self.members.remove(&stream).ok_or(Error::UnknownStream)?;
        self.reset_audience()
    }

    /// Revoke queued speech and prevent encoder history from crossing a
    /// change of audience. A new connection always gets a fresh handle.
    fn reset_audience(&mut self) -> Result<(), Error> {
        self.floor = None;
        self.window += 1;
        self.reset_encoders = true;
        for member in self.members.values_mut() {
            member.pending = None;
            member.decoder.reset_state().map_err(|_| Error::Codec)?;
        }
        Ok(())
    }

    pub fn mute(&mut self, stream: Stream, muted: bool) -> Result<(), Error> {
        let member = self.members.get_mut(&stream).ok_or(Error::UnknownStream)?;
        if member.muted == muted {
            return Ok(());
        }
        self.window += 1;
        self.reset_encoders |= muted;
        member.muted = muted;
        member.pending = None;
        member.decoder.reset_state().map_err(|_| Error::Codec)
    }

    /// Tag inbound data before buffering it. This number changes on playout
    /// and access changes and must never be used as an RTP timestamp.
    pub fn input_window(&self) -> u64 {
        self.window
    }

    pub fn receive(&mut self, stream: Stream, window: u64, packet: &[u8]) -> Result<(), Error> {
        let member = self.members.get_mut(&stream).ok_or(Error::UnknownStream)?;
        if window != self.window || member.muted || member.pending.is_some() {
            return Err(Error::StaleFrame);
        }
        if packet.is_empty()
            || packet.len() > MAX_PACKET
            || member.decoder.get_nb_samples(packet).ok() != Some(SAMPLES)
        {
            return Err(Error::InvalidOpus);
        }
        let mut frame = Box::new([0; SAMPLES]);
        if member.decoder.decode(packet, &mut *frame, false).ok() != Some(SAMPLES) {
            return Err(Error::InvalidOpus);
        }
        member.pending = Some(frame);
        Ok(())
    }

    /// Only the host's authorized reply winner may speak. Replacing the
    /// speaker also invalidates any delayed synthesis callbacks.
    pub fn start_speech(&mut self) -> Stream {
        self.interrupt();
        let token = fresh();
        self.floor = Some((token, None));
        token
    }

    pub fn speech(&mut self, token: Stream, window: u64, pcm: &Frame) -> Result<(), Error> {
        let Some((current, pending)) = &mut self.floor else {
            return Err(Error::StaleFrame);
        };
        if window != self.window || *current != token || pending.is_some() {
            return Err(Error::StaleFrame);
        }
        *pending = Some(Box::new(*pcm));
        Ok(())
    }

    pub fn interrupt(&mut self) {
        self.reset_encoders |= self.floor.take().is_some();
    }

    /// Sum once at wide precision, subtract self before clipping. Emit one
    /// packet even during silence. A missing uplink contributes silence.
    pub fn render(&mut self, mut emit: impl FnMut(Stream, &[u8])) -> Result<(), Error> {
        // Opus lookahead would otherwise include samples from a stopped source
        // in the next packet. Reset before emitting anything, even on silence.
        if self.reset_encoders {
            for member in self.members.values_mut() {
                member.encoder.reset_state().map_err(|_| Error::Codec)?;
            }
            self.reset_encoders = false;
        }
        let mut sum = [0_i32; SAMPLES];
        if let Some(pcm) = self.floor.as_mut().and_then(|(_, pending)| pending.take()) {
            add(&mut sum, &pcm);
        }
        for member in self.members.values() {
            if let Some(pcm) = &member.pending {
                add(&mut sum, pcm);
            }
        }
        let mut outgoing = [0; SAMPLES];
        let mut packet = [0; MAX_PACKET];
        self.window += 1;
        let mut result = Ok(());
        for (&id, member) in &mut self.members {
            minus(&sum, member.pending.take().as_deref(), &mut outgoing);
            match member.encoder.encode(&outgoing, &mut packet) {
                Ok(n) => emit(id, &packet[..n]),
                Err(_) => result = Err(Error::Codec),
            }
        }
        result
    }
}

/// One synchronized PCM window for the LingXi room service. The last input is
/// the optional Bot floor. Human listeners receive the mix minus their input.
pub fn mix_pcm(members: &mut [Frame], floor: &Frame) -> Result<(), Error> {
    if members.is_empty() || members.len() > MAX_MEMBERS {
        return Err(Error::Capacity);
    }
    let mut sum = [0_i32; SAMPLES];
    add(&mut sum, floor);
    for member in members.iter() {
        add(&mut sum, member);
    }
    let mut mixed = [0; SAMPLES];
    for member in members.iter_mut() {
        minus(&sum, Some(member), &mut mixed);
        member.copy_from_slice(&mixed);
    }
    Ok(())
}

#[test]
fn room_service_never_echoes_the_speaker() {
    let mut frames = [[30_000; SAMPLES], [20_000; SAMPLES], [-5_000; SAMPLES]];
    mix_pcm(&mut frames, &[100; SAMPLES]).unwrap();
    assert_eq!(frames[0], [15_100; SAMPLES]);
    assert_eq!(frames[1], [25_100; SAMPLES]);
    assert_eq!(frames[2], [i16::MAX; SAMPLES]);
    assert_eq!(mix_pcm(&mut [], &[0; SAMPLES]), Err(Error::Capacity));
}

fn add(sum: &mut [i32; SAMPLES], pcm: &Frame) {
    for (dst, &sample) in sum.iter_mut().zip(pcm) {
        *dst += i32::from(sample);
    }
}

fn minus(sum: &[i32; SAMPLES], own: Option<&Frame>, out: &mut Frame) {
    for i in 0..SAMPLES {
        let sample = sum[i] - own.map_or(0, |pcm| i32::from(pcm[i]));
        out[i] = sample.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
    }
}

#[test]
fn subtract_before_saturation() {
    let mut out = [0; SAMPLES];
    minus(&[50_000; SAMPLES], Some(&[30_000; SAMPLES]), &mut out);
    assert_eq!(out, [20_000; SAMPLES]);
    minus(&[-50_000; SAMPLES], None, &mut out);
    assert_eq!(out, [i16::MIN; SAMPLES]);
}
