#![no_std]
#![no_main]

use core::panic::PanicInfo;
use phoenix_syscall_abi::{ProcessStartInfo, ProcessStartString};

const SUCCESS: u64 = 0x5553_4552_5f4f_4b21;
const FAILURE_START_INFO: u64 = 1;
const FAILURE_ARGUMENTS: u64 = 2;
const FAILURE_ENVIRONMENT: u64 = 3;
const FAILURE_CONSOLE: u64 = 4;
const FAILURE_PANIC: u64 = 0xffff_ffff_ffff_fffe;

const ARGUMENT_ZERO: &[u8] = b"phoenix-test";
const ARGUMENT_ONE: &[u8] = b"--self-test";
const ENVIRONMENT_ZERO: &[u8] = b"MODE=qemu";

#[unsafe(no_mangle)]
pub extern "C" fn _start(info: *const ProcessStartInfo) -> ! {
    let Some(info_ref) = (unsafe { info.as_ref() }) else {
        phoenix_user_runtime::process_exit(FAILURE_START_INFO);
    };

    phoenix_user_runtime::start_with_info(program_main, info_ref)
}

extern "C" fn program_main(info: *const ProcessStartInfo) -> u64 {
    let Some(info) = (unsafe { info.as_ref() }) else {
        return FAILURE_START_INFO;
    };
    if info.validate().is_err() {
        return FAILURE_START_INFO;
    }
    if info.argument_count == 3
        && info.environment_count == 0
        && vector_entry_matches(info.argument_vector, 0, b"--socket-probe")
    {
        let Some(cap) = hex_arg(info.argument_vector, 1) else {
            return 30;
        };
        let Some(foreign) = hex_arg(info.argument_vector, 2) else {
            return 31;
        };
        return socket_probe(cap, foreign);
    }
    if info.argument_count == 2
        && info.environment_count == 0
        && vector_entry_matches(info.argument_vector, 0, b"--socket-owner")
    {
        let Some(raw) = hex_arg(info.argument_vector, 1) else {
            return 32;
        };
        let Some(h) = phoenix_syscall_abi::PackedSocketDescriptor::from_raw(raw) else {
            return 33;
        };
        return if phoenix_user_runtime::socket_close(h).is_ok() {
            SUCCESS
        } else {
            34
        };
    }
    if info.environment_count == 0
        && info.argument_count == 2
        && vector_entry_matches(info.argument_vector, 0, b"--loop-self")
    {
        let Some(cap) = hex_arg(info.argument_vector, 1) else {
            return 100;
        };
        return loopback_self(cap);
    }
    if info.environment_count == 0
        && info.argument_count == 4
        && vector_entry_matches(info.argument_vector, 0, b"--loop-send")
    {
        let (Some(cap), Some(foreign), Some(stream)) = (
            hex_arg(info.argument_vector, 1),
            hex_arg(info.argument_vector, 2),
            hex_arg(info.argument_vector, 3),
        ) else {
            return 101;
        };
        return loopback_send(cap, foreign, stream);
    }
    if info.environment_count == 0
        && info.argument_count == 3
        && vector_entry_matches(info.argument_vector, 0, b"--loop-recv")
    {
        let (Some(udp), Some(stream)) = (
            hex_arg(info.argument_vector, 1),
            hex_arg(info.argument_vector, 2),
        ) else {
            return 102;
        };
        return loopback_receive(udp, stream);
    }
    if info.environment_count == 0
        && info.argument_count == 2
        && vector_entry_matches(info.argument_vector, 0, b"--net-disabled")
    {
        let Some(cap) = hex_arg(info.argument_vector, 1) else {
            return 180;
        };
        return network_config_probe(cap, false);
    }
    if info.environment_count == 0
        && info.argument_count == 2
        && vector_entry_matches(info.argument_vector, 0, b"--net-restored")
    {
        let Some(cap) = hex_arg(info.argument_vector, 1) else {
            return 181;
        };
        return network_config_probe(cap, true);
    }
    if info.argument_count != 2 || info.environment_count != 1 {
        return FAILURE_START_INFO;
    }

    if !vector_entry_matches(info.argument_vector, 0, ARGUMENT_ZERO)
        || !vector_entry_matches(info.argument_vector, 1, ARGUMENT_ONE)
    {
        return FAILURE_ARGUMENTS;
    }

    if !vector_entry_matches(info.environment_vector, 0, ENVIRONMENT_ZERO) {
        return FAILURE_ENVIRONMENT;
    }

    if phoenix_user_runtime::console_write(b"userspace console self-test: OK\n").is_err() {
        return FAILURE_CONSOLE;
    }

    SUCCESS
}

fn vector_entry_matches(vector: u64, index: usize, expected: &[u8]) -> bool {
    if vector == 0 {
        return false;
    }

    let entry = unsafe { (vector as *const ProcessStartString).add(index).read() };
    if entry.length != expected.len() as u64 || entry.address == 0 {
        return false;
    }

    let bytes = unsafe { core::slice::from_raw_parts(entry.address as *const u8, expected.len()) };
    bytes == expected
}

fn hex_arg(vector: u64, index: usize) -> Option<u64> {
    let entry = unsafe { (vector as *const ProcessStartString).add(index).read() };
    if entry.length != 16 || entry.address == 0 {
        return None;
    }
    let bytes = unsafe { core::slice::from_raw_parts(entry.address as *const u8, 16) };
    phoenix_syscall_abi::PackedCapabilityHandle::parse_hex(bytes).map(|handle| handle.raw())
}

fn socket_probe(cap: u64, foreign: u64) -> u64 {
    use phoenix_syscall_abi::{
        PackedCapabilityHandle, PackedSocketDescriptor, SOCKET_DATAGRAM, SOCKET_STREAM,
        SYSCALL_STATUS_ACCESS_DENIED, SYSCALL_STATUS_BAD_ARGUMENTS,
        SYSCALL_STATUS_OPERATION_NOT_READY,
    };
    use phoenix_user_runtime::{self as rt, SyscallError};
    const PEER: [u8; 4] = [192, 0, 2, 2];
    const AGAIN: u64 = SYSCALL_STATUS_OPERATION_NOT_READY as u64;
    const BAD: u64 = SYSCALL_STATUS_BAD_ARGUMENTS as u64;
    const DENIED: u64 = SYSCALL_STATUS_ACCESS_DENIED as u64;
    let cap = PackedCapabilityHandle::from_raw(cap);
    let status = |e: SyscallError| e.status();
    macro_rules! need {
        ($condition:expr,$code:expr) => {
            if !$condition {
                return $code;
            }
        };
    }
    macro_rules! some {
        ($value:expr,$code:expr) => {
            match $value {
                Ok(value) => value,
                Err(_) => return $code,
            }
        };
    }
    macro_rules! log {
        ($msg:expr,$code:expr) => {
            need!(rt::console_write($msg).is_ok(), $code);
        };
    }
    need!(
        rt::socket_create(
            PackedCapabilityHandle::new(u32::MAX, u32::MAX),
            SOCKET_DATAGRAM
        )
        .map_err(status)
            == Err(DENIED),
        40
    );
    let foreign = PackedSocketDescriptor::from_raw(foreign).unwrap();
    need!(rt::socket_close(foreign).map_err(status) == Err(DENIED), 41);
    let quota_a = some!(rt::socket_create(cap, SOCKET_DATAGRAM), 84);
    let quota_b = some!(rt::socket_create(cap, SOCKET_DATAGRAM), 85);
    need!(
        rt::socket_create(cap, SOCKET_STREAM).map_err(status)
            == Err(phoenix_syscall_abi::SYSCALL_STATUS_RESOURCE_EXHAUSTED as u64),
        86
    );
    some!(rt::socket_close(quota_a), 87);
    some!(rt::socket_close(quota_b), 88);
    let udp = some!(rt::socket_create(cap, SOCKET_DATAGRAM), 42);
    need!(rt::socket_bind(udp, 0).map_err(status) == Err(BAD), 43);
    some!(rt::socket_bind(udp, 9200), 44);
    need!(
        rt::socket_connect(udp, [192, 0, 2, 3], 9201).map_err(status) == Err(BAD),
        45
    );
    some!(rt::socket_connect(udp, PEER, 9201), 46);
    let mut buf = [0_u8; 16];
    need!(
        rt::socket_recv(udp, &mut buf).map_err(status) == Err(AGAIN),
        47
    );
    need!(
        rt::phoenix_socket_send(udp.raw(), core::ptr::null(), 513).status == BAD,
        48
    );
    need!(
        rt::phoenix_socket_recv(udp.raw(), 0x4600_3fff as *mut u8, 2).status == BAD,
        49
    );
    need!(
        rt::phoenix_socket_recv(udp.raw(), b"readonly".as_ptr() as *mut u8, 2).status == BAD,
        50
    );
    let mut sent = false;
    for _ in 0..250_000 {
        match rt::socket_send(udp, b"socket-udp") {
            Ok(10) => {
                sent = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 51,
        }
    }
    need!(sent, 51);
    log!(b"socket userspace udp sent: OK\n", 52);
    let mut short = [0; 2];
    let mut ready = false;
    for _ in 0..250_000 {
        match rt::socket_recv(udp, &mut short) {
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            Err(e) if e.status() == BAD => {
                ready = true;
                break;
            }
            _ => return 53,
        }
    }
    need!(ready, 54);
    need!(
        rt::phoenix_socket_recv(udp.raw(), b"readonly".as_ptr() as *mut u8, 8).status == BAD,
        55
    );
    need!(
        rt::socket_recv(udp, &mut buf) == Ok(8) && &buf[..8] == b"peer-udp",
        56
    );
    some!(rt::socket_close(udp), 57);
    need!(rt::socket_close(udp).map_err(status) == Err(BAD), 58);
    log!(b"socket userspace udp received stale denied: OK\n", 59);

    let tcp = some!(rt::socket_create(cap, SOCKET_STREAM), 60);
    some!(rt::socket_bind(tcp, 9300), 61);
    need!(
        rt::socket_connect(tcp, PEER, 9301).map_err(status) == Err(AGAIN),
        62
    );
    log!(b"socket userspace tcp syn ready: OK\n", 63);
    let mut ready = false;
    for _ in 0..250_000 {
        match rt::socket_connect(tcp, PEER, 9301) {
            Ok(()) => {
                ready = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 64,
        }
    }
    need!(ready, 65);
    let mut sent = false;
    for _ in 0..250_000 {
        match rt::socket_send(tcp, b"socket-tcp") {
            Ok(10) => {
                sent = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 66,
        }
    }
    need!(sent, 66);
    log!(b"socket userspace tcp data sent: OK\n", 67);
    let mut first = [0; 3];
    let mut ready = false;
    for _ in 0..250_000 {
        match rt::socket_recv(tcp, &mut first) {
            Ok(3) => {
                ready = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 68,
        }
    }
    need!(ready && &first == b"pee", 69);
    need!(
        rt::socket_recv(tcp, &mut buf) == Ok(5) && &buf[..5] == b"r-tcp",
        70
    );
    let mut closed = false;
    for _ in 0..250_000 {
        match rt::socket_close(tcp) {
            Ok(()) => {
                closed = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 71,
        }
    }
    need!(closed, 71);
    log!(b"socket userspace tcp received closed: OK\n", 72);

    let listener = some!(rt::socket_create(cap, SOCKET_STREAM), 73);
    some!(rt::socket_bind(listener, 9400), 74);
    some!(rt::socket_listen(listener, PEER, 9401), 75);
    need!(
        rt::socket_accept(listener).map_err(status) == Err(AGAIN),
        76
    );
    log!(b"socket userspace passive listening: OK\n", 77);
    let mut accepted = None;
    for _ in 0..250_000 {
        match rt::socket_accept(listener) {
            Ok(h) => {
                accepted = Some(h);
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 78,
        }
    }
    let Some(child) = accepted else {
        return 79;
    };
    need!(
        child != listener && rt::socket_close(listener).map_err(status) == Err(BAD),
        80
    );
    need!(
        rt::socket_recv(child, &mut buf) == Ok(7) && &buf[..7] == b"passive",
        81
    );
    let mut sent = false;
    for _ in 0..250_000 {
        match rt::socket_send(child, b"accepted") {
            Ok(8) => {
                sent = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 82,
        }
    }
    need!(sent, 82);
    let mut closed = false;
    for _ in 0..250_000 {
        match rt::socket_close(child) {
            Ok(()) => {
                closed = true;
                break;
            }
            Err(e) if e.status() == AGAIN => core::hint::spin_loop(),
            _ => return 89,
        }
    }
    need!(closed, 89);
    log!(b"socket userspace passive accepted: OK\n", 83);
    // Намеренно оставить connected datagram: exit cleanup не зависит от TX.
    let leaked = some!(rt::socket_create(cap, SOCKET_DATAGRAM), 90);
    some!(rt::socket_bind(leaked, 9500), 91);
    some!(rt::socket_connect(leaked, PEER, 9501), 92);
    SUCCESS
}

const LOOPBACK: [u8; 4] = [127, 0, 0, 1];
const AGAIN: u64 = phoenix_syscall_abi::SYSCALL_STATUS_OPERATION_NOT_READY as u64;
const BAD: u64 = phoenix_syscall_abi::SYSCALL_STATUS_BAD_ARGUMENTS as u64;
const DENIED: u64 = phoenix_syscall_abi::SYSCALL_STATUS_ACCESS_DENIED as u64;
const RESET: u64 = phoenix_syscall_abi::SYSCALL_STATUS_CONNECTION_RESET as u64;
fn status(error: phoenix_user_runtime::SyscallError) -> u64 {
    error.status()
}
macro_rules! require_loop {
    ($condition:expr,$code:expr) => {
        if !$condition {
            return $code;
        }
    };
}
macro_rules! get_loop {
    ($value:expr,$code:expr) => {
        match $value {
            Ok(value) => value,
            Err(_) => return $code,
        }
    };
}

fn loopback_self(raw_cap: u64) -> u64 {
    use phoenix_syscall_abi::{PackedCapabilityHandle, SOCKET_DATAGRAM, SOCKET_STREAM};
    use phoenix_user_runtime as rt;
    let cap = PackedCapabilityHandle::from_raw(raw_cap);
    require_loop!(
        rt::socket_create(
            PackedCapabilityHandle::new(u32::MAX, u32::MAX),
            SOCKET_DATAGRAM
        )
        .map_err(status)
            == Err(DENIED),
        110
    );
    let udp = get_loop!(rt::socket_create(cap, SOCKET_DATAGRAM), 111);
    require_loop!(rt::socket_bind(udp, 0).map_err(status) == Err(BAD), 112);
    get_loop!(rt::socket_bind(udp, 9800), 113);
    require_loop!(
        rt::socket_connect(udp, [127, 0, 0, 2], 9800).map_err(status) == Err(BAD),
        114
    );
    get_loop!(rt::socket_connect(udp, LOOPBACK, 9800), 115);
    require_loop!(
        rt::socket_connect(udp, [192, 0, 2, 2], 9800).map_err(status) == Err(BAD),
        116
    );
    let mut buffer = [0; 512];
    require_loop!(
        rt::socket_recv(udp, &mut buffer).map_err(status) == Err(AGAIN),
        117
    );
    require_loop!(
        rt::socket_send(udp, &[0x5a; 513]).map_err(status) == Err(BAD),
        118
    );
    require_loop!(rt::socket_send(udp, &[0x5a; 512]) == Ok(512), 119);
    require_loop!(
        rt::socket_send(udp, b"full").map_err(status) == Err(AGAIN),
        120
    );
    require_loop!(
        rt::socket_recv(udp, &mut buffer[..511]).map_err(status) == Err(BAD),
        121
    );
    require_loop!(
        rt::phoenix_socket_recv(udp.raw(), b"readonly".as_ptr() as *mut u8, 16).status == BAD,
        122
    );
    require_loop!(
        rt::socket_recv(udp, &mut buffer) == Ok(512) && buffer == [0x5a; 512],
        123
    );
    require_loop!(rt::socket_send(udp, &[]) == Ok(0), 124);
    require_loop!(rt::socket_recv(udp, &mut buffer) == Ok(0), 125);
    require_loop!(
        rt::socket_recv(udp, &mut buffer).map_err(status) == Err(AGAIN),
        126
    );
    get_loop!(rt::socket_close(udp), 127);
    require_loop!(
        rt::socket_send(udp, b"stale").map_err(status) == Err(BAD),
        128
    );
    get_loop!(rt::console_write(b"loopback userspace self UDP: OK\n"), 129);
    let client = get_loop!(rt::socket_create(cap, SOCKET_STREAM), 130);
    let listener = get_loop!(rt::socket_create(cap, SOCKET_STREAM), 131);
    require_loop!(
        rt::socket_create(cap, SOCKET_DATAGRAM).map_err(status)
            == Err(phoenix_syscall_abi::SYSCALL_STATUS_RESOURCE_EXHAUSTED as u64),
        132
    );
    get_loop!(rt::socket_bind(client, 9810), 133);
    get_loop!(rt::socket_bind(listener, 9811), 134);
    require_loop!(
        rt::socket_connect(client, LOOPBACK, 9811).map_err(status) == Err(AGAIN),
        135
    );
    get_loop!(rt::socket_listen(listener, LOOPBACK, 9810), 136);
    require_loop!(
        rt::socket_accept(listener).map_err(status) == Err(AGAIN),
        137
    );
    get_loop!(rt::socket_connect(client, LOOPBACK, 9811), 138);
    require_loop!(
        rt::socket_send(client, b"before").map_err(status) == Err(AGAIN),
        139
    );
    let child = get_loop!(rt::socket_accept(listener), 140);
    require_loop!(
        child != listener && rt::socket_close(listener).map_err(status) == Err(BAD),
        141
    );
    require_loop!(rt::socket_send(client, b"abcdef") == Ok(6), 142);
    require_loop!(
        rt::socket_send(client, b"full").map_err(status) == Err(AGAIN),
        143
    );
    require_loop!(
        rt::socket_recv(child, &mut buffer[..2]) == Ok(2) && &buffer[..2] == b"ab",
        144
    );
    require_loop!(
        rt::socket_recv(child, &mut buffer[..4]) == Ok(4) && &buffer[..4] == b"cdef",
        145
    );
    require_loop!(rt::socket_send(child, b"back") == Ok(4), 146);
    require_loop!(
        rt::socket_recv(client, &mut buffer) == Ok(4) && &buffer[..4] == b"back",
        147
    );
    require_loop!(rt::socket_send(client, b"last") == Ok(4), 148);
    get_loop!(rt::socket_close(client), 149);
    require_loop!(
        rt::socket_send(child, b"reset").map_err(status) == Err(RESET),
        150
    );
    require_loop!(
        rt::socket_recv(child, &mut buffer) == Ok(4) && &buffer[..4] == b"last",
        151
    );
    require_loop!(
        rt::socket_recv(child, &mut buffer).map_err(status) == Err(RESET),
        152
    );
    get_loop!(rt::socket_close(child), 153);
    get_loop!(
        rt::console_write(b"loopback userspace self stream: OK\n"),
        154
    );
    SUCCESS
}

fn loopback_send(raw_cap: u64, foreign: u64, stream: u64) -> u64 {
    use phoenix_syscall_abi::{PackedCapabilityHandle, PackedSocketDescriptor, SOCKET_DATAGRAM};
    use phoenix_user_runtime as rt;
    let cap = PackedCapabilityHandle::from_raw(raw_cap);
    let foreign = PackedSocketDescriptor::from_raw(foreign).unwrap();
    let stream = PackedSocketDescriptor::from_raw(stream).unwrap();
    let mut buf = [0; 16];
    require_loop!(
        rt::socket_recv(foreign, &mut buf).map_err(status) == Err(DENIED),
        160
    );
    require_loop!(
        rt::socket_close(foreign).map_err(status) == Err(DENIED),
        161
    );
    let udp = get_loop!(rt::socket_create(cap, SOCKET_DATAGRAM), 162);
    get_loop!(rt::socket_bind(udp, 9600), 163);
    get_loop!(rt::socket_connect(udp, LOOPBACK, 9601), 164);
    require_loop!(rt::socket_send(udp, b"cross-udp") == Ok(9), 165);
    require_loop!(rt::socket_send(stream, b"cross-stream") == Ok(12), 166);
    require_loop!(
        rt::socket_send(udp, b"full").map_err(status) == Err(AGAIN),
        167
    );
    require_loop!(
        rt::socket_send(stream, b"full").map_err(status) == Err(AGAIN),
        168
    );
    get_loop!(
        rt::console_write(b"loopback userspace cross owner send: OK\n"),
        169
    );
    // Both descriptors deliberately left for process_exit cleanup.
    SUCCESS
}

fn loopback_receive(udp: u64, stream: u64) -> u64 {
    use phoenix_syscall_abi::PackedSocketDescriptor;
    use phoenix_user_runtime as rt;
    let udp = PackedSocketDescriptor::from_raw(udp).unwrap();
    let stream = PackedSocketDescriptor::from_raw(stream).unwrap();
    let mut buffer = [0; 16];
    require_loop!(
        rt::socket_recv(udp, &mut buffer[..8]).map_err(status) == Err(BAD),
        170
    );
    require_loop!(
        rt::socket_recv(udp, &mut buffer) == Ok(9) && &buffer[..9] == b"cross-udp",
        171
    );
    require_loop!(
        rt::socket_recv(udp, &mut buffer).map_err(status) == Err(RESET),
        172
    );
    require_loop!(
        rt::socket_recv(stream, &mut buffer[..6]) == Ok(6) && &buffer[..6] == b"cross-",
        173
    );
    require_loop!(
        rt::socket_recv(stream, &mut buffer) == Ok(6) && &buffer[..6] == b"stream",
        174
    );
    require_loop!(
        rt::socket_recv(stream, &mut buffer).map_err(status) == Err(RESET),
        175
    );
    require_loop!(
        rt::socket_send(stream, b"reset").map_err(status) == Err(RESET),
        176
    );
    get_loop!(
        rt::console_write(b"loopback userspace cross owner receive: OK\n"),
        177
    );
    // process_exit closes only these receiver-generation descriptors.
    SUCCESS
}

fn network_config_probe(raw_cap: u64, enabled: bool) -> u64 {
    use phoenix_syscall_abi::{PackedCapabilityHandle, SOCKET_DATAGRAM, SOCKET_STREAM};
    use phoenix_user_runtime as rt;
    let cap = PackedCapabilityHandle::from_raw(raw_cap);
    // Ordinary socket capability must not read or modify configuration.
    require_loop!(rt::network_status(cap).map_err(status) == Err(DENIED), 182);
    require_loop!(
        rt::network_set_loopback(cap, true).map_err(status) == Err(DENIED),
        183
    );
    let udp = get_loop!(rt::socket_create(cap, SOCKET_DATAGRAM), 184);
    get_loop!(rt::socket_bind(udp, 9920), 185);
    if !enabled {
        require_loop!(
            rt::socket_connect(udp, LOOPBACK, 9920).map_err(status) == Err(DENIED),
            186
        );
        let stream = get_loop!(rt::socket_create(cap, SOCKET_STREAM), 187);
        get_loop!(rt::socket_bind(stream, 9921), 188);
        require_loop!(
            rt::socket_listen(stream, LOOPBACK, 9922).map_err(status) == Err(DENIED),
            189
        );
        get_loop!(
            rt::console_write(b"network console disabled route denied: OK\n"),
            190
        );
        return SUCCESS;
    }
    get_loop!(rt::socket_connect(udp, LOOPBACK, 9920), 191);
    require_loop!(rt::socket_send(udp, b"restored") == Ok(8), 192);
    let mut buffer = [0; 8];
    require_loop!(
        rt::socket_recv(udp, &mut buffer) == Ok(8) && &buffer == b"restored",
        193
    );
    get_loop!(
        rt::console_write(b"network console loopback delivery restored: OK\n"),
        194
    );
    SUCCESS
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    phoenix_user_runtime::process_exit(FAILURE_PANIC)
}
