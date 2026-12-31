//! Один локальный TCP-сеанс, ограниченный stop-and-wait, без socket ABI/кучи.
//! Порт/адрес соседа заданы явно; таймеры и ISN передаёт вызывающий.
use crate::arp::{ArpError, Ipv4Address, Resolution, Resolver};
use crate::ethernet::{self, ETHERTYPE_IPV4, EthernetError, Frame};
use crate::ipv4::{self, Ipv4Error, PROTOCOL_TCP};
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface};
use core::num::NonZeroU16;

pub const HEADER_LEN: usize = 20;
pub const MAX_DATA_LEN: usize = ipv4::MAX_PAYLOAD_LEN - HEADER_LEN;
pub const WINDOW: usize = 512;
pub const FIN: u8 = 1;
pub const SYN: u8 = 2;
pub const RST: u8 = 4;
pub const PSH: u8 = 8;
pub const ACK: u8 = 16;
const RTO_MS: u64 = 1000;
const MAX_SENDS: u8 = 3;
const IDLE_MS: u64 = 120_000;
const TIME_WAIT_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecError {
    Truncated,
    TooLong,
    HeaderLength,
    Options,
    Flags,
    Port,
    Checksum,
    ShortBuffer { required: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment<'a> {
    pub source_port: NonZeroU16,
    pub destination_port: NonZeroU16,
    pub sequence: u32,
    pub acknowledgement: u32,
    pub flags: u8,
    pub window: u16,
    pub mss: Option<NonZeroU16>,
    pub data: &'a [u8],
}
impl<'a> Segment<'a> {
    fn valid_flags(&self) -> bool {
        self.flags & !(FIN | SYN | RST | PSH | ACK) == 0
            && self.flags != 0
            && (self.flags & SYN == 0
                || (self.flags & (FIN | RST | PSH) == 0 && self.data.is_empty()))
            && (self.flags & RST == 0
                || (self.flags & (FIN | SYN | PSH) == 0 && self.data.is_empty()))
            && (self.data.is_empty() || self.flags & ACK != 0)
            && (self.mss.is_none() || self.flags & SYN != 0)
    }
    pub fn parse(
        source: Ipv4Address,
        destination: Ipv4Address,
        bytes: &'a [u8],
    ) -> Result<Self, CodecError> {
        if bytes.len() < HEADER_LEN {
            return Err(CodecError::Truncated);
        }
        if bytes.len() > ipv4::MAX_PAYLOAD_LEN {
            return Err(CodecError::TooLong);
        }
        let header_len = usize::from(bytes[12] >> 4) * 4;
        if header_len < HEADER_LEN {
            return Err(CodecError::HeaderLength);
        }
        if header_len > bytes.len() {
            return Err(CodecError::Truncated);
        }
        if bytes[12] & 15 != 0 || bytes[18..20] != [0, 0] {
            return Err(CodecError::Flags);
        }
        // Не договариваемся о scaling/SACK/timestamps; неизвестные корректные
        // опции пропускаем. MSS учитываем строго, только на SYN.
        let mut options = &bytes[HEADER_LEN..header_len];
        let mut mss = None;
        while let Some(&kind) = options.first() {
            if kind == 0 {
                if options.iter().any(|b| *b != 0) {
                    return Err(CodecError::Options);
                }
                break;
            }
            if kind == 1 {
                options = &options[1..];
                continue;
            }
            if options.len() < 2 {
                return Err(CodecError::Options);
            }
            let n = usize::from(options[1]);
            if n < 2 || n > options.len() {
                return Err(CodecError::Options);
            }
            if kind == 2 {
                if n != 4 || bytes[13] & SYN == 0 || mss.is_some() {
                    return Err(CodecError::Options);
                }
                mss = Some(
                    NonZeroU16::new(u16::from_be_bytes([options[2], options[3]]))
                        .ok_or(CodecError::Options)?,
                );
            }
            options = &options[n..];
        }
        let result = Self {
            source_port: NonZeroU16::new(u16::from_be_bytes([bytes[0], bytes[1]]))
                .ok_or(CodecError::Port)?,
            destination_port: NonZeroU16::new(u16::from_be_bytes([bytes[2], bytes[3]]))
                .ok_or(CodecError::Port)?,
            sequence: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
            acknowledgement: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
            flags: bytes[13],
            window: u16::from_be_bytes([bytes[14], bytes[15]]),
            mss,
            data: &bytes[header_len..],
        };
        if !result.valid_flags() {
            return Err(CodecError::Flags);
        }
        if ipv4::transport_checksum(source, destination, PROTOCOL_TCP, bytes) != 0 {
            return Err(CodecError::Checksum);
        }
        Ok(result)
    }
    pub fn write(
        self,
        source: Ipv4Address,
        destination: Ipv4Address,
        output: &mut [u8],
    ) -> Result<usize, CodecError> {
        let header_len = HEADER_LEN + if self.mss.is_some() { 4 } else { 0 };
        if self.data.len() > ipv4::MAX_PAYLOAD_LEN - header_len {
            return Err(CodecError::TooLong);
        }
        if !self.valid_flags() {
            return Err(CodecError::Flags);
        }
        let n = header_len + self.data.len();
        if output.len() < n {
            return Err(CodecError::ShortBuffer { required: n });
        }
        output[..header_len].fill(0);
        output[..2].copy_from_slice(&self.source_port.get().to_be_bytes());
        output[2..4].copy_from_slice(&self.destination_port.get().to_be_bytes());
        output[4..8].copy_from_slice(&self.sequence.to_be_bytes());
        output[8..12].copy_from_slice(&self.acknowledgement.to_be_bytes());
        output[12] = ((header_len / 4) as u8) << 4;
        output[13] = self.flags;
        output[14..16].copy_from_slice(&self.window.to_be_bytes());
        if let Some(mss) = self.mss {
            output[20..22].copy_from_slice(&[2, 4]);
            output[22..24].copy_from_slice(&mss.get().to_be_bytes());
        }
        output[header_len..n].copy_from_slice(self.data);
        let c = ipv4::transport_checksum(source, destination, PROTOCOL_TCP, &output[..n]);
        output[16..18].copy_from_slice(&c.to_be_bytes());
        Ok(n)
    }
    fn sequence_len(&self) -> u32 {
        self.data.len() as u32 + u32::from(self.flags & SYN != 0) + u32::from(self.flags & FIN != 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    Closing,
    CloseWait,
    LastAck,
    TimeWait,
    Closed,
    Reset,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event<'a> {
    Ignored,
    Ack,
    Connected,
    Data(&'a [u8]),
    PeerClosed(&'a [u8]),
    Closed,
    Reset,
    Timeout,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    State,
    Busy,
    Window,
    Length,
    Clock,
    Expired,
    Output(E),
}

#[derive(Clone, Copy)]
struct Pending {
    sequence: u32,
    flags: u8,
    bytes: [u8; WINDOW],
    len: usize,
    attempts: u8,
    deadline: u64,
}
impl Pending {
    fn length(self) -> u32 {
        self.len as u32 + u32::from(self.flags & SYN != 0) + u32::from(self.flags & FIN != 0)
    }
}

#[derive(Clone, Copy)]
pub struct Connection {
    local_port: NonZeroU16,
    peer_port: NonZeroU16,
    state: State,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    peer_window: u16,
    peer_mss: u16,
    pending: Option<Pending>,
    last_time: u64,
    expires: u64,
}
impl Connection {
    pub fn listen(local_port: NonZeroU16, peer_port: NonZeroU16, isn: u32, now: u64) -> Self {
        Self {
            local_port,
            peer_port,
            state: State::Listen,
            snd_una: isn,
            snd_nxt: isn,
            rcv_nxt: 0,
            peer_window: 0,
            peer_mss: 536,
            pending: None,
            last_time: now,
            expires: now.saturating_add(IDLE_MS),
        }
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub const fn send_next(&self) -> u32 {
        self.snd_nxt
    }
    pub const fn receive_next(&self) -> u32 {
        self.rcv_nxt
    }
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
    fn advance<E>(&mut self, now: u64) -> Result<(), Error<E>> {
        if now < self.last_time {
            return Err(Error::Clock);
        }
        if now >= self.expires && !matches!(self.state, State::Closed | State::Reset) {
            return Err(Error::Expired);
        }
        self.last_time = now;
        if !matches!(self.state, State::TimeWait | State::Closed | State::Reset) {
            self.expires = now.saturating_add(IDLE_MS);
        }
        Ok(())
    }
    fn segment<'a>(&self, sequence: u32, flags: u8, data: &'a [u8]) -> Segment<'a> {
        Segment {
            source_port: self.local_port,
            destination_port: self.peer_port,
            sequence,
            acknowledgement: if flags & ACK != 0 { self.rcv_nxt } else { 0 },
            flags,
            window: WINDOW as u16,
            mss: None,
            data,
        }
    }
    fn ack<E>(
        &self,
        transmit: &mut impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        transmit(self.segment(self.snd_nxt, ACK, &[])).map_err(Error::Output)
    }
    fn queue<E>(
        &mut self,
        flags: u8,
        data: &[u8],
        now: u64,
        transmit: &mut impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        if self.pending.is_some() {
            return Err(Error::Busy);
        }
        if data.len() > WINDOW {
            return Err(Error::Window);
        }
        let mut p = Pending {
            sequence: self.snd_nxt,
            flags,
            bytes: [0; WINDOW],
            len: data.len(),
            attempts: 1,
            deadline: now.saturating_add(RTO_MS),
        };
        p.bytes[..data.len()].copy_from_slice(data);
        transmit(self.segment(p.sequence, p.flags, &p.bytes[..p.len])).map_err(Error::Output)?;
        self.snd_nxt = self.snd_nxt.wrapping_add(p.length());
        self.pending = Some(p);
        Ok(())
    }
    /// Переходы фиксируются только после принятия исходящего сегмента адаптером.
    pub fn connect<E>(
        &mut self,
        now: u64,
        mut transmit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        if self.state != State::Listen {
            return Err(Error::State);
        }
        let mut n = *self;
        n.advance(now)?;
        n.queue(SYN, &[], now, &mut transmit)?;
        n.state = State::SynSent;
        *self = n;
        Ok(())
    }
    pub fn send<E>(
        &mut self,
        data: &[u8],
        now: u64,
        mut transmit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        if !matches!(self.state, State::Established | State::CloseWait) {
            return Err(Error::State);
        }
        if data.len() > WINDOW || data.len() > usize::from(self.peer_mss) {
            return Err(Error::Length);
        }
        if data.is_empty() || data.len() > usize::from(self.peer_window) {
            return Err(Error::Window);
        }
        let mut n = *self;
        n.advance(now)?;
        n.queue(ACK | PSH, data, now, &mut transmit)?;
        *self = n;
        Ok(())
    }
    pub fn close<E>(
        &mut self,
        now: u64,
        mut transmit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        let target = match self.state {
            State::Established => State::FinWait1,
            State::CloseWait => State::LastAck,
            _ => return Err(Error::State),
        };
        // FIN consumes one sequence number; cannot send into closed peer window.
        if self.peer_window == 0 {
            return Err(Error::Window);
        }
        let mut n = *self;
        n.advance(now)?;
        n.queue(ACK | FIN, &[], now, &mut transmit)?;
        n.state = target;
        *self = n;
        Ok(())
    }
    pub fn abort<E>(
        &mut self,
        now: u64,
        mut transmit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<(), Error<E>> {
        if matches!(
            self.state,
            State::Listen | State::SynSent | State::Closed | State::Reset | State::TimeWait
        ) {
            return Err(Error::State);
        }
        let mut n = *self;
        n.advance(now)?;
        transmit(n.segment(n.snd_nxt, RST | ACK, &[])).map_err(Error::Output)?;
        n.pending = None;
        n.state = State::Reset;
        *self = n;
        Ok(())
    }
    fn time_wait(&mut self, now: u64) {
        self.state = State::TimeWait;
        self.expires = now.saturating_add(TIME_WAIT_MS);
    }
    fn accepted_ack(&mut self, ack: u32) -> bool {
        let delta = ack.wrapping_sub(self.snd_una);
        if delta > self.snd_nxt.wrapping_sub(self.snd_una) {
            return false;
        }
        if delta == 0 {
            return true;
        }
        self.snd_una = ack;
        if let Some(mut p) = self.pending {
            if delta == p.length() {
                self.pending = None;
            } else {
                // Частичный ACK возможен только для данных (SYN/FIN длиной один).
                let used = delta as usize;
                p.bytes.copy_within(used..p.len, 0);
                p.len -= used;
                p.sequence = ack;
                self.pending = Some(p);
            }
        }
        true
    }
    pub fn receive<'a, E>(
        &mut self,
        s: Segment<'a>,
        now: u64,
        mut transmit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<Event<'a>, Error<E>> {
        self.receive_inner(s, now, &mut transmit)
    }
    fn receive_inner<'a, E, F: FnMut(Segment<'_>) -> Result<(), E>>(
        &mut self,
        s: Segment<'a>,
        now: u64,
        transmit: &mut F,
    ) -> Result<Event<'a>, Error<E>> {
        if now < self.last_time {
            return Err(Error::Clock);
        }
        if now >= self.expires && !matches!(self.state, State::Closed | State::Reset) {
            let event = if self.state == State::TimeWait {
                Event::Closed
            } else {
                Event::Timeout
            };
            self.pending = None;
            self.state = State::Closed;
            self.last_time = now;
            return Ok(event);
        }
        if s.source_port != self.peer_port
            || s.destination_port != self.local_port
            || !s.valid_flags()
            || s.data.len() > WINDOW
        {
            return Ok(Event::Ignored);
        }
        let mut n = *self;
        let event = match n.state {
            State::Listen => {
                if s.flags != SYN {
                    return Ok(Event::Ignored);
                }
                n.rcv_nxt = s.sequence.wrapping_add(1);
                n.peer_window = s.window;
                n.peer_mss = s.mss.map_or(536, NonZeroU16::get);
                n.queue(SYN | ACK, &[], now, transmit)?;
                n.state = State::SynReceived;
                Event::Ack
            }
            State::SynSent => {
                if s.flags == (RST | ACK) && s.acknowledgement == n.snd_nxt {
                    n.pending = None;
                    n.state = State::Reset;
                    Event::Reset
                } else {
                    if s.flags != (SYN | ACK) || s.acknowledgement != n.snd_nxt {
                        return Ok(Event::Ignored);
                    }
                    n.accepted_ack(s.acknowledgement);
                    n.rcv_nxt = s.sequence.wrapping_add(1);
                    n.peer_window = s.window;
                    n.peer_mss = s.mss.map_or(536, NonZeroU16::get);
                    n.ack(transmit)?;
                    n.state = State::Established;
                    Event::Connected
                }
            }
            State::SynReceived => {
                if s.flags == SYN && s.sequence.wrapping_add(1) == n.rcv_nxt {
                    // Duplicate SYN does not create another connection or bypass retry budget.
                    return n.retransmit_duplicate(self, now, transmit);
                }
                if s.flags & RST != 0 && s.sequence == n.rcv_nxt {
                    n.pending = None;
                    n.state = State::Reset;
                    Event::Reset
                } else {
                    if s.flags & ACK == 0
                        || s.flags & (SYN | RST) != 0
                        || s.sequence != n.rcv_nxt
                        || s.acknowledgement != n.snd_nxt
                    {
                        return Ok(Event::Ignored);
                    }
                    n.accepted_ack(s.acknowledgement);
                    n.peer_window = s.window;
                    n.state = State::Established;
                    if s.sequence_len() != 0 {
                        let event = n.receive_inner(s, now, transmit)?;
                        *self = n;
                        return Ok(event);
                    }
                    Event::Connected
                }
            }
            State::Closed | State::Reset => return Ok(Event::Ignored),
            State::TimeWait => {
                // Повтор сегмента, завершившего peer stream, может содержать
                // уже принятые данные перед FIN. ACK охватывает весь sequence
                // span (data + FIN), не доставляя payload повторно.
                if (s.flags == (FIN | ACK) || s.flags == (FIN | ACK | PSH))
                    && s.sequence_len() <= WINDOW as u32
                    && s.sequence.wrapping_add(s.sequence_len()) == n.rcv_nxt
                    && s.acknowledgement == n.snd_nxt
                {
                    n.ack(transmit)?;
                    n.time_wait(now);
                    Event::Ack
                } else {
                    return Ok(Event::Ignored);
                }
            }
            _ => {
                if s.flags & RST != 0 {
                    // RFC5961-style exact sequence: out-of-window reset не закрывает соединение.
                    if s.sequence != n.rcv_nxt {
                        return Ok(Event::Ignored);
                    }
                    n.state = State::Reset;
                    n.pending = None;
                    Event::Reset
                } else {
                    // Repeated SYN/ACK after lost final handshake ACK: confirm current position.
                    if s.flags == (SYN | ACK)
                        && s.sequence.wrapping_add(1) == n.rcv_nxt
                        && s.acknowledgement == n.snd_una
                    {
                        n.ack(transmit)?;
                        return Ok(Event::Ack);
                    }
                    if s.flags & SYN != 0 || s.flags & ACK == 0 {
                        return Ok(Event::Ignored);
                    }
                    if s.sequence != n.rcv_nxt {
                        n.ack(transmit)?;
                        return Ok(Event::Ack);
                    }
                    if !n.accepted_ack(s.acknowledgement) {
                        n.ack(transmit)?;
                        return Ok(Event::Ack);
                    }
                    n.peer_window = s.window;
                    if n.pending.is_none() {
                        match n.state {
                            State::FinWait1 => n.state = State::FinWait2,
                            State::Closing => n.time_wait(now),
                            State::LastAck => n.state = State::Closed,
                            _ => {}
                        }
                    }
                    if s.sequence_len() != 0 {
                        if !matches!(
                            n.state,
                            State::Established | State::FinWait1 | State::FinWait2
                        ) || s.sequence_len() > WINDOW as u32
                        {
                            n.ack(transmit)?;
                            return Ok(Event::Ack);
                        }
                        n.rcv_nxt = n.rcv_nxt.wrapping_add(s.sequence_len());
                        if s.flags & FIN != 0 {
                            match n.state {
                                State::Established => n.state = State::CloseWait,
                                State::FinWait1 => n.state = State::Closing,
                                State::FinWait2 => n.time_wait(now),
                                _ => unreachable!(),
                            }
                            n.ack(transmit)?;
                            Event::PeerClosed(s.data)
                        } else {
                            n.ack(transmit)?;
                            Event::Data(s.data)
                        }
                    } else if n.state == State::Closed {
                        Event::Closed
                    } else {
                        Event::Ack
                    }
                }
            }
        };
        n.advance(now)?;
        *self = n;
        Ok(event)
    }
    fn retransmit_duplicate<E>(
        &mut self,
        original: &mut Self,
        now: u64,
        tx: &mut impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<Event<'static>, Error<E>> {
        let Some(mut p) = self.pending else {
            return Ok(Event::Ignored);
        };
        if p.attempts >= MAX_SENDS {
            return Ok(Event::Ignored);
        }
        tx(self.segment(p.sequence, p.flags, &p.bytes[..p.len])).map_err(Error::Output)?;
        p.attempts += 1;
        p.deadline = now.saturating_add(RTO_MS);
        self.pending = Some(p);
        self.last_time = now;
        *original = *self;
        Ok(Event::Ack)
    }
    /// Ограниченный повтор только одного неподтверждённого сегмента.
    /// При исчерпании бюджета закрываем локальный сеанс; новой передачи нет.
    pub fn tick<E>(
        &mut self,
        now: u64,
        mut transmit: impl FnMut(Segment<'_>) -> Result<(), E>,
    ) -> Result<Event<'static>, Error<E>> {
        if now < self.last_time {
            return Err(Error::Clock);
        }
        if matches!(self.state, State::Closed | State::Reset) {
            return Ok(Event::Ignored);
        }
        let mut n = *self;
        n.last_time = now;
        if now >= n.expires {
            let event = if n.state == State::TimeWait {
                Event::Closed
            } else {
                Event::Timeout
            };
            n.pending = None;
            n.state = State::Closed;
            *self = n;
            return Ok(event);
        }
        if let Some(mut p) = n.pending {
            if now >= p.deadline {
                if p.attempts >= MAX_SENDS {
                    n.pending = None;
                    n.state = State::Closed;
                    *self = n;
                    return Ok(Event::Timeout);
                }
                transmit(n.segment(p.sequence, p.flags, &p.bytes[..p.len]))
                    .map_err(Error::Output)?;
                p.attempts += 1;
                p.deadline = now.saturating_add(RTO_MS);
                n.pending = Some(p);
                *self = n;
                return Ok(Event::Ack);
            }
        }
        *self = n;
        Ok(Event::Ignored)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointError {
    Ethernet(EthernetError),
    Ipv4(Ipv4Error),
    Tcp(CodecError),
    Arp(ArpError),
    ArpPending(Resolution),
    Network(NetworkError),
    Binding,
}
pub struct Scratch {
    tcp: [u8; ipv4::MAX_PAYLOAD_LEN],
    ipv4: [u8; ipv4::MAX_PACKET_LEN],
    ethernet: [u8; ethernet::MAX_FRAME_LEN],
}
impl Scratch {
    pub const fn new() -> Self {
        Self {
            tcp: [0; ipv4::MAX_PAYLOAD_LEN],
            ipv4: [0; ipv4::MAX_PACKET_LEN],
            ethernet: [0; ethernet::MAX_FRAME_LEN],
        }
    }
}
impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

/// Одна заранее заданная локальная пара. Никаких внешних маршрутов или поиска портов.
pub struct Endpoint {
    local_ip: Ipv4Address,
    local_mac: MacAddress,
    local_port: NonZeroU16,
    peer_ip: Ipv4Address,
    peer_mac: MacAddress,
    peer_port: NonZeroU16,
}
impl Endpoint {
    pub fn new(
        local_ip: Ipv4Address,
        local_mac: MacAddress,
        local_port: NonZeroU16,
        peer_ip: Ipv4Address,
        peer_mac: MacAddress,
        peer_port: NonZeroU16,
    ) -> Result<Self, EndpointError> {
        if local_ip == peer_ip || local_mac == peer_mac {
            return Err(EndpointError::Binding);
        }
        Ok(Self {
            local_ip,
            local_mac,
            local_port,
            peer_ip,
            peer_mac,
            peer_port,
        })
    }
    pub fn receive<'a>(&self, input: &'a [u8]) -> Result<Option<Segment<'a>>, EndpointError> {
        let frame = Frame::parse(input).map_err(EndpointError::Ethernet)?;
        if frame.ether_type != ETHERTYPE_IPV4
            || frame.destination != self.local_mac.octets()
            || frame.source != self.peer_mac
        {
            return Ok(None);
        }
        let packet = ipv4::Packet::parse(frame.payload).map_err(EndpointError::Ipv4)?;
        if packet.header.source != self.peer_ip
            || packet.header.destination != self.local_ip
            || packet.header.protocol != PROTOCOL_TCP
        {
            return Ok(None);
        }
        let s = Segment::parse(self.peer_ip, self.local_ip, packet.payload)
            .map_err(EndpointError::Tcp)?;
        if s.source_port != self.peer_port || s.destination_port != self.local_port {
            return Ok(None);
        }
        Ok(Some(s))
    }
    pub fn send<D: NetworkDevice, const N: usize>(
        &self,
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<N>,
        segment: Segment<'_>,
        ip_id: u16,
        now: u64,
        scratch: &mut Scratch,
    ) -> Result<(), EndpointError> {
        if interface.info().mac_address() != self.local_mac
            || arp.local_mac() != self.local_mac
            || arp.local_ip() != self.local_ip
            || segment.source_port != self.local_port
            || segment.destination_port != self.peer_port
        {
            return Err(EndpointError::Binding);
        }
        let m = segment
            .write(self.local_ip, self.peer_ip, &mut scratch.tcp)
            .map_err(EndpointError::Tcp)?;
        match arp
            .resolve(interface, self.peer_ip, now, &mut scratch.ethernet)
            .map_err(EndpointError::Arp)?
        {
            Resolution::Resolved(mac) if mac == self.peer_mac => {}
            Resolution::Resolved(_) => return Err(EndpointError::Binding),
            other => return Err(EndpointError::ArpPending(other)),
        }
        let p = ipv4::write_packet(
            ipv4::Header {
                source: self.local_ip,
                destination: self.peer_ip,
                identification: ip_id,
                ttl: 64,
                protocol: PROTOCOL_TCP,
                traffic_class: 0,
                dont_fragment: true,
            },
            &scratch.tcp[..m],
            &mut scratch.ipv4,
        )
        .map_err(EndpointError::Ipv4)?;
        let f = ethernet::write_frame(
            self.peer_mac.octets(),
            self.local_mac,
            ETHERTYPE_IPV4,
            &scratch.ipv4[..p],
            &mut scratch.ethernet,
        )
        .map_err(EndpointError::Ethernet)?;
        interface
            .transmit(&scratch.ethernet[..f])
            .map_err(EndpointError::Network)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn port(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }
    fn ip(n: u8) -> Ipv4Address {
        Ipv4Address::new([192, 0, 2, n]).unwrap()
    }
    fn peer<'a>(seq: u32, ack: u32, flags: u8, data: &'a [u8]) -> Segment<'a> {
        Segment {
            source_port: port(9001),
            destination_port: port(9000),
            sequence: seq,
            acknowledgement: ack,
            flags,
            window: WINDOW as u16,
            mss: None,
            data,
        }
    }
    fn no_tx(_: Segment<'_>) -> Result<(), ()> {
        panic!("unexpected TX")
    }
    fn expect(
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) -> impl FnMut(Segment<'_>) -> Result<(), ()> + '_ {
        move |s| {
            assert_eq!(s.source_port, port(9000));
            assert_eq!(s.destination_port, port(9001));
            assert_eq!(
                (s.sequence, s.acknowledgement, s.flags, s.data),
                (seq, ack, flags, data)
            );
            Ok(())
        }
    }
    fn active() -> Connection {
        let mut c = Connection::listen(port(9000), port(9001), 100, 0);
        c.connect(0, expect(100, 0, SYN, &[])).unwrap();
        assert_eq!(
            c.receive(
                peer(200, 101, SYN | ACK, &[]),
                1,
                expect(101, 201, ACK, &[])
            ),
            Ok(Event::Connected)
        );
        c
    }
    #[test]
    fn codec_roundtrip_and_pseudoheader_checksum() {
        for (data, expected) in [
            (&b"abc"[..], 0x1b9e_u16),
            (&b"abcd"[..], 0x1b39),
            (&b""[..], 0xe003),
        ] {
            let mut out = [0xa5; 64];
            let s = peer(0x12345678, 0xabcdef01, ACK, data);
            let n = s.write(ip(2), ip(1), &mut out).unwrap();
            assert_eq!(Segment::parse(ip(2), ip(1), &out[..n]), Ok(s));
            assert_eq!(&out[12..16], &[0x50, ACK, 2, 0]);
            assert_eq!(&out[16..18], &expected.to_be_bytes());
            assert_eq!(
                Segment::parse(ip(2), ip(3), &out[..n]),
                Err(CodecError::Checksum)
            );
            assert!(out[n..].iter().all(|b| *b == 0xa5));
        }
    }
    #[test]
    fn codec_rejects_bad_options_flags_checksum_ports_bounds() {
        for n in 0..20 {
            assert_eq!(
                Segment::parse(ip(2), ip(1), &[0; 20][..n]),
                Err(CodecError::Truncated)
            );
        }
        let mut out = [0; 21];
        peer(1, 2, ACK, b"x").write(ip(2), ip(1), &mut out).unwrap();
        let mut bad = out;
        bad[12] = 0x60;
        assert_eq!(
            Segment::parse(ip(2), ip(1), &bad),
            Err(CodecError::Truncated)
        );
        bad = out;
        bad[12] = 0x51;
        assert_eq!(Segment::parse(ip(2), ip(1), &bad), Err(CodecError::Flags));
        bad = out;
        bad[0..2].fill(0);
        assert_eq!(Segment::parse(ip(2), ip(1), &bad), Err(CodecError::Port));
        bad = out;
        bad[20] ^= 1;
        assert_eq!(
            Segment::parse(ip(2), ip(1), &bad),
            Err(CodecError::Checksum)
        );
        let mut tiny = [0xa5; 19];
        assert_eq!(
            peer(1, 2, SYN | FIN, &[]).write(ip(2), ip(1), &mut tiny),
            Err(CodecError::Flags)
        );
        assert_eq!(
            peer(1, 2, ACK, &[]).write(ip(2), ip(1), &mut tiny),
            Err(CodecError::ShortBuffer { required: 20 })
        );
        assert_eq!(tiny, [0xa5; 19]);
        assert_eq!(
            peer(1, 2, ACK, &[0; 1461]).write(ip(2), ip(1), &mut tiny),
            Err(CodecError::TooLong)
        );
    }
    #[test]
    fn validates_options_and_honors_peer_mss() {
        let mut s = peer(200, 101, SYN | ACK, &[]);
        s.mss = Some(port(4));
        let mut buf = [0; 28];
        let n = s.write(ip(2), ip(1), &mut buf).unwrap();
        assert_eq!(n, 24);
        assert_eq!(Segment::parse(ip(2), ip(1), &buf[..n]), Ok(s));
        let mut bad = buf;
        bad[21] = 1;
        assert_eq!(
            Segment::parse(ip(2), ip(1), &bad[..n]),
            Err(CodecError::Options)
        );
        bad = buf;
        bad[22..24].fill(0);
        assert_eq!(
            Segment::parse(ip(2), ip(1), &bad[..n]),
            Err(CodecError::Options)
        );
        bad = buf;
        bad[12] = 0x70;
        bad[24..28].copy_from_slice(&[2, 4, 0, 4]);
        assert_eq!(Segment::parse(ip(2), ip(1), &bad), Err(CodecError::Options));
        let mut c = Connection::listen(port(9000), port(9001), 100, 0);
        c.connect(0, expect(100, 0, SYN, &[])).unwrap();
        c.receive(s, 1, expect(101, 201, ACK, &[])).unwrap();
        assert_eq!(c.send(b"12345", 2, no_tx), Err(Error::Length));
        c.send(b"1234", 2, expect(101, 201, ACK | PSH, b"1234"))
            .unwrap();
        assert_eq!(c.abort(3, |_| Err(7)), Err(Error::Output(7)));
        assert_eq!(c.state(), State::Established);
        c.abort(3, expect(105, 201, RST | ACK, &[])).unwrap();
        assert_eq!(c.state(), State::Reset);
        assert!(!c.has_pending());
    }

    #[test]
    fn passive_final_ack_may_carry_data_and_half_close() {
        let mut c = Connection::listen(port(9000), port(9001), 100, 0);
        c.receive(peer(200, 0, SYN, &[]), 1, expect(100, 201, SYN | ACK, &[]))
            .unwrap();
        assert_eq!(
            c.receive(
                peer(201, 101, ACK | PSH | FIN, b"x"),
                2,
                expect(101, 203, ACK, &[])
            ),
            Ok(Event::PeerClosed(b"x"))
        );
        assert_eq!(c.state(), State::CloseWait);
    }

    #[test]
    fn passive_handshake_duplicate_syn_and_exact_ack() {
        let mut c = Connection::listen(port(9000), port(9001), 100, 0);
        assert_eq!(
            c.receive(peer(200, 0, SYN, &[]), 1, expect(100, 201, SYN | ACK, &[])),
            Ok(Event::Ack)
        );
        assert_eq!(c.state(), State::SynReceived);
        assert_eq!(
            c.receive(peer(200, 0, SYN, &[]), 2, expect(100, 201, SYN | ACK, &[])),
            Ok(Event::Ack)
        );
        assert_eq!(
            c.receive(peer(201, 999, ACK, &[]), 3, no_tx),
            Ok(Event::Ignored)
        );
        assert_eq!(
            c.receive(peer(201, 101, ACK, &[]), 4, no_tx),
            Ok(Event::Connected)
        );
        assert!(!c.has_pending());
    }
    #[test]
    fn active_data_window_duplicate_out_of_order_partial_ack() {
        let mut c = active();
        c.send(b"hello", 2, expect(101, 201, ACK | PSH, b"hello"))
            .unwrap();
        assert_eq!(c.send(b"x", 3, no_tx), Err(Error::Busy));
        assert_eq!(
            c.receive(peer(201, 103, ACK, &[]), 4, no_tx),
            Ok(Event::Ack)
        );
        assert!(c.has_pending());
        assert_eq!(
            c.tick(1002, expect(103, 201, ACK | PSH, b"llo")),
            Ok(Event::Ack)
        );
        assert_eq!(
            c.receive(peer(201, 1000, ACK, b"x"), 1003, expect(106, 201, ACK, &[])),
            Ok(Event::Ack)
        );
        assert_eq!(
            c.receive(peer(202, 106, ACK, b"x"), 1004, expect(106, 201, ACK, &[])),
            Ok(Event::Ack)
        );
        assert_eq!(
            c.receive(
                peer(201, 106, ACK | PSH, b"world"),
                1005,
                expect(106, 206, ACK, &[])
            ),
            Ok(Event::Data(b"world"))
        );
        assert!(!c.has_pending());
        assert_eq!(
            c.receive(
                peer(201, 106, ACK | PSH, b"world"),
                1006,
                expect(106, 206, ACK, &[])
            ),
            Ok(Event::Ack)
        );
        assert_eq!(c.receive_next(), 206);
        let mut z = peer(206, 106, ACK, &[]);
        z.window = 0;
        assert_eq!(c.receive(z, 1007, no_tx), Ok(Event::Ack));
        assert_eq!(c.send(b"x", 1008, no_tx), Err(Error::Window));
    }
    #[test]
    fn wrapping_sequences_and_active_close_time_wait() {
        let mut c = Connection::listen(port(9000), port(9001), u32::MAX, 0);
        c.connect(0, expect(u32::MAX, 0, SYN, &[])).unwrap();
        c.receive(peer(u32::MAX, 0, SYN | ACK, &[]), 1, expect(0, 0, ACK, &[]))
            .unwrap();
        c.send(b"ab", 2, expect(0, 0, ACK | PSH, b"ab")).unwrap();
        c.receive(peer(0, 2, ACK | PSH, b"c"), 3, expect(2, 1, ACK, &[]))
            .unwrap();
        c.close(4, expect(2, 1, FIN | ACK, &[])).unwrap();
        assert_eq!(c.state(), State::FinWait1);
        c.receive(peer(1, 3, ACK, &[]), 5, no_tx).unwrap();
        assert_eq!(c.state(), State::FinWait2);
        assert_eq!(
            c.receive(peer(1, 3, FIN | ACK, &[]), 6, expect(3, 2, ACK, &[])),
            Ok(Event::PeerClosed(&[]))
        );
        assert_eq!(c.state(), State::TimeWait);
        c.receive(peer(1, 3, FIN | ACK, &[]), 8, expect(3, 2, ACK, &[]))
            .unwrap();
        assert_eq!(c.tick(60007, no_tx), Ok(Event::Ignored));
        assert_eq!(c.tick(60008, no_tx), Ok(Event::Closed));
        assert_eq!(c.state(), State::Closed);
    }
    #[test]
    fn time_wait_reacknowledges_original_payload_fin_without_redelivery() {
        let mut c = active();
        c.close(2, expect(101, 201, FIN | ACK, &[])).unwrap();
        let fin = peer(201, 102, FIN | ACK | PSH, b"tail");
        assert_eq!(
            c.receive(fin, 3, expect(102, 206, ACK, &[])),
            Ok(Event::PeerClosed(b"tail"))
        );
        assert_eq!(c.state(), State::TimeWait);
        assert_eq!(c.expires, 60003);
        // The peer did not receive our final ACK: an identical retransmission
        // must be acknowledged, even when FIN carries payload.
        assert_eq!(c.receive(fin, 4, |_| Err(7_u8)), Err(Error::Output(7)));
        assert_eq!(c.expires, 60003);
        assert_eq!(c.receive_next(), 206);
        assert_eq!(
            c.receive(peer(202, 102, FIN | ACK | PSH, b"tail"), 5, no_tx),
            Ok(Event::Ignored)
        );
        assert_eq!(c.expires, 60003);
        assert_eq!(
            c.receive(fin, 6, expect(102, 206, ACK, &[])),
            Ok(Event::Ack)
        );
        assert_eq!(c.receive_next(), 206);
        assert_eq!(c.expires, 60006);
        assert_eq!(c.tick(60005, no_tx), Ok(Event::Ignored));
        assert_eq!(c.tick(60006, no_tx), Ok(Event::Closed));
    }

    #[test]
    fn time_wait_payload_fin_sequence_span_wraps() {
        let mut c = Connection::listen(port(9000), port(9001), 100, 0);
        c.connect(0, expect(100, 0, SYN, &[])).unwrap();
        c.receive(
            peer(u32::MAX - 2, 101, SYN | ACK, &[]),
            1,
            expect(101, u32::MAX - 1, ACK, &[]),
        )
        .unwrap();
        c.close(2, expect(101, u32::MAX - 1, FIN | ACK, &[]))
            .unwrap();
        let fin = peer(u32::MAX - 1, 102, FIN | ACK, b"xy");
        assert_eq!(
            c.receive(fin, 3, expect(102, 1, ACK, &[])),
            Ok(Event::PeerClosed(b"xy"))
        );
        assert_eq!(c.receive(fin, 4, expect(102, 1, ACK, &[])), Ok(Event::Ack));
        assert_eq!(c.receive_next(), 1);
    }

    #[test]
    fn passive_close_and_reset_validation() {
        let mut c = active();
        assert_eq!(
            c.receive(peer(999, 0, RST, &[]), 2, no_tx),
            Ok(Event::Ignored)
        );
        assert_eq!(c.state(), State::Established);
        assert_eq!(
            c.receive(
                peer(201, 101, FIN | ACK, &[]),
                3,
                expect(101, 202, ACK, &[])
            ),
            Ok(Event::PeerClosed(&[]))
        );
        assert_eq!(c.state(), State::CloseWait);
        c.close(4, expect(101, 202, FIN | ACK, &[])).unwrap();
        assert_eq!(c.state(), State::LastAck);
        assert_eq!(
            c.receive(peer(202, 102, ACK, &[]), 5, no_tx),
            Ok(Event::Closed)
        );
        assert_eq!(c.state(), State::Closed);
        let mut c = active();
        assert_eq!(
            c.receive(peer(201, 0, RST, &[]), 2, no_tx),
            Ok(Event::Reset)
        );
        assert_eq!(c.state(), State::Reset);
    }
    #[test]
    fn simultaneous_close_and_expiration_do_not_revive_session() {
        let mut c = active();
        c.close(2, expect(101, 201, FIN | ACK, &[])).unwrap();
        assert_eq!(
            c.receive(
                peer(201, 101, FIN | ACK, &[]),
                3,
                expect(102, 202, ACK, &[])
            ),
            Ok(Event::PeerClosed(&[]))
        );
        assert_eq!(c.state(), State::Closing);
        c.receive(peer(202, 102, ACK, &[]), 4, no_tx).unwrap();
        assert_eq!(c.state(), State::TimeWait);
        assert_eq!(
            c.receive(peer(201, 102, FIN | ACK, &[]), 60004, no_tx),
            Ok(Event::Closed)
        );
        assert_eq!(c.state(), State::Closed);
        let mut c = active();
        assert_eq!(c.send(b"x", 120001, no_tx), Err(Error::Expired));
        assert_eq!(
            c.receive(peer(201, 101, ACK, b"x"), 120001, no_tx),
            Ok(Event::Timeout)
        );
        assert_eq!(c.state(), State::Closed);
    }

    #[test]
    fn endpoint_exact_peer_port_ipv4_and_checksum() {
        let mac = |v| MacAddress::new([2, 0, 0, 0, 0, v]).unwrap();
        let endpoint = Endpoint::new(ip(1), mac(1), port(9000), ip(2), mac(2), port(9001)).unwrap();
        let mut message = [0; 1480];
        let m = peer(200, 101, ACK, b"abc")
            .write(ip(2), ip(1), &mut message)
            .unwrap();
        let mut packet = [0; 1500];
        let p = ipv4::write_packet(
            ipv4::Header {
                source: ip(2),
                destination: ip(1),
                identification: 1,
                ttl: 64,
                protocol: PROTOCOL_TCP,
                traffic_class: 0,
                dont_fragment: true,
            },
            &message[..m],
            &mut packet,
        )
        .unwrap();
        let mut frame = [0; 1514];
        let f = ethernet::write_frame(
            mac(1).octets(),
            mac(2),
            ETHERTYPE_IPV4,
            &packet[..p],
            &mut frame,
        )
        .unwrap();
        assert_eq!(
            endpoint.receive(&frame[..f]),
            Ok(Some(peer(200, 101, ACK, b"abc")))
        );
        let other = Endpoint::new(ip(1), mac(1), port(9002), ip(2), mac(2), port(9001)).unwrap();
        assert_eq!(other.receive(&frame[..f]), Ok(None));
        let other = Endpoint::new(ip(1), mac(1), port(9000), ip(2), mac(3), port(9001)).unwrap();
        assert_eq!(other.receive(&frame[..f]), Ok(None));
        frame[54] ^= 1;
        assert_eq!(
            endpoint.receive(&frame[..f]),
            Err(EndpointError::Tcp(CodecError::Checksum))
        );
        frame[20] = 0x20;
        assert_eq!(
            endpoint.receive(&frame[..f]),
            Err(EndpointError::Ipv4(Ipv4Error::Fragmented))
        );
    }

    #[test]
    fn output_busy_is_transactional_and_retry_budget_bounded() {
        let mut c = Connection::listen(port(9000), port(9001), 100, 0);
        assert_eq!(c.connect(0, |_| Err(7)), Err(Error::Output(7)));
        assert_eq!(c.state(), State::Listen);
        c.connect(0, expect(100, 0, SYN, &[])).unwrap();
        assert_eq!(c.tick(999, no_tx), Ok(Event::Ignored));
        assert_eq!(c.tick(1000, |_| Err(7)), Err(Error::Output(7)));
        c.tick(1000, expect(100, 0, SYN, &[])).unwrap();
        c.tick(2000, expect(100, 0, SYN, &[])).unwrap();
        assert_eq!(c.tick(3000, no_tx), Ok(Event::Timeout));
        assert_eq!(c.state(), State::Closed);
        let mut c = active();
        assert_eq!(
            c.receive(peer(201, 101, ACK, b"x"), 2, |_| Err(7)),
            Err(Error::Output(7))
        );
        assert_eq!(c.receive_next(), 201);
        assert_eq!(
            c.receive(peer(201, 101, ACK, b"x"), 2, expect(101, 202, ACK, &[])),
            Ok(Event::Data(b"x"))
        );
        assert_eq!(c.tick(1, no_tx), Err(Error::Clock));
    }
}
