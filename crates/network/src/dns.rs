//! Ограниченный DNS A/IN поверх существующих UDP/ARP, без системного DNS,
//! кеша, CNAME recursion, TCP, EDNS, DNSSEC или обращения к внешней сети.
use crate::arp::{ArpError, Ipv4Address, Resolution, Resolver};
use crate::udp::{self, Endpoint, EndpointError, Request, SendOutcome};
use crate::{MacAddress, NetworkDevice, NetworkInterface};
use core::num::NonZeroU16;

const HEADER: usize = 12;
const MAX_MESSAGE: usize = 512;
const MAX_NAME: usize = 255;
const MAX_RECORDS: usize = 16;
const MAX_POINTERS: usize = 16;
pub const MAX_ADDRESSES: usize = 4;
pub const TIMEOUT_MS: u64 = 4_000;
pub const SERVER_PORT: u16 = 53;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidName,
    InvalidBinding,
    State,
    Time,
    Timeout,
    Truncated,
    TooLong,
    Header,
    Transaction,
    Question,
    Compression,
    Answer,
    UnsupportedRecord,
    Capacity,
    ResponseCode(u8),
    NoAnswer,
    WrongPeer,
    Arp(ArpError),
    Udp(EndpointError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Initial,
    Waiting,
    Complete,
    Failed,
    TimedOut,
}

/// Нормализованное DNS wire-имя для hostname, с завершающим root label.
/// ASCII, без search suffix, IDNA/Unicode и произвольных binary labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Name {
    wire: [u8; MAX_NAME],
    len: usize,
}
impl Name {
    pub fn from_ascii(input: &str) -> Result<Self, Error> {
        let input = input.strip_suffix('.').unwrap_or(input);
        if input.is_empty() || input.len() > 253 {
            return Err(Error::InvalidName);
        }
        let mut name = Self {
            wire: [0; MAX_NAME],
            len: 0,
        };
        for label in input.split('.') {
            name.push(label.as_bytes())?;
        }
        name.finish()?;
        Ok(name)
    }
    fn push(&mut self, label: &[u8]) -> Result<(), Error> {
        if label.is_empty()
            || label.len() > 63
            || label[0] == b'-'
            || label[label.len() - 1] == b'-'
            || !label
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return Err(Error::InvalidName);
        }
        let end = self.len + 1 + label.len();
        if end >= MAX_NAME {
            return Err(Error::InvalidName);
        }
        self.wire[self.len] = label.len() as u8;
        for (out, byte) in self.wire[self.len + 1..end].iter_mut().zip(label) {
            *out = byte.to_ascii_lowercase();
        }
        self.len = end;
        Ok(())
    }
    fn finish(&mut self) -> Result<(), Error> {
        if self.len >= MAX_NAME {
            return Err(Error::InvalidName);
        }
        self.wire[self.len] = 0;
        self.len += 1;
        Ok(())
    }
    pub fn wire(&self) -> &[u8] {
        &self.wire[..self.len]
    }
}

#[derive(Clone, Copy)]
struct Boundaries([u8; MAX_MESSAGE / 8]);
impl Boundaries {
    fn new() -> Self {
        Self([0; MAX_MESSAGE / 8])
    }
    fn insert(&mut self, offset: usize) {
        self.0[offset / 8] |= 1 << (offset % 8);
    }
    fn contains(&self, offset: usize) -> bool {
        offset < MAX_MESSAGE && self.0[offset / 8] & (1 << (offset % 8)) != 0
    }
    fn union(&mut self, other: Self) {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a |= b;
        }
    }
}

/// Переходы только назад на уже подтверждённые границы меток ранее
/// разобранных имён. Не принимаем указатели внутрь чужих полей или RDATA,
/// неизвестных парсеру. Никакой рекурсии; ограничение числа переходов.
fn decode_name(message: &[u8], cursor: &mut usize, known: &mut Boundaries) -> Result<Name, Error> {
    let mut name = Name {
        wire: [0; MAX_NAME],
        len: 0,
    };
    let mut offset = *cursor;
    let mut next = None;
    let mut pointers = 0;
    let mut direct = Boundaries::new();
    loop {
        let byte = *message.get(offset).ok_or(Error::Truncated)?;
        if next.is_none() {
            direct.insert(offset);
        }
        if byte == 0 {
            name.finish()?;
            *cursor = next.unwrap_or(offset + 1);
            known.union(direct);
            return Ok(name);
        }
        if byte & 0xc0 == 0xc0 {
            let second = *message.get(offset + 1).ok_or(Error::Truncated)?;
            let target = usize::from(u16::from_be_bytes([byte & 0x3f, second]));
            if target < HEADER
                || target >= offset
                || !known.contains(target)
                || pointers == MAX_POINTERS
            {
                return Err(Error::Compression);
            }
            pointers += 1;
            if next.is_none() {
                next = Some(offset + 2);
            }
            offset = target;
            continue;
        }
        if byte & 0xc0 != 0 {
            return Err(Error::Compression);
        }
        let end = offset + 1 + usize::from(byte);
        let label = message.get(offset + 1..end).ok_or(Error::Truncated)?;
        name.push(label)?;
        offset = end;
    }
}

fn encode_query(name: Name, id: NonZeroU16, output: &mut [u8; MAX_MESSAGE]) -> usize {
    output[..HEADER].fill(0);
    output[..2].copy_from_slice(&id.get().to_be_bytes());
    output[2] = 1; // RD
    output[5] = 1; // exactly one question
    let end = HEADER + name.len;
    output[HEADER..end].copy_from_slice(name.wire());
    output[end..end + 4].copy_from_slice(&[0, 1, 0, 1]);
    end + 4
}
fn read16(message: &[u8], offset: usize) -> Result<u16, Error> {
    Ok(u16::from_be_bytes(
        message
            .get(offset..offset + 2)
            .ok_or(Error::Truncated)?
            .try_into()
            .unwrap(),
    ))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    pub ip: Ipv4Address,
    pub ttl_seconds: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    addresses: [Option<Address>; MAX_ADDRESSES],
}
impl Answer {
    pub fn addresses(&self) -> impl Iterator<Item = Address> + '_ {
        self.addresses.iter().flatten().copied()
    }
    fn add(&mut self, address: Address) -> Result<(), Error> {
        if let Some(existing) = self
            .addresses
            .iter_mut()
            .flatten()
            .find(|a| a.ip == address.ip)
        {
            existing.ttl_seconds = existing.ttl_seconds.min(address.ttl_seconds);
            return Ok(());
        }
        let slot = self
            .addresses
            .iter_mut()
            .find(|a| a.is_none())
            .ok_or(Error::Capacity)?;
        *slot = Some(address);
        Ok(())
    }
}

fn parse_response(message: &[u8], name: Name, id: NonZeroU16) -> Result<Answer, Error> {
    if message.len() < HEADER {
        return Err(Error::Truncated);
    }
    if message.len() > MAX_MESSAGE {
        return Err(Error::TooLong);
    }
    if read16(message, 0)? != id.get() {
        return Err(Error::Transaction);
    }
    let flags = read16(message, 2)?;
    // QR=1, opcode=QUERY, TC=0, reserved Z bit=0. DNSSEC bits AD/CD
    // are not interpreted as trust. TC never yields a partial answer.
    if flags & 0x8000 == 0 || flags & 0x7a40 != 0 {
        return Err(Error::Header);
    }
    if read16(message, 4)? != 1 {
        return Err(Error::Question);
    }
    let answers = usize::from(read16(message, 6)?);
    let records = answers + usize::from(read16(message, 8)?) + usize::from(read16(message, 10)?);
    if records > MAX_RECORDS {
        return Err(Error::Capacity);
    }
    let rcode = (flags & 15) as u8;
    if rcode != 0 && answers != 0 {
        return Err(Error::Header);
    }
    let mut cursor = HEADER;
    let mut boundaries = Boundaries::new();
    if decode_name(message, &mut cursor, &mut boundaries)? != name
        || read16(message, cursor)? != 1
        || read16(message, cursor + 2)? != 1
    {
        return Err(Error::Question);
    }
    cursor += 4;
    let mut answer = Answer {
        addresses: [None; MAX_ADDRESSES],
    };
    for idx in 0..records {
        let owner = decode_name(message, &mut cursor, &mut boundaries)?;
        let kind = read16(message, cursor)?;
        let class = read16(message, cursor + 2)?;
        let ttl = u32::from_be_bytes(
            message
                .get(cursor + 4..cursor + 8)
                .ok_or(Error::Truncated)?
                .try_into()
                .unwrap(),
        );
        let length = usize::from(read16(message, cursor + 8)?);
        cursor += 10;
        let data = message
            .get(cursor..cursor + length)
            .ok_or(Error::Truncated)?;
        cursor += length;
        if kind == 0 || class == 0 || kind == 41 {
            return Err(Error::UnsupportedRecord);
        }
        // Authority/additional RDATA opaque и никогда не используются для
        // ответа или кеша. Проверяем общие границы, и длину известного A.
        if kind == 1 && class == 1 && length != 4 {
            return Err(Error::Answer);
        }
        if idx >= answers {
            continue;
        }
        if kind != 1 || class != 1 {
            return Err(Error::UnsupportedRecord);
        }
        if owner != name {
            return Err(Error::Answer);
        }
        let ip = Ipv4Address::new(data.try_into().unwrap()).map_err(|_| Error::Answer)?;
        // RFC 2181: TTL with its high bit set is treated as zero.
        answer.add(Address {
            ip,
            ttl_seconds: if ttl > i32::MAX as u32 { 0 } else { ttl },
        })?;
    }
    if cursor != message.len() {
        return Err(Error::Answer);
    }
    if rcode != 0 {
        return Err(Error::ResponseCode(rcode));
    }
    if answer.addresses.iter().all(|a| a.is_none()) {
        return Err(Error::NoAnswer);
    }
    Ok(answer)
}

/// Одноразовая DNS-транзакция с явно заданной on-link парой. MAC/IP/port/XID
/// и question — корреляция, не криптографическая аутентификация.
pub struct Client {
    endpoint: Endpoint,
    local_ip: Ipv4Address,
    local_mac: MacAddress,
    server: Ipv4Address,
    server_mac: MacAddress,
    name: Name,
    id: NonZeroU16,
    state: State,
    last_ms: u64,
    deadline_ms: u64,
}
impl Client {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        local_ip: Ipv4Address,
        local_mac: MacAddress,
        port: NonZeroU16,
        server: Ipv4Address,
        server_mac: MacAddress,
        name: Name,
        id: NonZeroU16,
        now_ms: u64,
    ) -> Result<Self, Error> {
        if local_ip == server || local_mac == server_mac || port.get() < 49152 {
            return Err(Error::InvalidBinding);
        }
        let deadline_ms = now_ms.checked_add(TIMEOUT_MS).ok_or(Error::Time)?;
        Ok(Self {
            endpoint: Endpoint::new(local_ip, local_mac, port),
            local_ip,
            local_mac,
            server,
            server_mac,
            name,
            id,
            state: State::Initial,
            last_ms: now_ms,
            deadline_ms,
        })
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub fn advance(&mut self, now_ms: u64) -> Result<(), Error> {
        if now_ms < self.last_ms {
            return Err(Error::Time);
        }
        self.last_ms = now_ms;
        if matches!(self.state, State::Initial | State::Waiting) && now_ms >= self.deadline_ms {
            self.state = State::TimedOut;
            return Err(Error::Timeout);
        }
        Ok(())
    }
    /// ARP resolution и передача принадлежат имеющимся UDP/ARP. При pending
    /// или WouldBlock phase остаётся Initial, общий deadline не продлевается.
    pub fn send<D: NetworkDevice, const N: usize>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<N>,
        now_ms: u64,
        ip_id: u16,
        scratch: &mut udp::Scratch,
    ) -> Result<SendOutcome, Error> {
        self.advance(now_ms)?;
        if self.state != State::Initial {
            return Err(Error::State);
        }
        if interface.info().mac_address() != self.local_mac
            || arp.local_mac() != self.local_mac
            || arp.local_ip() != self.local_ip
        {
            return Err(Error::InvalidBinding);
        }
        let mut arp_frame = [0; 60];
        match arp
            .resolve(interface, self.server, now_ms, &mut arp_frame)
            .map_err(Error::Arp)?
        {
            Resolution::Resolved(mac) if mac != self.server_mac => return Err(Error::WrongPeer),
            Resolution::Resolved(_) => {}
            other => return Ok(SendOutcome::Arp(other)),
        }
        let mut message = [0; MAX_MESSAGE];
        let length = encode_query(self.name, self.id, &mut message);
        let result = self
            .endpoint
            .send(
                interface,
                arp,
                Request {
                    peer: self.server,
                    destination_port: NonZeroU16::new(SERVER_PORT).unwrap(),
                    ip_id,
                    data: &message[..length],
                },
                now_ms,
                scratch,
            )
            .map_err(Error::Udp)?;
        if result == SendOutcome::Sent {
            self.state = State::Waiting;
        }
        Ok(result)
    }
    /// Только корректный ответ от заданного peer завершает ожидающую
    /// транзакцию. Ошибочные пакеты не заменяют результат и не продлевают срок.
    pub fn receive(&mut self, frame: &[u8], now_ms: u64) -> Result<Answer, Error> {
        self.advance(now_ms)?;
        if self.state != State::Waiting {
            return Err(Error::State);
        }
        let r = self
            .endpoint
            .receive(frame)
            .map_err(Error::Udp)?
            .ok_or(Error::WrongPeer)?;
        if r.peer_ip != self.server
            || r.peer_mac != self.server_mac
            || r.datagram.source_port != SERVER_PORT
        {
            return Err(Error::WrongPeer);
        }
        match parse_response(r.datagram.data, self.name, self.id) {
            Ok(answer) => {
                self.state = State::Complete;
                Ok(answer)
            }
            Err(error @ (Error::ResponseCode(_) | Error::NoAnswer)) => {
                self.state = State::Failed;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        LinkState, NetworkDeviceInfo, NetworkError,
        arp::{Packet, ReceiveOutcome},
        ethernet, ipv4,
    };
    use core::cell::Cell;
    fn ip(n: u8) -> Ipv4Address {
        Ipv4Address::new([192, 0, 2, n]).unwrap()
    }
    fn mac(n: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn port(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }
    fn id() -> NonZeroU16 {
        port(0x1234)
    }
    fn name() -> Name {
        Name::from_ascii("example.test").unwrap()
    }
    const RECORD: [u8; 16] = [0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 10];
    fn response() -> ([u8; MAX_MESSAGE], usize) {
        let mut m = [0; MAX_MESSAGE];
        let n = encode_query(name(), id(), &mut m);
        m[2..4].copy_from_slice(&[0x81, 0x80]);
        m[7] = 1;
        m[n..n + 16].copy_from_slice(&RECORD);
        (m, n + 16)
    }
    fn expected() -> Address {
        Address {
            ip: ip(10),
            ttl_seconds: 60,
        }
    }
    #[test]
    fn exact_query_name_case_and_limits() {
        let n = Name::from_ascii("ExAmPlE.TEST.").unwrap();
        assert_eq!(n, name());
        let mut m = [0xa5; MAX_MESSAGE];
        let len = encode_query(n, id(), &mut m);
        assert_eq!(len, 30);
        assert_eq!(&m[..len],b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x04test\x00\x00\x01\x00\x01");
        assert!(m[len..].iter().all(|b| *b == 0xa5));
        for n in [
            "",
            ".",
            "a..b",
            "-a.test",
            "a-.test",
            "a_.test",
            "пример.test",
            "a b.test",
        ] {
            assert_eq!(Name::from_ascii(n), Err(Error::InvalidName));
        }
        let max = [b'a'; 63];
        let label = core::str::from_utf8(&max).unwrap();
        assert!(Name::from_ascii(label).is_ok());
        assert_eq!(
            Name::from_ascii(core::str::from_utf8(&[b'a'; 64]).unwrap()),
            Err(Error::InvalidName)
        );
        let mut max_name = [b'a'; 253];
        for i in [63, 127, 191] {
            max_name[i] = b'.';
        }
        assert_eq!(
            Name::from_ascii(core::str::from_utf8(&max_name).unwrap())
                .unwrap()
                .wire()
                .len(),
            255
        );
    }
    #[test]
    fn valid_compressed_and_uncompressed_casefold_dedup() {
        let (mut m, n) = response();
        m[13] = b'E';
        assert_eq!(
            parse_response(&m[..n], name(), id())
                .unwrap()
                .addresses()
                .next(),
            Some(expected())
        );
        // Second owner points to previously validated compressed answer name.
        m[7] = 2;
        m[n..n + 16].copy_from_slice(&RECORD);
        m[n + 1] = 30;
        m[n + 9] = 20;
        let a = parse_response(&m[..n + 16], name(), id()).unwrap();
        assert_eq!(a.addresses().count(), 1);
        assert_eq!(a.addresses().next().unwrap().ttl_seconds, 20);
        let (mut high_ttl, n) = response();
        high_ttl[36] = 0x80;
        assert_eq!(
            parse_response(&high_ttl[..n], name(), id())
                .unwrap()
                .addresses()
                .next()
                .unwrap()
                .ttl_seconds,
            0
        );
        // Full uncompressed owner name; exactly the same canonical answer.
        let (mut m, _) = response();
        let qlen = 30;
        m[qlen..qlen + 14].copy_from_slice(name().wire());
        m[qlen + 14..qlen + 28].copy_from_slice(&RECORD[2..]);
        assert_eq!(
            parse_response(&m[..qlen + 28], name(), id())
                .unwrap()
                .addresses()
                .next(),
            Some(expected())
        );
    }
    #[test]
    fn compression_requires_known_backward_boundary_and_bounded_chain() {
        let (mut m, n) = response();
        for pointer in [0_u16, 11, 13, 29, 30, 31, 511, 16383] {
            let b = (0xc000 | pointer).to_be_bytes();
            m[30..32].copy_from_slice(&b);
            assert_eq!(
                parse_response(&m[..n], name(), id()),
                Err(Error::Compression),
                "{pointer}"
            );
        }
        let mut known = Boundaries::new();
        let mut m = [0; MAX_MESSAGE];
        m[12] = 1;
        m[13] = b'a';
        m[14] = 0;
        let mut cursor = 12;
        decode_name(&m, &mut cursor, &mut known).unwrap();
        // 16 chain links allowed, 17th rejected. Every link earlier in message.
        let mut target = 12;
        for i in 0..=MAX_POINTERS {
            let offset = 20 + 2 * i;
            m[offset..offset + 2].copy_from_slice(&(0xc000 | target as u16).to_be_bytes());
            let mut cursor = offset;
            let r = decode_name(&m, &mut cursor, &mut known);
            if i == MAX_POINTERS {
                assert_eq!(r, Err(Error::Compression));
            } else {
                assert!(r.is_ok());
            }
            target = offset;
        }
    }
    #[test]
    fn rejects_flags_question_id_and_all_truncated_prefixes() {
        let (m, n) = response();
        for len in 0..n {
            assert!(parse_response(&m[..len], name(), id()).is_err(), "{len}");
        }
        assert_eq!(parse_response(&m, name(), id()), Err(Error::Answer));
        assert_eq!(parse_response(&[0; 513], name(), id()), Err(Error::TooLong));
        for (index, value, error) in [
            (0, 0, Error::Transaction),
            (2, 1, Error::Header),
            (2, 0x83, Error::Header),
            (2, 0x89, Error::Header),
            (3, 0xc0, Error::Header),
            (5, 2, Error::Question),
            (13, b'x', Error::Question),
            (27, 28, Error::Question),
            (29, 3, Error::Question),
        ] {
            let mut bad = m;
            bad[index] = value;
            assert_eq!(
                parse_response(&bad[..n], name(), id()),
                Err(error),
                "{index}"
            );
        }
    }
    #[test]
    fn only_a_in_with_exact_owner_and_valid_address() {
        let (m, n) = response();
        for (index, value, error) in [
            (31, 20, Error::Answer),
            (33, 5, Error::UnsupportedRecord),
            (35, 3, Error::UnsupportedRecord),
            (41, 3, Error::Answer),
            (42, 127, Error::Answer),
        ] {
            let mut bad = m;
            bad[index] = value;
            // pointer 20 is 'test' label, valid but not matching owner.
            assert_eq!(
                parse_response(&bad[..n], name(), id()),
                Err(error),
                "{index}"
            );
        }
    }
    #[test]
    fn bounded_records_addresses_negative_and_no_additional_injection() {
        let (mut m, n) = response();
        m[7] = 0;
        m[11] = 1;
        assert_eq!(parse_response(&m[..n], name(), id()), Err(Error::NoAnswer));
        m[3] = 0x83; // NXDOMAIN with additional A ignored
        assert_eq!(
            parse_response(&m[..n], name(), id()),
            Err(Error::ResponseCode(3))
        );
        m[11] = 17;
        assert_eq!(parse_response(&m[..n], name(), id()), Err(Error::Capacity));
        let (mut m, n) = response();
        m[7] = 5;
        for i in 0..4 {
            let pos = n + i * 16;
            m[pos..pos + 16].copy_from_slice(&RECORD);
            m[pos + 15] = 11 + i as u8;
        }
        assert_eq!(
            parse_response(&m[..n + 64], name(), id()),
            Err(Error::Capacity)
        );
        m[7] = 4;
        assert_eq!(
            parse_response(&m[..n + 48], name(), id())
                .unwrap()
                .addresses()
                .count(),
            4
        );
    }

    struct Device<'a> {
        busy: &'a Cell<bool>,
        sent: &'a Cell<usize>,
        frame: [u8; 1514],
        len: usize,
    }
    impl NetworkDevice for Device<'_> {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(mac(1), 1514).unwrap()
        }
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn poll_receive(&mut self, _: &mut [u8]) -> Result<Option<usize>, NetworkError> {
            Ok(None)
        }
        fn transmit(&mut self, f: &[u8]) -> Result<(), NetworkError> {
            if self.busy.get() {
                return Err(NetworkError::WouldBlock);
            }
            self.sent.set(self.sent.get() + 1);
            self.frame[..f.len()].copy_from_slice(f);
            self.len = f.len();
            Ok(())
        }
    }
    fn client() -> Client {
        Client::new(ip(1), mac(1), port(53000), ip(2), mac(2), name(), id(), 0).unwrap()
    }
    fn dev<'a>(busy: &'a Cell<bool>, sent: &'a Cell<usize>) -> NetworkInterface<Device<'a>> {
        NetworkInterface::new(Device {
            busy,
            sent,
            frame: [0; 1514],
            len: 0,
        })
    }
    fn learn<D: NetworkDevice>(
        interface: &mut NetworkInterface<D>,
        arp: &mut Resolver<2>,
        server: MacAddress,
    ) {
        let mut f = [0; 60];
        let mut scratch = [0; 60];
        Packet::reply(server, ip(2), mac(1), ip(1))
            .write_frame(&mut f)
            .unwrap();
        assert_eq!(
            arp.handle_frame(interface, &f, 1, &mut scratch),
            Ok(ReceiveOutcome::Resolved {
                ip: ip(2),
                mac: server
            })
        );
    }
    fn dns_frame(
        message: &[u8],
        source: Ipv4Address,
        source_mac: MacAddress,
        sp: u16,
        dp: u16,
    ) -> ([u8; 1514], usize) {
        let mut u = [0; udp::HEADER_LEN + MAX_MESSAGE];
        let n = udp::Datagram {
            source_port: sp,
            destination_port: port(dp),
            data: message,
        }
        .write(source, ip(1), &mut u)
        .unwrap();
        let mut p = [0; ipv4::MAX_PACKET_LEN];
        let n = ipv4::write_packet(
            ipv4::Header {
                source,
                destination: ip(1),
                identification: 1,
                ttl: 64,
                protocol: 17,
                traffic_class: 0,
                dont_fragment: true,
            },
            &u[..n],
            &mut p,
        )
        .unwrap();
        let mut f = [0; 1514];
        let n = ethernet::write_frame(
            mac(1).octets(),
            source_mac,
            ethernet::ETHERTYPE_IPV4,
            &p[..n],
            &mut f,
        )
        .unwrap();
        (f, n)
    }
    #[test]
    fn reuses_arp_udp_checks_pinned_peer_and_transactional_send() {
        let busy = Cell::new(false);
        let sent = Cell::new(0);
        let mut interface = dev(&busy, &sent);
        let mut c = client();
        let mut arp = Resolver::new(ip(1), mac(1));
        let mut scratch = udp::Scratch::new();
        assert_eq!(
            c.send(&mut interface, &mut arp, 0, 1, &mut scratch),
            Ok(SendOutcome::Arp(Resolution::RequestSent))
        );
        assert_eq!(c.state(), State::Initial);
        learn(&mut interface, &mut arp, mac(2));
        busy.set(true);
        assert_eq!(
            c.send(&mut interface, &mut arp, 2, 1, &mut scratch),
            Err(Error::Udp(EndpointError::Network(NetworkError::WouldBlock)))
        );
        assert_eq!(c.state(), State::Initial);
        busy.set(false);
        assert_eq!(
            c.send(&mut interface, &mut arp, 3, 1, &mut scratch),
            Ok(SendOutcome::Sent)
        );
        assert_eq!(sent.get(), 2);
        assert_eq!(c.state(), State::Waiting);
        assert_eq!(
            c.send(&mut interface, &mut arp, 3, 1, &mut scratch),
            Err(Error::State)
        );
        let d = interface.into_device();
        let frame = ethernet::Frame::parse(&d.frame[..d.len]).unwrap();
        assert_eq!(frame.destination, mac(2).octets());
        let packet = ipv4::Packet::parse(frame.payload).unwrap();
        let datagram = udp::Datagram::parse(ip(1), ip(2), packet.payload).unwrap();
        assert_eq!(datagram.source_port, 53000);
        assert_eq!(datagram.destination_port.get(), 53);
        let (m, n) = response();
        for (source, source_mac, sp, dp) in [
            (ip(3), mac(2), 53, 53000),
            (ip(2), mac(3), 53, 53000),
            (ip(2), mac(2), 54, 53000),
            (ip(2), mac(2), 53, 53001),
        ] {
            let (f, len) = dns_frame(&m[..n], source, source_mac, sp, dp);
            assert_eq!(c.receive(&f[..len], 4), Err(Error::WrongPeer));
        }
        let (f, len) = dns_frame(&m[..n], ip(2), mac(2), 53, 53000);
        assert_eq!(
            c.receive(&f[..len], 4).unwrap().addresses().next(),
            Some(expected())
        );
        assert_eq!(c.state(), State::Complete);
        assert_eq!(c.receive(&f[..len], 5), Err(Error::State));
    }
    #[test]
    fn wrong_arp_binding_never_emits_dns_and_deadline_covers_resolution() {
        let busy = Cell::new(false);
        let sent = Cell::new(0);
        let mut interface = dev(&busy, &sent);
        let mut c = client();
        let mut arp = Resolver::new(ip(1), mac(1));
        let mut scratch = udp::Scratch::new();
        c.send(&mut interface, &mut arp, 0, 1, &mut scratch)
            .unwrap();
        learn(&mut interface, &mut arp, mac(3));
        assert_eq!(
            c.send(&mut interface, &mut arp, 2, 1, &mut scratch),
            Err(Error::WrongPeer)
        );
        assert_eq!(sent.get(), 1);
        assert_eq!(c.advance(1), Err(Error::Time));
        assert_eq!(c.advance(TIMEOUT_MS), Err(Error::Timeout));
        assert_eq!(c.state(), State::TimedOut);
        assert_eq!(
            c.send(&mut interface, &mut arp, TIMEOUT_MS + 1, 1, &mut scratch),
            Err(Error::State)
        );
        assert!(matches!(
            Client::new(
                ip(1),
                mac(1),
                port(53000),
                ip(2),
                mac(2),
                name(),
                id(),
                u64::MAX
            ),
            Err(Error::Time)
        ));
    }
    #[test]
    fn valid_rcode_terminal_and_late_reply_never_accepted() {
        let busy = Cell::new(false);
        let sent = Cell::new(0);
        let mut interface = dev(&busy, &sent);
        let mut c = client();
        let mut arp = Resolver::new(ip(1), mac(1));
        let mut scratch = udp::Scratch::new();
        c.send(&mut interface, &mut arp, 0, 1, &mut scratch)
            .unwrap();
        learn(&mut interface, &mut arp, mac(2));
        c.send(&mut interface, &mut arp, 2, 1, &mut scratch)
            .unwrap();
        let (mut m, n) = response();
        m[7] = 0;
        m[3] = 0x83;
        let (f, len) = dns_frame(&m[..n - 16], ip(2), mac(2), 53, 53000);
        assert_eq!(c.receive(&f[..len], 3), Err(Error::ResponseCode(3)));
        assert_eq!(c.state(), State::Failed);
        let mut c = client();
        c.send(&mut interface, &mut arp, 3, 1, &mut scratch)
            .unwrap();
        let (m, n) = response();
        let (f, len) = dns_frame(&m[..n], ip(2), mac(2), 53, 53000);
        assert_eq!(c.receive(&f[..len], TIMEOUT_MS), Err(Error::Timeout));
        assert_eq!(c.state(), State::TimedOut);
        assert_eq!(c.receive(&f[..len], TIMEOUT_MS + 1), Err(Error::State));
    }
}
