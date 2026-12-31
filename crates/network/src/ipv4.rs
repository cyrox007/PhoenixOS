//! Минимальный IPv4 без опций, фрагментации, маршрутизации и кучи.

use crate::arp::Ipv4Address;

pub const HEADER_LEN: usize = 20;
pub const MAX_PACKET_LEN: usize = 1500;
pub const MAX_PAYLOAD_LEN: usize = MAX_PACKET_LEN - HEADER_LEN;
pub const PROTOCOL_ICMP: u8 = 1;
pub const PROTOCOL_UDP: u8 = 17;
pub const PROTOCOL_TCP: u8 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipv4Error {
    Truncated,
    TooLong,
    Version,
    HeaderLength,
    OptionsUnsupported,
    InvalidLength,
    ReservedFlag,
    Fragmented,
    Checksum,
    InvalidTtl,
    InvalidAddress,
    BufferTooSmall { required: usize },
}

/// Контрольная сумма Internet checksum. Складывание с переносом ограничивает
/// сумму даже для длинного буфера; нечётный последний байт — старший байт слова.
pub fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0_u32;
    let mut words = bytes.chunks_exact(2);
    for word in &mut words {
        sum += u32::from(u16::from_be_bytes([word[0], word[1]]));
        sum = (sum & 0xffff) + (sum >> 16);
    }
    if let Some(byte) = words.remainder().first() {
        sum += u32::from(*byte) << 8;
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Контрольная сумма IPv4 transport pseudoheader + сегмент (без выделения).
pub(crate) fn transport_checksum(
    source: Ipv4Address,
    destination: Ipv4Address,
    protocol: u8,
    bytes: &[u8],
) -> u16 {
    transport_checksum_wire(source.octets(), destination.octets(), protocol, bytes)
}

pub(crate) fn transport_checksum_wire(
    source: [u8; 4],
    destination: [u8; 4],
    protocol: u8,
    bytes: &[u8],
) -> u16 {
    debug_assert!(bytes.len() <= MAX_PAYLOAD_LEN);
    let mut pseudo = [0; 12];
    pseudo[..4].copy_from_slice(&source);
    pseudo[4..8].copy_from_slice(&destination);
    pseudo[9] = protocol;
    pseudo[10..12].copy_from_slice(&(bytes.len() as u16).to_be_bytes());
    let sum = u32::from(!checksum(&pseudo)) + u32::from(!checksum(bytes));
    !(((sum & 0xffff) + (sum >> 16)) as u16)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub source: Ipv4Address,
    pub destination: Ipv4Address,
    pub identification: u16,
    pub ttl: u8,
    pub protocol: u8,
    pub traffic_class: u8,
    pub dont_fragment: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet<'a> {
    pub header: Header,
    pub payload: &'a [u8],
}

impl<'a> Packet<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Ipv4Error> {
        let wire = parse_wire(bytes)?;
        let bytes = wire.header;
        let source = Ipv4Address::new(bytes[12..16].try_into().unwrap())
            .map_err(|_| Ipv4Error::InvalidAddress)?;
        let destination = Ipv4Address::new(bytes[16..20].try_into().unwrap())
            .map_err(|_| Ipv4Error::InvalidAddress)?;
        Ok(Self {
            header: Header {
                source,
                destination,
                identification: u16::from_be_bytes([bytes[4], bytes[5]]),
                ttl: bytes[8],
                protocol: bytes[9],
                traffic_class: bytes[1],
                dont_fragment: bytes[6] & 0x40 != 0,
            },
            payload: wire.payload,
        })
    }
}

// Внутренний wire-слой без адресной политики. DHCP bootstrap проверяет
// строго ограниченные адреса/порты самостоятельно; публичный Packet остаётся unicast.
pub(crate) struct WirePacket<'a> {
    pub header: &'a [u8],
    pub payload: &'a [u8],
}
pub(crate) fn parse_wire(bytes: &[u8]) -> Result<WirePacket<'_>, Ipv4Error> {
    if bytes.len() < HEADER_LEN {
        return Err(Ipv4Error::Truncated);
    }
    if bytes[0] >> 4 != 4 {
        return Err(Ipv4Error::Version);
    }
    match bytes[0] & 15 {
        0..=4 => return Err(Ipv4Error::HeaderLength),
        5 => {}
        _ => return Err(Ipv4Error::OptionsUnsupported),
    }
    let length = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
    if length < HEADER_LEN {
        return Err(Ipv4Error::InvalidLength);
    }
    if length > MAX_PACKET_LEN {
        return Err(Ipv4Error::TooLong);
    }
    if length > bytes.len() {
        return Err(Ipv4Error::Truncated);
    }
    let flags = u16::from_be_bytes([bytes[6], bytes[7]]);
    if flags & 0x8000 != 0 {
        return Err(Ipv4Error::ReservedFlag);
    }
    // MF или ненулевое fragment offset: без реассемблирования
    // такой пакет не передаётся протоколам верхнего уровня.
    if flags & 0x3fff != 0 {
        return Err(Ipv4Error::Fragmented);
    }
    if checksum(&bytes[..HEADER_LEN]) != 0 {
        return Err(Ipv4Error::Checksum);
    }
    if bytes[8] == 0 {
        return Err(Ipv4Error::InvalidTtl);
    }
    Ok(WirePacket {
        header: &bytes[..HEADER_LEN],
        payload: &bytes[HEADER_LEN..length],
    })
}

/// Полный IPv4-пакет, без опций и fragment offset. При отказе буфер не меняется.
pub fn write_packet(header: Header, payload: &[u8], output: &mut [u8]) -> Result<usize, Ipv4Error> {
    write_wire(
        header.source.octets(),
        header.destination.octets(),
        header.identification,
        header.ttl,
        header.protocol,
        header.traffic_class,
        header.dont_fragment,
        payload,
        output,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_wire(
    source: [u8; 4],
    destination: [u8; 4],
    identification: u16,
    ttl: u8,
    protocol: u8,
    traffic_class: u8,
    dont_fragment: bool,
    payload: &[u8],
    output: &mut [u8],
) -> Result<usize, Ipv4Error> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(Ipv4Error::TooLong);
    }
    if ttl == 0 {
        return Err(Ipv4Error::InvalidTtl);
    }
    let length = HEADER_LEN + payload.len();
    if output.len() < length {
        return Err(Ipv4Error::BufferTooSmall { required: length });
    }
    output[..HEADER_LEN].fill(0);
    output[0] = 0x45;
    output[1] = traffic_class;
    output[2..4].copy_from_slice(&(length as u16).to_be_bytes());
    output[4..6].copy_from_slice(&identification.to_be_bytes());
    if dont_fragment {
        output[6] = 0x40;
    }
    output[8] = ttl;
    output[9] = protocol;
    output[12..16].copy_from_slice(&source);
    output[16..20].copy_from_slice(&destination);
    let sum = checksum(&output[..HEADER_LEN]);
    output[10..12].copy_from_slice(&sum.to_be_bytes());
    output[HEADER_LEN..length].copy_from_slice(payload);
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            source: Ipv4Address::new([192, 0, 2, 1]).unwrap(),
            destination: Ipv4Address::new([192, 0, 2, 2]).unwrap(),
            identification: 0x1234,
            ttl: 64,
            protocol: PROTOCOL_ICMP,
            traffic_class: 0,
            dont_fragment: true,
        }
    }
    fn repair(bytes: &mut [u8]) {
        bytes[10..12].fill(0);
        let sum = checksum(&bytes[..20]);
        bytes[10..12].copy_from_slice(&sum.to_be_bytes());
    }

    #[test]
    fn checksum_known_vector_and_odd_byte() {
        assert_eq!(
            checksum(&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]),
            0x220d
        );
        assert_eq!(checksum(&[1]), 0xfeff);
        assert_eq!(checksum(&[]), 0xffff);
        assert_eq!(checksum(&[0xff, 0xff, 0, 1]), 0xfffe);
    }

    #[test]
    fn exact_header_roundtrip_padding_not_payload() {
        let mut bytes = [0xa5; 64];
        let h = header();
        assert_eq!(write_packet(h, &[1, 2, 3], &mut bytes), Ok(23));
        assert_eq!(&bytes[..10], &[0x45, 0, 0, 23, 0x12, 0x34, 0x40, 0, 64, 1]);
        assert_eq!(&bytes[12..20], &[192, 0, 2, 1, 192, 0, 2, 2]);
        assert_eq!(checksum(&bytes[..20]), 0);
        assert_eq!(
            Packet::parse(&bytes),
            Ok(Packet {
                header: h,
                payload: &[1, 2, 3]
            })
        );
        assert!(bytes[23..].iter().all(|b| *b == 0xa5));
    }

    #[test]
    fn reject_version_options_and_fragmentation_before_delivery() {
        let mut bytes = [0; 64];
        write_packet(header(), &[1, 2, 3], &mut bytes).unwrap();
        for (first, error) in [
            (0x65, Ipv4Error::Version),
            (0x44, Ipv4Error::HeaderLength),
            (0x46, Ipv4Error::OptionsUnsupported),
        ] {
            let mut bad = bytes;
            bad[0] = first;
            repair(&mut bad);
            assert_eq!(Packet::parse(&bad), Err(error));
        }
        for (flags, error) in [
            (0x8000_u16, Ipv4Error::ReservedFlag),
            (0x2000, Ipv4Error::Fragmented),
            (0x0001, Ipv4Error::Fragmented),
            (0x3fff, Ipv4Error::Fragmented),
        ] {
            let mut bad = bytes;
            bad[6..8].copy_from_slice(&flags.to_be_bytes());
            repair(&mut bad);
            assert_eq!(Packet::parse(&bad), Err(error));
        }
    }

    #[test]
    fn reject_all_truncations_total_length_checksum_ttl_and_address() {
        let mut bytes = [0; 64];
        write_packet(header(), &[1, 2, 3], &mut bytes).unwrap();
        for length in 0..23 {
            assert_eq!(Packet::parse(&bytes[..length]), Err(Ipv4Error::Truncated));
        }
        let mut bad = bytes;
        bad[2..4].copy_from_slice(&19_u16.to_be_bytes());
        repair(&mut bad);
        assert_eq!(Packet::parse(&bad), Err(Ipv4Error::InvalidLength));
        let mut bad = bytes;
        bad[2..4].copy_from_slice(&1501_u16.to_be_bytes());
        repair(&mut bad);
        assert_eq!(Packet::parse(&bad), Err(Ipv4Error::TooLong));
        let mut bad = bytes;
        bad[10] ^= 1;
        assert_eq!(Packet::parse(&bad), Err(Ipv4Error::Checksum));
        let mut bad = bytes;
        bad[8] = 0;
        repair(&mut bad);
        assert_eq!(Packet::parse(&bad), Err(Ipv4Error::InvalidTtl));
        let mut bad = bytes;
        bad[12..16].fill(0);
        repair(&mut bad);
        assert_eq!(Packet::parse(&bad), Err(Ipv4Error::InvalidAddress));
        let mut bad = bytes;
        bad[16..20].copy_from_slice(&[224, 0, 0, 1]);
        repair(&mut bad);
        assert_eq!(Packet::parse(&bad), Err(Ipv4Error::InvalidAddress));
    }

    #[test]
    fn maximum_payload_and_no_partial_write() {
        let mut output = [0xa5; 19];
        assert_eq!(
            write_packet(header(), &[], &mut output),
            Err(Ipv4Error::BufferTooSmall { required: 20 })
        );
        assert_eq!(output, [0xa5; 19]);
        assert_eq!(
            write_packet(header(), &[0; 1481], &mut output),
            Err(Ipv4Error::TooLong)
        );
        let mut h = header();
        h.ttl = 0;
        assert_eq!(
            write_packet(h, &[], &mut output),
            Err(Ipv4Error::InvalidTtl)
        );
        assert_eq!(output, [0xa5; 19]);
        let mut max = [0; 1500];
        assert_eq!(write_packet(header(), &[0; 1480], &mut max), Ok(1500));
        assert_eq!(Packet::parse(&max).unwrap().payload.len(), 1480);
    }
}
