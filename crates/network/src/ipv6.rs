//! Ограниченный IPv6 wire-слой: фиксированный заголовок и статический
//! unicast-сосед. Не реализует протоколы верхнего уровня или маршрутизацию.

use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface, ethernet};

pub const HEADER_LEN: usize = 40;
pub const MAX_PACKET_LEN: usize = ethernet::MAX_FRAME_LEN - crate::ETHERNET_HEADER_LEN;
pub const MAX_PAYLOAD_LEN: usize = MAX_PACKET_LEN - HEADER_LEN;
pub const NEXT_HEADER_EXPERIMENTAL: u8 = 253;
pub const NEXT_HEADER_NO_NEXT: u8 = 59;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Truncated,
    TooLong,
    Version,
    InvalidLength,
    UnsupportedNextHeader,
    InvalidHopLimit,
    InvalidFlowLabel,
    InvalidAddress,
    BufferTooSmall { required: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address([u8; 16]);

impl Address {
    /// Только локальный wire unicast: без multicast, unspecified, loopback
    /// и IPv4-embedded адресов. Это ограничение профиля, не полный IPv6 API.
    pub fn new(bytes: [u8; 16]) -> Result<Self, Error> {
        if bytes[0] == 0xff
            || bytes[..12] == [0; 12]
            || (bytes[..10] == [0; 10] && bytes[10..12] == [0xff; 2])
        {
            return Err(Error::InvalidAddress);
        }
        Ok(Self(bytes))
    }

    pub const fn octets(self) -> [u8; 16] {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub source: Address,
    pub destination: Address,
    pub traffic_class: u8,
    pub flow_label: u32,
    pub next_header: u8,
    pub hop_limit: u8,
}

/// Internal destination used only by the NDP codec. Public Address/Peer
/// retain their original unicast-only contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireDestination {
    Unicast(Address),
    SolicitedNode(Address),
}
impl WireDestination {
    pub(crate) fn octets(self) -> [u8; 16] {
        match self {
            Self::Unicast(addr) => addr.octets(),
            Self::SolicitedNode(target) => solicited_node(target),
        }
    }
}
pub(crate) fn solicited_node(target: Address) -> [u8; 16] {
    let a = target.octets();
    [
        0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, a[13], a[14], a[15],
    ]
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WireHeader {
    pub source: Address,
    pub destination: [u8; 16],
    pub traffic_class: u8,
    pub flow_label: u32,
    pub next_header: u8,
    pub hop_limit: u8,
}

fn validate_header(next: u8, hop: u8, flow: u32, payload_len: usize) -> Result<(), Error> {
    if payload_len > MAX_PAYLOAD_LEN {
        return Err(Error::TooLong);
    }
    if hop == 0 {
        return Err(Error::InvalidHopLimit);
    }
    if flow > 0x000f_ffff {
        return Err(Error::InvalidFlowLabel);
    }
    match next {
        6 | 17 | 58 | NEXT_HEADER_EXPERIMENTAL | 254 if payload_len != 0 => Ok(()),
        NEXT_HEADER_NO_NEXT if payload_len == 0 => Ok(()),
        6 | 17 | 58 | NEXT_HEADER_EXPERIMENTAL | 254 | NEXT_HEADER_NO_NEXT => {
            Err(Error::InvalidLength)
        }
        _ => Err(Error::UnsupportedNextHeader),
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawHeader {
    source: [u8; 16],
    destination: [u8; 16],
    traffic_class: u8,
    flow_label: u32,
    next_header: u8,
    hop_limit: u8,
}
/// Shared private wire structure; each protocol must impose its own address
/// policy before returning a packet. No public raw header interface.
fn parse_raw(bytes: &[u8]) -> Result<(RawHeader, &[u8]), Error> {
    if bytes.len() < HEADER_LEN {
        return Err(Error::Truncated);
    }
    if bytes[0] >> 4 != 6 {
        return Err(Error::Version);
    }
    let length = usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
    if length > MAX_PAYLOAD_LEN {
        return Err(Error::TooLong);
    }
    if bytes.len() < HEADER_LEN + length {
        return Err(Error::Truncated);
    }
    if bytes.len() != HEADER_LEN + length {
        return Err(Error::InvalidLength);
    }
    let prefix = u32::from_be_bytes(bytes[..4].try_into().unwrap());
    let h = RawHeader {
        source: bytes[8..24].try_into().unwrap(),
        destination: bytes[24..40].try_into().unwrap(),
        traffic_class: ((prefix >> 20) & 0xff) as u8,
        flow_label: prefix & 0x000f_ffff,
        next_header: bytes[6],
        hop_limit: bytes[7],
    };
    Ok((h, &bytes[HEADER_LEN..]))
}
pub(crate) fn parse_wire(
    bytes: &[u8],
    solicited_target: Option<Address>,
) -> Result<(WireHeader, &[u8]), Error> {
    let (h, payload) = parse_raw(bytes)?;
    let source = Address::new(h.source)?;
    if Address::new(h.destination).is_err()
        && !(solicited_target.is_some_and(|target| solicited_node(target) == h.destination)
            && h.next_header == 58
            && h.hop_limit == 255)
    {
        return Err(Error::InvalidAddress);
    }
    validate_header(h.next_header, h.hop_limit, h.flow_label, payload.len())?;
    Ok((
        WireHeader {
            source,
            destination: h.destination,
            traffic_class: h.traffic_class,
            flow_label: h.flow_label,
            next_header: h.next_header,
            hop_limit: h.hop_limit,
        },
        payload,
    ))
}
fn write_raw(
    source: [u8; 16],
    destination: [u8; 16],
    tc: u8,
    flow: u32,
    next: u8,
    hop: u8,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, Error> {
    validate_header(next, hop, flow, payload.len())?;
    let n = HEADER_LEN + payload.len();
    if out.len() < n {
        return Err(Error::BufferTooSmall { required: n });
    }
    let prefix = (6_u32 << 28) | (u32::from(tc) << 20) | flow;
    out[..4].copy_from_slice(&prefix.to_be_bytes());
    out[4..6].copy_from_slice(&(payload.len() as u16).to_be_bytes());
    out[6] = next;
    out[7] = hop;
    out[8..24].copy_from_slice(&source);
    out[24..40].copy_from_slice(&destination);
    out[HEADER_LEN..n].copy_from_slice(payload);
    Ok(n)
}
pub(crate) fn write_wire(
    source: Address,
    destination: WireDestination,
    tc: u8,
    flow: u32,
    next: u8,
    hop: u8,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, Error> {
    validate_header(next, hop, flow, payload.len())?;
    if matches!(destination, WireDestination::SolicitedNode(_)) && (next != 58 || hop != 255) {
        return Err(Error::InvalidAddress);
    }
    write_raw(
        source.octets(),
        destination.octets(),
        tc,
        flow,
        next,
        hop,
        payload,
        out,
    )
}
/// Common IPv6 upper-layer checksum (40-byte even pseudoheader). Used by
/// ICMPv6 and the private DHCPv6 UDP path, not an exposed socket interface.
pub(crate) fn transport_checksum(
    source: [u8; 16],
    destination: [u8; 16],
    protocol: u8,
    bytes: &[u8],
) -> u16 {
    debug_assert!(bytes.len() <= MAX_PAYLOAD_LEN);
    let mut pseudo = [0; 40];
    pseudo[..16].copy_from_slice(&source);
    pseudo[16..32].copy_from_slice(&destination);
    pseudo[32..36].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    pseudo[39] = protocol;
    let sum = u32::from(!crate::ipv4::checksum(&pseudo)) + u32::from(!crate::ipv4::checksum(bytes));
    !(((sum & 0xffff) + (sum >> 16)) as u16)
}
pub(crate) const DHCPV6_SERVERS: [u8; 16] = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2];
/// Only DHCPv6 client multicast UDP 546→547 from link-local, never general
/// multicast or an IPv6 UDP socket. The caller validates the datagram.
pub(crate) fn write_dhcpv6(
    source: Address,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, Error> {
    if !is_link_local(source) || payload.get(..4) != Some(&[2, 34, 2, 35]) {
        return Err(Error::InvalidAddress);
    }
    write_raw(source.octets(), DHCPV6_SERVERS, 0, 0, 17, 1, payload, out)
}
pub(crate) const ALL_NODES: [u8; 16] = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
pub(crate) const ALL_ROUTERS: [u8; 16] = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
pub(crate) fn write_dad(
    target: Address,
    payload: &[u8; 24],
    out: &mut [u8],
) -> Result<usize, Error> {
    if payload[0] != 135 || payload[8..24] != target.octets() {
        return Err(Error::InvalidAddress);
    }
    write_raw([0; 16], solicited_node(target), 0, 0, 58, 255, payload, out)
}
pub(crate) fn write_rs(
    source: Address,
    payload: &[u8; 16],
    out: &mut [u8],
) -> Result<usize, Error> {
    if payload[0] != 133 || !is_link_local(source) {
        return Err(Error::InvalidAddress);
    }
    write_raw(source.octets(), ALL_ROUTERS, 0, 0, 58, 255, payload, out)
}
pub(crate) fn is_link_local(addr: Address) -> bool {
    addr.octets()[..8] == [0xfe, 0x80, 0, 0, 0, 0, 0, 0]
}
/// DAD accepts only an optionless NS from unspecified source at the target's
/// solicited-node address, or a unicast-source NA at all-nodes. Message/body,
/// Ethernet and checksum validation remain the SLAAC client's responsibility.
pub(crate) fn parse_dad(
    bytes: &[u8],
    target: Address,
) -> Result<([u8; 16], [u8; 16], &[u8]), Error> {
    let (h, p) = parse_raw(bytes)?;
    validate_header(h.next_header, h.hop_limit, h.flow_label, p.len())?;
    if h.next_header != 58 || h.hop_limit != 255 {
        return Err(Error::InvalidAddress);
    }
    match p.first().copied() {
        Some(135) if h.source == [0; 16] && h.destination == solicited_node(target) => {}
        Some(136) if Address::new(h.source).is_ok() && h.destination == ALL_NODES => {}
        _ => return Err(Error::InvalidAddress),
    }
    Ok((h.source, h.destination, p))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet<'a> {
    pub header: Header,
    pub payload: &'a [u8],
}
impl<'a> Packet<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let (h, payload) = parse_wire(bytes, None)?;
        Ok(Self {
            header: Header {
                source: h.source,
                destination: Address::new(h.destination)?,
                traffic_class: h.traffic_class,
                flow_label: h.flow_label,
                next_header: h.next_header,
                hop_limit: h.hop_limit,
            },
            payload,
        })
    }
}
pub fn write_packet(header: Header, payload: &[u8], output: &mut [u8]) -> Result<usize, Error> {
    write_wire(
        header.source,
        WireDestination::Unicast(header.destination),
        header.traffic_class,
        header.flow_label,
        header.next_header,
        header.hop_limit,
        payload,
        output,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerError {
    Packet(Error),
    Frame(ethernet::EthernetError),
    Network(NetworkError),
    Interface,
    WrongEtherType,
    WrongPeer,
    Padding,
}

/// Явно заданная пара on-link адресов и MAC. Не создаёт кэш, маршрут,
/// не выполняет Neighbor Discovery и не меняет конфигурацию интерфейса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    local: Address,
    local_mac: MacAddress,
    remote: Address,
    remote_mac: MacAddress,
}

impl Peer {
    pub fn new(
        local: Address,
        local_mac: MacAddress,
        remote: Address,
        remote_mac: MacAddress,
    ) -> Result<Self, PeerError> {
        if local == remote || local_mac == remote_mac {
            return Err(PeerError::WrongPeer);
        }
        Ok(Self {
            local,
            local_mac,
            remote,
            remote_mac,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send<D: NetworkDevice>(
        self,
        interface: &mut NetworkInterface<D>,
        next_header: u8,
        traffic_class: u8,
        flow_label: u32,
        hop_limit: u8,
        payload: &[u8],
        packet: &mut [u8],
        frame: &mut [u8],
    ) -> Result<(), PeerError> {
        if interface.info().mac_address() != self.local_mac {
            return Err(PeerError::Interface);
        }
        let length = write_packet(
            Header {
                source: self.local,
                destination: self.remote,
                next_header,
                traffic_class,
                flow_label,
                hop_limit,
            },
            payload,
            packet,
        )
        .map_err(PeerError::Packet)?;
        let frame_len = ethernet::write_frame(
            self.remote_mac.octets(),
            self.local_mac,
            ethernet::ETHERTYPE_IPV6,
            &packet[..length],
            frame,
        )
        .map_err(PeerError::Frame)?;
        interface
            .transmit(&frame[..frame_len])
            .map_err(PeerError::Network)
    }

    /// Получение из уже принятого Ethernet кадра. Только канонический
    /// нулевой padding до Ethernet 60 B (не часть IPv6 payload).
    pub fn receive<'a>(self, bytes: &'a [u8]) -> Result<Packet<'a>, PeerError> {
        let frame = ethernet::Frame::parse(bytes).map_err(PeerError::Frame)?;
        if frame.ether_type != ethernet::ETHERTYPE_IPV6 {
            return Err(PeerError::WrongEtherType);
        }
        if frame.source != self.remote_mac || frame.destination != self.local_mac.octets() {
            return Err(PeerError::WrongPeer);
        }
        let payload = frame.payload;
        if payload.len() < HEADER_LEN {
            return Err(PeerError::Packet(Error::Truncated));
        }
        let length = HEADER_LEN + usize::from(u16::from_be_bytes([payload[4], payload[5]]));
        if length > MAX_PACKET_LEN {
            return Err(PeerError::Packet(Error::TooLong));
        }
        if payload.len() < length {
            return Err(PeerError::Packet(Error::Truncated));
        }
        let packet = Packet::parse(&payload[..length]).map_err(PeerError::Packet)?;
        let wire_len = (crate::ETHERNET_HEADER_LEN + length).max(ethernet::MIN_WIRE_FRAME_LEN);
        if bytes.len() != wire_len || payload[length..].iter().any(|byte| *byte != 0) {
            return Err(PeerError::Padding);
        }
        if packet.header.source != self.remote || packet.header.destination != self.local {
            return Err(PeerError::WrongPeer);
        }
        Ok(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkState, NetworkDeviceInfo};

    fn ip(last: u8) -> Address {
        Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, last]).unwrap()
    }
    fn mac(last: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, last]).unwrap()
    }
    fn header() -> Header {
        Header {
            source: ip(1),
            destination: ip(2),
            traffic_class: 0xab,
            flow_label: 0x54321,
            next_header: NEXT_HEADER_EXPERIMENTAL,
            hop_limit: 64,
        }
    }

    #[test]
    fn exact_header_fields_network_order_and_payload() {
        let hdr = header();
        let mut bytes = [0xa5; 44];
        assert_eq!(write_packet(hdr, b"abc", &mut bytes), Ok(43));
        assert_eq!(&bytes[..8], &[0x6a, 0xb5, 0x43, 0x21, 0, 3, 253, 64]);
        assert_eq!(&bytes[8..24], &hdr.source.octets());
        assert_eq!(&bytes[24..40], &hdr.destination.octets());
        assert_eq!(bytes[43], 0xa5);
        assert_eq!(
            Packet::parse(&bytes[..43]),
            Ok(Packet {
                header: hdr,
                payload: b"abc"
            })
        );
    }

    #[test]
    fn address_profile_rejects_unspecified_loopback_multicast_embedded() {
        assert_eq!(Address::new([0; 16]), Err(Error::InvalidAddress));
        let mut addr = [0; 16];
        addr[15] = 1;
        assert_eq!(Address::new(addr), Err(Error::InvalidAddress));
        addr[0] = 0xff;
        assert_eq!(Address::new(addr), Err(Error::InvalidAddress));
        addr[0] = 0;
        addr[10..12].fill(0xff);
        assert_eq!(Address::new(addr), Err(Error::InvalidAddress));
        addr = ip(2).octets();
        addr[0..2].copy_from_slice(&[0xfe, 0x80]);
        assert!(Address::new(addr).is_ok());
    }

    #[test]
    fn malformed_length_version_and_extensions_are_not_parsed() {
        let mut bytes = [0; 44];
        write_packet(header(), b"abc", &mut bytes).unwrap();
        for len in 0..43 {
            assert_eq!(Packet::parse(&bytes[..len]), Err(Error::Truncated));
        }
        assert_eq!(Packet::parse(&bytes), Err(Error::InvalidLength));
        bytes[4..6].copy_from_slice(&1461_u16.to_be_bytes());
        assert_eq!(Packet::parse(&bytes[..43]), Err(Error::TooLong));
        bytes[4..6].copy_from_slice(&3_u16.to_be_bytes());
        for next in [0, 43, 44, 50, 51, 60, 135, 255] {
            bytes[6] = next;
            assert_eq!(
                Packet::parse(&bytes[..43]),
                Err(Error::UnsupportedNextHeader)
            );
        }
        bytes[6] = 253;
        bytes[7] = 0;
        assert_eq!(Packet::parse(&bytes[..43]), Err(Error::InvalidHopLimit));
        bytes[7] = 64;
        bytes[0] = 0x40;
        assert_eq!(Packet::parse(&bytes[..43]), Err(Error::Version));
    }

    #[test]
    fn serializer_preserves_buffer_on_invalid_input_and_short_output() {
        let mut bytes = [0xa5; 42];
        let mut hdr = header();
        assert_eq!(
            write_packet(hdr, b"abc", &mut bytes),
            Err(Error::BufferTooSmall { required: 43 })
        );
        hdr.flow_label = 0x100000;
        assert_eq!(
            write_packet(hdr, b"abc", &mut bytes),
            Err(Error::InvalidFlowLabel)
        );
        hdr.flow_label = 0;
        hdr.hop_limit = 0;
        assert_eq!(
            write_packet(hdr, b"abc", &mut bytes),
            Err(Error::InvalidHopLimit)
        );
        hdr.hop_limit = 1;
        assert_eq!(
            write_packet(hdr, &[0; MAX_PAYLOAD_LEN + 1], &mut bytes),
            Err(Error::TooLong)
        );
        hdr.next_header = 59;
        assert_eq!(
            write_packet(hdr, b"abc", &mut bytes),
            Err(Error::InvalidLength)
        );
        assert_eq!(bytes, [0xa5; 42]);
        assert_eq!(write_packet(hdr, b"", &mut bytes), Ok(40));
        assert_eq!(
            Packet::parse(&bytes[..40]),
            Ok(Packet {
                header: hdr,
                payload: b""
            })
        );
        hdr.next_header = 253;
        assert_eq!(
            write_packet(hdr, b"", &mut bytes),
            Err(Error::InvalidLength)
        );
    }

    #[test]
    fn max_packet_is_bounded() {
        let mut bytes = [0; MAX_PACKET_LEN];
        let payload = [0x5a; MAX_PAYLOAD_LEN];
        assert_eq!(
            write_packet(header(), &payload, &mut bytes),
            Ok(MAX_PACKET_LEN)
        );
        assert_eq!(Packet::parse(&bytes).unwrap().payload, &payload);
    }

    struct Device {
        mac: MacAddress,
        busy: bool,
        frame: [u8; 64],
        len: usize,
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(self.mac, self.frame.len()).unwrap()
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
            self.frame[..frame.len()].copy_from_slice(frame);
            self.len = frame.len();
            Ok(())
        }
    }

    #[test]
    fn peer_transmit_reuses_interface_nonblocking_and_ethernet_padding() {
        let peer = Peer::new(ip(1), mac(1), ip(2), mac(2)).unwrap();
        let reverse = Peer::new(ip(2), mac(2), ip(1), mac(1)).unwrap();
        let mut device = NetworkInterface::new(Device {
            mac: mac(1),
            busy: true,
            frame: [0; 64],
            len: 0,
        });
        let mut packet = [0; 64];
        let mut frame = [0; 64];
        assert_eq!(
            peer.send(
                &mut device,
                253,
                0xab,
                0x54321,
                64,
                b"a",
                &mut packet,
                &mut frame
            ),
            Err(PeerError::Network(NetworkError::WouldBlock))
        );
        let mut dev = device.into_device();
        assert_eq!(dev.len, 0);
        dev.busy = false;
        let mut device = NetworkInterface::new(dev);
        assert_eq!(
            peer.send(
                &mut device,
                253,
                0xab,
                0x54321,
                64,
                b"a",
                &mut packet,
                &mut frame
            ),
            Ok(())
        );
        let dev = device.into_device();
        assert_eq!(dev.len, 60);
        let received = reverse.receive(&dev.frame[..60]).unwrap();
        assert_eq!(received.header, header());
        assert_eq!(received.payload, b"a");
    }

    #[test]
    fn peer_rejects_foreign_mac_ip_type_padding_and_interface() {
        let peer = Peer::new(ip(1), mac(1), ip(2), mac(2)).unwrap();
        let reverse = Peer::new(ip(2), mac(2), ip(1), mac(1)).unwrap();
        assert_eq!(
            Peer::new(ip(1), mac(1), ip(1), mac(2)),
            Err(PeerError::WrongPeer)
        );
        let mut device = NetworkInterface::new(Device {
            mac: mac(1),
            busy: false,
            frame: [0; 64],
            len: 0,
        });
        let mut packet = [0; 64];
        let mut frame = [0; 64];
        assert_eq!(
            reverse.send(&mut device, 253, 0, 0, 64, b"a", &mut packet, &mut frame),
            Err(PeerError::Interface)
        );
        peer.send(&mut device, 253, 0, 0, 64, b"a", &mut packet, &mut frame)
            .unwrap();
        assert_eq!(peer.receive(&frame[..60]), Err(PeerError::WrongPeer));
        frame[12..14].copy_from_slice(&ethernet::ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(
            reverse.receive(&frame[..60]),
            Err(PeerError::WrongEtherType)
        );
        frame[12..14].copy_from_slice(&ethernet::ETHERTYPE_IPV6.to_be_bytes());
        frame[37] = 9; // last octet of source
        assert_eq!(reverse.receive(&frame[..60]), Err(PeerError::WrongPeer));
        frame[37] = 1;
        frame[59] = 1;
        assert_eq!(reverse.receive(&frame[..60]), Err(PeerError::Padding));
        frame[59] = 0;
        assert_eq!(reverse.receive(&frame[..61]), Err(PeerError::Padding));
        assert!(reverse.receive(&frame[..60]).is_ok());
    }
}
