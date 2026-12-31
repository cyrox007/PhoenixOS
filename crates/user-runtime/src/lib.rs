#![no_std]

use core::arch::asm;

use phoenix_syscall_abi::{
    ConsoleWriteArguments, FILE_OPEN_CREATE, FILE_OPEN_READ, FILE_OPEN_TRUNCATE, FILE_OPEN_WRITE,
    FILE_READY_ERROR, FILE_READY_HANGUP, FILE_READY_READ, FILE_READY_WRITE, FILE_SEEK_CURRENT,
    FILE_SEEK_END, FILE_SEEK_START, FileIoArguments, FileOpenArguments, FilePollArguments,
    FileSeekArguments, InputEventRecord, InputReadArguments, IpcReceiveArguments,
    IpcReceiveMetadata, IpcSendArguments, PackedCapabilityHandle, PackedFileDescriptor,
    ProcessStartInfo, SYSCALL_STATUS_ACCESS_DENIED, SYSCALL_STATUS_BAD_ARGUMENTS,
    SYSCALL_STATUS_OPERATION_NOT_READY, SYSCALL_STATUS_UNKNOWN_CALL, SyscallRequest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyscallError {
    status: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeCallResult {
    pub value: u64,
    pub status: u64,
}

impl RuntimeCallResult {
    pub const fn is_success(self) -> bool {
        self.status == 0
    }
}

pub const ERRNO_EIO: i32 = 5;
pub const ERRNO_EAGAIN: i32 = 11;
pub const ERRNO_EACCES: i32 = 13;
pub const ERRNO_EINVAL: i32 = 22;
pub const ERRNO_ENFILE: i32 = 23;
pub const ERRNO_ECONNRESET: i32 = 104;
pub const ERRNO_ENOSYS: i32 = 38;

pub const fn errno_from_status(status: u64) -> i32 {
    match status {
        0 => 0,
        value if value == SYSCALL_STATUS_UNKNOWN_CALL as u64 => ERRNO_ENOSYS,
        value if value == SYSCALL_STATUS_BAD_ARGUMENTS as u64 => ERRNO_EINVAL,
        value if value == SYSCALL_STATUS_OPERATION_NOT_READY as u64 => ERRNO_EAGAIN,
        value if value == SYSCALL_STATUS_ACCESS_DENIED as u64 => ERRNO_EACCES,
        value if value == phoenix_syscall_abi::SYSCALL_STATUS_RESOURCE_EXHAUSTED as u64 => {
            ERRNO_ENFILE
        }
        value if value == phoenix_syscall_abi::SYSCALL_STATUS_CONNECTION_RESET as u64 => {
            ERRNO_ECONNRESET
        }
        _ => ERRNO_EIO,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_errno_from_status(status: u64) -> i32 {
    errno_from_status(status)
}

pub type MainFunction = extern "C" fn() -> u64;
pub type ArgumentMainFunction = extern "C" fn(*const ProcessStartInfo) -> u64;

/// Runs a user program's main function and terminates the current process with
/// the returned status.
pub fn start(main: MainFunction) -> ! {
    process_exit(run_main(main))
}

/// Runs a C-compatible main function with the kernel-provided process-entry
/// block and terminates the process with its return value.
pub fn start_with_info(main: ArgumentMainFunction, info: &ProcessStartInfo) -> ! {
    process_exit(run_main_with_info(main, info))
}

/// Terminates the current process. A conforming kernel never returns from this
/// system call; trap if it rejects the request instead of continuing execution.
pub fn process_exit(status: u64) -> ! {
    let _ = invoke(build_process_exit_request(status));

    unsafe {
        asm!("ud2", options(noreturn));
    }
}

impl SyscallError {
    pub const fn status(self) -> u64 {
        self.status
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    flags: u64,
}

impl OpenOptions {
    pub const fn read_only() -> Self {
        Self {
            flags: FILE_OPEN_READ,
        }
    }

    pub const fn write_only() -> Self {
        Self {
            flags: FILE_OPEN_WRITE,
        }
    }

    pub const fn read_write() -> Self {
        Self {
            flags: FILE_OPEN_READ | FILE_OPEN_WRITE,
        }
    }

    pub const fn create(mut self) -> Self {
        self.flags |= FILE_OPEN_CREATE;
        self
    }

    pub const fn truncate(mut self) -> Self {
        self.flags |= FILE_OPEN_TRUNCATE;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(i64),
    Current(i64),
    End(i64),
}

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileReadyEvents(u64);

impl FileReadyEvents {
    pub const READ: Self = Self(FILE_READY_READ);
    pub const WRITE: Self = Self(FILE_READY_WRITE);
    pub const ERROR: Self = Self(FILE_READY_ERROR);
    pub const HANGUP: Self = Self(FILE_READY_HANGUP);

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }
}

pub fn file_open(path: &str, options: OpenOptions) -> Result<PackedFileDescriptor, SyscallError> {
    let value = invoke(build_file_open_request(path, options))?;
    Ok(PackedFileDescriptor::from_raw(value))
}

pub fn file_read(
    descriptor: PackedFileDescriptor,
    buffer: &mut [u8],
) -> Result<usize, SyscallError> {
    let value = invoke(build_file_read_request(descriptor, buffer))?;
    usize::try_from(value).map_err(|_| SyscallError { status: u64::MAX })
}

pub fn file_write(descriptor: PackedFileDescriptor, buffer: &[u8]) -> Result<usize, SyscallError> {
    let value = invoke(build_file_write_request(descriptor, buffer))?;
    usize::try_from(value).map_err(|_| SyscallError { status: u64::MAX })
}

pub fn file_seek(descriptor: PackedFileDescriptor, from: SeekFrom) -> Result<u64, SyscallError> {
    invoke(build_file_seek_request(descriptor, from))
}

pub fn file_close(descriptor: PackedFileDescriptor) -> Result<(), SyscallError> {
    invoke(SyscallRequest::file_close(descriptor)).map(|_| ())
}

pub fn file_poll(
    descriptor: PackedFileDescriptor,
    events: FileReadyEvents,
) -> Result<FileReadyEvents, SyscallError> {
    let ready = invoke(SyscallRequest::file_poll(FilePollArguments {
        descriptor,
        events: events.bits(),
    }))?;
    Ok(FileReadyEvents::from_bits(ready))
}

/// Получает одну запись от ядра при наличии права чтения устройства ввода.
/// Если очередь пуста, возвращает ошибку EAGAIN без изменения `event`.
pub fn input_read(
    capability: PackedCapabilityHandle,
    event: &mut InputEventRecord,
) -> Result<(), SyscallError> {
    let request = build_input_read_request(capability, event);
    invoke(request).map(|_| ())
}

fn build_input_read_request(
    capability: PackedCapabilityHandle,
    event: &mut InputEventRecord,
) -> SyscallRequest {
    SyscallRequest::input_read(InputReadArguments {
        capability,
        event_address: event as *mut InputEventRecord as u64,
        event_capacity: core::mem::size_of::<InputEventRecord>() as u64,
    })
}

pub fn console_write(buffer: &[u8]) -> Result<usize, SyscallError> {
    let value = invoke(SyscallRequest::console_write(ConsoleWriteArguments {
        buffer_address: buffer.as_ptr() as u64,
        buffer_length: buffer.len() as u64,
    }))?;
    usize::try_from(value).map_err(|_| SyscallError { status: u64::MAX })
}

pub use phoenix_syscall_abi::{PackedSocketDescriptor, SOCKET_DATAGRAM, SOCKET_STREAM};
use phoenix_syscall_abi::{
    SYSCALL_SOCKET_ACCEPT, SYSCALL_SOCKET_CLOSE, SYSCALL_SOCKET_CONNECT, SYSCALL_SOCKET_LISTEN,
    SYSCALL_SOCKET_RECV, SYSCALL_SOCKET_SEND,
};

pub fn socket_create(
    capability: PackedCapabilityHandle,
    kind: u64,
) -> Result<PackedSocketDescriptor, SyscallError> {
    PackedSocketDescriptor::from_raw(invoke(SyscallRequest::socket_create(capability, kind))?)
        .ok_or(SyscallError { status: u64::MAX })
}
/// Read the live bounded service configuration; three register-only reads,
/// not fabricated counters or a promise of general routing support.
pub fn network_status(
    capability: PackedCapabilityHandle,
) -> Result<phoenix_syscall_abi::NetworkConsoleStatus, SyscallError> {
    use phoenix_syscall_abi::{
        NETWORK_GET_LOCAL_IPV4, NETWORK_GET_PEER_IPV4, NETWORK_GET_STATUS, NetworkConsoleStatus,
    };
    let flags = invoke(SyscallRequest::network_control(
        capability,
        NETWORK_GET_STATUS,
        0,
    ))?;
    let local = invoke(SyscallRequest::network_control(
        capability,
        NETWORK_GET_LOCAL_IPV4,
        0,
    ))?;
    let peer = invoke(SyscallRequest::network_control(
        capability,
        NETWORK_GET_PEER_IPV4,
        0,
    ))?;
    NetworkConsoleStatus::decode(flags, local, peer).ok_or(SyscallError { status: u64::MAX })
}
pub fn network_set_loopback(
    capability: PackedCapabilityHandle,
    enabled: bool,
) -> Result<(), SyscallError> {
    invoke(SyscallRequest::network_control(
        capability,
        phoenix_syscall_abi::NETWORK_SET_LOOPBACK,
        u64::from(enabled),
    ))
    .map(|_| ())
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_network_control(
    capability: u64,
    operation: u64,
    value: u64,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::network_control(
        PackedCapabilityHandle::from_raw(capability),
        operation,
        value,
    ))
}
pub fn socket_bind(h: PackedSocketDescriptor, port: u16) -> Result<(), SyscallError> {
    invoke(SyscallRequest::socket_bind(h, port)).map(|_| ())
}
pub fn socket_connect(
    h: PackedSocketDescriptor,
    ip: [u8; 4],
    port: u16,
) -> Result<(), SyscallError> {
    invoke(SyscallRequest::socket_peer(
        SYSCALL_SOCKET_CONNECT,
        h,
        ip,
        port,
    ))
    .map(|_| ())
}
pub fn socket_listen(
    h: PackedSocketDescriptor,
    ip: [u8; 4],
    port: u16,
) -> Result<(), SyscallError> {
    invoke(SyscallRequest::socket_peer(
        SYSCALL_SOCKET_LISTEN,
        h,
        ip,
        port,
    ))
    .map(|_| ())
}
pub fn socket_accept(h: PackedSocketDescriptor) -> Result<PackedSocketDescriptor, SyscallError> {
    PackedSocketDescriptor::from_raw(invoke(SyscallRequest::socket_handle(
        SYSCALL_SOCKET_ACCEPT,
        h,
    ))?)
    .ok_or(SyscallError { status: u64::MAX })
}
pub fn socket_send(h: PackedSocketDescriptor, data: &[u8]) -> Result<usize, SyscallError> {
    usize::try_from(invoke(SyscallRequest::socket_io(
        SYSCALL_SOCKET_SEND,
        h,
        data.as_ptr() as u64,
        data.len() as u64,
    ))?)
    .map_err(|_| SyscallError { status: u64::MAX })
}
pub fn socket_recv(h: PackedSocketDescriptor, data: &mut [u8]) -> Result<usize, SyscallError> {
    usize::try_from(invoke(SyscallRequest::socket_io(
        SYSCALL_SOCKET_RECV,
        h,
        data.as_mut_ptr() as u64,
        data.len() as u64,
    ))?)
    .map_err(|_| SyscallError { status: u64::MAX })
}
pub fn socket_close(h: PackedSocketDescriptor) -> Result<(), SyscallError> {
    invoke(SyscallRequest::socket_handle(SYSCALL_SOCKET_CLOSE, h)).map(|_| ())
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_create(capability: u64, kind: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::socket_create(
        PackedCapabilityHandle::from_raw(capability),
        kind,
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_bind(handle: u64, port: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        phoenix_syscall_abi::SYSCALL_SOCKET_BIND,
        [handle, port, 0, 0, 0, 0],
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_connect(handle: u64, ip: u64, port: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        SYSCALL_SOCKET_CONNECT,
        [handle, ip, port, 0, 0, 0],
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_listen(handle: u64, ip: u64, port: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        SYSCALL_SOCKET_LISTEN,
        [handle, ip, port, 0, 0, 0],
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_accept(handle: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        SYSCALL_SOCKET_ACCEPT,
        [handle, 0, 0, 0, 0, 0],
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_send(handle: u64, data: *const u8, len: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        SYSCALL_SOCKET_SEND,
        [handle, data as u64, len, 0, 0, 0],
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_recv(handle: u64, data: *mut u8, len: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        SYSCALL_SOCKET_RECV,
        [handle, data as u64, len, 0, 0, 0],
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn phoenix_socket_close(handle: u64) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::new(
        SYSCALL_SOCKET_CLOSE,
        [handle, 0, 0, 0, 0, 0],
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_file_open(
    path: *const u8,
    path_length: u64,
    flags: u64,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::file_open(FileOpenArguments {
        path_address: path as u64,
        path_length,
        flags,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_file_read(
    descriptor: PackedFileDescriptor,
    buffer: *mut u8,
    buffer_length: u64,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::file_read(FileIoArguments {
        descriptor,
        buffer_address: buffer as u64,
        buffer_length,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_file_write(
    descriptor: PackedFileDescriptor,
    buffer: *const u8,
    buffer_length: u64,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::file_write(FileIoArguments {
        descriptor,
        buffer_address: buffer as u64,
        buffer_length,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_file_seek(
    descriptor: PackedFileDescriptor,
    offset: i64,
    origin: u64,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::file_seek(FileSeekArguments {
        descriptor,
        offset,
        origin,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_file_close(descriptor: PackedFileDescriptor) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::file_close(descriptor))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_file_poll(
    descriptor: PackedFileDescriptor,
    events: u64,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::file_poll(FilePollArguments {
        descriptor,
        events,
    }))
}

#[unsafe(no_mangle)]
pub extern "C" fn phoenix_input_read(
    capability: PackedCapabilityHandle,
    event: *mut InputEventRecord,
) -> RuntimeCallResult {
    invoke_raw(SyscallRequest::input_read(InputReadArguments {
        capability,
        event_address: event as u64,
        event_capacity: core::mem::size_of::<InputEventRecord>() as u64,
    }))
}

pub fn ipc_send(
    endpoint: PackedCapabilityHandle,
    words: &[u64],
    transferred_capability: Option<PackedCapabilityHandle>,
) -> Result<u64, SyscallError> {
    invoke(build_ipc_send_request(
        endpoint,
        words,
        transferred_capability,
    ))
}

pub fn ipc_receive(
    endpoint: PackedCapabilityHandle,
    words: &mut [u64],
    metadata: &mut IpcReceiveMetadata,
) -> Result<u64, SyscallError> {
    invoke(build_ipc_receive_request(endpoint, words, metadata))
}

fn build_file_open_request(path: &str, options: OpenOptions) -> SyscallRequest {
    SyscallRequest::file_open(FileOpenArguments {
        path_address: path.as_ptr() as u64,
        path_length: path.len() as u64,
        flags: options.flags,
    })
}

fn build_file_read_request(descriptor: PackedFileDescriptor, buffer: &mut [u8]) -> SyscallRequest {
    SyscallRequest::file_read(FileIoArguments {
        descriptor,
        buffer_address: buffer.as_mut_ptr() as u64,
        buffer_length: buffer.len() as u64,
    })
}

fn build_file_write_request(descriptor: PackedFileDescriptor, buffer: &[u8]) -> SyscallRequest {
    SyscallRequest::file_write(FileIoArguments {
        descriptor,
        buffer_address: buffer.as_ptr() as u64,
        buffer_length: buffer.len() as u64,
    })
}

fn build_file_seek_request(descriptor: PackedFileDescriptor, from: SeekFrom) -> SyscallRequest {
    let (offset, origin) = match from {
        SeekFrom::Start(offset) => (offset, FILE_SEEK_START),
        SeekFrom::Current(offset) => (offset, FILE_SEEK_CURRENT),
        SeekFrom::End(offset) => (offset, FILE_SEEK_END),
    };
    SyscallRequest::file_seek(FileSeekArguments {
        descriptor,
        offset,
        origin,
    })
}

fn build_ipc_send_request(
    endpoint: PackedCapabilityHandle,
    words: &[u64],
    transferred_capability: Option<PackedCapabilityHandle>,
) -> SyscallRequest {
    SyscallRequest::ipc_send(IpcSendArguments {
        endpoint,
        words_address: words.as_ptr() as u64,
        word_count: words.len() as u64,
        transferred_capability,
        flags: 0,
    })
}

fn build_ipc_receive_request(
    endpoint: PackedCapabilityHandle,
    words: &mut [u64],
    metadata: &mut IpcReceiveMetadata,
) -> SyscallRequest {
    SyscallRequest::ipc_receive(IpcReceiveArguments {
        endpoint,
        words_address: words.as_mut_ptr() as u64,
        word_capacity: words.len() as u64,
        metadata_address: metadata as *mut IpcReceiveMetadata as u64,
        flags: 0,
    })
}

fn build_process_exit_request(status: u64) -> SyscallRequest {
    SyscallRequest::process_exit(status)
}

fn run_main(main: MainFunction) -> u64 {
    main()
}

fn run_main_with_info(main: ArgumentMainFunction, info: &ProcessStartInfo) -> u64 {
    main(info)
}

#[inline(always)]
fn invoke(request: SyscallRequest) -> Result<u64, SyscallError> {
    let result = invoke_raw(request);
    if result.is_success() {
        return Ok(result.value);
    }

    Err(SyscallError {
        status: result.status,
    })
}

#[inline(always)]
fn invoke_raw(request: SyscallRequest) -> RuntimeCallResult {
    let arguments = request.arguments;
    let mut value = request.number;
    let mut status = arguments[2];

    unsafe {
        asm!(
            "syscall",
            inlateout("rax") value,
            in("rdi") arguments[0],
            in("rsi") arguments[1],
            inlateout("rdx") status,
            in("r10") arguments[3],
            in("r8") arguments[4],
            in("r9") arguments[5],
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }

    RuntimeCallResult { value, status }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_syscall_abi::{
        NO_TRANSFERRED_CAPABILITY, SYSCALL_IPC_RECEIVE, SYSCALL_IPC_SEND, SYSCALL_PROCESS_EXIT,
    };

    extern "C" fn successful_main() -> u64 {
        23
    }

    extern "C" fn argument_main(info: *const ProcessStartInfo) -> u64 {
        let info = unsafe { &*info };
        info.argument_count + info.environment_count
    }

    #[test]
    fn socket_new_statuses_map_without_aliasing_eagain() {
        assert_eq!(
            errno_from_status(phoenix_syscall_abi::SYSCALL_STATUS_RESOURCE_EXHAUSTED as u64),
            ERRNO_ENFILE
        );
        assert_eq!(
            errno_from_status(phoenix_syscall_abi::SYSCALL_STATUS_CONNECTION_RESET as u64),
            ERRNO_ECONNRESET
        );
        assert_eq!(
            errno_from_status(phoenix_syscall_abi::SYSCALL_STATUS_TRANSPORT_ERROR as u64),
            ERRNO_EIO
        );
    }
    #[test]
    fn syscall_status_maps_to_basic_errno_values() {
        assert_eq!(errno_from_status(0), 0);
        assert_eq!(
            errno_from_status(SYSCALL_STATUS_UNKNOWN_CALL as u64),
            ERRNO_ENOSYS
        );
        assert_eq!(
            errno_from_status(SYSCALL_STATUS_BAD_ARGUMENTS as u64),
            ERRNO_EINVAL
        );
        assert_eq!(
            errno_from_status(SYSCALL_STATUS_OPERATION_NOT_READY as u64),
            ERRNO_EAGAIN
        );
        assert_eq!(
            errno_from_status(SYSCALL_STATUS_ACCESS_DENIED as u64),
            ERRNO_EACCES
        );
        assert_eq!(errno_from_status(u64::MAX), ERRNO_EIO);
    }

    #[test]
    fn c_result_has_stable_layout() {
        assert_eq!(core::mem::size_of::<RuntimeCallResult>(), 16);
        assert_eq!(core::mem::align_of::<RuntimeCallResult>(), 8);
        assert!(
            RuntimeCallResult {
                value: 7,
                status: 0,
            }
            .is_success()
        );
        assert!(
            !RuntimeCallResult {
                value: 0,
                status: 2,
            }
            .is_success()
        );
    }

    #[test]
    fn file_wrappers_build_stable_requests() {
        let path = "/etc/hostname";
        let open = build_file_open_request(path, OpenOptions::read_write().create().truncate());
        assert_eq!(open.number, phoenix_syscall_abi::SYSCALL_FILE_OPEN);
        assert_eq!(open.arguments[0], path.as_ptr() as u64);
        assert_eq!(open.arguments[1], path.len() as u64);
        assert_eq!(
            open.arguments[2],
            FILE_OPEN_READ | FILE_OPEN_WRITE | FILE_OPEN_CREATE | FILE_OPEN_TRUNCATE
        );

        let descriptor = PackedFileDescriptor::new(2, 7);
        let mut read_buffer = [0_u8; 8];
        let read_address = read_buffer.as_mut_ptr() as u64;
        let read = build_file_read_request(descriptor, &mut read_buffer);
        assert_eq!(read.arguments, [descriptor.raw(), read_address, 8, 0, 0, 0]);

        let write_buffer = *b"phoenix!";
        let write = build_file_write_request(descriptor, &write_buffer);
        assert_eq!(
            write.arguments,
            [descriptor.raw(), write_buffer.as_ptr() as u64, 8, 0, 0, 0]
        );

        let poll = SyscallRequest::file_poll(FilePollArguments {
            descriptor,
            events: FileReadyEvents::READ.union(FileReadyEvents::WRITE).bits(),
        });
        assert_eq!(
            poll.arguments,
            [
                descriptor.raw(),
                FILE_READY_READ | FILE_READY_WRITE,
                0,
                0,
                0,
                0
            ]
        );
    }

    #[test]
    fn seek_wrapper_preserves_signed_relative_offsets() {
        let descriptor = PackedFileDescriptor::new(3, 9);
        let request = build_file_seek_request(descriptor, SeekFrom::End(-4));

        assert_eq!(request.number, phoenix_syscall_abi::SYSCALL_FILE_SEEK);
        assert_eq!(
            request.arguments,
            [descriptor.raw(), (-4_i64) as u64, FILE_SEEK_END, 0, 0, 0]
        );
    }

    #[test]
    fn send_wrapper_builds_stable_register_contract() {
        let words = [0x11_u64, 0x22];
        let endpoint = PackedCapabilityHandle::new(3, 7);
        let transfer = PackedCapabilityHandle::new(5, 9);
        let request = build_ipc_send_request(endpoint, &words, Some(transfer));

        assert_eq!(request.number, SYSCALL_IPC_SEND);
        assert_eq!(request.arguments[0], endpoint.raw());
        assert_eq!(request.arguments[1], words.as_ptr() as u64);
        assert_eq!(request.arguments[2], 2);
        assert_eq!(request.arguments[3], transfer.raw());
        assert_eq!(request.arguments[4], 0);
        assert_eq!(request.arguments[5], 0);
    }

    #[test]
    fn send_wrapper_marks_missing_transfer_explicitly() {
        let words = [1_u64];
        let request = build_ipc_send_request(PackedCapabilityHandle::new(1, 1), &words, None);

        assert_eq!(request.arguments[3], NO_TRANSFERRED_CAPABILITY);
    }

    #[test]
    fn receive_wrapper_passes_mutable_buffers_and_metadata() {
        let endpoint = PackedCapabilityHandle::new(4, 8);
        let mut words = [0_u64; 6];
        let mut metadata = IpcReceiveMetadata::new(0, 0, None);
        let words_address = words.as_mut_ptr() as u64;
        let metadata_address = &mut metadata as *mut IpcReceiveMetadata as u64;
        let request = build_ipc_receive_request(endpoint, &mut words, &mut metadata);

        assert_eq!(request.number, SYSCALL_IPC_RECEIVE);
        assert_eq!(request.arguments[0], endpoint.raw());
        assert_eq!(request.arguments[1], words_address);
        assert_eq!(request.arguments[2], 6);
        assert_eq!(request.arguments[3], metadata_address);
        assert_eq!(request.arguments[4], 0);
        assert_eq!(request.arguments[5], 0);
    }

    #[test]
    fn process_exit_wrapper_builds_public_abi_request() {
        let request = build_process_exit_request(23);

        assert_eq!(request.number, SYSCALL_PROCESS_EXIT);
        assert_eq!(request.arguments, [23, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn runtime_entry_returns_main_status() {
        assert_eq!(run_main(successful_main), 23);
    }

    #[test]
    fn runtime_entry_passes_process_start_info() {
        let info = ProcessStartInfo::new(2, 0x4000, 1, 0x5000).unwrap();

        assert_eq!(run_main_with_info(argument_main, &info), 3);
    }
    #[test]
    fn input_wrapper_preserves_capability_and_destination() {
        let capability = PackedCapabilityHandle::new(3, 9);
        let mut event = InputEventRecord::EMPTY;
        let ptr = &mut event as *mut InputEventRecord as u64;
        let request = build_input_read_request(capability, &mut event);
        assert_eq!(request.number, phoenix_syscall_abi::SYSCALL_INPUT_READ);
        assert_eq!(request.arguments, [capability.raw(), ptr, 48, 0, 0, 0]);
    }
}
