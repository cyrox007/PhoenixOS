//! Ограниченный ARP для Ethernet/IPv4 на одном локальном интерфейсе.
//! Без IP-стека, DHCP, маршрутизации, proxy ARP, ACD и выделения памяти.

use crate::ethernet::{self, BROADCAST, ETHERTYPE_ARP, EthernetError, Frame};
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface};

pub const PACKET_LEN: usize = 28;
pub const CACHE_TTL_MS: u64 = 60_000;
pub const RETRY_INTERVAL_MS: u64 = 1_000;
pub const RESOLUTION_TIMEOUT_MS: u64 = 3_000;
pub const MAX_ATTEMPTS: u8 = 3;

/// IPv4-адрес соседа или локального интерфейса. Это не реализация IP-пакета.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Address([u8; 4]);

impl Ipv4Address {
    pub fn new(bytes: [u8; 4]) -> Result<Self, ArpError> {
        // Нулевые/зарезервированные, loopback, multicast и limited broadcast
        // не разрешаются. Проверка направленного broadcast требует префикса
        // подсети, который должен предоставить будущий IP-слой.
        if matches!(bytes[0], 0 | 127 | 224..=255) {
            return Err(ArpError::InvalidIp);
        }
        Ok(Self(bytes))
    }

    pub const fn octets(self) -> [u8; 4] {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpError {
    Ethernet(EthernetError),
    Network(NetworkError),
    Truncated,
    UnsupportedFormat,
    UnsupportedOpcode,
    InvalidMac,
    InvalidIp,
    AddressMismatch,
    WrongInterface,
    ClockReversed,
    ClockOverflow,
    CacheFull,
}

impl From<EthernetError> for ArpError {
    fn from(error: EthernetError) -> Self {
        Self::Ethernet(error)
    }
}
impl From<NetworkError> for ArpError {
    fn from(error: NetworkError) -> Self {
        Self::Network(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    Request,
    Reply,
}

/// Структурно проверенный ARP Ethernet/IPv4; target hardware у запроса может
/// быть нулевым. Остальные типы адресов и операции явно не поддерживаются.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub opcode: Opcode,
    pub sender_mac: MacAddress,
    pub sender_ip: Ipv4Address,
    pub target_mac: [u8; 6],
    pub target_ip: Ipv4Address,
}

impl Packet {
    pub const fn request(
        sender_mac: MacAddress,
        sender_ip: Ipv4Address,
        target_ip: Ipv4Address,
    ) -> Self {
        Self {
            opcode: Opcode::Request,
            sender_mac,
            sender_ip,
            target_mac: [0; 6],
            target_ip,
        }
    }

    pub const fn reply(
        sender_mac: MacAddress,
        sender_ip: Ipv4Address,
        target_mac: MacAddress,
        target_ip: Ipv4Address,
    ) -> Self {
        Self {
            opcode: Opcode::Reply,
            sender_mac,
            sender_ip,
            target_mac: target_mac.octets(),
            target_ip,
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, ArpError> {
        if bytes.len() < PACKET_LEN {
            return Err(ArpError::Truncated);
        }
        if bytes[..6] != [0, 1, 8, 0, 6, 4] {
            return Err(ArpError::UnsupportedFormat);
        }
        let opcode = match u16::from_be_bytes([bytes[6], bytes[7]]) {
            1 => Opcode::Request,
            2 => Opcode::Reply,
            _ => return Err(ArpError::UnsupportedOpcode),
        };
        let sender_mac =
            MacAddress::new(bytes[8..14].try_into().unwrap()).map_err(|_| ArpError::InvalidMac)?;
        let sender_ip = Ipv4Address::new(bytes[14..18].try_into().unwrap())?;
        let target_mac: [u8; 6] = bytes[18..24].try_into().unwrap();
        if opcode == Opcode::Reply || target_mac != [0; 6] {
            MacAddress::new(target_mac).map_err(|_| ArpError::InvalidMac)?;
        }
        let target_ip = Ipv4Address::new(bytes[24..28].try_into().unwrap())?;
        Ok(Self {
            opcode,
            sender_mac,
            sender_ip,
            target_mac,
            target_ip,
        })
    }

    pub fn write_frame(self, output: &mut [u8]) -> Result<usize, ArpError> {
        let mut bytes = [0; PACKET_LEN];
        bytes[..6].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
        bytes[6..8].copy_from_slice(
            &(if self.opcode == Opcode::Request {
                1_u16
            } else {
                2_u16
            })
            .to_be_bytes(),
        );
        bytes[8..14].copy_from_slice(&self.sender_mac.octets());
        bytes[14..18].copy_from_slice(&self.sender_ip.octets());
        bytes[18..24].copy_from_slice(&self.target_mac);
        bytes[24..28].copy_from_slice(&self.target_ip.octets());
        let destination = if self.opcode == Opcode::Request {
            BROADCAST
        } else {
            self.target_mac
        };
        // Публичные поля Packet могут быть созданы вручную: повторно проверим
        // целевой MAC перед сериализацией, не доверяя вызывающему коду.
        if self.opcode == Opcode::Reply || self.target_mac != [0; 6] {
            MacAddress::new(self.target_mac).map_err(|_| ArpError::InvalidMac)?;
        }
        Ok(ethernet::write_frame(
            destination,
            self.sender_mac,
            ETHERTYPE_ARP,
            &bytes,
            output,
        )?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Resolved(MacAddress),
    RequestSent,
    Waiting,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveOutcome {
    Ignored,
    Replied,
    Resolved { ip: Ipv4Address, mac: MacAddress },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Pending {
        deadline: u64,
        next_retry: u64,
        attempts: u8,
    },
    Reachable {
        mac: MacAddress,
        expires: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    ip: Ipv4Address,
    state: State,
}

/// Ограниченный кэш конкретного интерфейса. Часы передаются вызывающей
/// стороной в монотонных миллисекундах; таймеров, очередей пакетов и кучи нет.
/// Незапрошенные ответы и запросы не меняют соответствия адресов.
pub struct Resolver<const N: usize> {
    local_ip: Ipv4Address,
    local_mac: MacAddress,
    entries: [Option<Entry>; N],
    last_time: Option<u64>,
}

impl<const N: usize> Resolver<N> {
    pub const fn new(local_ip: Ipv4Address, local_mac: MacAddress) -> Self {
        Self {
            local_ip,
            local_mac,
            entries: [None; N],
            last_time: None,
        }
    }

    pub const fn local_ip(&self) -> Ipv4Address {
        self.local_ip
    }
    pub const fn local_mac(&self) -> MacAddress {
        self.local_mac
    }

    fn check_interface<D: NetworkDevice>(
        &self,
        interface: &NetworkInterface<D>,
    ) -> Result<(), ArpError> {
        if interface.info().mac_address() != self.local_mac {
            return Err(ArpError::WrongInterface);
        }
        Ok(())
    }

    fn observe_time(&mut self, now: u64) -> Result<(), ArpError> {
        if self.last_time.is_some_and(|last| now < last) {
            return Err(ArpError::ClockReversed);
        }
        self.last_time = Some(now);
        Ok(())
    }

    fn index(&self, ip: Ipv4Address) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.is_some_and(|entry| entry.ip == ip))
    }

    fn send<D: NetworkDevice>(
        packet: Packet,
        interface: &mut NetworkInterface<D>,
        scratch: &mut [u8],
    ) -> Result<(), ArpError> {
        let length = packet.write_frame(scratch)?;
        interface.transmit(&scratch[..length])?;
        Ok(())
    }

    /// Получить MAC либо неблокирующе начать/продолжить разрешение.
    /// Только успешно поставленный в очередь запрос расходует попытку.
    /// Pending до deadline и живые записи не вытесняются. Истёкшие записи
    /// других соседей можно переиспользовать; явный TimedOut сообщает об
    /// истечении ещё учтённого запроса. Следующий вызов может начать новый.
    pub fn resolve<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        target: Ipv4Address,
        now: u64,
        scratch: &mut [u8],
    ) -> Result<Resolution, ArpError> {
        self.check_interface(interface)?;
        if target == self.local_ip {
            return Err(ArpError::AddressMismatch);
        }
        self.observe_time(now)?;
        let existing = self.index(target);
        if let Some(index) = existing {
            let entry = self.entries[index].unwrap();
            match entry.state {
                State::Reachable { mac, expires } if now < expires => {
                    return Ok(Resolution::Resolved(mac));
                }
                State::Reachable { .. } => {}
                State::Pending { deadline, .. } if now >= deadline => {
                    self.entries[index] = None;
                    return Ok(Resolution::TimedOut);
                }
                State::Pending {
                    deadline,
                    next_retry,
                    attempts,
                } => {
                    if now < next_retry || attempts >= MAX_ATTEMPTS {
                        return Ok(Resolution::Waiting);
                    }
                    let retry = now
                        .checked_add(RETRY_INTERVAL_MS)
                        .ok_or(ArpError::ClockOverflow)?;
                    Self::send(
                        Packet::request(self.local_mac, self.local_ip, target),
                        interface,
                        scratch,
                    )?;
                    self.entries[index] = Some(Entry {
                        ip: target,
                        state: State::Pending {
                            deadline,
                            next_retry: retry,
                            attempts: attempts + 1,
                        },
                    });
                    return Ok(Resolution::RequestSent);
                }
            }
        }
        let index = existing
            .or_else(|| self.entries.iter().position(Option::is_none))
            .or_else(|| {
                self.entries.iter().position(|entry| {
                    entry.is_some_and(|entry| match entry.state {
                        State::Pending { deadline, .. } => now >= deadline,
                        State::Reachable { expires, .. } => now >= expires,
                    })
                })
            })
            .ok_or(ArpError::CacheFull)?;
        let deadline = now
            .checked_add(RESOLUTION_TIMEOUT_MS)
            .ok_or(ArpError::ClockOverflow)?;
        let next_retry = now
            .checked_add(RETRY_INTERVAL_MS)
            .ok_or(ArpError::ClockOverflow)?;
        Self::send(
            Packet::request(self.local_mac, self.local_ip, target),
            interface,
            scratch,
        )?;
        self.entries[index] = Some(Entry {
            ip: target,
            state: State::Pending {
                deadline,
                next_retry,
                attempts: 1,
            },
        });
        Ok(Resolution::RequestSent)
    }

    /// Разобрать входящий кадр. Отвечаем только на запрос к собственному IP;
    /// кэшируем только целевой, согласованный ответ на живой Pending.
    /// ARP не аутентифицирует соседа — эти ограничения не обещают защиту
    /// от злоумышленника, который подделает ответ на активный запрос.
    pub fn handle_frame<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        input: &[u8],
        now: u64,
        scratch: &mut [u8],
    ) -> Result<ReceiveOutcome, ArpError> {
        self.check_interface(interface)?;
        self.observe_time(now)?;
        let frame = Frame::parse(input)?;
        if frame.ether_type != ETHERTYPE_ARP {
            return Ok(ReceiveOutcome::Ignored);
        }
        let packet = Packet::parse(frame.payload)?;
        if packet.sender_mac != frame.source {
            return Err(ArpError::AddressMismatch);
        }
        if packet.sender_ip == self.local_ip || packet.sender_mac == self.local_mac {
            if packet.sender_ip == self.local_ip && packet.sender_mac == self.local_mac {
                return Ok(ReceiveOutcome::Ignored);
            }
            return Err(ArpError::AddressMismatch);
        }
        if packet.target_ip != self.local_ip {
            return Ok(ReceiveOutcome::Ignored);
        }
        match packet.opcode {
            Opcode::Request => {
                if frame.destination != BROADCAST && frame.destination != self.local_mac.octets() {
                    return Ok(ReceiveOutcome::Ignored);
                }
                if packet.target_mac != [0; 6] && packet.target_mac != self.local_mac.octets() {
                    return Err(ArpError::AddressMismatch);
                }
                Self::send(
                    Packet::reply(
                        self.local_mac,
                        self.local_ip,
                        packet.sender_mac,
                        packet.sender_ip,
                    ),
                    interface,
                    scratch,
                )?;
                Ok(ReceiveOutcome::Replied)
            }
            Opcode::Reply => {
                if frame.destination != self.local_mac.octets()
                    || packet.target_mac != self.local_mac.octets()
                {
                    return Err(ArpError::AddressMismatch);
                }
                let Some(index) = self.index(packet.sender_ip) else {
                    return Ok(ReceiveOutcome::Ignored);
                };
                let Some(Entry {
                    state: State::Pending { deadline, .. },
                    ..
                }) = self.entries[index]
                else {
                    return Ok(ReceiveOutcome::Ignored);
                };
                if now >= deadline {
                    return Ok(ReceiveOutcome::Ignored);
                }
                let expires = now
                    .checked_add(CACHE_TTL_MS)
                    .ok_or(ArpError::ClockOverflow)?;
                self.entries[index] = Some(Entry {
                    ip: packet.sender_ip,
                    state: State::Reachable {
                        mac: packet.sender_mac,
                        expires,
                    },
                });
                Ok(ReceiveOutcome::Resolved {
                    ip: packet.sender_ip,
                    mac: packet.sender_mac,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkState, NetworkDeviceInfo};

    fn mac(id: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, id]).unwrap()
    }
    fn ip(id: u8) -> Ipv4Address {
        Ipv4Address::new([192, 0, 2, id]).unwrap()
    }

    struct Device {
        info: NetworkDeviceInfo,
        sent: [u8; 60],
        count: usize,
        blocked: bool,
    }
    impl Device {
        fn new(id: u8) -> Self {
            Self {
                info: NetworkDeviceInfo::new(mac(id), 1514).unwrap(),
                sent: [0; 60],
                count: 0,
                blocked: false,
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
            if self.blocked {
                return Err(NetworkError::WouldBlock);
            }
            self.sent.copy_from_slice(frame);
            self.count += 1;
            Ok(())
        }
    }
    fn reply_frame(
        sender_ip: Ipv4Address,
        sender_mac: MacAddress,
        target_ip: Ipv4Address,
        target_mac: MacAddress,
    ) -> [u8; 60] {
        let mut frame = [0; 60];
        Packet::reply(sender_mac, sender_ip, target_mac, target_ip)
            .write_frame(&mut frame)
            .unwrap();
        frame
    }

    #[test]
    fn exact_request_reply_bytes_and_all_truncations() {
        let mut frame = [0xa5; 64];
        let packet = Packet::request(mac(1), ip(1), ip(2));
        assert_eq!(packet.write_frame(&mut frame), Ok(60));
        assert_eq!(
            &frame[..42],
            &[
                255, 255, 255, 255, 255, 255, 2, 0, 0, 0, 0, 1, 8, 6, 0, 1, 8, 0, 6, 4, 0, 1, 2, 0,
                0, 0, 0, 1, 192, 0, 2, 1, 0, 0, 0, 0, 0, 0, 192, 0, 2, 2
            ]
        );
        assert!(frame[42..60].iter().all(|byte| *byte == 0));
        assert_eq!(&frame[60..], &[0xa5; 4]);
        let wire = Frame::parse(&frame[..60]).unwrap();
        assert_eq!(Packet::parse(wire.payload), Ok(packet));
        for length in 0..28 {
            assert_eq!(
                Packet::parse(&wire.payload[..length]),
                Err(ArpError::Truncated)
            );
        }
        let response = reply_frame(ip(2), mac(2), ip(1), mac(1));
        let wire = Frame::parse(&response).unwrap();
        assert_eq!(wire.destination, mac(1).octets());
        assert_eq!(
            Packet::parse(wire.payload),
            Ok(Packet::reply(mac(2), ip(2), mac(1), ip(1)))
        );
    }

    #[test]
    fn rejects_unsupported_arp_formats_and_addresses() {
        let original = reply_frame(ip(2), mac(2), ip(1), mac(1));
        for offset in 14..20 {
            let mut frame = original;
            frame[offset] ^= 0xff;
            assert_eq!(
                Packet::parse(&frame[14..]),
                Err(ArpError::UnsupportedFormat)
            );
        }
        let mut frame = original;
        frame[21] = 3;
        assert_eq!(
            Packet::parse(&frame[14..]),
            Err(ArpError::UnsupportedOpcode)
        );
        let mut frame = original;
        frame[22] = 1;
        assert_eq!(Packet::parse(&frame[14..]), Err(ArpError::InvalidMac));
        let mut frame = original;
        frame[28..32].fill(0);
        assert_eq!(Packet::parse(&frame[14..]), Err(ArpError::InvalidIp));
        let mut frame = original;
        frame[32..38].fill(0);
        assert_eq!(Packet::parse(&frame[14..]), Err(ArpError::InvalidMac));
        for address in [
            [0, 0, 0, 0],
            [127, 0, 0, 1],
            [224, 1, 2, 3],
            [255, 255, 255, 255],
        ] {
            assert_eq!(Ipv4Address::new(address), Err(ArpError::InvalidIp));
        }
    }

    #[test]
    fn two_interfaces_resolve_and_cache_only_solicited_reply() {
        let mut a = Resolver::<2>::new(ip(1), mac(1));
        let mut b = Resolver::<2>::new(ip(2), mac(2));
        let mut left = NetworkInterface::new(Device::new(1));
        let mut right = NetworkInterface::new(Device::new(2));
        let mut tx = [0; 60];
        assert_eq!(
            a.resolve(&mut left, ip(2), 0, &mut tx),
            Ok(Resolution::RequestSent)
        );
        let left_device = left.into_device();
        let request = left_device.sent;
        let mut left = NetworkInterface::new(left_device);
        assert_eq!(
            b.handle_frame(&mut right, &request, 1, &mut tx),
            Ok(ReceiveOutcome::Replied)
        );
        let reply = right.into_device().sent;
        assert_eq!(
            a.handle_frame(&mut left, &reply, 2, &mut tx),
            Ok(ReceiveOutcome::Resolved {
                ip: ip(2),
                mac: mac(2)
            })
        );
        let before = tx;
        assert_eq!(
            a.resolve(&mut left, ip(2), 3, &mut tx),
            Ok(Resolution::Resolved(mac(2)))
        );
        assert_eq!(tx, before);
        assert_eq!(left.into_device().count, 1);
        // Request received by responder did not populate its cache.
        assert!(b.index(ip(1)).is_none());
    }

    #[test]
    fn timeout_and_retry_limits_only_count_successful_transmits() {
        let mut resolver = Resolver::<1>::new(ip(1), mac(1));
        let mut interface = NetworkInterface::new(Device::new(1));
        let mut tx = [0; 60];
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 0, &mut tx),
            Ok(Resolution::RequestSent)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 999, &mut tx),
            Ok(Resolution::Waiting)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 1000, &mut tx),
            Ok(Resolution::RequestSent)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 2000, &mut tx),
            Ok(Resolution::RequestSent)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 2999, &mut tx),
            Ok(Resolution::Waiting)
        );
        let late = reply_frame(ip(2), mac(2), ip(1), mac(1));
        assert_eq!(
            resolver.handle_frame(&mut interface, &late, 3000, &mut tx),
            Ok(ReceiveOutcome::Ignored)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 3000, &mut tx),
            Ok(Resolution::TimedOut)
        );
        assert_eq!(interface.into_device().count, 3);
        assert!(resolver.index(ip(2)).is_none());
    }

    #[test]
    fn busy_or_short_buffer_never_creates_false_pending_or_consumes_retry() {
        let mut resolver = Resolver::<1>::new(ip(1), mac(1));
        let mut device = Device::new(1);
        device.blocked = true;
        let mut interface = NetworkInterface::new(device);
        let mut tx = [0; 60];
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 0, &mut tx),
            Err(ArpError::Network(NetworkError::WouldBlock))
        );
        assert!(resolver.index(ip(2)).is_none());
        let mut device = interface.into_device();
        device.blocked = false;
        let mut interface = NetworkInterface::new(device);
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 1, &mut [0; 59]),
            Err(ArpError::Ethernet(EthernetError::BufferTooSmall {
                required: 60
            }))
        );
        assert!(resolver.index(ip(2)).is_none());
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 2, &mut tx),
            Ok(Resolution::RequestSent)
        );
        let mut device = interface.into_device();
        device.blocked = true;
        let mut interface = NetworkInterface::new(device);
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 1002, &mut tx),
            Err(ArpError::Network(NetworkError::WouldBlock))
        );
        assert!(matches!(
            resolver.entries[0].unwrap().state,
            State::Pending { attempts: 1, .. }
        ));
    }

    #[test]
    fn unsolicited_mismatched_and_duplicate_reply_cannot_poison_cache() {
        let mut resolver = Resolver::<1>::new(ip(1), mac(1));
        let mut interface = NetworkInterface::new(Device::new(1));
        let mut tx = [0; 60];
        let good = reply_frame(ip(2), mac(2), ip(1), mac(1));
        assert_eq!(
            resolver.handle_frame(&mut interface, &good, 0, &mut tx),
            Ok(ReceiveOutcome::Ignored)
        );
        assert!(resolver.index(ip(2)).is_none());
        resolver.resolve(&mut interface, ip(2), 1, &mut tx).unwrap();
        let mut bad = good;
        bad[11] = 3;
        assert_eq!(
            resolver.handle_frame(&mut interface, &bad, 2, &mut tx),
            Err(ArpError::AddressMismatch)
        );
        let mut bad = good;
        bad[37] = 3;
        assert_eq!(
            resolver.handle_frame(&mut interface, &bad, 2, &mut tx),
            Err(ArpError::AddressMismatch)
        );
        let mut bad = good;
        bad[..6].fill(255);
        assert_eq!(
            resolver.handle_frame(&mut interface, &bad, 2, &mut tx),
            Err(ArpError::AddressMismatch)
        );
        assert_eq!(
            resolver.handle_frame(&mut interface, &good, 3, &mut tx),
            Ok(ReceiveOutcome::Resolved {
                ip: ip(2),
                mac: mac(2)
            })
        );
        let forged = reply_frame(ip(2), mac(3), ip(1), mac(1));
        assert_eq!(
            resolver.handle_frame(&mut interface, &forged, 4, &mut tx),
            Ok(ReceiveOutcome::Ignored)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 4, &mut tx),
            Ok(Resolution::Resolved(mac(2)))
        );
    }

    #[test]
    fn bounded_cache_expiry_clock_and_interface_binding() {
        let mut resolver = Resolver::<1>::new(ip(1), mac(1));
        let mut interface = NetworkInterface::new(Device::new(1));
        let mut wrong = NetworkInterface::new(Device::new(3));
        let mut tx = [0; 60];
        assert_eq!(
            resolver.resolve(&mut wrong, ip(2), 0, &mut tx),
            Err(ArpError::WrongInterface)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(1), 0, &mut tx),
            Err(ArpError::AddressMismatch)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(2), 0, &mut tx),
            Ok(Resolution::RequestSent)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(3), 1, &mut tx),
            Err(ArpError::CacheFull)
        );
        let reply = reply_frame(ip(2), mac(2), ip(1), mac(1));
        resolver
            .handle_frame(&mut interface, &reply, 2, &mut tx)
            .unwrap();
        assert_eq!(
            resolver.resolve(&mut interface, ip(3), CACHE_TTL_MS + 1, &mut tx),
            Err(ArpError::CacheFull)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(3), CACHE_TTL_MS + 2, &mut tx),
            Ok(Resolution::RequestSent)
        );
        assert_eq!(
            resolver.resolve(&mut interface, ip(4), 1, &mut tx),
            Err(ArpError::ClockReversed)
        );
        assert_eq!(
            Resolver::<0>::new(ip(1), mac(1)).resolve(&mut interface, ip(2), 0, &mut tx),
            Err(ArpError::CacheFull)
        );
        assert_eq!(
            Resolver::<1>::new(ip(1), mac(1)).resolve(&mut interface, ip(2), u64::MAX, &mut tx),
            Err(ArpError::ClockOverflow)
        );
    }

    #[test]
    fn only_own_address_requests_get_replies_and_failed_reply_is_not_success() {
        let mut resolver = Resolver::<1>::new(ip(1), mac(1));
        let mut interface = NetworkInterface::new(Device::new(1));
        let mut tx = [0; 60];
        let mut request = [0; 60];
        Packet::request(mac(2), ip(2), ip(3))
            .write_frame(&mut request)
            .unwrap();
        assert_eq!(
            resolver.handle_frame(&mut interface, &request, 0, &mut tx),
            Ok(ReceiveOutcome::Ignored)
        );
        Packet::request(mac(2), ip(2), ip(1))
            .write_frame(&mut request)
            .unwrap();
        assert_eq!(
            resolver.handle_frame(&mut interface, &request, 1, &mut [0; 59]),
            Err(ArpError::Ethernet(EthernetError::BufferTooSmall {
                required: 60
            }))
        );
        assert_eq!(
            resolver.handle_frame(&mut interface, &request, 1, &mut tx),
            Ok(ReceiveOutcome::Replied)
        );
        assert_eq!(interface.into_device().count, 1);
        assert!(resolver.index(ip(2)).is_none());
    }
}
