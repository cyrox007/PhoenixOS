//! Ограниченная системная таблица локальных сокетов над существующими UDP/TCP.
//! Не POSIX: одна заданная on-link пара, явные порты, nonblocking,
//! single-use listener, abortive close; никакого маршрута/loopback/heap.
use crate::{
    MacAddress, NetworkDevice, NetworkError, NetworkInterface,
    arp::{Ipv4Address, Resolver},
    ethernet, ipv4, tcp, udp,
};
use core::num::NonZeroU16;

pub const CAPACITY: usize = 4;
pub const MAX_PER_OWNER: usize = 2;
pub const BUFFER_LEN: usize = 512;
pub type Owner = u64;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handle {
    pub slot: u32,
    pub generation: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Datagram,
    Stream,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    BadHandle,
    AccessDenied,
    Capacity,
    PortInUse,
    State,
    Address,
    Length,
    NotReady,
    Transport,
    Reset,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Created,
    Bound,
    Connecting,
    Listening,
    Connected,
}
#[derive(Clone, Copy)]
struct Entry {
    owner: Owner,
    kind: Kind,
    status: Status,
    local: Option<NonZeroU16>,
    peer: Option<NonZeroU16>,
    connection: Option<tcp::Connection>,
    rx: [u8; BUFFER_LEN],
    rx_len: Option<usize>,
    eof: bool,
}
impl Entry {
    fn new(owner: Owner, kind: Kind) -> Self {
        Self {
            owner,
            kind,
            status: Status::Created,
            local: None,
            peer: None,
            connection: None,
            rx: [0; BUFFER_LEN],
            rx_len: None,
            eof: false,
        }
    }
}
#[derive(Clone, Copy)]
struct Slot {
    generation: u32,
    entry: Option<Entry>,
}
impl Slot {
    const EMPTY: Self = Self {
        generation: 1,
        entry: None,
    };
}

struct Deferred {
    bytes: [u8; ethernet::MAX_FRAME_LEN],
    len: usize,
    handle: Handle,
}
pub struct Service<D: NetworkDevice> {
    interface: NetworkInterface<D>,
    arp: Resolver<2>,
    peer_ip: Ipv4Address,
    peer_mac: MacAddress,
    slots: [Slot; CAPACITY],
    isn: u32,
    ip_id: u16,
    deferred: Option<Deferred>,
}
impl<D: NetworkDevice> Service<D> {
    pub fn new(
        interface: NetworkInterface<D>,
        arp: Resolver<2>,
        peer_ip: Ipv4Address,
        peer_mac: MacAddress,
        isn_seed: u32,
        ip_id: u16,
    ) -> Result<Self, (Error, NetworkInterface<D>, Resolver<2>)> {
        if arp.local_mac() != interface.info().mac_address()
            || arp.local_ip() == peer_ip
            || arp.local_mac() == peer_mac
        {
            return Err((Error::Address, interface, arp));
        }
        Ok(Self {
            interface,
            arp,
            peer_ip,
            peer_mac,
            slots: [Slot::EMPTY; CAPACITY],
            isn: isn_seed,
            ip_id,
            deferred: None,
        })
    }
    pub const fn peer_ip(&self) -> Ipv4Address {
        self.peer_ip
    }
    pub fn count(&self) -> usize {
        self.slots.iter().filter(|s| s.entry.is_some()).count()
    }
    pub fn into_device(self) -> Result<D, Self> {
        if self.count() != 0 {
            return Err(self);
        }
        Ok(self.interface.into_device())
    }
    fn index(&self, owner: Owner, h: Handle) -> Result<usize, Error> {
        let i = h.slot as usize;
        let s = self.slots.get(i).ok_or(Error::BadHandle)?;
        if s.generation != h.generation {
            return Err(Error::BadHandle);
        }
        let e = s.entry.as_ref().ok_or(Error::BadHandle)?;
        if e.owner != owner {
            return Err(Error::AccessDenied);
        }
        Ok(i)
    }
    fn handle(&self, i: usize) -> Handle {
        Handle {
            slot: i as u32,
            generation: self.slots[i].generation,
        }
    }
    pub fn create(&mut self, owner: Owner, kind: Kind) -> Result<Handle, Error> {
        if self
            .slots
            .iter()
            .filter(|s| s.entry.is_some_and(|e| e.owner == owner))
            .count()
            >= MAX_PER_OWNER
        {
            return Err(Error::Capacity);
        }
        let i = self
            .slots
            .iter()
            .position(|s| s.entry.is_none() && s.generation != u32::MAX)
            .ok_or(Error::Capacity)?;
        self.slots[i].entry = Some(Entry::new(owner, kind));
        Ok(self.handle(i))
    }
    pub fn bind(&mut self, owner: Owner, h: Handle, port: NonZeroU16) -> Result<(), Error> {
        let i = self.index(owner, h)?;
        let e = self.slots[i].entry.unwrap();
        if e.status != Status::Created {
            return Err(Error::State);
        }
        if self
            .slots
            .iter()
            .filter_map(|s| s.entry.as_ref())
            .any(|other| other.kind == e.kind && other.local == Some(port))
        {
            return Err(Error::PortInUse);
        }
        let e = self.slots[i].entry.as_mut().unwrap();
        e.local = Some(port);
        e.status = Status::Bound;
        Ok(())
    }
    fn new_isn(&mut self) -> Result<u32, Error> {
        let current = self.isn;
        self.isn = self.isn.checked_add(0x10000).ok_or(Error::Capacity)?;
        Ok(current)
    }
    fn tcp_endpoint(&self, e: &Entry) -> Result<tcp::Endpoint, Error> {
        tcp::Endpoint::new(
            self.arp.local_ip(),
            self.arp.local_mac(),
            e.local.ok_or(Error::State)?,
            self.peer_ip,
            self.peer_mac,
            e.peer.ok_or(Error::State)?,
        )
        .map_err(|_| Error::Address)
    }
    fn tx_tcp(
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<2>,
        ep: &tcp::Endpoint,
        id: &mut u16,
        now: u64,
        s: tcp::Segment<'_>,
    ) -> Result<(), tcp::EndpointError> {
        let mut scratch = tcp::Scratch::new();
        ep.send(interface, arp, s, *id, now, &mut scratch)?;
        *id = id.wrapping_add(1);
        Ok(())
    }
    fn tcp_error(e: tcp::Error<tcp::EndpointError>) -> Error {
        match e {
            tcp::Error::Busy
            | tcp::Error::Window
            | tcp::Error::Output(tcp::EndpointError::ArpPending(_))
            | tcp::Error::Output(tcp::EndpointError::Network(NetworkError::WouldBlock)) => {
                Error::NotReady
            }
            tcp::Error::State => Error::State,
            tcp::Error::Length => Error::Length,
            tcp::Error::Clock | tcp::Error::Expired => Error::Reset,
            _ => Error::Transport,
        }
    }
    pub fn connect(
        &mut self,
        owner: Owner,
        h: Handle,
        peer: Ipv4Address,
        port: NonZeroU16,
        now: u64,
    ) -> Result<(), Error> {
        let i = self.index(owner, h)?;
        if peer != self.peer_ip {
            return Err(Error::Address);
        }
        let mut e = self.slots[i].entry.unwrap();
        if matches!(e.status, Status::Connecting | Status::Connected) {
            if e.peer != Some(port) {
                return Err(Error::State);
            }
            self.pump(now)?;
            e = self.slots[i].entry.unwrap();
            if e.status == Status::Connected
                && e.connection.is_none_or(|c| {
                    matches!(c.state(), tcp::State::Established | tcp::State::CloseWait)
                })
            {
                return Ok(());
            }
            if e.connection
                .is_some_and(|c| matches!(c.state(), tcp::State::Closed | tcp::State::Reset))
            {
                return Err(Error::Reset);
            }
            return Err(Error::NotReady);
        }
        if e.status != Status::Bound {
            return Err(Error::State);
        }
        e.peer = Some(port);
        if e.kind == Kind::Datagram {
            e.status = Status::Connected;
            self.slots[i].entry = Some(e);
            return Ok(());
        }
        self.pump(now)?;
        let ep = self.tcp_endpoint(&e)?;
        let next_isn = self.isn.checked_add(0x10000).ok_or(Error::Capacity)?;
        let mut c = tcp::Connection::listen(e.local.unwrap(), port, self.isn, now);
        c.connect(now, |s| {
            Self::tx_tcp(
                &mut self.interface,
                &mut self.arp,
                &ep,
                &mut self.ip_id,
                now,
                s,
            )
        })
        .map_err(Self::tcp_error)?;
        self.isn = next_isn;
        e.connection = Some(c);
        e.status = Status::Connecting;
        self.slots[i].entry = Some(e);
        Err(Error::NotReady)
    }
    /// Только stream, заранее известны on-link peer и его порт; accept одноразовый.
    pub fn listen(
        &mut self,
        owner: Owner,
        h: Handle,
        peer: Ipv4Address,
        port: NonZeroU16,
        now: u64,
    ) -> Result<(), Error> {
        let i = self.index(owner, h)?;
        if peer != self.peer_ip {
            return Err(Error::Address);
        }
        let mut e = self.slots[i].entry.unwrap();
        if e.kind != Kind::Stream || e.status != Status::Bound {
            return Err(Error::State);
        }
        e.peer = Some(port);
        e.connection = Some(tcp::Connection::listen(
            e.local.unwrap(),
            port,
            self.new_isn()?,
            now,
        ));
        e.status = Status::Listening;
        self.slots[i].entry = Some(e);
        Ok(())
    }
    /// Новый generation того же слота, listener становится недействительным.
    pub fn accept(&mut self, owner: Owner, h: Handle, now: u64) -> Result<Handle, Error> {
        let i = self.index(owner, h)?;
        if self.slots[i].entry.unwrap().status != Status::Listening {
            return Err(Error::State);
        }
        if self.slots[i].generation == u32::MAX - 1 {
            return Err(Error::Capacity);
        }
        self.pump(now)?;
        let e = self.slots[i].entry.as_mut().unwrap();
        match e.connection.as_ref().map(tcp::Connection::state) {
            Some(tcp::State::Established | tcp::State::CloseWait) => {
                e.status = Status::Connected;
                self.slots[i].generation += 1;
                Ok(self.handle(i))
            }
            Some(tcp::State::Closed | tcp::State::Reset) => Err(Error::Reset),
            _ => Err(Error::NotReady),
        }
    }
    /// Одна неделимая UDP датаграмма или единичный TCP write (до 512 B).
    pub fn send(&mut self, owner: Owner, h: Handle, data: &[u8], now: u64) -> Result<usize, Error> {
        let i = self.index(owner, h)?;
        if data.len() > BUFFER_LEN {
            return Err(Error::Length);
        }
        if self.slots[i].entry.unwrap().status != Status::Connected {
            return Err(Error::State);
        }
        self.pump(now)?;
        let mut e = self.slots[i].entry.unwrap();
        if e.kind == Kind::Datagram {
            let ep =
                udp::Endpoint::new(self.arp.local_ip(), self.arp.local_mac(), e.local.unwrap())
                    .with_pinned_peer(self.peer_mac);
            let mut scratch = udp::Scratch::new();
            match ep.send(
                &mut self.interface,
                &mut self.arp,
                udp::Request {
                    peer: self.peer_ip,
                    destination_port: e.peer.unwrap(),
                    ip_id: self.ip_id,
                    data,
                },
                now,
                &mut scratch,
            ) {
                Ok(udp::SendOutcome::Sent) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    Ok(data.len())
                }
                Ok(udp::SendOutcome::Arp(_))
                | Err(udp::EndpointError::Network(NetworkError::WouldBlock)) => {
                    Err(Error::NotReady)
                }
                _ => Err(Error::Transport),
            }
        } else {
            let ep = self.tcp_endpoint(&e)?;
            let c = e.connection.as_mut().ok_or(Error::State)?;
            if matches!(c.state(), tcp::State::Closed | tcp::State::Reset) {
                return Err(Error::Reset);
            }
            c.send(data, now, |s| {
                Self::tx_tcp(
                    &mut self.interface,
                    &mut self.arp,
                    &ep,
                    &mut self.ip_id,
                    now,
                    s,
                )
            })
            .map_err(Self::tcp_error)?;
            self.slots[i].entry = Some(e);
            Ok(data.len())
        }
    }
    /// Не удаляет данные: syscall завершает copy-out и вызывает consume отдельно.
    /// UDP short buffer не обрезает сообщение. TCP читает доступный префикс.
    pub fn peek(
        &mut self,
        owner: Owner,
        h: Handle,
        out: &mut [u8],
        now: u64,
    ) -> Result<usize, Error> {
        let i = self.index(owner, h)?;
        if out.len() > BUFFER_LEN {
            return Err(Error::Length);
        }
        if self.slots[i].entry.unwrap().status != Status::Connected {
            return Err(Error::State);
        }
        self.pump(now)?;
        let e = self.slots[i].entry.as_ref().unwrap();
        let Some(n) = e.rx_len else {
            if e.eof {
                return Ok(0);
            }
            if e.connection
                .is_some_and(|c| matches!(c.state(), tcp::State::Reset | tcp::State::Closed))
            {
                return Err(Error::Reset);
            }
            return Err(Error::NotReady);
        };
        if e.kind == Kind::Datagram && out.len() < n {
            return Err(Error::Length);
        }
        let n = n.min(out.len());
        out[..n].copy_from_slice(&e.rx[..n]);
        Ok(n)
    }
    pub fn consume(&mut self, owner: Owner, h: Handle, n: usize) -> Result<(), Error> {
        let i = self.index(owner, h)?;
        let e = self.slots[i].entry.as_mut().unwrap();
        let Some(total) = e.rx_len else {
            return if n == 0 && e.eof {
                Ok(())
            } else {
                Err(Error::State)
            };
        };
        if n > total || e.kind == Kind::Datagram && n != total {
            return Err(Error::Length);
        }
        e.rx.copy_within(n..total, 0);
        e.rx[total - n..total].fill(0);
        e.rx_len = if n == total { None } else { Some(total - n) };
        Ok(())
    }
    fn clear_deferred(&mut self, i: usize) {
        if self
            .deferred
            .as_ref()
            .is_some_and(|d| d.handle.slot as usize == i)
        {
            self.deferred = None;
        }
    }
    fn release(&mut self, i: usize, now: u64) {
        if let Some(mut e) = self.slots[i].entry.take() {
            if let (Ok(ep), Some(c)) = (self.tcp_endpoint(&e), e.connection.as_mut()) {
                // Abortive close: best effort RST; освобождение локальных ресурсов
                // не зависит от устройства, peer или очереди TX.
                let _ = c.abort(now, |s| {
                    Self::tx_tcp(
                        &mut self.interface,
                        &mut self.arp,
                        &ep,
                        &mut self.ip_id,
                        now,
                        s,
                    )
                });
            }
            self.clear_deferred(i);
            self.slots[i].generation = self.slots[i].generation.saturating_add(1);
        }
    }
    pub fn close(&mut self, owner: Owner, h: Handle, now: u64) -> Result<(), Error> {
        let i = self.index(owner, h)?;
        let mut e = self.slots[i].entry.unwrap();
        if let (Ok(ep), Some(c)) = (self.tcp_endpoint(&e), e.connection.as_mut()) {
            if let Err(error) = c.abort(now, |s| {
                Self::tx_tcp(
                    &mut self.interface,
                    &mut self.arp,
                    &ep,
                    &mut self.ip_id,
                    now,
                    s,
                )
            }) {
                // Explicit close retries transient TX backpressure; owner exit
                // calls independent bounded cleanup and never waits on the peer.
                if Self::tcp_error(error) == Error::NotReady {
                    return Err(Error::NotReady);
                }
            }
        }
        self.slots[i].entry = None;
        self.clear_deferred(i);
        self.slots[i].generation = self.slots[i].generation.saturating_add(1);
        Ok(())
    }
    pub fn cleanup(&mut self, owner: Owner, now: u64) -> usize {
        let mut n = 0;
        for i in 0..CAPACITY {
            if self.slots[i].entry.is_some_and(|e| e.owner == owner) {
                self.release(i, now);
                n += 1;
            }
        }
        n
    }
    /// Одно RX и не более одного tick на каждый активный TCP slot.
    /// Отрицательные пакеты не изменяют состояние; RX TCP без места не ACK.
    pub fn pump(&mut self, now: u64) -> Result<(), Error> {
        if self.pump_rx(now)? {
            self.pump_ticks(now)?;
        }
        Ok(())
    }

    /// False only when a TCP output WouldBlock defers RX; skip ticks just as
    /// before so no extra transmissions compete with that deferred packet.
    fn pump_rx(&mut self, now: u64) -> Result<bool, Error> {
        let mut input = [0; ethernet::MAX_FRAME_LEN];
        let length = if let Some(d) = self.deferred.take() {
            let i = d.handle.slot as usize;
            if self
                .slots
                .get(i)
                .is_some_and(|s| s.generation == d.handle.generation && s.entry.is_some())
            {
                input = d.bytes;
                Some(d.len)
            } else {
                None
            }
        } else {
            self.interface
                .poll_receive(&mut input)
                .map_err(|_| Error::Transport)?
        };
        let Some(n) = length else { return Ok(true) };
        let Ok(frame) = ethernet::Frame::parse(&input[..n]) else {
            return Ok(true);
        };
        if frame.ether_type == ethernet::ETHERTYPE_ARP {
            let mut scratch = [0; 60];
            let _ = self
                .arp
                .handle_frame(&mut self.interface, &input[..n], now, &mut scratch);
            return Ok(true);
        }
        if frame.ether_type != ethernet::ETHERTYPE_IPV4
            || frame.source != self.peer_mac
            || frame.destination != self.arp.local_mac().octets()
        {
            return Ok(true);
        }
        let Ok(packet) = ipv4::Packet::parse(frame.payload) else {
            return Ok(true);
        };
        if packet.header.source != self.peer_ip || packet.header.destination != self.arp.local_ip()
        {
            return Ok(true);
        }
        match packet.header.protocol {
            ipv4::PROTOCOL_UDP => {
                self.receive_udp(packet.payload);
                Ok(true)
            }
            ipv4::PROTOCOL_TCP => self.receive_tcp(input, n, now),
            _ => Ok(true),
        }
    }

    fn receive_udp(&mut self, payload: &[u8]) {
        let Ok(d) = udp::Datagram::parse(self.peer_ip, self.arp.local_ip(), payload) else {
            return;
        };
        for i in 0..CAPACITY {
            let Some(mut e) = self.slots[i].entry else {
                continue;
            };
            if e.kind != Kind::Datagram
                || !matches!(
                    e.status,
                    Status::Connecting | Status::Listening | Status::Connected
                )
                || Some(d.destination_port) != e.local
                || NonZeroU16::new(d.source_port) != e.peer
            {
                continue;
            }
            if e.rx_len.is_none() && d.data.len() <= BUFFER_LEN {
                e.rx[..d.data.len()].copy_from_slice(d.data);
                e.rx_len = Some(d.data.len());
                self.slots[i].entry = Some(e);
            }
            return;
        }
    }

    fn receive_tcp(
        &mut self,
        input: [u8; ethernet::MAX_FRAME_LEN],
        n: usize,
        now: u64,
    ) -> Result<bool, Error> {
        for i in 0..CAPACITY {
            let Some(mut e) = self.slots[i].entry else {
                continue;
            };
            if e.kind != Kind::Stream
                || !matches!(
                    e.status,
                    Status::Connecting | Status::Listening | Status::Connected
                )
            {
                continue;
            }
            let ep = self.tcp_endpoint(&e)?;
            let Ok(Some(s)) = ep.receive(&input[..n]) else {
                continue;
            };
            if !s.data.is_empty() && e.rx_len.is_some() {
                return Ok(true);
            }
            let mut c = e.connection.unwrap();
            let result = c.receive(s, now, |seg| {
                Self::tx_tcp(
                    &mut self.interface,
                    &mut self.arp,
                    &ep,
                    &mut self.ip_id,
                    now,
                    seg,
                )
            });
            match result {
                Ok(event) => {
                    match event {
                        tcp::Event::Connected => {
                            if e.status == Status::Connecting {
                                e.status = Status::Connected;
                            }
                        }
                        tcp::Event::Data(data) | tcp::Event::PeerClosed(data) => {
                            if !data.is_empty() {
                                e.rx[..data.len()].copy_from_slice(data);
                                e.rx_len = Some(data.len());
                            }
                            if matches!(event, tcp::Event::PeerClosed(_)) {
                                e.eof = true;
                            }
                            if e.status == Status::Connecting {
                                e.status = Status::Connected;
                            }
                        }
                        tcp::Event::Reset | tcp::Event::Timeout => {
                            e.rx.fill(0);
                            e.rx_len = None;
                            e.eof = false;
                        }
                        _ => {}
                    }
                    e.connection = Some(c);
                    self.slots[i].entry = Some(e);
                }
                Err(tcp::Error::Output(tcp::EndpointError::Network(NetworkError::WouldBlock))) => {
                    self.deferred = Some(Deferred {
                        bytes: input,
                        len: n,
                        handle: self.handle(i),
                    });
                    return Ok(false);
                }
                Err(_) => {}
            }
            return Ok(true);
        }
        Ok(true)
    }

    fn pump_ticks(&mut self, now: u64) -> Result<(), Error> {
        for i in 0..CAPACITY {
            let Some(mut e) = self.slots[i].entry else {
                continue;
            };
            let Some(mut c) = e.connection else { continue };
            let ep = self.tcp_endpoint(&e)?;
            if let Ok(event) = c.tick(now, |seg| {
                Self::tx_tcp(
                    &mut self.interface,
                    &mut self.arp,
                    &ep,
                    &mut self.ip_id,
                    now,
                    seg,
                )
            }) {
                if matches!(event, tcp::Event::Timeout | tcp::Event::Reset) {
                    e.rx.fill(0);
                    e.rx_len = None;
                    e.eof = false;
                }
                e.connection = Some(c);
                self.slots[i].entry = Some(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        LinkState, NetworkDeviceInfo,
        arp::{Packet, ReceiveOutcome},
    };
    fn port(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }
    fn ip(n: u8) -> Ipv4Address {
        Ipv4Address::new([192, 0, 2, n]).unwrap()
    }
    fn mac(n: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    struct Device {
        rx: Option<([u8; 1514], usize)>,
        tx: [u8; 1514],
        tx_len: usize,
        tx_count: usize,
        busy: bool,
    }
    impl Device {
        fn new() -> Self {
            Self {
                rx: None,
                tx: [0; 1514],
                tx_len: 0,
                tx_count: 0,
                busy: false,
            }
        }
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(mac(1), 1514).unwrap()
        }
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn transmit(&mut self, frame: &[u8]) -> Result<(), NetworkError> {
            if self.busy {
                return Err(NetworkError::WouldBlock);
            }
            self.tx[..frame.len()].copy_from_slice(frame);
            self.tx_len = frame.len();
            self.tx_count += 1;
            Ok(())
        }
        fn poll_receive(&mut self, buffer: &mut [u8]) -> Result<Option<usize>, NetworkError> {
            if let Some((frame, n)) = self.rx.take() {
                buffer[..n].copy_from_slice(&frame[..n]);
                Ok(Some(n))
            } else {
                Ok(None)
            }
        }
    }
    fn service() -> Service<Device> {
        service_with_cached_mac(mac(2))
    }
    fn service_with_cached_mac(cached_mac: MacAddress) -> Service<Device> {
        let mut iface = NetworkInterface::new(Device::new());
        let mut arp = Resolver::<2>::new(ip(1), mac(1));
        let mut work = [0; 60];
        assert_eq!(
            arp.resolve(&mut iface, ip(2), 0, &mut work),
            Ok(crate::arp::Resolution::RequestSent)
        );
        let mut reply = [0; 60];
        Packet::reply(cached_mac, ip(2), mac(1), ip(1))
            .write_frame(&mut reply)
            .unwrap();
        assert_eq!(
            arp.handle_frame(&mut iface, &reply, 1, &mut work),
            Ok(ReceiveOutcome::Resolved {
                ip: ip(2),
                mac: cached_mac
            })
        );
        match Service::new(iface, arp, ip(2), mac(2), 1000, 0x2601) {
            Ok(s) => s,
            Err(_) => panic!("binding"),
        }
    }
    fn wire(protocol: u8, message: &[u8]) -> ([u8; 1514], usize) {
        let mut p = [0; 1500];
        let n = ipv4::write_packet(
            ipv4::Header {
                source: ip(2),
                destination: ip(1),
                identification: 1,
                ttl: 64,
                protocol,
                traffic_class: 0,
                dont_fragment: true,
            },
            message,
            &mut p,
        )
        .unwrap();
        let mut f = [0; 1514];
        let len = ethernet::write_frame(
            mac(1).octets(),
            mac(2),
            ethernet::ETHERTYPE_IPV4,
            &p[..n],
            &mut f,
        )
        .unwrap();
        (f, len)
    }
    fn udp_wire(source: u16, dest: u16, data: &[u8]) -> ([u8; 1514], usize) {
        let mut m = [0; 1480];
        let n = udp::Datagram {
            source_port: source,
            destination_port: port(dest),
            data,
        }
        .write(ip(2), ip(1), &mut m)
        .unwrap();
        wire(ipv4::PROTOCOL_UDP, &m[..n])
    }
    fn tcp_wire(
        source: u16,
        dest: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        data: &[u8],
    ) -> ([u8; 1514], usize) {
        let mut m = [0; 1480];
        let n = tcp::Segment {
            source_port: port(source),
            destination_port: port(dest),
            sequence: seq,
            acknowledgement: ack,
            flags,
            window: 512,
            mss: None,
            data,
        }
        .write(ip(2), ip(1), &mut m)
        .unwrap();
        wire(ipv4::PROTOCOL_TCP, &m[..n])
    }
    fn inject(s: &mut Service<Device>, frame: ([u8; 1514], usize)) {
        let mut dev = core::mem::replace(&mut s.interface, NetworkInterface::new(Device::new()))
            .into_device();
        assert!(dev.rx.is_none());
        dev.rx = Some(frame);
        s.interface = NetworkInterface::new(dev);
    }
    fn transmitted(s: &mut Service<Device>) -> ([u8; 1514], usize) {
        let dev = core::mem::replace(&mut s.interface, NetworkInterface::new(Device::new()))
            .into_device();
        let result = (dev.tx, dev.tx_len);
        s.interface = NetworkInterface::new(dev);
        result
    }
    #[test]
    fn udp_rejects_resolved_unpinned_peer_before_payload_tx() {
        let mut s = service_with_cached_mac(mac(3));
        let h = s.create(1, Kind::Datagram).unwrap();
        s.bind(1, h, port(9200)).unwrap();
        s.connect(1, h, ip(2), port(9201), 2).unwrap();
        let before = transmitted(&mut s);
        let id = s.ip_id;
        assert_eq!(s.send(1, h, b"private", 2), Err(Error::Transport));
        assert_eq!(s.send(1, h, b"private", 2), Err(Error::Transport));
        assert_eq!(transmitted(&mut s), before);
        assert_eq!(s.ip_id, id);
    }
    #[test]
    fn tcp_oversize_negotiated_mss_is_permanent_length_error() {
        let mut s = service();
        let h = s.create(1, Kind::Stream).unwrap();
        s.bind(1, h, port(9300)).unwrap();
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Err(Error::NotReady));
        let mut msg = [0; 1480];
        let n = tcp::Segment {
            source_port: port(9301),
            destination_port: port(9300),
            sequence: 2000,
            acknowledgement: 1001,
            flags: tcp::SYN | tcp::ACK,
            window: 512,
            mss: Some(port(4)),
            data: &[],
        }
        .write(ip(2), ip(1), &mut msg)
        .unwrap();
        inject(&mut s, wire(ipv4::PROTOCOL_TCP, &msg[..n]));
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Ok(()));
        let before = transmitted(&mut s);
        let id = s.ip_id;
        assert_eq!(s.send(1, h, b"12345", 2), Err(Error::Length));
        assert_eq!(s.send(1, h, b"12345", 2), Err(Error::Length));
        assert_eq!(transmitted(&mut s), before);
        assert_eq!(s.ip_id, id);
        assert_eq!(s.send(1, h, b"1234", 2), Ok(4));
    }
    #[test]
    fn tcp_transient_window_remains_not_ready_then_recovers() {
        let mut s = service();
        let h = s.create(1, Kind::Stream).unwrap();
        s.bind(1, h, port(9300)).unwrap();
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Err(Error::NotReady));
        let m = |window, flags| {
            let mut msg = [0; 1480];
            let n = tcp::Segment {
                source_port: port(9301),
                destination_port: port(9300),
                sequence: if flags & tcp::SYN != 0 { 2000 } else { 2001 },
                acknowledgement: 1001,
                flags,
                window,
                mss: if flags & tcp::SYN != 0 {
                    Some(port(4))
                } else {
                    None
                },
                data: &[],
            }
            .write(ip(2), ip(1), &mut msg)
            .unwrap();
            wire(ipv4::PROTOCOL_TCP, &msg[..n])
        };
        inject(&mut s, m(2, tcp::SYN | tcp::ACK));
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Ok(()));
        let before = transmitted(&mut s);
        let id = s.ip_id;
        assert_eq!(s.send(1, h, b"1234", 2), Err(Error::NotReady));
        assert_eq!(transmitted(&mut s), before);
        assert_eq!(s.ip_id, id);
        inject(&mut s, m(4, tcp::ACK));
        assert_eq!(s.send(1, h, b"1234", 3), Ok(4));
        assert_eq!(s.send(1, h, b"1234", 3), Err(Error::NotReady)); // pending ACK
        assert_eq!(s.send(1, h, b"12345", 3), Err(Error::Length)); // permanent
    }
    #[test]
    fn malformed_rx_and_stale_deferred_do_not_skip_tcp_ticks() {
        let mut s = service();
        let h = s.create(1, Kind::Stream).unwrap();
        s.bind(1, h, port(9300)).unwrap();
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Err(Error::NotReady));
        let id = s.ip_id;
        inject(&mut s, ([0; 1514], 14)); // malformed Ethernet
        s.pump(1002).unwrap();
        assert_eq!(s.ip_id, id.wrapping_add(1)); // SYN retransmission due
        let mut invalid = h;
        invalid.generation += 1;
        s.deferred = Some(Deferred {
            bytes: [0; ethernet::MAX_FRAME_LEN],
            len: 14,
            handle: invalid,
        });
        inject(
            &mut s,
            tcp_wire(9301, 9300, 2000, 1001, tcp::SYN | tcp::ACK, &[]),
        );
        s.pump(2002).unwrap(); // stale deferred consumes this RX turn; still ticks
        assert_eq!(s.ip_id, id.wrapping_add(2));
        assert!(s.deferred.is_none());
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2002), Ok(())); // queued valid RX remains
    }
    #[test]
    fn ownership_generation_quota_bind_and_cleanup() {
        let mut s = service();
        let a = s.create(1, Kind::Datagram).unwrap();
        let b = s.create(1, Kind::Stream).unwrap();
        assert_eq!(s.create(1, Kind::Datagram), Err(Error::Capacity));
        let c = s.create(2, Kind::Datagram).unwrap();
        let d = s.create(2, Kind::Stream).unwrap();
        assert_eq!(s.create(3, Kind::Datagram), Err(Error::Capacity));
        assert_eq!(s.close(2, a, 2), Err(Error::AccessDenied));
        assert_eq!(s.bind(1, a, port(9200)), Ok(()));
        assert_eq!(s.bind(2, c, port(9200)), Err(Error::PortInUse));
        assert_eq!(s.bind(1, b, port(9200)), Ok(())); // distinct protocol namespace
        assert_eq!(s.cleanup(1, 2), 2);
        assert_eq!(s.count(), 2);
        assert_eq!(s.close(1, a, 2), Err(Error::BadHandle));
        let next = s.create(3, Kind::Datagram).unwrap();
        assert_eq!(next.slot, a.slot);
        assert_ne!(next.generation, a.generation);
        assert_eq!(s.close(3, a, 2), Err(Error::BadHandle));
        s.close(2, c, 2).unwrap();
        s.close(2, d, 2).unwrap();
        let mut s = match s.into_device() {
            Ok(_) => panic!("must retain occupied service"),
            Err(s) => s,
        };
        assert_eq!(s.cleanup(3, 2), 1);
        assert!(s.into_device().is_ok());
    }
    #[test]
    fn udp_connected_bounds_filter_and_transactional_read() {
        let mut s = service();
        let h = s.create(1, Kind::Datagram).unwrap();
        s.bind(1, h, port(9200)).unwrap();
        assert_eq!(s.connect(1, h, ip(3), port(9201), 2), Err(Error::Address));
        s.connect(1, h, ip(2), port(9201), 2).unwrap();
        assert_eq!(s.send(1, h, &[0; 513], 2), Err(Error::Length));
        let mut b = [0; 8];
        assert_eq!(s.peek(1, h, &mut b, 2), Err(Error::NotReady));
        assert_eq!(s.send(1, h, b"request", 2), Ok(7));
        let (f, len) = transmitted(&mut s);
        let frame = ethernet::Frame::parse(&f[..len]).unwrap();
        let p = ipv4::Packet::parse(frame.payload).unwrap();
        assert_eq!(
            udp::Datagram::parse(ip(1), ip(2), p.payload).unwrap().data,
            b"request"
        );
        inject(&mut s, udp_wire(9202, 9200, b"wrong"));
        assert_eq!(s.peek(1, h, &mut b, 2), Err(Error::NotReady));
        inject(&mut s, udp_wire(9201, 9200, b"reply"));
        assert_eq!(s.peek(1, h, &mut b[..2], 2), Err(Error::Length));
        assert_eq!(s.peek(1, h, &mut b, 2), Ok(5));
        assert_eq!(&b[..5], b"reply");
        assert_eq!(s.peek(1, h, &mut b, 2), Ok(5)); // uncommitted copy-out
        assert_eq!(s.consume(1, h, 2), Err(Error::Length));
        s.consume(1, h, 5).unwrap();
        assert_eq!(s.peek(1, h, &mut b, 2), Err(Error::NotReady));
        inject(&mut s, udp_wire(9201, 9200, b""));
        assert_eq!(s.peek(1, h, &mut b, 2), Ok(0));
        s.consume(1, h, 0).unwrap();
    }
    #[test]
    fn deferred_tcp_receive_preserved_only_until_current_generation() {
        let mut s = service();
        let h = s.create(1, Kind::Stream).unwrap();
        s.bind(1, h, port(9300)).unwrap();
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Err(Error::NotReady));
        inject(
            &mut s,
            tcp_wire(9301, 9300, 2000, 1001, tcp::SYN | tcp::ACK, &[]),
        );
        let mut dev = core::mem::replace(&mut s.interface, NetworkInterface::new(Device::new()))
            .into_device();
        dev.busy = true;
        s.interface = NetworkInterface::new(dev);
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Err(Error::NotReady));
        assert!(s.deferred.is_some());
        let mut dev = core::mem::replace(&mut s.interface, NetworkInterface::new(Device::new()))
            .into_device();
        dev.busy = false;
        s.interface = NetworkInterface::new(dev);
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Ok(()));
        assert!(s.deferred.is_none());
        s.close(1, h, 2).unwrap();
    }
    #[test]
    fn tcp_active_and_passive_one_shot_accept() {
        let mut s = service();
        let h = s.create(1, Kind::Stream).unwrap();
        s.bind(1, h, port(9300)).unwrap();
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Err(Error::NotReady));
        inject(
            &mut s,
            tcp_wire(9301, 9300, 2000, 1001, tcp::SYN | tcp::ACK, &[]),
        );
        assert_eq!(s.connect(1, h, ip(2), port(9301), 2), Ok(()));
        assert_eq!(s.send(1, h, b"socket-tcp", 2), Ok(10));
        inject(
            &mut s,
            tcp_wire(9301, 9300, 2001, 1011, tcp::ACK | tcp::PSH, b"peer-tcp"),
        );
        let mut b = [0; 8];
        assert_eq!(s.peek(1, h, &mut b[..3], 2), Ok(3));
        assert_eq!(&b[..3], b"pee");
        s.consume(1, h, 3).unwrap();
        assert_eq!(s.peek(1, h, &mut b, 2), Ok(5));
        assert_eq!(&b[..5], b"r-tcp");
        s.consume(1, h, 5).unwrap();
        let mut device = core::mem::replace(&mut s.interface, NetworkInterface::new(Device::new()))
            .into_device();
        device.busy = true;
        s.interface = NetworkInterface::new(device);
        assert_eq!(s.close(1, h, 2), Err(Error::NotReady));
        assert_eq!(s.count(), 1);
        let mut device = core::mem::replace(&mut s.interface, NetworkInterface::new(Device::new()))
            .into_device();
        device.busy = false;
        s.interface = NetworkInterface::new(device);
        s.close(1, h, 2).unwrap();
        assert_eq!(s.close(1, h, 2), Err(Error::BadHandle));
        let l = s.create(1, Kind::Stream).unwrap();
        s.bind(1, l, port(9400)).unwrap();
        s.listen(1, l, ip(2), port(9401), 2).unwrap();
        inject(&mut s, tcp_wire(9401, 9400, 3000, 0, tcp::SYN, &[]));
        assert_eq!(s.accept(1, l, 2), Err(Error::NotReady));
        inject(
            &mut s,
            tcp_wire(9401, 9400, 3001, 66537, tcp::ACK | tcp::PSH, b"passive"),
        );
        let child = s.accept(1, l, 2).unwrap();
        assert_ne!(l, child);
        assert_eq!(s.close(1, l, 2), Err(Error::BadHandle));
        assert_eq!(s.peek(1, child, &mut b, 2), Ok(7));
        assert_eq!(&b[..7], b"passive");
        s.consume(1, child, 7).unwrap();
        assert_eq!(s.send(1, child, b"accepted", 2), Ok(8));
        assert_eq!(s.cleanup(1, 2), 1);
        assert_eq!(s.count(), 0);
    }
}
