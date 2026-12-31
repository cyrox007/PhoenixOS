//! Ограниченный UDP поверх локального IPv4, без сокетов, очередей и кучи.
use crate::arp::{ArpError, Ipv4Address, Resolution, Resolver};
use crate::ethernet::{self, ETHERTYPE_IPV4, EthernetError, Frame};
use crate::ipv4::{self, Ipv4Error, PROTOCOL_UDP};
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface};
use core::num::NonZeroU16;

pub const HEADER_LEN: usize = 8;
pub const MAX_DATA_LEN: usize = ipv4::MAX_PAYLOAD_LEN - HEADER_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpError {
    Truncated,
    TooLong,
    InvalidLength,
    InvalidDestinationPort,
    Checksum,
    BufferTooSmall { required: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Datagram<'a> {
    /// Ноль допустим в IPv4 UDP, когда исходный порт не задан.
    pub source_port: u16,
    pub destination_port: NonZeroU16,
    pub data: &'a [u8],
}

impl<'a> Datagram<'a> {
    pub fn parse(
        source: Ipv4Address,
        destination: Ipv4Address,
        bytes: &'a [u8],
    ) -> Result<Self, UdpError> {
        Self::parse_wire(source.octets(), destination.octets(), bytes)
    }

    pub(crate) fn parse_wire(
        source: [u8; 4],
        destination: [u8; 4],
        bytes: &'a [u8],
    ) -> Result<Self, UdpError> {
        if bytes.len() < HEADER_LEN {
            return Err(UdpError::Truncated);
        }
        if bytes.len() > ipv4::MAX_PAYLOAD_LEN {
            return Err(UdpError::TooLong);
        }
        let length = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
        // Строгий локальный профиль: UDP length равна IPv4 payload, не Ethernet padding.
        if length < HEADER_LEN || length != bytes.len() {
            return Err(UdpError::InvalidLength);
        }
        let destination_port = NonZeroU16::new(u16::from_be_bytes([bytes[2], bytes[3]]))
            .ok_or(UdpError::InvalidDestinationPort)?;
        // IPv4 UDP допускает отсутствие checksum (wire value zero). Исходящие
        // пакеты всегда содержат checksum; вычисленный ноль кодируется 0xffff.
        if bytes[6..8] != [0, 0]
            && ipv4::transport_checksum_wire(source, destination, PROTOCOL_UDP, bytes) != 0
        {
            return Err(UdpError::Checksum);
        }
        Ok(Self {
            source_port: u16::from_be_bytes([bytes[0], bytes[1]]),
            destination_port,
            data: &bytes[HEADER_LEN..],
        })
    }

    pub fn write(
        self,
        source: Ipv4Address,
        destination: Ipv4Address,
        output: &mut [u8],
    ) -> Result<usize, UdpError> {
        self.write_wire(source.octets(), destination.octets(), output)
    }

    pub(crate) fn write_wire(
        self,
        source: [u8; 4],
        destination: [u8; 4],
        output: &mut [u8],
    ) -> Result<usize, UdpError> {
        if self.data.len() > MAX_DATA_LEN {
            return Err(UdpError::TooLong);
        }
        let length = HEADER_LEN + self.data.len();
        if output.len() < length {
            return Err(UdpError::BufferTooSmall { required: length });
        }
        output[..2].copy_from_slice(&self.source_port.to_be_bytes());
        output[2..4].copy_from_slice(&self.destination_port.get().to_be_bytes());
        output[4..6].copy_from_slice(&(length as u16).to_be_bytes());
        output[6..8].fill(0);
        output[8..length].copy_from_slice(self.data);
        let sum =
            ipv4::transport_checksum_wire(source, destination, PROTOCOL_UDP, &output[..length]);
        output[6..8].copy_from_slice(&(if sum == 0 { 0xffff } else { sum }).to_be_bytes());
        Ok(length)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointError {
    Ethernet(EthernetError),
    Ipv4(Ipv4Error),
    Udp(UdpError),
    Arp(ArpError),
    Network(NetworkError),
    WrongInterface,
    AddressMismatch,
}
impl From<EthernetError> for EndpointError {
    fn from(error: EthernetError) -> Self {
        Self::Ethernet(error)
    }
}
impl From<Ipv4Error> for EndpointError {
    fn from(error: Ipv4Error) -> Self {
        Self::Ipv4(error)
    }
}
impl From<UdpError> for EndpointError {
    fn from(error: UdpError) -> Self {
        Self::Udp(error)
    }
}
impl From<ArpError> for EndpointError {
    fn from(error: ArpError) -> Self {
        Self::Arp(error)
    }
}
impl From<NetworkError> for EndpointError {
    fn from(error: NetworkError) -> Self {
        Self::Network(error)
    }
}

/// Буферы принадлежат вызывающему и могут повторно использоваться.
/// Нет скрытого копирования пакетов в долгоживущую очередь.
pub struct Scratch {
    message: [u8; ipv4::MAX_PAYLOAD_LEN],
    ipv4: [u8; ipv4::MAX_PACKET_LEN],
    ethernet: [u8; ethernet::MAX_FRAME_LEN],
}
impl Scratch {
    pub const fn new() -> Self {
        Self {
            message: [0; ipv4::MAX_PAYLOAD_LEN],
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
    /// ARP уже начал/продолжает разрешение. UDP ещё не отправлен.
    /// Вызывающий может повторить запрос/ответ, если буфер всё ещё доступен.
    Arp(Resolution),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received<'a> {
    pub peer_ip: Ipv4Address,
    pub peer_mac: MacAddress,
    pub datagram: Datagram<'a>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    pub peer: Ipv4Address,
    pub destination_port: NonZeroU16,
    pub ip_id: u16,
    pub data: &'a [u8],
}

pub struct Endpoint {
    pinned_peer: Option<MacAddress>,
    local_ip: Ipv4Address,
    local_mac: MacAddress,
    port: NonZeroU16,
}
impl Endpoint {
    pub const fn new(local_ip: Ipv4Address, local_mac: MacAddress, port: NonZeroU16) -> Self {
        Self {
            pinned_peer: None,
            local_ip,
            local_mac,
            port,
        }
    }

    pub(crate) const fn with_pinned_peer(mut self, mac: MacAddress) -> Self {
        self.pinned_peer = Some(mac);
        self
    }

    /// Демультиплексирование единственного endpoint по MAC/IP/protocol/port.
    /// Полученные данные не аутентифицируют отправителя.
    pub fn receive<'a>(&self, input: &'a [u8]) -> Result<Option<Received<'a>>, EndpointError> {
        let frame = Frame::parse(input)?;
        if frame.ether_type != ETHERTYPE_IPV4 || frame.destination != self.local_mac.octets() {
            return Ok(None);
        }
        let packet = ipv4::Packet::parse(frame.payload)?;
        if packet.header.destination != self.local_ip || packet.header.protocol != PROTOCOL_UDP {
            return Ok(None);
        }
        if packet.header.source == self.local_ip || frame.source == self.local_mac {
            return Err(EndpointError::AddressMismatch);
        }
        let datagram = Datagram::parse(
            packet.header.source,
            packet.header.destination,
            packet.payload,
        )?;
        if datagram.destination_port != self.port {
            return Ok(None);
        }
        Ok(Some(Received {
            peer_ip: packet.header.source,
            peer_mac: frame.source,
            datagram,
        }))
    }

    pub fn send<D: NetworkDevice, const N: usize>(
        &self,
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<N>,
        request: Request<'_>,
        now: u64,
        scratch: &mut Scratch,
    ) -> Result<SendOutcome, EndpointError> {
        if interface.info().mac_address() != self.local_mac
            || arp.local_mac() != self.local_mac
            || arp.local_ip() != self.local_ip
        {
            return Err(EndpointError::WrongInterface);
        }
        if request.peer == self.local_ip {
            return Err(EndpointError::AddressMismatch);
        }
        let datagram = Datagram {
            source_port: self.port.get(),
            destination_port: request.destination_port,
            data: request.data,
        };
        let message_len = datagram.write(self.local_ip, request.peer, &mut scratch.message)?;
        let peer_mac = match arp.resolve(interface, request.peer, now, &mut scratch.ethernet)? {
            Resolution::Resolved(mac) => mac,
            other => return Ok(SendOutcome::Arp(other)),
        };
        if self
            .pinned_peer
            .is_some_and(|expected| expected != peer_mac)
        {
            return Err(EndpointError::AddressMismatch);
        }
        let packet_len = ipv4::write_packet(
            ipv4::Header {
                source: self.local_ip,
                destination: request.peer,
                identification: request.ip_id,
                ttl: 64,
                protocol: PROTOCOL_UDP,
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
    fn ip(n: u8) -> Ipv4Address {
        Ipv4Address::new([192, 0, 2, n]).unwrap()
    }
    fn mac(n: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn port(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }
    fn sample(data: &[u8]) -> Datagram<'_> {
        Datagram {
            source_port: 9000,
            destination_port: port(9001),
            data,
        }
    }

    #[test]
    fn exact_known_odd_and_even_checksum_round_trip() {
        for (data, expected) in [
            (&b"abc"[..], 0x7120_u16),
            (&b"abcd"[..], 0x70ba),
            (&b""[..], 0x3589),
        ] {
            let mut out = [0xa5; 16];
            let n = sample(data).write(ip(1), ip(2), &mut out).unwrap();
            assert_eq!(&out[..6], &[0x23, 0x28, 0x23, 0x29, 0, n as u8]);
            assert_eq!(&out[6..8], &expected.to_be_bytes());
            assert_eq!(Datagram::parse(ip(1), ip(2), &out[..n]), Ok(sample(data)));
            assert!(out[n..].iter().all(|b| *b == 0xa5));
            assert_eq!(
                Datagram::parse(ip(1), ip(3), &out[..n]),
                Err(UdpError::Checksum)
            );
        }
    }
    #[test]
    fn zero_checksum_and_computed_zero_are_distinct() {
        let mut out = [0; 10];
        let d = sample(&[0, 0]);
        d.write(ip(1), ip(2), &mut out).unwrap();
        let data = [out[6], out[7]];
        sample(&data).write(ip(1), ip(2), &mut out).unwrap();
        assert_eq!(&out[6..8], &[255, 255]);
        assert_eq!(Datagram::parse(ip(1), ip(2), &out), Ok(sample(&data)));
        out[6..8].fill(0);
        assert!(Datagram::parse(ip(1), ip(2), &out).is_ok());
    }
    #[test]
    fn all_truncations_lengths_port_checksum_and_buffer_bounds() {
        let mut out = [0; 11];
        sample(b"abc").write(ip(1), ip(2), &mut out).unwrap();
        for n in 0..8 {
            assert_eq!(
                Datagram::parse(ip(1), ip(2), &out[..n]),
                Err(UdpError::Truncated)
            );
        }
        for n in 8..11 {
            assert_eq!(
                Datagram::parse(ip(1), ip(2), &out[..n]),
                Err(UdpError::InvalidLength)
            );
        }
        let mut bad = out;
        bad[2..4].fill(0);
        assert_eq!(
            Datagram::parse(ip(1), ip(2), &bad),
            Err(UdpError::InvalidDestinationPort)
        );
        bad = out;
        bad[10] ^= 1;
        assert_eq!(Datagram::parse(ip(1), ip(2), &bad), Err(UdpError::Checksum));
        let mut tiny = [0xa5; 7];
        assert_eq!(
            sample(b"").write(ip(1), ip(2), &mut tiny),
            Err(UdpError::BufferTooSmall { required: 8 })
        );
        assert_eq!(
            sample(&[0; 1473]).write(ip(1), ip(2), &mut tiny),
            Err(UdpError::TooLong)
        );
        assert_eq!(tiny, [0xa5; 7]);
        let mut max = [0; 1480];
        assert_eq!(sample(&[0; 1472]).write(ip(1), ip(2), &mut max), Ok(1480));
        assert_eq!(
            Datagram::parse(ip(1), ip(2), &max).unwrap().data.len(),
            1472
        );
    }
    #[test]
    fn only_bound_destination_port_and_valid_ipv4_delivered() {
        let endpoint = Endpoint::new(ip(2), mac(2), port(9001));
        let mut udp = [0; 1480];
        let n = sample(b"abc").write(ip(1), ip(2), &mut udp).unwrap();
        let mut packet = [0; 1500];
        let p = ipv4::write_packet(
            ipv4::Header {
                source: ip(1),
                destination: ip(2),
                identification: 1,
                ttl: 64,
                protocol: PROTOCOL_UDP,
                traffic_class: 0,
                dont_fragment: true,
            },
            &udp[..n],
            &mut packet,
        )
        .unwrap();
        let mut frame = [0; 1514];
        let f = ethernet::write_frame(
            mac(2).octets(),
            mac(1),
            ETHERTYPE_IPV4,
            &packet[..p],
            &mut frame,
        )
        .unwrap();
        assert_eq!(
            endpoint.receive(&frame[..f]).unwrap().unwrap().datagram,
            sample(b"abc")
        );
        assert_eq!(
            Endpoint::new(ip(2), mac(2), port(9002)).receive(&frame[..f]),
            Ok(None)
        );
        assert_eq!(
            Endpoint::new(ip(3), mac(2), port(9001)).receive(&frame[..f]),
            Ok(None)
        );
        frame[20] = 0x20;
        assert_eq!(
            endpoint.receive(&frame[..f]),
            Err(EndpointError::Ipv4(Ipv4Error::Fragmented))
        );
    }
}
