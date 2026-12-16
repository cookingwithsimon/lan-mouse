use input_event::{Event as InputEvent, KeyboardEvent, PointerEvent};
use num_enum::{IntoPrimitive, TryFromPrimitive, TryFromPrimitiveError};
use paste::paste;
use std::{
    fmt::{Debug, Display, Formatter},
    mem::size_of,
};
use thiserror::Error;

/// defines the maximum size an encoded event can take up
/// this is currently the pointer motion event
/// type: u8, time: u32, dx: f64, dy: f64
pub const MAX_EVENT_SIZE: usize = size_of::<u8>() + size_of::<u32>() + 2 * size_of::<f64>();

/// Size of the receive buffer used for every datagram.
///
/// Datagrams can be larger than [`MAX_EVENT_SIZE`] (audio), so receivers
/// must read into a buffer of this size: `webrtc-dtls` fails a read whose
/// buffer is smaller than the record, which the receive loops treat as a
/// disconnect.
pub const MAX_DATAGRAM_SIZE: usize = 1400;

/// [`ProtoEvent::Capabilities`] flag: the sender can receive and play
/// [`AudioPacket`]s. Audio must only be sent to peers that advertised it.
pub const CAP_AUDIO_RECEIVE: u32 = 1;

/// Audio datagram header: type (u8), seq (u32), sample_rate (u32), channels (u8).
pub const AUDIO_HEADER_SIZE: usize =
    size_of::<u8>() + size_of::<u32>() + size_of::<u32>() + size_of::<u8>();

/// Maximum PCM payload of a single audio datagram.
pub const MAX_AUDIO_PAYLOAD: usize = MAX_DATAGRAM_SIZE - AUDIO_HEADER_SIZE;

/// error type for protocol violations
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// event type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidEventId(#[from] TryFromPrimitiveError<EventType>),
    /// position type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidPosition(#[from] TryFromPrimitiveError<Position>),
    /// datagram contained no data
    #[error("empty datagram")]
    EmptyDatagram,
    /// an audio datagram was passed to the fixed-size event decoder
    #[error("audio datagram is not an event")]
    NotAnEvent,
    /// malformed audio datagram
    #[error("invalid audio packet: {0}")]
    InvalidAudio(&'static str),
}

/// Position of a client
#[derive(Clone, Copy, Debug, TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Display for Position {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// main lan-mouse protocol event type
#[derive(Clone, Copy, Debug)]
pub enum ProtoEvent {
    /// notify a client that the cursor entered its region at the given position
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Enter(Position),
    /// notify a client that the cursor left its region
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Leave(u32),
    /// acknowledge of an [`ProtoEvent::Enter`] or [`ProtoEvent::Leave`] event
    Ack(u32),
    /// Input event
    Input(InputEvent),
    /// Ping event for tracking unresponsive clients.
    /// A client has to respond with [`ProtoEvent::Pong`].
    Ping,
    /// Response to [`ProtoEvent::Ping`], true if emulation is enabled / available
    Pong(bool),
    /// Build identification for the sending peer. Sent by the
    /// connect side once after the connection authenticates, and
    /// echoed back by the listen side in reply, so each end can
    /// display the peer's build hash and warn (soft) on mismatch.
    /// `commit` is the 8-byte ASCII short commit hash from
    /// `shadow_rs`'s `SHORT_COMMIT`. Old peers that don't
    /// recognize the event type silently skip it per the
    /// forward-compat handling in the receive loop.
    Hello { commit: [u8; 8] },
    /// Bitflags (`CAP_*`) describing optional features the sender
    /// supports. Sent by the connect side after [`ProtoEvent::Hello`]
    /// (and repeated periodically); old peers skip it.
    Capabilities(u32),
}

impl Display for ProtoEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoEvent::Enter(s) => write!(f, "Enter({s})"),
            ProtoEvent::Leave(s) => write!(f, "Leave({s})"),
            ProtoEvent::Ack(s) => write!(f, "Ack({s})"),
            ProtoEvent::Input(e) => write!(f, "{e}"),
            ProtoEvent::Ping => write!(f, "ping"),
            ProtoEvent::Pong(alive) => {
                write!(
                    f,
                    "pong: {}",
                    if *alive { "alive" } else { "not available" }
                )
            }
            ProtoEvent::Hello { commit } => {
                let s = std::str::from_utf8(commit).unwrap_or("????????");
                write!(f, "Hello({s})")
            }
            ProtoEvent::Capabilities(flags) => write!(f, "Capabilities({flags:#x})"),
        }
    }
}

#[derive(TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum EventType {
    PointerMotion,
    PointerButton,
    PointerAxis,
    PointerAxisValue120,
    KeyboardKey,
    KeyboardModifiers,
    Ping,
    Pong,
    Enter,
    Leave,
    Ack,
    Hello,
    Capabilities,
    /// raw audio datagram, see [`AudioPacket`]; not a [`ProtoEvent`]
    Audio,
}

impl ProtoEvent {
    fn event_type(&self) -> EventType {
        match self {
            ProtoEvent::Input(e) => match e {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { .. } => EventType::PointerMotion,
                    PointerEvent::Button { .. } => EventType::PointerButton,
                    PointerEvent::Axis { .. } => EventType::PointerAxis,
                    PointerEvent::AxisDiscrete120 { .. } => EventType::PointerAxisValue120,
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { .. } => EventType::KeyboardKey,
                    KeyboardEvent::Modifiers { .. } => EventType::KeyboardModifiers,
                },
            },
            ProtoEvent::Ping => EventType::Ping,
            ProtoEvent::Pong(_) => EventType::Pong,
            ProtoEvent::Enter(_) => EventType::Enter,
            ProtoEvent::Leave(_) => EventType::Leave,
            ProtoEvent::Ack(_) => EventType::Ack,
            ProtoEvent::Hello { .. } => EventType::Hello,
            ProtoEvent::Capabilities(_) => EventType::Capabilities,
        }
    }
}

impl TryFrom<[u8; MAX_EVENT_SIZE]> for ProtoEvent {
    type Error = ProtocolError;

    fn try_from(buf: [u8; MAX_EVENT_SIZE]) -> Result<Self, Self::Error> {
        let mut buf = &buf[..];
        let event_type = decode_u8(&mut buf)?;
        match EventType::try_from(event_type)? {
            EventType::PointerMotion => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Motion {
                    time: decode_u32(&mut buf)?,
                    dx: decode_f64(&mut buf)?,
                    dy: decode_f64(&mut buf)?,
                })))
            }
            EventType::PointerButton => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Button {
                    time: decode_u32(&mut buf)?,
                    button: decode_u32(&mut buf)?,
                    state: decode_u32(&mut buf)?,
                })))
            }
            EventType::PointerAxis => Ok(Self::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: decode_u32(&mut buf)?,
                axis: decode_u8(&mut buf)?,
                value: decode_f64(&mut buf)?,
            }))),
            EventType::PointerAxisValue120 => Ok(Self::Input(InputEvent::Pointer(
                PointerEvent::AxisDiscrete120 {
                    axis: decode_u8(&mut buf)?,
                    value: decode_i32(&mut buf)?,
                },
            ))),
            EventType::KeyboardKey => Ok(Self::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: decode_u32(&mut buf)?,
                key: decode_u32(&mut buf)?,
                state: decode_u8(&mut buf)?,
            }))),
            EventType::KeyboardModifiers => Ok(Self::Input(InputEvent::Keyboard(
                KeyboardEvent::Modifiers {
                    depressed: decode_u32(&mut buf)?,
                    latched: decode_u32(&mut buf)?,
                    locked: decode_u32(&mut buf)?,
                    group: decode_u32(&mut buf)?,
                },
            ))),
            EventType::Ping => Ok(Self::Ping),
            EventType::Pong => Ok(Self::Pong(decode_u8(&mut buf)? != 0)),
            EventType::Enter => Ok(Self::Enter(decode_u8(&mut buf)?.try_into()?)),
            EventType::Leave => Ok(Self::Leave(decode_u32(&mut buf)?)),
            EventType::Ack => Ok(Self::Ack(decode_u32(&mut buf)?)),
            EventType::Hello => {
                let mut commit = [0u8; 8];
                for b in commit.iter_mut() {
                    *b = decode_u8(&mut buf)?;
                }
                Ok(Self::Hello { commit })
            }
            EventType::Capabilities => Ok(Self::Capabilities(decode_u32(&mut buf)?)),
            EventType::Audio => Err(ProtocolError::NotAnEvent),
        }
    }
}

impl From<ProtoEvent> for ([u8; MAX_EVENT_SIZE], usize) {
    fn from(event: ProtoEvent) -> Self {
        let mut buf = [0u8; MAX_EVENT_SIZE];
        let mut len = 0usize;
        {
            let mut buf = &mut buf[..];
            let buf = &mut buf;
            let len = &mut len;
            encode_u8(buf, len, event.event_type() as u8);
            match event {
                ProtoEvent::Input(event) => match event {
                    InputEvent::Pointer(p) => match p {
                        PointerEvent::Motion { time, dx, dy } => {
                            encode_u32(buf, len, time);
                            encode_f64(buf, len, dx);
                            encode_f64(buf, len, dy);
                        }
                        PointerEvent::Button {
                            time,
                            button,
                            state,
                        } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, button);
                            encode_u32(buf, len, state);
                        }
                        PointerEvent::Axis { time, axis, value } => {
                            encode_u32(buf, len, time);
                            encode_u8(buf, len, axis);
                            encode_f64(buf, len, value);
                        }
                        PointerEvent::AxisDiscrete120 { axis, value } => {
                            encode_u8(buf, len, axis);
                            encode_i32(buf, len, value);
                        }
                    },
                    InputEvent::Keyboard(k) => match k {
                        KeyboardEvent::Key { time, key, state } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, key);
                            encode_u8(buf, len, state);
                        }
                        KeyboardEvent::Modifiers {
                            depressed,
                            latched,
                            locked,
                            group,
                        } => {
                            encode_u32(buf, len, depressed);
                            encode_u32(buf, len, latched);
                            encode_u32(buf, len, locked);
                            encode_u32(buf, len, group);
                        }
                    },
                },
                ProtoEvent::Ping => {}
                ProtoEvent::Pong(alive) => encode_u8(buf, len, alive as u8),
                ProtoEvent::Enter(pos) => encode_u8(buf, len, pos as u8),
                ProtoEvent::Leave(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Ack(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Hello { commit } => {
                    for b in commit.iter() {
                        encode_u8(buf, len, *b);
                    }
                }
                ProtoEvent::Capabilities(flags) => encode_u32(buf, len, flags),
            }
        }
        (buf, len)
    }
}

macro_rules! decode_impl {
    ($t:ty) => {
        paste! {
            fn [<decode_ $t>](data: &mut &[u8]) -> Result<$t, ProtocolError> {
                let (int_bytes, rest) = data.split_at(size_of::<$t>());
                *data = rest;
                Ok($t::from_be_bytes(int_bytes.try_into().unwrap()))
            }
        }
    };
}

decode_impl!(u8);
decode_impl!(u32);
decode_impl!(i32);
decode_impl!(f64);

macro_rules! encode_impl {
    ($t:ty) => {
        paste! {
            fn [<encode_ $t>](buf: &mut &mut [u8], amt: &mut usize, n: $t) {
                let src = n.to_be_bytes();
                let data = std::mem::take(buf);
                let (int_bytes, rest) = data.split_at_mut(size_of::<$t>());
                int_bytes.copy_from_slice(&src);
                *amt += size_of::<$t>();
                *buf = rest
            }
        }
    };
}

encode_impl!(u8);
encode_impl!(u32);
encode_impl!(i32);
encode_impl!(f64);

/// One chunk of interleaved signed 16-bit little-endian PCM.
///
/// Wire format: `[type=Audio u8][seq u32 BE][sample_rate u32 BE][channels u8][payload]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPacket<'a> {
    /// sequence number, incremented (wrapping) per packet
    pub seq: u32,
    /// sample rate in Hz
    pub sample_rate: u32,
    /// number of interleaved channels
    pub channels: u8,
    /// interleaved i16 little-endian samples
    pub samples: &'a [u8],
}

impl<'a> AudioPacket<'a> {
    fn validate(channels: u8, payload_len: usize) -> Result<(), ProtocolError> {
        if channels == 0 {
            return Err(ProtocolError::InvalidAudio("zero channels"));
        }
        if payload_len > MAX_AUDIO_PAYLOAD {
            return Err(ProtocolError::InvalidAudio("payload too large"));
        }
        if !payload_len.is_multiple_of(2 * channels as usize) {
            return Err(ProtocolError::InvalidAudio("payload is not whole frames"));
        }
        Ok(())
    }

    /// number of frames (samples per channel) in this packet
    pub fn frames(&self) -> usize {
        self.samples.len() / (2 * self.channels.max(1) as usize)
    }

    /// size of the encoded datagram
    pub fn encoded_len(&self) -> usize {
        AUDIO_HEADER_SIZE + self.samples.len()
    }

    /// encode into `buf`, returning the number of bytes written
    pub fn encode_into(&self, buf: &mut [u8]) -> Result<usize, ProtocolError> {
        Self::validate(self.channels, self.samples.len())?;
        let len = self.encoded_len();
        if buf.len() < len {
            return Err(ProtocolError::InvalidAudio("output buffer too small"));
        }
        buf[0] = EventType::Audio.into();
        buf[1..5].copy_from_slice(&self.seq.to_be_bytes());
        buf[5..9].copy_from_slice(&self.sample_rate.to_be_bytes());
        buf[9] = self.channels;
        buf[AUDIO_HEADER_SIZE..len].copy_from_slice(self.samples);
        Ok(len)
    }

    /// encode into a newly allocated buffer
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut buf = vec![0u8; self.encoded_len()];
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// decode an audio datagram (including the type byte)
    pub fn decode(buf: &'a [u8]) -> Result<Self, ProtocolError> {
        if buf.len() < AUDIO_HEADER_SIZE {
            return Err(ProtocolError::InvalidAudio("truncated header"));
        }
        if buf[0] != u8::from(EventType::Audio) {
            return Err(ProtocolError::InvalidAudio("not an audio datagram"));
        }
        let seq = u32::from_be_bytes(buf[1..5].try_into().expect("4 bytes"));
        let sample_rate = u32::from_be_bytes(buf[5..9].try_into().expect("4 bytes"));
        let channels = buf[9];
        let samples = &buf[AUDIO_HEADER_SIZE..];
        Self::validate(channels, samples.len())?;
        Ok(Self {
            seq,
            sample_rate,
            channels,
            samples,
        })
    }
}

/// A decoded datagram: either a fixed-size event or an audio packet.
#[derive(Clone, Copy, Debug)]
pub enum Datagram<'a> {
    Event(ProtoEvent),
    Audio(AudioPacket<'a>),
}

/// Decode a received datagram of any type. `buf` must be exactly the
/// received bytes. Never panics.
pub fn decode_datagram(buf: &[u8]) -> Result<Datagram<'_>, ProtocolError> {
    let Some(&first) = buf.first() else {
        return Err(ProtocolError::EmptyDatagram);
    };
    if first == u8::from(EventType::Audio) {
        return AudioPacket::decode(buf).map(Datagram::Audio);
    }
    // Events are decoded from a fixed, zero-padded buffer (as before);
    // anything beyond MAX_EVENT_SIZE is ignored.
    let mut event = [0u8; MAX_EVENT_SIZE];
    let n = buf.len().min(MAX_EVENT_SIZE);
    event[..n].copy_from_slice(&buf[..n]);
    ProtoEvent::try_from(event).map(Datagram::Event)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_events() -> Vec<ProtoEvent> {
        vec![
            ProtoEvent::Enter(Position::Left),
            ProtoEvent::Enter(Position::Bottom),
            ProtoEvent::Leave(7),
            ProtoEvent::Ack(u32::MAX),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Motion {
                time: 1,
                dx: -1.5,
                dy: 2.25,
            })),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Button {
                time: 2,
                button: 272,
                state: 1,
            })),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: 3,
                axis: 1,
                value: -3.0,
            })),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: -120,
            })),
            ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: 4,
                key: 30,
                state: 1,
            })),
            ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Modifiers {
                depressed: 1,
                latched: 2,
                locked: 3,
                group: 4,
            })),
            ProtoEvent::Ping,
            ProtoEvent::Pong(true),
            ProtoEvent::Pong(false),
            ProtoEvent::Hello {
                commit: *b"abcdef12",
            },
            ProtoEvent::Capabilities(CAP_AUDIO_RECEIVE),
            ProtoEvent::Capabilities(0xdead_beef),
        ]
    }

    #[test]
    fn event_roundtrip() {
        for event in all_events() {
            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            // via the fixed-size decoder
            let decoded = ProtoEvent::try_from(buf).expect("decode");
            assert_eq!(format!("{decoded:?}"), format!("{event:?}"));
            // via the datagram decoder, using only the encoded bytes
            match decode_datagram(&buf[..len]).expect("decode datagram") {
                Datagram::Event(decoded) => {
                    assert_eq!(format!("{decoded:?}"), format!("{event:?}"))
                }
                Datagram::Audio(_) => panic!("decoded event as audio"),
            }
        }
    }

    #[test]
    fn capabilities_encoding() {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
            ProtoEvent::Capabilities(0x0102_0304).into();
        assert_eq!(len, 5);
        assert_eq!(buf[0], u8::from(EventType::Capabilities));
        assert_eq!(&buf[1..5], &[1, 2, 3, 4]);
        assert_eq!(ProtoEvent::Capabilities(1).to_string(), "Capabilities(0x1)");
    }

    #[test]
    fn existing_discriminants_unchanged() {
        assert_eq!(u8::from(EventType::PointerMotion), 0);
        assert_eq!(u8::from(EventType::Hello), 11);
        assert_eq!(u8::from(EventType::Capabilities), 12);
        assert_eq!(u8::from(EventType::Audio), 13);
    }

    #[test]
    fn audio_roundtrip() {
        let pcm: Vec<u8> = (0..960u32).map(|i| i as u8).collect();
        let packet = AudioPacket {
            seq: 0xfeed_beef,
            sample_rate: 48000,
            channels: 2,
            samples: &pcm,
        };
        let encoded = packet.encode().expect("encode");
        assert_eq!(encoded.len(), AUDIO_HEADER_SIZE + 960);
        assert_eq!(packet.frames(), 240);
        assert_eq!(AudioPacket::decode(&encoded).expect("decode"), packet);
        match decode_datagram(&encoded).expect("decode datagram") {
            Datagram::Audio(p) => assert_eq!(p, packet),
            Datagram::Event(e) => panic!("decoded audio as event {e}"),
        }

        let mut buf = [0u8; MAX_DATAGRAM_SIZE];
        let n = packet.encode_into(&mut buf).expect("encode_into");
        assert_eq!(&buf[..n], &encoded[..]);

        // maximum payload fits
        let pcm = vec![0u8; MAX_AUDIO_PAYLOAD];
        let packet = AudioPacket {
            seq: 0,
            sample_rate: 44100,
            channels: 1,
            samples: &pcm,
        };
        assert_eq!(packet.encode().expect("encode").len(), MAX_DATAGRAM_SIZE);
    }

    #[test]
    fn invalid_audio_rejected() {
        let mut encoded = AudioPacket {
            seq: 1,
            sample_rate: 48000,
            channels: 2,
            samples: &[0u8; 8],
        }
        .encode()
        .expect("encode");

        // truncated header
        for n in 0..AUDIO_HEADER_SIZE {
            assert!(AudioPacket::decode(&encoded[..n]).is_err());
        }
        // not whole frames
        assert!(AudioPacket::decode(&encoded[..encoded.len() - 1]).is_err());
        assert!(AudioPacket::decode(&encoded[..encoded.len() - 2]).is_err());
        // zero channels
        encoded[9] = 0;
        assert!(AudioPacket::decode(&encoded).is_err());
        // too large
        let mut big = vec![0u8; MAX_DATAGRAM_SIZE + 2];
        big[0] = EventType::Audio.into();
        big[9] = 1;
        assert!(AudioPacket::decode(&big).is_err());
        // encoder validates too
        let odd = [0u8; 3];
        let packet = AudioPacket {
            seq: 0,
            sample_rate: 48000,
            channels: 1,
            samples: &odd,
        };
        assert!(packet.encode().is_err());
        let packet = AudioPacket {
            seq: 0,
            sample_rate: 48000,
            channels: 2,
            samples: &[0u8; 8],
        };
        assert!(packet.encode_into(&mut [0u8; 10]).is_err());
        // the fixed-size event decoder refuses audio instead of panicking
        let mut event = [0u8; MAX_EVENT_SIZE];
        event[0] = EventType::Audio.into();
        assert!(matches!(
            ProtoEvent::try_from(event),
            Err(ProtocolError::NotAnEvent)
        ));
    }

    #[test]
    fn decode_datagram_never_panics() {
        let zeros = vec![0u8; MAX_DATAGRAM_SIZE];
        assert!(matches!(
            decode_datagram(&[]),
            Err(ProtocolError::EmptyDatagram)
        ));
        let mut buf = zeros.clone();
        for ty in 0..=u8::MAX {
            buf[0] = ty;
            for len in 0..=MAX_DATAGRAM_SIZE {
                let _ = decode_datagram(&buf[..len]);
            }
        }
        // and with a non-zero filler, which yields valid audio headers
        let mut buf = vec![0x01u8; MAX_DATAGRAM_SIZE];
        for ty in 0..=u8::MAX {
            buf[0] = ty;
            for len in 0..=MAX_DATAGRAM_SIZE {
                let _ = decode_datagram(&buf[..len]);
            }
        }
    }
}
