//! Изолированный DHCPv4 bootstrap: один DORA, без назначения адреса интерфейсу.
//! DHCP не аутентифицирует сервер. Здесь нет relay, unicast renewal, маршрутизации,
//! фонового таймера и автоматического присвоения недоверенной конфигурации.
use crate::arp::Ipv4Address;
use crate::ethernet::{self, BROADCAST, ETHERTYPE_IPV4, Frame};
use crate::ipv4::{self, PROTOCOL_UDP};
use crate::udp::{self, Datagram};
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface};
use core::num::{NonZeroU16, NonZeroU32};

const UNSPECIFIED: [u8; 4] = [0; 4];
const LIMITED_BROADCAST: [u8; 4] = [255; 4];
const CLIENT_PORT: u16 = 68;
const SERVER_PORT: u16 = 67;
const COOKIE: [u8; 4] = [99, 130, 83, 99];
const FIXED: usize = 240;
const MIN_MESSAGE: usize = 300;
const MAX_LEASE_SECS: u32 = 30 * 24 * 60 * 60;
pub const TIMEOUT_MS: u64 = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    State,
    Time,
    Expired,
    Interface,
    Ethernet,
    Ipv4,
    Udp,
    Identity,
    Malformed,
    Options,
    Address,
    Lease,
    Server,
    Network(NetworkError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Initial,
    Selecting,
    Offered,
    Requesting,
    Bound,
    Failed,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Configuration {
    pub address: Ipv4Address,
    pub subnet_mask: [u8; 4],
    pub server: Ipv4Address,
    pub lease_seconds: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    pub configuration: Configuration,
    pub expires_at_ms: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Offer {
    configuration: Configuration,
    mac: MacAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Offered(Configuration),
    Bound(Lease),
    Rejected,
}

pub struct Scratch {
    message: [u8; MIN_MESSAGE],
    udp: [u8; MIN_MESSAGE + udp::HEADER_LEN],
    ip: [u8; MIN_MESSAGE + udp::HEADER_LEN + ipv4::HEADER_LEN],
    frame: [u8; MIN_MESSAGE + udp::HEADER_LEN + ipv4::HEADER_LEN + 14],
}
impl Scratch {
    pub const fn new() -> Self {
        Self {
            message: [0; MIN_MESSAGE],
            udp: [0; MIN_MESSAGE + udp::HEADER_LEN],
            ip: [0; MIN_MESSAGE + udp::HEADER_LEN + ipv4::HEADER_LEN],
            frame: [0; MIN_MESSAGE + udp::HEADER_LEN + ipv4::HEADER_LEN + 14],
        }
    }
}
impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Client {
    mac: MacAddress,
    xid: NonZeroU32,
    state: State,
    last_ms: u64,
    deadline_ms: u64,
    request_sent_ms: Option<u64>,
    offer: Option<Offer>,
    lease: Option<Lease>,
}
impl Client {
    /// Вызывающий выбирает новый неповторяющийся XID для каждой попытки.
    pub fn new(mac: MacAddress, xid: NonZeroU32, now_ms: u64) -> Self {
        Self {
            mac,
            xid,
            state: State::Initial,
            last_ms: now_ms,
            deadline_ms: now_ms,
            request_sent_ms: None,
            offer: None,
            lease: None,
        }
    }
    pub const fn state(&self) -> State {
        self.state
    }

    /// Монотонное время от вызывающего; нет скрытого таймера. После expiry
    /// конфигурация недоступна, поздние ответы не воскрешают аренду.
    pub fn advance(&mut self, now_ms: u64) -> Result<(), Error> {
        if now_ms < self.last_ms {
            return Err(Error::Time);
        }
        self.last_ms = now_ms;
        if matches!(
            self.state,
            State::Selecting | State::Offered | State::Requesting
        ) && now_ms >= self.deadline_ms
        {
            self.state = State::Failed;
            self.request_sent_ms = None;
            self.offer = None;
            return Err(Error::Expired);
        }
        if self.state == State::Bound && now_ms >= self.deadline_ms {
            self.state = State::Expired;
            self.offer = None;
            self.lease = None;
            return Err(Error::Expired);
        }
        Ok(())
    }
    pub fn lease(&mut self, now_ms: u64) -> Result<Option<Lease>, Error> {
        self.advance(now_ms)?;
        Ok(self.lease)
    }
    fn send<D: NetworkDevice>(
        &self,
        interface: &mut NetworkInterface<D>,
        scratch: &mut Scratch,
        offer: Option<Offer>,
        identification: u16,
    ) -> Result<(), Error> {
        if interface.info().mac_address() != self.mac {
            return Err(Error::Interface);
        }
        let m = &mut scratch.message;
        m.fill(0);
        m[..3].copy_from_slice(&[1, 1, 6]); // BOOTREQUEST, Ethernet, hlen
        m[4..8].copy_from_slice(&self.xid.get().to_be_bytes());
        m[10] = 0x80; // broadcast flag
        m[28..34].copy_from_slice(&self.mac.octets());
        m[236..240].copy_from_slice(&COOKIE);
        m[240..243].copy_from_slice(&[53, 1, if offer.is_some() { 3 } else { 1 }]);
        m[243..246].copy_from_slice(&[61, 7, 1]);
        m[246..252].copy_from_slice(&self.mac.octets());
        let mut i = 252;
        if let Some(selected) = offer {
            m[i..i + 2].copy_from_slice(&[50, 4]);
            m[i + 2..i + 6].copy_from_slice(&selected.configuration.address.octets());
            m[i + 6..i + 8].copy_from_slice(&[54, 4]);
            m[i + 8..i + 12].copy_from_slice(&selected.configuration.server.octets());
            i += 12;
        }
        // Запрашиваем только маску. Lease передаётся сервером отдельно; router/DNS
        // пока не импортируются, как и остальные незапрошенные опции.
        m[i..i + 4].copy_from_slice(&[55, 1, 1, 255]);
        let n = Datagram {
            source_port: CLIENT_PORT,
            destination_port: NonZeroU16::new(SERVER_PORT).unwrap(),
            data: m,
        }
        .write_wire(UNSPECIFIED, LIMITED_BROADCAST, &mut scratch.udp)
        .map_err(|_| Error::Udp)?;
        let n = ipv4::write_wire(
            UNSPECIFIED,
            LIMITED_BROADCAST,
            identification,
            64,
            PROTOCOL_UDP,
            0,
            true,
            &scratch.udp[..n],
            &mut scratch.ip,
        )
        .map_err(|_| Error::Ipv4)?;
        let n = ethernet::write_frame(
            BROADCAST,
            self.mac,
            ETHERTYPE_IPV4,
            &scratch.ip[..n],
            &mut scratch.frame,
        )
        .map_err(|_| Error::Ethernet)?;
        interface
            .transmit(&scratch.frame[..n])
            .map_err(Error::Network)
    }
    pub fn discover<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now_ms: u64,
        identification: u16,
        scratch: &mut Scratch,
    ) -> Result<(), Error> {
        self.advance(now_ms)?;
        if self.state != State::Initial {
            return Err(Error::State);
        }
        let deadline = now_ms.checked_add(TIMEOUT_MS).ok_or(Error::Time)?;
        self.send(interface, scratch, None, identification)?;
        self.state = State::Selecting;
        self.deadline_ms = deadline;
        Ok(())
    }
    pub fn request<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now_ms: u64,
        identification: u16,
        scratch: &mut Scratch,
    ) -> Result<(), Error> {
        self.advance(now_ms)?;
        if self.state != State::Offered {
            return Err(Error::State);
        }
        let deadline = now_ms.checked_add(TIMEOUT_MS).ok_or(Error::Time)?;
        self.send(interface, scratch, self.offer, identification)?;
        self.request_sent_ms = Some(now_ms);
        self.state = State::Requesting;
        self.deadline_ms = deadline;
        Ok(())
    }

    /// Невалидный кадр не изменяет выбранное предложение/аренду.
    /// При отсутствии пакета вызывающий вызывает advance для контроля срока.
    pub fn receive(&mut self, bytes: &[u8], now_ms: u64) -> Result<Event, Error> {
        self.advance(now_ms)?;
        if !matches!(self.state, State::Selecting | State::Requesting) {
            return Err(Error::State);
        }
        let frame = Frame::parse(bytes).map_err(|_| Error::Ethernet)?;
        if frame.ether_type != ETHERTYPE_IPV4 || frame.destination != BROADCAST {
            return Err(Error::Ethernet);
        }
        let ip = ipv4::parse_wire(frame.payload).map_err(|_| Error::Ipv4)?;
        if ip.header[9] != PROTOCOL_UDP || ip.header[16..20] != LIMITED_BROADCAST {
            return Err(Error::Ipv4);
        }
        let source: [u8; 4] = ip.header[12..16].try_into().unwrap();
        let server = Ipv4Address::new(source).map_err(|_| Error::Server)?;
        let udp =
            Datagram::parse_wire(source, LIMITED_BROADCAST, ip.payload).map_err(|_| Error::Udp)?;
        if udp.source_port != SERVER_PORT || udp.destination_port.get() != CLIENT_PORT {
            return Err(Error::Udp);
        }
        let reply = Reply::parse(udp.data, self.mac, self.xid)?;
        if reply.server != server {
            return Err(Error::Server);
        }
        if self.state == State::Selecting {
            if reply.kind != 2 {
                return Err(Error::State);
            }
            let configuration = reply.configuration()?;
            self.offer = Some(Offer {
                configuration,
                mac: frame.source,
            });
            self.state = State::Offered;
            return Ok(Event::Offered(configuration));
        }
        let offer = self.offer.ok_or(Error::State)?;
        if server != offer.configuration.server || frame.source != offer.mac {
            return Err(Error::Server);
        }
        if reply.kind == 6 {
            if reply.address != UNSPECIFIED {
                return Err(Error::Address);
            }
            self.offer = None;
            self.request_sent_ms = None;
            self.state = State::Failed;
            return Ok(Event::Rejected);
        }
        if reply.kind != 5 {
            return Err(Error::State);
        }
        let configuration = reply.configuration()?;
        if configuration.address != offer.configuration.address
            || configuration.subnet_mask != offer.configuration.subnet_mask
        {
            return Err(Error::Address);
        }
        // RFC 2131 §4.4.1: original successful DHCPREQUEST send, not ACK receive.
        let expires_at_ms = self
            .request_sent_ms
            .ok_or(Error::State)?
            .checked_add(u64::from(configuration.lease_seconds) * 1000)
            .ok_or(Error::Time)?;
        self.request_sent_ms = None;
        self.offer = None;
        if now_ms >= expires_at_ms {
            self.state = State::Expired;
            self.deadline_ms = expires_at_ms;
            return Err(Error::Expired);
        }
        let lease = Lease {
            configuration,
            expires_at_ms,
        };
        self.lease = Some(lease);
        self.deadline_ms = expires_at_ms;
        self.state = State::Bound;
        Ok(Event::Bound(lease))
    }
}

struct Reply {
    kind: u8,
    server: Ipv4Address,
    address: [u8; 4],
    mask: Option<[u8; 4]>,
    lease: Option<u32>,
}
impl Reply {
    fn parse(bytes: &[u8], mac: MacAddress, xid: NonZeroU32) -> Result<Self, Error> {
        if bytes.len() < FIXED
            || bytes[..4] != [2, 1, 6, 0]
            || bytes[236..240] != COOKIE
            || bytes[12..16] != UNSPECIFIED
            || bytes[24..28] != UNSPECIFIED
            || u16::from_be_bytes(bytes[10..12].try_into().unwrap()) & 0x7fff != 0
        {
            return Err(Error::Malformed);
        }
        if bytes[4..8] != xid.get().to_be_bytes()
            || bytes[28..34] != mac.octets()
            || bytes[34..44].iter().any(|b| *b != 0)
        {
            return Err(Error::Identity);
        }
        let mut kind = None;
        let mut server = None;
        let mut mask = None;
        let mut lease = None;
        let mut client_identifier = false;
        let mut options = &bytes[FIXED..];
        loop {
            let (&code, tail) = options.split_first().ok_or(Error::Options)?;
            options = tail;
            match code {
                0 => continue,
                255 => {
                    if options.iter().any(|b| *b != 0) {
                        return Err(Error::Options);
                    }
                    break;
                }
                _ => {}
            }
            let (&len, tail) = options.split_first().ok_or(Error::Options)?;
            let len = usize::from(len);
            let value = tail.get(..len).ok_or(Error::Options)?;
            options = &tail[len..];
            match code {
                53 if kind.is_none() && len == 1 => kind = Some(value[0]),
                54 if server.is_none() && len == 4 => {
                    server = Some(
                        Ipv4Address::new(value.try_into().unwrap()).map_err(|_| Error::Server)?,
                    );
                }
                1 if mask.is_none() && len == 4 => mask = Some(value.try_into().unwrap()),
                51 if lease.is_none() && len == 4 => {
                    lease = Some(u32::from_be_bytes(value.try_into().unwrap()))
                }
                61 if !client_identifier
                    && len == 7
                    && value[0] == 1
                    && value[1..] == mac.octets() =>
                {
                    client_identifier = true;
                }
                // Дубликаты критичных полей и option-overload (свой формат
                // в file/sname) не поддерживаются и отклоняются.
                1 | 51 | 52 | 53 | 54 | 61 => return Err(Error::Options),
                _ => {} // неизвестная TLV уже проверена на границы
            }
        }
        let kind = kind.ok_or(Error::Options)?;
        if !matches!(kind, 2 | 5 | 6) {
            return Err(Error::Options);
        }
        Ok(Self {
            kind,
            server: server.ok_or(Error::Options)?,
            address: bytes[16..20].try_into().unwrap(),
            mask,
            lease,
        })
    }
    fn configuration(&self) -> Result<Configuration, Error> {
        let address = Ipv4Address::new(self.address).map_err(|_| Error::Address)?;
        let subnet_mask = self.mask.ok_or(Error::Options)?;
        let mask = u32::from_be_bytes(subnet_mask);
        let prefix = mask.leading_ones();
        if !(1..=30).contains(&prefix) || mask != u32::MAX << (32 - prefix) {
            return Err(Error::Address);
        }
        let ip = u32::from_be_bytes(self.address);
        let server = u32::from_be_bytes(self.server.octets());
        // Без relay и маршрутов сервер непосредственно в той же подсети,
        // оба адреса — разные usable host addresses.
        if ip & mask != server & mask
            || ip == server
            || [ip, server]
                .iter()
                .any(|v| v & !mask == 0 || v & !mask == !mask)
        {
            return Err(Error::Address);
        }
        let lease_seconds = self.lease.ok_or(Error::Lease)?;
        if !(1..=MAX_LEASE_SECS).contains(&lease_seconds) {
            return Err(Error::Lease);
        }
        Ok(Configuration {
            address,
            subnet_mask,
            server: self.server,
            lease_seconds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkState, NetworkDeviceInfo};
    const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const SERVER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];
    const IP: [u8; 4] = [192, 0, 2, 10];
    const SERVER: [u8; 4] = [192, 0, 2, 2];
    const XID: u32 = 0x12345678;
    struct Device {
        busy: bool,
        frame: [u8; 342],
        sent: usize,
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(MacAddress::new(MAC).unwrap(), 1514).unwrap()
        }
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn poll_receive(&mut self, _: &mut [u8]) -> Result<Option<usize>, NetworkError> {
            Ok(None)
        }
        fn transmit(&mut self, frame: &[u8]) -> Result<(), NetworkError> {
            if self.busy {
                return Err(NetworkError::WouldBlock);
            }
            self.frame.copy_from_slice(frame);
            self.sent += 1;
            Ok(())
        }
    }
    fn client() -> Client {
        Client::new(
            MacAddress::new(MAC).unwrap(),
            NonZeroU32::new(XID).unwrap(),
            0,
        )
    }
    fn interface(busy: bool) -> NetworkInterface<Device> {
        NetworkInterface::new(Device {
            busy,
            frame: [0; 342],
            sent: 0,
        })
    }
    fn payload(kind: u8) -> [u8; 300] {
        let mut m = [0; 300];
        m[..3].copy_from_slice(&[2, 1, 6]);
        m[4..8].copy_from_slice(&XID.to_be_bytes());
        if kind != 6 {
            m[16..20].copy_from_slice(&IP);
        }
        m[28..34].copy_from_slice(&MAC);
        m[236..240].copy_from_slice(&COOKIE);
        m[240..262].copy_from_slice(&[
            53, 1, kind, 54, 4, 192, 0, 2, 2, 1, 4, 255, 255, 255, 0, 51, 4, 0, 0, 0, 60, 255,
        ]);
        m
    }
    fn frame(m: &[u8], source: [u8; 4], mac: [u8; 6], port: u16) -> [u8; 342] {
        let mut u = [0; 308];
        let n = Datagram {
            source_port: port,
            destination_port: NonZeroU16::new(68).unwrap(),
            data: m,
        }
        .write_wire(source, LIMITED_BROADCAST, &mut u)
        .unwrap();
        let mut ip = [0; 328];
        let n = ipv4::write_wire(
            source,
            LIMITED_BROADCAST,
            1,
            64,
            17,
            0,
            true,
            &u[..n],
            &mut ip,
        )
        .unwrap();
        let mut f = [0; 342];
        ethernet::write_frame(
            BROADCAST,
            MacAddress::new(mac).unwrap(),
            ETHERTYPE_IPV4,
            &ip[..n],
            &mut f,
        )
        .unwrap();
        f
    }
    fn reply(kind: u8) -> [u8; 342] {
        frame(&payload(kind), SERVER, SERVER_MAC, 67)
    }
    fn selecting() -> Client {
        let mut c = client();
        c.discover(&mut interface(false), 0, 1, &mut Scratch::new())
            .unwrap();
        c
    }
    fn requesting() -> Client {
        let mut c = selecting();
        c.receive(&reply(2), 1).unwrap();
        c.request(&mut interface(false), 2, 2, &mut Scratch::new())
            .unwrap();
        c
    }
    #[test]
    fn exact_dora_and_expiry_no_public_broadcast() {
        let mut c = client();
        let mut dev = interface(false);
        let mut scratch = Scratch::new();
        c.discover(&mut dev, 0, 1, &mut scratch).unwrap();
        assert_eq!(c.lease(1), Ok(None));
        let offer = match c.receive(&reply(2), 1).unwrap() {
            Event::Offered(o) => o,
            _ => panic!(),
        };
        assert_eq!(offer.address.octets(), IP);
        assert_eq!(c.lease(1), Ok(None));
        c.request(&mut dev, 2, 2, &mut scratch).unwrap();
        let device = dev.into_device();
        assert_eq!(device.sent, 2);
        let ethernet = Frame::parse(&device.frame).unwrap();
        assert_eq!(ethernet.destination, BROADCAST);
        assert!(matches!(
            ipv4::Packet::parse(ethernet.payload),
            Err(ipv4::Ipv4Error::InvalidAddress)
        ));
        let p = ipv4::parse_wire(ethernet.payload).unwrap();
        let d = Datagram::parse_wire(UNSPECIFIED, LIMITED_BROADCAST, p.payload).unwrap();
        assert_eq!(d.source_port, 68);
        assert_eq!(d.destination_port.get(), 67);
        assert_eq!(
            &d.data[240..268],
            &[
                53, 1, 3, 61, 7, 1, 2, 0, 0, 0, 0, 1, 50, 4, 192, 0, 2, 10, 54, 4, 192, 0, 2, 2,
                55, 1, 1, 255
            ]
        );
        let lease = match c.receive(&reply(5), 3).unwrap() {
            Event::Bound(l) => l,
            _ => panic!(),
        };
        assert_eq!(lease.expires_at_ms, 60002);
        assert_eq!(c.lease(60001), Ok(Some(lease)));
        assert_eq!(c.lease(60002), Err(Error::Expired));
        assert_eq!(c.lease(60002), Ok(None));
        assert_eq!(c.receive(&reply(5), 60003), Err(Error::State));
    }
    #[test]
    fn delayed_ack_lease_clock_starts_at_successful_request() {
        let mut c = selecting();
        let mut scratch = Scratch::new();
        c.receive(&reply(2), 1).unwrap();
        assert_eq!(
            c.request(&mut interface(true), 2, 2, &mut scratch),
            Err(Error::Network(NetworkError::WouldBlock))
        );
        c.request(&mut interface(false), 100, 2, &mut scratch)
            .unwrap();
        // Another request is not allowed in this bounded bootstrap, so it
        // cannot move the timestamp of the successfully transmitted request.
        assert_eq!(
            c.request(&mut interface(false), 200, 3, &mut scratch),
            Err(Error::State)
        );
        let Event::Bound(lease) = c.receive(&reply(5), 3999).unwrap() else {
            panic!()
        };
        assert_eq!(lease.expires_at_ms, 60100);
        assert_eq!(c.lease(60099), Ok(Some(lease)));
        assert_eq!(c.lease(60100), Err(Error::Expired));
        assert_eq!(c.lease(60100), Ok(None));
        assert_eq!(c.receive(&reply(5), 60101), Err(Error::State));
    }
    #[test]
    fn delayed_short_ack_already_expired_is_never_exposed() {
        let mut c = requesting();
        let mut m = payload(5);
        m[257..261].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(
            c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1002),
            Err(Error::Expired)
        );
        assert_eq!(c.state(), State::Expired);
        assert_eq!(c.lease(1002), Ok(None));
        assert_eq!(c.receive(&reply(5), 1003), Err(Error::State));
    }
    #[test]
    fn transport_backpressure_does_not_commit_phase() {
        let mut c = client();
        let mut scratch = Scratch::new();
        assert_eq!(
            c.discover(&mut interface(true), 0, 1, &mut scratch),
            Err(Error::Network(NetworkError::WouldBlock))
        );
        assert_eq!(c.state(), State::Initial);
        c.discover(&mut interface(false), 1, 1, &mut scratch)
            .unwrap();
        c.receive(&reply(2), 2).unwrap();
        assert_eq!(
            c.request(&mut interface(true), 3, 2, &mut scratch),
            Err(Error::Network(NetworkError::WouldBlock))
        );
        assert_eq!(c.state(), State::Offered);
        c.request(&mut interface(false), 4, 2, &mut scratch)
            .unwrap();
        assert_eq!(c.state(), State::Requesting);
    }
    #[test]
    fn validate_transaction_client_id_and_bootp_shape() {
        let mut c = selecting();
        for (index, value, error) in [
            (4, 0, Error::Identity),
            (28, 3, Error::Identity),
            (34, 3, Error::Identity),
            (236, 1, Error::Malformed),
            (24, 1, Error::Malformed),
            (2, 5, Error::Malformed),
            (3, 1, Error::Malformed),
        ] {
            let mut m = payload(2);
            m[index] = value;
            assert_eq!(c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1), Err(error));
        }
        let mut m = payload(2);
        m[261..271].copy_from_slice(&[61, 7, 1, 2, 0, 0, 0, 0, 9, 255]);
        assert_eq!(
            c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1),
            Err(Error::Options)
        );
        assert_eq!(c.state(), State::Selecting);
        assert!(matches!(c.receive(&reply(2), 1), Ok(Event::Offered(_))));
    }
    #[test]
    fn options_bounds_duplicates_overload_and_end_required() {
        let mut c = selecting();
        for options in [
            &[53, 1, 2, 53, 1, 2, 255][..],
            &[53, 255][..],
            &[52, 1, 1, 255][..],
            &[53, 1, 2][..],
        ] {
            let mut m = payload(2);
            m[240..].fill(0);
            m[240..240 + options.len()].copy_from_slice(options);
            assert_eq!(
                c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1),
                Err(Error::Options)
            );
        }
        let mut m = payload(2);
        m[299] = 42;
        assert_eq!(
            c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1),
            Err(Error::Options)
        );
        let mut m = payload(2);
        m[261..266].copy_from_slice(&[100, 2, 9, 8, 255]);
        assert!(matches!(
            c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1),
            Ok(Event::Offered(_))
        ));
    }
    #[test]
    fn invalid_address_mask_and_lease_rejected() {
        let mut c = selecting();
        for (index, value, error) in [
            (16, 127, Error::Address),
            (19, 0, Error::Address),
            (19, 255, Error::Address),
            (19, 2, Error::Address),
            (254, 1, Error::Address),
            (260, 0, Error::Lease),
            (257, 255, Error::Lease),
        ] {
            let mut m = payload(2);
            m[index] = value;
            assert_eq!(
                c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 1),
                Err(error),
                "{index}"
            );
        }
        assert_eq!(
            c.receive(&frame(&payload(2), [192, 0, 2, 3], SERVER_MAC, 67), 1),
            Err(Error::Server)
        );
        assert_eq!(c.state(), State::Selecting);
    }
    #[test]
    fn selected_server_and_offered_address_pinned_nak_is_terminal() {
        let mut c = requesting();
        assert_eq!(
            c.receive(&frame(&payload(5), SERVER, [2, 0, 0, 0, 0, 3], 67), 3),
            Err(Error::Server)
        );
        let mut m = payload(5);
        m[248] = 3;
        assert_eq!(
            c.receive(&frame(&m, [192, 0, 2, 3], SERVER_MAC, 67), 3),
            Err(Error::Server)
        );
        let mut m = payload(5);
        m[19] = 11;
        assert_eq!(
            c.receive(&frame(&m, SERVER, SERVER_MAC, 67), 3),
            Err(Error::Address)
        );
        assert_eq!(c.lease(3), Ok(None));
        assert_eq!(c.receive(&reply(6), 3), Ok(Event::Rejected));
        assert_eq!(c.state(), State::Failed);
        assert_eq!(c.receive(&reply(5), 4), Err(Error::State));
    }
    #[test]
    fn strict_udp_ip_checks_and_truncation() {
        let mut c = selecting();
        let mut f = reply(2);
        assert_eq!(c.receive(&f[..100], 1), Err(Error::Ipv4));
        f[24] ^= 1;
        assert_eq!(c.receive(&f, 1), Err(Error::Ipv4));
        f[24] ^= 1;
        f[341] ^= 1;
        assert_eq!(c.receive(&f, 1), Err(Error::Udp));
        assert_eq!(
            c.receive(&frame(&payload(2), SERVER, SERVER_MAC, 66), 1),
            Err(Error::Udp)
        );
        assert_eq!(c.state(), State::Selecting);
    }
    #[test]
    fn deadlines_monotonic_and_late_reply_rejected() {
        let mut c = selecting();
        assert_eq!(c.advance(1), Ok(()));
        assert_eq!(c.advance(0), Err(Error::Time));
        assert_eq!(c.receive(&reply(2), TIMEOUT_MS), Err(Error::Expired));
        assert_eq!(c.receive(&reply(2), TIMEOUT_MS + 1), Err(Error::State));
        let mut c = requesting();
        assert_eq!(c.receive(&reply(5), TIMEOUT_MS + 2), Err(Error::Expired));
        let mut c = Client::new(
            MacAddress::new(MAC).unwrap(),
            NonZeroU32::new(XID).unwrap(),
            u64::MAX,
        );
        assert_eq!(
            c.discover(&mut interface(false), u64::MAX, 1, &mut Scratch::new()),
            Err(Error::Time)
        );
        assert_eq!(c.state(), State::Initial);
    }
}
