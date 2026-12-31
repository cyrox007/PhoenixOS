//! ICMPv4 Echo Request/Reply на одном локальном IPv4-интерфейсе.
//! Без маршрутизации, других ICMP сообщений, очереди пакетов и кучи.

use crate::arp::{ArpError, Ipv4Address, Resolution, Resolver};
use crate::ethernet::{self, ETHERTYPE_IPV4, EthernetError, Frame};
use crate::ipv4::{self, Ipv4Error, PROTOCOL_ICMP};
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface};

pub const HEADER_LEN: usize = 8;
pub const MAX_MESSAGE_LEN: usize = ipv4::MAX_PAYLOAD_LEN;
pub const MAX_DATA_LEN: usize = MAX_MESSAGE_LEN - HEADER_LEN;
const OUTBOUND_TTL: u8 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcmpError {
    Truncated,
    TooLong,
    UnsupportedType,
    InvalidCode,
    Checksum,
    BufferTooSmall { required: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Request,
    Reply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Echo<'a> {
    pub kind: Kind,
    pub identifier: u16,
    pub sequence: u16,
    pub data: &'a [u8],
}

impl<'a> Echo<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, IcmpError> {
        if bytes.len() < HEADER_LEN {
            return Err(IcmpError::Truncated);
        }
        if bytes.len() > MAX_MESSAGE_LEN {
            return Err(IcmpError::TooLong);
        }
        let kind = match bytes[0] {
            8 => Kind::Request,
            0 => Kind::Reply,
            _ => return Err(IcmpError::UnsupportedType),
        };
        if bytes[1] != 0 {
            return Err(IcmpError::InvalidCode);
        }
        if ipv4::checksum(bytes) != 0 {
            return Err(IcmpError::Checksum);
        }
        Ok(Self {
            kind,
            identifier: u16::from_be_bytes([bytes[4], bytes[5]]),
            sequence: u16::from_be_bytes([bytes[6], bytes[7]]),
            data: &bytes[HEADER_LEN..],
        })
    }

    pub fn write(self, output: &mut [u8]) -> Result<usize, IcmpError> {
        if self.data.len() > MAX_DATA_LEN {
            return Err(IcmpError::TooLong);
        }
        let length = HEADER_LEN + self.data.len();
        if output.len() < length {
            return Err(IcmpError::BufferTooSmall { required: length });
        }
        output[0] = if self.kind == Kind::Request { 8 } else { 0 };
        output[1..4].fill(0);
        output[4..6].copy_from_slice(&self.identifier.to_be_bytes());
        output[6..8].copy_from_slice(&self.sequence.to_be_bytes());
        output[HEADER_LEN..length].copy_from_slice(self.data);
        let sum = ipv4::checksum(&output[..length]);
        output[2..4].copy_from_slice(&sum.to_be_bytes());
        Ok(length)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoError {
    Ethernet(EthernetError),
    Ipv4(Ipv4Error),
    Icmp(IcmpError),
    Arp(ArpError),
    Network(NetworkError),
    WrongInterface,
    AddressMismatch,
    NotRequest,
}
impl From<EthernetError> for EchoError {
    fn from(error: EthernetError) -> Self {
        Self::Ethernet(error)
    }
}
impl From<Ipv4Error> for EchoError {
    fn from(error: Ipv4Error) -> Self {
        Self::Ipv4(error)
    }
}
impl From<IcmpError> for EchoError {
    fn from(error: IcmpError) -> Self {
        Self::Icmp(error)
    }
}
impl From<ArpError> for EchoError {
    fn from(error: ArpError) -> Self {
        Self::Arp(error)
    }
}
impl From<NetworkError> for EchoError {
    fn from(error: NetworkError) -> Self {
        Self::Network(error)
    }
}

/// Буферы принадлежат вызывающему и могут повторно использоваться.
/// Нет скрытого копирования пакетов в долгоживущую очередь.
pub struct Scratch {
    message: [u8; MAX_MESSAGE_LEN],
    ipv4: [u8; ipv4::MAX_PACKET_LEN],
    ethernet: [u8; ethernet::MAX_FRAME_LEN],
}
impl Scratch {
    pub const fn new() -> Self {
        Self {
            message: [0; MAX_MESSAGE_LEN],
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    /// ARP уже начал/продолжает разрешение. ICMP ещё не отправлен.
    /// Вызывающий может повторить запрос/ответ, если буфер всё ещё доступен.
    Arp(Resolution),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received<'a> {
    peer_ip: Ipv4Address,
    peer_mac: MacAddress,
    echo: Echo<'a>,
    local_ip: Ipv4Address,
    local_mac: MacAddress,
}

impl<'a> Received<'a> {
    pub const fn peer_ip(&self) -> Ipv4Address {
        self.peer_ip
    }
    pub const fn peer_mac(&self) -> MacAddress {
        self.peer_mac
    }
    pub const fn echo(&self) -> Echo<'a> {
        self.echo
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    pub peer: Ipv4Address,
    pub ip_id: u16,
    pub identifier: u16,
    pub sequence: u16,
    pub data: &'a [u8],
}

/// Точка Echo для одного явно заданного локального адреса. Нет forwarding,
/// broadcast/multicast ответов и собственного ARP кэша. Вызывающий выбирает
/// on-link соседа; маршрутизация и префиксы остаются следующим задачам.
pub struct Endpoint {
    local_ip: Ipv4Address,
    local_mac: MacAddress,
}
impl Endpoint {
    pub const fn new(local_ip: Ipv4Address, local_mac: MacAddress) -> Self {
        Self {
            local_ip,
            local_mac,
        }
    }

    /// Входящий unicast Ethernet/IPv4/ICMP Echo; другие протоколы и адресаты
    /// игнорируются. Повреждённые пакеты возвращают ошибку без побочных эффектов.
    pub fn receive<'a>(&self, input: &'a [u8]) -> Result<Option<Received<'a>>, EchoError> {
        let frame = Frame::parse(input)?;
        if frame.ether_type != ETHERTYPE_IPV4 || frame.destination != self.local_mac.octets() {
            return Ok(None);
        }
        let packet = ipv4::Packet::parse(frame.payload)?;
        if packet.header.destination != self.local_ip || packet.header.protocol != PROTOCOL_ICMP {
            return Ok(None);
        }
        if packet.header.source == self.local_ip || frame.source == self.local_mac {
            return Err(EchoError::AddressMismatch);
        }
        let echo = Echo::parse(packet.payload)?;
        Ok(Some(Received {
            peer_ip: packet.header.source,
            peer_mac: frame.source,
            echo,
            local_ip: self.local_ip,
            local_mac: self.local_mac,
        }))
    }

    pub fn request<D: NetworkDevice, const N: usize>(
        &self,
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<N>,
        request: Request<'_>,
        now: u64,
        scratch: &mut Scratch,
    ) -> Result<SendOutcome, EchoError> {
        let echo = Echo {
            kind: Kind::Request,
            identifier: request.identifier,
            sequence: request.sequence,
            data: request.data,
        };
        self.send(
            interface,
            arp,
            request.peer,
            request.ip_id,
            echo,
            None,
            now,
            scratch,
        )
    }

    /// Ответ только на разобранный request собственного интерфейса. ID,
    /// последовательность и весь payload сохраняются. MAC в принятом кадре
    /// должен совпадать с отдельно разрешённым ARP соответствием.
    pub fn reply<D: NetworkDevice, const N: usize>(
        &self,
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<N>,
        request: &Received<'_>,
        ip_id: u16,
        now: u64,
        scratch: &mut Scratch,
    ) -> Result<SendOutcome, EchoError> {
        if request.local_ip != self.local_ip || request.local_mac != self.local_mac {
            return Err(EchoError::WrongInterface);
        }
        if request.echo.kind != Kind::Request {
            return Err(EchoError::NotRequest);
        }
        let echo = Echo {
            kind: Kind::Reply,
            identifier: request.echo.identifier,
            sequence: request.echo.sequence,
            data: request.echo.data,
        };
        self.send(
            interface,
            arp,
            request.peer_ip,
            ip_id,
            echo,
            Some(request.peer_mac),
            now,
            scratch,
        )
    }

    fn send<D: NetworkDevice, const N: usize>(
        &self,
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<N>,
        peer: Ipv4Address,
        ip_id: u16,
        echo: Echo<'_>,
        expected_mac: Option<MacAddress>,
        now: u64,
        scratch: &mut Scratch,
    ) -> Result<SendOutcome, EchoError> {
        if interface.info().mac_address() != self.local_mac
            || arp.local_mac() != self.local_mac
            || arp.local_ip() != self.local_ip
        {
            return Err(EchoError::WrongInterface);
        }
        if peer == self.local_ip {
            return Err(EchoError::AddressMismatch);
        }
        // Невалидный размер проверяется до возможного ARP запроса.
        let message_len = echo.write(&mut scratch.message)?;
        let peer_mac = match arp.resolve(interface, peer, now, &mut scratch.ethernet)? {
            Resolution::Resolved(mac) => mac,
            other => return Ok(SendOutcome::Arp(other)),
        };
        if expected_mac.is_some_and(|expected| expected != peer_mac) {
            return Err(EchoError::AddressMismatch);
        }
        let packet_len = ipv4::write_packet(
            ipv4::Header {
                source: self.local_ip,
                destination: peer,
                identification: ip_id,
                ttl: OUTBOUND_TTL,
                protocol: PROTOCOL_ICMP,
                traffic_class: 0,
                dont_fragment: true,
            },
            &scratch.message[..message_len],
            &mut scratch.ipv4,
        )?;
        let frame_len = ethernet::write_frame(
            peer_mac.octets(),
            self.local_mac,
            ETHERTYPE_IPV4,
            &scratch.ipv4[..packet_len],
            &mut scratch.ethernet,
        )?;
        interface.transmit(&scratch.ethernet[..frame_len])?;
        Ok(SendOutcome::Sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arp::{Packet as ArpPacket, ReceiveOutcome};
    use crate::{LinkState, NetworkDeviceInfo};

    fn mac(id: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, id]).unwrap()
    }
    fn ip(id: u8) -> Ipv4Address {
        Ipv4Address::new([192, 0, 2, id]).unwrap()
    }
    fn request() -> Request<'static> {
        Request {
            peer: ip(2),
            ip_id: 0x2301,
            identifier: 0x1234,
            sequence: 1,
            data: b"odd!x",
        }
    }
    fn repair(bytes: &mut [u8]) {
        bytes[2..4].fill(0);
        let sum = ipv4::checksum(bytes);
        bytes[2..4].copy_from_slice(&sum.to_be_bytes());
    }

    struct Device {
        info: NetworkDeviceInfo,
        sent: [u8; 1514],
        len: usize,
        count: usize,
        busy: bool,
    }
    impl Device {
        fn new(id: u8) -> Self {
            Self {
                info: NetworkDeviceInfo::new(mac(id), 1514).unwrap(),
                sent: [0; 1514],
                len: 0,
                count: 0,
                busy: false,
            }
        }
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            self.info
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
            self.sent[..frame.len()].copy_from_slice(frame);
            self.len = frame.len();
            self.count += 1;
            Ok(())
        }
    }
    fn wire(source: u8, destination: u8, echo: Echo<'_>, protocol: u8) -> ([u8; 1514], usize) {
        let mut message = [0; 1480];
        let m = echo.write(&mut message).unwrap();
        let mut packet = [0; 1500];
        let p = ipv4::write_packet(
            ipv4::Header {
                source: ip(source),
                destination: ip(destination),
                identification: 3,
                ttl: 64,
                protocol,
                traffic_class: 0,
                dont_fragment: true,
            },
            &message[..m],
            &mut packet,
        )
        .unwrap();
        let mut frame = [0; 1514];
        let f = ethernet::write_frame(
            mac(destination).octets(),
            mac(source),
            ETHERTYPE_IPV4,
            &packet[..p],
            &mut frame,
        )
        .unwrap();
        (frame, f)
    }
    fn learn(
        arp: &mut Resolver<2>,
        interface: &mut NetworkInterface<Device>,
        local: u8,
        peer: u8,
        now: u64,
    ) {
        let mut scratch = [0; 60];
        assert_eq!(
            arp.resolve(interface, ip(peer), now, &mut scratch),
            Ok(Resolution::RequestSent)
        );
        let mut reply = [0; 60];
        ArpPacket::reply(mac(peer), ip(peer), mac(local), ip(local))
            .write_frame(&mut reply)
            .unwrap();
        assert_eq!(
            arp.handle_frame(interface, &reply, now + 1, &mut scratch),
            Ok(ReceiveOutcome::Resolved {
                ip: ip(peer),
                mac: mac(peer)
            })
        );
    }

    #[test]
    fn exact_echo_header_odd_data_and_checksum() {
        let original = Echo {
            kind: Kind::Request,
            identifier: 0x1234,
            sequence: 0x0102,
            data: b"abc",
        };
        let mut bytes = [0xa5; 16];
        let len = original.write(&mut bytes).unwrap();
        assert_eq!(len, 11);
        assert_eq!(&bytes[..2], &[8, 0]);
        assert_eq!(&bytes[4..8], &[0x12, 0x34, 1, 2]);
        assert_eq!(&bytes[8..11], b"abc");
        assert_eq!(ipv4::checksum(&bytes[..len]), 0);
        assert_eq!(Echo::parse(&bytes[..len]), Ok(original));
        assert_eq!(&bytes[len..], &[0xa5; 5]);
        bytes[10] ^= 1;
        assert_eq!(Echo::parse(&bytes[..len]), Err(IcmpError::Checksum));
    }

    #[test]
    fn rejects_all_truncations_code_type_and_oversize() {
        for len in 0..8 {
            assert_eq!(Echo::parse(&[0; 8][..len]), Err(IcmpError::Truncated));
        }
        assert_eq!(Echo::parse(&[0; 1481]), Err(IcmpError::TooLong));
        let mut bytes = [0; 8];
        Echo {
            kind: Kind::Reply,
            identifier: 1,
            sequence: 2,
            data: &[],
        }
        .write(&mut bytes)
        .unwrap();
        bytes[1] = 1;
        repair(&mut bytes);
        assert_eq!(Echo::parse(&bytes), Err(IcmpError::InvalidCode));
        bytes[1] = 0;
        bytes[0] = 3;
        repair(&mut bytes);
        assert_eq!(Echo::parse(&bytes), Err(IcmpError::UnsupportedType));
    }

    #[test]
    fn maximum_and_no_partial_output() {
        let mut bytes = [0xa5; 7];
        let echo = Echo {
            kind: Kind::Request,
            identifier: 1,
            sequence: 1,
            data: &[],
        };
        assert_eq!(
            echo.write(&mut bytes),
            Err(IcmpError::BufferTooSmall { required: 8 })
        );
        assert_eq!(bytes, [0xa5; 7]);
        let big = Echo {
            data: &[0; 1473],
            ..echo
        };
        assert_eq!(big.write(&mut bytes), Err(IcmpError::TooLong));
        assert_eq!(bytes, [0xa5; 7]);
        let mut maximum = [0; 1480];
        let echo = Echo {
            data: &[0; 1472],
            ..echo
        };
        assert_eq!(echo.write(&mut maximum), Ok(1480));
        assert_eq!(Echo::parse(&maximum).unwrap().data.len(), 1472);
    }

    #[test]
    fn endpoint_resolves_with_existing_arp_then_preserves_echo_reply() {
        let endpoint = Endpoint::new(ip(1), mac(1));
        let mut arp = Resolver::<2>::new(ip(1), mac(1));
        let mut left = NetworkInterface::new(Device::new(1));
        let mut scratch = Scratch::new();
        assert_eq!(
            endpoint.request(&mut left, &mut arp, request(), 0, &mut scratch),
            Ok(SendOutcome::Arp(Resolution::RequestSent))
        );
        let device = left.into_device();
        assert_eq!(
            Frame::parse(&device.sent[..device.len]).unwrap().ether_type,
            ethernet::ETHERTYPE_ARP
        );
        assert_eq!(device.count, 1);
        let mut left = NetworkInterface::new(device);
        let mut reply = [0; 60];
        ArpPacket::reply(mac(2), ip(2), mac(1), ip(1))
            .write_frame(&mut reply)
            .unwrap();
        let mut work = [0; 60];
        arp.handle_frame(&mut left, &reply, 1, &mut work).unwrap();
        assert_eq!(
            endpoint.request(&mut left, &mut arp, request(), 2, &mut scratch),
            Ok(SendOutcome::Sent)
        );
        let device = left.into_device();
        assert_eq!(device.count, 2);
        let bytes = device.sent;
        let len = device.len;
        let mut left = NetworkInterface::new(device);
        let responder = Endpoint::new(ip(2), mac(2));
        let received = responder.receive(&bytes[..len]).unwrap().unwrap();
        assert_eq!(received.peer_ip(), ip(1));
        assert_eq!(
            received.echo(),
            Echo {
                kind: Kind::Request,
                identifier: 0x1234,
                sequence: 1,
                data: b"odd!x"
            }
        );
        let mut right = NetworkInterface::new(Device::new(2));
        let mut peer_arp = Resolver::<2>::new(ip(2), mac(2));
        learn(&mut peer_arp, &mut right, 2, 1, 2);
        assert_eq!(
            responder.reply(
                &mut right,
                &mut peer_arp,
                &received,
                0x2302,
                4,
                &mut scratch
            ),
            Ok(SendOutcome::Sent)
        );
        let device = right.into_device();
        assert_eq!(device.count, 2);
        let response = endpoint
            .receive(&device.sent[..device.len])
            .unwrap()
            .unwrap();
        assert_eq!(
            response.echo(),
            Echo {
                kind: Kind::Reply,
                identifier: 0x1234,
                sequence: 1,
                data: b"odd!x"
            }
        );
        assert_eq!(
            endpoint.reply(&mut left, &mut arp, &response, 0, 5, &mut scratch),
            Err(EchoError::NotRequest)
        );
        assert_eq!(left.into_device().count, 2);
    }

    #[test]
    fn nonlocal_nonicmp_and_corrupt_echo_never_delivered() {
        let endpoint = Endpoint::new(ip(1), mac(1));
        let echo = Echo {
            kind: Kind::Request,
            identifier: 1,
            sequence: 2,
            data: b"abc",
        };
        let (nonlocal, len) = wire(2, 3, echo, PROTOCOL_ICMP);
        assert_eq!(endpoint.receive(&nonlocal[..len]), Ok(None));
        let (other, len) = wire(2, 1, echo, 17);
        assert_eq!(endpoint.receive(&other[..len]), Ok(None));
        let (mut corrupt, len) = wire(2, 1, echo, PROTOCOL_ICMP);
        corrupt[14 + 20 + 2] ^= 1;
        assert_eq!(
            endpoint.receive(&corrupt[..len]),
            Err(EchoError::Icmp(IcmpError::Checksum))
        );
        let (mut fragment, len) = wire(2, 1, echo, PROTOCOL_ICMP);
        fragment[14 + 6] = 0x20;
        assert_eq!(
            endpoint.receive(&fragment[..len]),
            Err(EchoError::Ipv4(Ipv4Error::Fragmented))
        );
        let (mut broadcast, len) = wire(2, 1, echo, PROTOCOL_ICMP);
        broadcast[..6].fill(255);
        assert_eq!(endpoint.receive(&broadcast[..len]), Ok(None));
    }

    #[test]
    fn rejects_wrong_binding_address_and_oversize_before_arp() {
        let endpoint = Endpoint::new(ip(1), mac(1));
        let mut arp = Resolver::<2>::new(ip(1), mac(1));
        let mut interface = NetworkInterface::new(Device::new(1));
        let mut scratch = Scratch::new();
        let large = Request {
            data: &[0; 1473],
            ..request()
        };
        assert_eq!(
            endpoint.request(&mut interface, &mut arp, large, 0, &mut scratch),
            Err(EchoError::Icmp(IcmpError::TooLong))
        );
        let mut wrong = Resolver::<2>::new(ip(3), mac(1));
        assert_eq!(
            endpoint.request(&mut interface, &mut wrong, request(), 0, &mut scratch),
            Err(EchoError::WrongInterface)
        );
        let self_target = Request {
            peer: ip(1),
            ..request()
        };
        assert_eq!(
            endpoint.request(&mut interface, &mut arp, self_target, 0, &mut scratch),
            Err(EchoError::AddressMismatch)
        );
        assert_eq!(interface.into_device().count, 0);
    }

    #[test]
    fn reply_checks_resolved_arp_mac_and_propagates_busy() {
        let endpoint = Endpoint::new(ip(1), mac(1));
        let mut arp = Resolver::<2>::new(ip(1), mac(1));
        let mut interface = NetworkInterface::new(Device::new(1));
        let mut scratch = Scratch::new();
        learn(&mut arp, &mut interface, 1, 2, 0);
        let echo = Echo {
            kind: Kind::Request,
            identifier: 1,
            sequence: 2,
            data: b"x",
        };
        let (mut bytes, len) = wire(2, 1, echo, PROTOCOL_ICMP);
        bytes[11] = 3;
        let received = endpoint.receive(&bytes[..len]).unwrap().unwrap();
        assert_eq!(
            endpoint.reply(&mut interface, &mut arp, &received, 0, 2, &mut scratch),
            Err(EchoError::AddressMismatch)
        );
        let mut device = interface.into_device();
        assert_eq!(device.count, 1);
        device.busy = true;
        let mut interface = NetworkInterface::new(device);
        assert_eq!(
            endpoint.request(&mut interface, &mut arp, request(), 3, &mut scratch),
            Err(EchoError::Network(NetworkError::WouldBlock))
        );
        assert_eq!(interface.into_device().count, 1);
    }
}
