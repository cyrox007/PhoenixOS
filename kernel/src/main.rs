#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]
#![feature(alloc_error_handler)]

extern crate alloc;

mod acpi;
mod arch;
mod dma_boot;
mod elf_user_loader;
mod file_user_memory;
mod heap;
mod input_service;
mod ipc_user_memory;
mod nvme_admin;
mod nvme_driver;
mod nvme_fs;
mod nvme_mmio;
mod pcie;
mod process_space;
mod qemu;
mod reference_edu;
mod serial;
mod thread;
mod thread_manager;
mod virtio_gpu;
mod virtio_memory;
mod virtio_net;
mod xhci_command;
mod xhci_driver;
mod xhci_mmio;
mod xhci_service;

use alloc::boxed::Box;
use alloc::vec::Vec;
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{BootInfo, entry_point};
use core::alloc::Layout;
use phoenix_framebuffer::route::{DisplayRoute, FirmwarePurpose};
use phoenix_framebuffer::{draw_boot_banner, draw_emergency_banner, firmware_sample};
use phoenix_memory::{MemorySummary, SystemFrameAllocator};
use phoenix_vm::{ActivePageTable, InactivePageTable, root_registry};
use qemu::ExitCode;
use x86_64::VirtAddr;
use x86_64::structures::paging::{Page, PageTableFlags, Size4KiB};

static USERSPACE_SMOKE_ELF: &[u8] = include_bytes!(env!("PHOENIX_USERSPACE_SMOKE"));
static USERSPACE_INPUT_PROBE_ELF: &[u8] = include_bytes!(env!("PHOENIX_USERSPACE_INPUT_PROBE"));
static USERSPACE_SHELL_ELF: &[u8] = include_bytes!(env!("PHOENIX_USERSPACE_SHELL"));

const SYSTEM_MEMORY_RANGE_CAPACITY: usize = 256;
const VM_TEST_ADDRESS: u64 = 0x0000_6000_0000_0000;
const VM_TEST_VALUE: u64 = 0x5048_4f45_4e49_584f;
const PROCESS_VM_TEST_ADDRESS: u64 = 0x0000_0000_4000_0000;
const PROCESS_VM_TEST_VALUE: u64 = 0x5052_4f43_5f56_4d21;
const PROCESS_CR3_TEST_VALUE: u64 = 0x4352_335f_5357_4954;
const USER_MODE_TEST_CODE_ADDRESS: u64 = 0x0000_0000_4000_0000;
const USER_MODE_TEST_STACK_ADDRESS: u64 = 0x0000_0000_4000_1000;
const HEAP_TEST_VALUE: u64 = 0x4845_4150_5f4f_4b21;
const APIC_TIMER_TEST_TICKS: u64 = 3;
const THREAD_CONTEXT_TEST_STACK_SIZE: usize = 64 * 1024;
const PREEMPTION_TEST_STACK_SIZE: usize = 16 * 1024;
static PREEMPTION_TEST_ENTERED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static HARDWARE_PREEMPTION_FIRST_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static HARDWARE_PREEMPTION_SECOND_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static HARDWARE_PREEMPTION_THIRD_SEEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    // Стек начальной загрузки содержит крупные фиксированные буферы
    // PhoenixFS (не менее 6 × 4 КиБ) и две проверки суперблоков.
    // Стандартных 80 КиБ загрузчика недостаточно: в QEMU выявлено
    // переполнение. Выделяем 256 КиБ со штатной защитной страницей.
    config.kernel_stack_size = 256 * 1024;
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let mut out = serial::console();

    log_boot_start(&mut out);

    arch::x86_64::init();
    serial::line(&mut out, "INFO", format_args!("interrupt tables: OK"));

    if !arch::x86_64::exceptions::prepared_kernel_timer_frame_self_test() {
        panic!("заранее подготовленный кадр таймера не совпадает с ассемблерным входом");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("thread prepared interrupt frame self-test: OK"),
    );

    if !arch::x86_64::user_privilege_stack_ready() {
        panic!("TSS не содержит корректный стек смены привилегий");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("user privilege stack self-test: OK"),
    );

    let syscall_msrs =
        arch::x86_64::syscall::init().expect("процессор не поддерживает x86-64 SYSCALL/SYSRET");
    if syscall_msrs.lstar == 0 || syscall_msrs.efer & 1 == 0 {
        panic!("MSR системных вызовов не прошли проверку после записи");
    }
    serial::line(&mut out, "INFO", format_args!("syscall msr self-test: OK"));

    if !arch::x86_64::syscall::user_return_selectors_valid(syscall_msrs) {
        panic!("пользовательские сегменты SYSRET не согласованы с IA32_STAR");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("syscall user selectors self-test: OK"),
    );

    if !arch::x86_64::syscall::entry_self_test() {
        panic!("аппаратный вход SYSCALL повредил запрос или результат");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("syscall entry self-test: OK"),
    );

    if !arch::x86_64::syscall::entry_stack_self_test() {
        panic!("SYSCALL не переключился на отдельный стек ядра");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("syscall entry stack self-test: OK"),
    );

    if !arch::x86_64::syscall::return_context_self_test() {
        panic!("контекст возврата SYSRET не прошёл проверку");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("syscall return context self-test: OK"),
    );

    if !arch::x86_64::syscall::process_exit_dispatch_self_test() {
        panic!("системный вызов завершения процесса не прошёл проверку диспетчера");
    }

    if !arch::x86_64::syscall::ipc_dispatch_self_test() {
        panic!("IPC-вызовы не прошли проверку диспетчера");
    }
    if !arch::x86_64::syscall::file_dispatch_self_test() {
        panic!("файловые системные вызовы не прошли проверку диспетчера");
    }
    if !arch::x86_64::syscall::input_dispatch_self_test() {
        panic!("системный вызов ввода не прошёл проверку аргументов и контекста");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("input syscall dispatch self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("file syscall dispatch self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("ipc syscall dispatch self-test: OK"),
    );

    process_capability_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("process capability self-test: OK"),
    );

    ipc_self_test();
    serial::line(&mut out, "INFO", format_args!("ipc endpoint self-test: OK"));
    serial::line(
        &mut out,
        "INFO",
        format_args!("ipc endpoint registry self-test: OK"),
    );

    system_service_lifecycle_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("system service lifecycle self-test: OK"),
    );

    arch::x86_64::exceptions::smoke_test_breakpoint();
    serial::line(&mut out, "INFO", format_args!("breakpoint self-test: OK"));

    let memory = MemorySummary::from_regions(&boot_info.memory_regions);
    log_memory_summary(&mut out, memory);

    let mut frames = SystemFrameAllocator::<SYSTEM_MEMORY_RANGE_CAPACITY>::from_regions(
        &boot_info.memory_regions,
    )
    .expect("не удалось создать системный распределитель физической памяти");

    serial::line(
        &mut out,
        "INFO",
        format_args!("physical memory: free_frames={}", frames.free_frames()),
    );

    let physical_memory_offset = VirtAddr::new(
        boot_info
            .physical_memory_offset
            .into_option()
            .expect("загрузчик не передал отображение физической памяти"),
    );

    let rsdp_address = boot_info
        .rsdp_addr
        .into_option()
        .expect("загрузчик не передал RSDP для современного профиля ACPI");
    let platform_acpi = acpi::discover(rsdp_address, physical_memory_offset)
        .expect("не удалось проверить обязательные таблицы ACPI");
    if platform_acpi.madt.processor_count == 0
        || platform_acpi.madt.io_apic_count == 0
        || platform_acpi.mcfg.segment_count == 0
    {
        panic!("ACPI не описывает обязательные ресурсы современного профиля");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "acpi platform discovery: OK cpus={} x2apic={} ioapic={} pci_segments={}",
            platform_acpi.madt.processor_count,
            platform_acpi.madt.x2apic_processor_count,
            platform_acpi.madt.io_apic_count,
            platform_acpi.mcfg.segment_count
        ),
    );

    // Фактическая многоядерная проверка выполняется уже ПОСЛЕ выхода
    // из UEFI. Штатное ядро предназначено только для испытаний QEMU;
    // диагностический образ ASUS этот код не включает.
    let ap_probe =
        arch::x86_64::smp_probe::run(&platform_acpi.topology, &mut frames, physical_memory_offset)
            .expect("не удалось запустить и проверить вспомогательные процессоры в QEMU");
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "kernel AP snapshot: OK measured={} expected={} distinct={} cache={} cr3={} physical_dma=false",
            ap_probe.measured,
            ap_probe.expected,
            ap_probe.distinct,
            ap_probe.cache_agrees,
            ap_probe.cr3_agrees
        ),
    );

    let pcie = pcie::enumerate(
        &platform_acpi.mcfg,
        &boot_info.memory_regions,
        physical_memory_offset,
    )
    .expect("не удалось перечислить PCIe через ECAM");
    if pcie.function_count == 0 {
        panic!("ECAM не обнаружил ни одной PCIe-функции");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "pcie ecam enumeration: OK functions={} bridges={} storage={} usb={}",
            pcie.function_count,
            pcie.bridge_count,
            pcie.storage_controller_count,
            pcie.usb_controller_count
        ),
    );

    // PCI-функции старых IDE/PATA и USB-контроллеров можно перечислять,
    // но они не проходят общий выбор рабочих драйверов NVMe/xHCI.
    assert_eq!(pcie.legacy.xhci, pcie.xhci_controller_count);
    assert_eq!(pcie.legacy.nvme, pcie.nvme_controller_count);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "modern pci policy: OK nvme={} xhci={} ide_pata={} uhci={} ohci={} ehci={} legacy_excluded={}",
            pcie.legacy.nvme,
            pcie.legacy.xhci,
            pcie.legacy.ide_pata,
            pcie.legacy.uhci,
            pcie.legacy.ohci,
            pcie.legacy.ehci,
            pcie.legacy.excluded_legacy_total()
        ),
    );

    // Выбор графического профиля основан на действительных идентификаторах
    // PCIe. Драйвер не запускается: экран остаётся за ранним UEFI GOP.
    if let Some(graphics) = pcie.graphics.preferred_target() {
        serial::line(
            &mut out,
            "INFO",
            format_args!(
                "graphics profile discovery: OK profile={} vendor={:04x} id={:04x} bus={} device={} displays={} asus_reference={} driver_ready={} gop_fallback={}",
                graphics.profile.name(),
                graphics.function.vendor_id,
                graphics.function.device_id,
                graphics.function.bus,
                graphics.function.device,
                pcie.graphics.display_controllers,
                graphics.is_reference_asus(),
                graphics.profile.driver_ready(),
                pcie.graphics.firmware_output_required()
            ),
        );
    } else {
        serial::line(
            &mut out,
            "WARN",
            format_args!(
                "graphics profile discovery: unavailable displays={} unknown={} gop_fallback={}",
                pcie.graphics.display_controllers,
                pcie.graphics.unknown_controllers,
                pcie.graphics.firmware_output_required()
            ),
        );
    }

    let xhci = pcie
        .first_xhci
        .expect("QEMU-профиль обязан содержать контроллер xHCI");
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci pcie discovery: OK controllers={} bus={} device={} function={} vendor={:04x} id={:04x} bar0={:#x} memory={} bus_master={}",
            pcie.xhci_controller_count,
            xhci.function.bus,
            xhci.function.device,
            xhci.function.function,
            xhci.function.vendor_id,
            xhci.function.device_id,
            xhci.mmio_base,
            xhci.memory_enabled,
            xhci.bus_master_enabled
        ),
    );

    let nvme = pcie
        .first_nvme
        .expect("QEMU-профиль обязан содержать контроллер NVMe");
    assert!(
        pcie.nvme_controller_count >= 1,
        "не обнаружено ни одного NVMe-контроллера"
    );
    assert!(
        nvme.mmio_base != xhci.mmio_base,
        "NVMe и xHCI не могут совместно владеть одним BAR"
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme pcie discovery: OK controllers={} bus={} device={} function={} vendor={:04x} id={:04x} bar0={:#x} memory={} bus_master={}",
            pcie.nvme_controller_count,
            nvme.function.bus,
            nvme.function.device,
            nvme.function.function,
            nvme.function.vendor_id,
            nvme.function.device_id,
            nvme.mmio_base,
            nvme.memory_enabled,
            nvme.bus_master_enabled
        ),
    );

    let mut page_table = unsafe { ActivePageTable::from_current(physical_memory_offset) };
    // Отдельное изолированное Ethernet-соединение с тестовым процессом QEMU.
    // Не используется TCP/IP, NAT, внешний интерфейс или физическая сеть.
    let network = pcie
        .first_virtio_net
        .expect("QEMU-профиль требует современный VirtIO-net");
    let (launch, active_net) = virtio_net::start(
        network,
        &mut page_table,
        &mut frames,
        physical_memory_offset,
    )
    .expect("не удалось запустить VirtIO-net QEMU");
    assert_eq!(launch.name, "virtio-net-qemu");
    let mut interface = phoenix_network::NetworkInterface::new(active_net);
    let guest_mac = interface.info().mac_address().octets();
    let host_mac = [0x02, 0, 0, 0, 0, 2];
    assert_eq!(guest_mac, [0x52, 0x54, 0, 0x12, 0x34, 0x56]);
    assert_eq!(interface.info().max_frame_size(), 1514);
    assert_eq!(
        interface.transmit(&[0; 13]),
        Err(phoenix_network::NetworkError::FrameTooShort)
    );
    assert_eq!(
        interface.transmit(&[0; 1515]),
        Err(phoenix_network::NetworkError::FrameTooLong)
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio net registry: OK modern=1 queues=2"),
    );
    // Десять обменов оборачивают восьмипозиционные кольца. При нехватке
    // буфера RX кадр не возвращается устройству и читается без потерь.
    for sequence in 0..10_u8 {
        let mut frame = [0; 64];
        frame[..6].copy_from_slice(&host_mac);
        frame[6..12].copy_from_slice(&guest_mac);
        frame[12..14].copy_from_slice(&[0x88, 0xb5]);
        for (index, byte) in frame[14..].iter_mut().enumerate() {
            *byte = sequence ^ (index as u8 + 14);
        }
        let mut sent = false;
        for _ in 0..120_000_000_u32 {
            match interface.transmit(&frame) {
                Ok(()) => {
                    sent = true;
                    break;
                }
                Err(phoenix_network::NetworkError::WouldBlock) => core::hint::spin_loop(),
                Err(error) => panic!("VirtIO-net TX: {error:?}"),
            }
        }
        assert!(sent, "таймаут TX VirtIO-net");
        serial::line(
            &mut out,
            "INFO",
            format_args!("virtio net TX ready: seq={sequence}"),
        );
        let mut available = false;
        for _ in 0..120_000_000_u32 {
            match interface.poll_receive(&mut [0; 13]) {
                Ok(None) => core::hint::spin_loop(),
                Err(phoenix_network::NetworkError::BufferTooSmall { required: 64 }) => {
                    available = true;
                    break;
                }
                result => panic!("VirtIO-net RX buffer guard: {result:?}"),
            }
        }
        assert!(available, "таймаут RX VirtIO-net");
        let mut received = [0; 64];
        assert_eq!(interface.poll_receive(&mut received), Ok(Some(64)));
        frame[..6].copy_from_slice(&guest_mac);
        frame[6..12].copy_from_slice(&host_mac);
        for byte in &mut frame[14..] {
            *byte ^= 0xa5;
        }
        assert_eq!(received, frame, "VirtIO-net RX не совпадает с кадром хоста");
        assert_eq!(interface.poll_receive(&mut received), Ok(None));
        serial::line(
            &mut out,
            "INFO",
            format_args!("virtio net RX: OK seq={sequence} bytes=64 buffer_retry=1"),
        );
    }
    // Настоящий ARP поверх того же NetworkInterface и виртуальной линии.
    // Адреса TEST-NET-1 принадлежат только изолированной тестовой паре.
    use phoenix_network::arp::{ArpError, Ipv4Address, ReceiveOutcome, Resolution, Resolver};
    let local_ip = Ipv4Address::new([192, 0, 2, 1]).unwrap();
    let peer_ip = Ipv4Address::new([192, 0, 2, 2]).unwrap();
    let local_mac = interface.info().mac_address();
    let peer_mac = phoenix_network::MacAddress::new(host_mac).unwrap();
    let mut arp = Resolver::<2>::new(local_ip, local_mac);
    let mut scratch = [0; 60];
    let mut queued = false;
    for _ in 0..120_000_000_u32 {
        match arp.resolve(&mut interface, peer_ip, 0, &mut scratch) {
            Ok(Resolution::RequestSent) => {
                queued = true;
                break;
            }
            Err(ArpError::Network(phoenix_network::NetworkError::WouldBlock)) => {
                core::hint::spin_loop()
            }
            result => panic!("ARP request: {result:?}"),
        }
    }
    assert!(queued, "ARP request TX timeout");
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio arp request ready: OK"),
    );
    let mut arp_frame = [0; 64];
    let mut resolved = false;
    for _ in 0..120_000_000_u32 {
        match interface
            .poll_receive(&mut arp_frame)
            .expect("ARP reply RX")
        {
            None => core::hint::spin_loop(),
            Some(60) => {
                assert_eq!(
                    arp.handle_frame(&mut interface, &arp_frame[..60], 1, &mut scratch),
                    Ok(ReceiveOutcome::Resolved {
                        ip: peer_ip,
                        mac: peer_mac
                    })
                );
                resolved = true;
                break;
            }
            length => panic!("неожиданная длина ARP: {length:?}"),
        }
    }
    assert!(resolved, "ARP reply RX timeout");
    assert_eq!(
        arp.resolve(&mut interface, peer_ip, 2, &mut scratch),
        Ok(Resolution::Resolved(peer_mac))
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio arp resolved: OK cached=1 bytes=60"),
    );
    let mut request_received = false;
    for _ in 0..120_000_000_u32 {
        match interface
            .poll_receive(&mut arp_frame)
            .expect("ARP request RX")
        {
            None => core::hint::spin_loop(),
            Some(60) => {
                request_received = true;
                break;
            }
            length => panic!("неожиданная длина ARP запроса: {length:?}"),
        }
    }
    assert!(request_received, "ARP request RX timeout");
    let mut replied = false;
    for _ in 0..120_000_000_u32 {
        match arp.handle_frame(&mut interface, &arp_frame[..60], 3, &mut scratch) {
            Ok(ReceiveOutcome::Replied) => {
                replied = true;
                break;
            }
            Err(ArpError::Network(phoenix_network::NetworkError::WouldBlock)) => {
                core::hint::spin_loop()
            }
            result => panic!("ARP reply: {result:?}"),
        }
    }
    assert!(replied, "ARP reply TX timeout");
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio arp reply queued: OK bytes=60"),
    );

    // IPv4/ICMPv4 Echo на той же локальной линии и уже разрешённом ARP.
    // Нет маршрутизации, внешнего сетевого доступа или физических устройств.
    use phoenix_network::icmpv4::{
        Echo, EchoError, Endpoint, IcmpError, Kind, Request, Scratch, SendOutcome,
    };
    let endpoint = Endpoint::new(local_ip, local_mac);
    let mut icmp_scratch = Scratch::new();
    let echo_request = Request {
        peer: peer_ip,
        ip_id: 0x2301,
        identifier: 0x1234,
        sequence: 1,
        data: b"phoenix-icmp!",
    };
    let mut sent = false;
    for _ in 0..120_000_000_u32 {
        match endpoint.request(&mut interface, &mut arp, echo_request, 4, &mut icmp_scratch) {
            Ok(SendOutcome::Sent) => {
                sent = true;
                break;
            }
            Err(EchoError::Network(phoenix_network::NetworkError::WouldBlock)) => {
                core::hint::spin_loop()
            }
            result => panic!("ICMP request: {result:?}"),
        }
    }
    assert!(sent, "ICMP request timeout");
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio icmp request ready: OK id=1234 seq=1 bytes=13"),
    );
    fn wait_icmp_frame<D: phoenix_network::NetworkDevice>(
        interface: &mut phoenix_network::NetworkInterface<D>,
        input: &mut [u8],
    ) -> usize {
        for _ in 0..120_000_000_u32 {
            match interface.poll_receive(input).expect("ICMP RX") {
                Some(length) => return length,
                None => core::hint::spin_loop(),
            }
        }
        panic!("ICMP RX timeout");
    }
    let mut icmp_frame = [0; 1514];
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    assert_eq!(length, 60);
    let reply = endpoint
        .receive(&icmp_frame[..length])
        .expect("неверный ICMP ответ")
        .expect("нет ICMP ответа");
    assert_eq!(reply.peer_ip(), peer_ip);
    assert_eq!(reply.peer_mac(), peer_mac);
    assert_eq!(
        reply.echo(),
        Echo {
            kind: Kind::Reply,
            identifier: 0x1234,
            sequence: 1,
            data: b"phoenix-icmp!"
        }
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio icmp reply received: OK id=1234 seq=1 bytes=13"),
    );
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    assert_eq!(length, 60);
    assert_eq!(
        endpoint.receive(&icmp_frame[..length]),
        Err(EchoError::Icmp(IcmpError::Checksum))
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio icmp invalid dropped: OK checksum=1"),
    );
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    assert_eq!(length, 60);
    let request = endpoint
        .receive(&icmp_frame[..length])
        .expect("неверный ICMP запрос")
        .expect("нет ICMP запроса");
    assert_eq!(request.peer_ip(), peer_ip);
    assert_eq!(request.peer_mac(), peer_mac);
    assert_eq!(
        request.echo(),
        Echo {
            kind: Kind::Request,
            identifier: 0x4321,
            sequence: 2,
            data: b"host-echo\0"
        }
    );
    let mut replied = false;
    for _ in 0..120_000_000_u32 {
        match endpoint.reply(
            &mut interface,
            &mut arp,
            &request,
            0x2302,
            5,
            &mut icmp_scratch,
        ) {
            Ok(SendOutcome::Sent) => {
                replied = true;
                break;
            }
            Err(EchoError::Network(phoenix_network::NetworkError::WouldBlock)) => {
                core::hint::spin_loop()
            }
            result => panic!("ICMP reply: {result:?}"),
        }
    }
    assert!(replied, "ICMP reply timeout");
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio icmp reply queued: OK id=4321 seq=2 bytes=10"),
    );

    use phoenix_network::udp;
    let udp_port = |value| core::num::NonZeroU16::new(value).unwrap();
    let udp_endpoint = udp::Endpoint::new(local_ip, local_mac, udp_port(9000));
    let mut udp_scratch = udp::Scratch::new();
    let mut send_udp = |interface: &mut _, arp: &mut _, request| {
        for _ in 0..120_000_000_u32 {
            match udp_endpoint.send(interface, arp, request, 6, &mut udp_scratch) {
                Ok(udp::SendOutcome::Sent) => return,
                Err(udp::EndpointError::Network(phoenix_network::NetworkError::WouldBlock)) => {
                    core::hint::spin_loop()
                }
                result => panic!("UDP send: {result:?}"),
            }
        }
        panic!("UDP send timeout");
    };
    send_udp(
        &mut interface,
        &mut arp,
        udp::Request {
            peer: peer_ip,
            destination_port: udp_port(9001),
            ip_id: 0x2401,
            data: b"phoenix-udp",
        },
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio udp request ready: OK ports=9000/9001 bytes=11"),
    );
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    let response = udp_endpoint
        .receive(&icmp_frame[..length])
        .expect("UDP parse")
        .expect("UDP reply");
    assert_eq!((response.peer_ip, response.peer_mac), (peer_ip, peer_mac));
    assert_eq!(
        response.datagram,
        udp::Datagram {
            source_port: 9001,
            destination_port: udp_port(9000),
            data: b"phoenix-udp"
        }
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio udp reply received: OK checksum=1 bytes=11"),
    );
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    assert_eq!(
        udp_endpoint.receive(&icmp_frame[..length]),
        Err(udp::EndpointError::Udp(udp::UdpError::Checksum))
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio udp invalid dropped: OK checksum=1"),
    );
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    assert_eq!(udp_endpoint.receive(&icmp_frame[..length]), Ok(None));
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio udp wrong port ignored: OK"),
    );
    let length = wait_icmp_frame(&mut interface, &mut icmp_frame);
    let request = udp_endpoint
        .receive(&icmp_frame[..length])
        .expect("UDP parse")
        .expect("UDP request");
    assert_eq!((request.peer_ip, request.peer_mac), (peer_ip, peer_mac));
    assert_eq!(
        request.datagram,
        udp::Datagram {
            source_port: 9001,
            destination_port: udp_port(9000),
            data: b"host-udp"
        }
    );
    send_udp(
        &mut interface,
        &mut arp,
        udp::Request {
            peer: request.peer_ip,
            destination_port: udp_port(request.datagram.source_port),
            ip_id: 0x2402,
            data: request.datagram.data,
        },
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio udp reply queued: OK bytes=8"),
    );

    // TCP: только явно заданная пара на существующей закрытой UNIX socketpair.
    use phoenix_network::tcp;
    let tcp_endpoint = tcp::Endpoint::new(
        local_ip,
        local_mac,
        udp_port(9100),
        peer_ip,
        peer_mac,
        udp_port(9101),
    )
    .expect("TCP binding");
    let mut tcp_scratch = tcp::Scratch::new();
    let mut tcp_id = 0x2501_u16;
    fn tcp_transmit<D: phoenix_network::NetworkDevice>(
        endpoint: &tcp::Endpoint,
        interface: &mut phoenix_network::NetworkInterface<D>,
        arp: &mut phoenix_network::arp::Resolver<2>,
        segment: tcp::Segment<'_>,
        id: &mut u16,
        scratch: &mut tcp::Scratch,
    ) -> Result<(), tcp::EndpointError> {
        for _ in 0..120_000_000_u32 {
            match endpoint.send(interface, arp, segment, *id, 6, scratch) {
                Ok(()) => {
                    *id = id.wrapping_add(1);
                    return Ok(());
                }
                Err(tcp::EndpointError::Network(phoenix_network::NetworkError::WouldBlock)) => {
                    core::hint::spin_loop()
                }
                Err(error) => return Err(error),
            }
        }
        Err(tcp::EndpointError::Network(
            phoenix_network::NetworkError::WouldBlock,
        ))
    }
    macro_rules! tcp_tx {
        () => {
            |seg| {
                tcp_transmit(
                    &tcp_endpoint,
                    &mut interface,
                    &mut arp,
                    seg,
                    &mut tcp_id,
                    &mut tcp_scratch,
                )
            }
        };
    }
    macro_rules! tcp_rx {
        () => {{
            let n = wait_icmp_frame(&mut interface, &mut icmp_frame);
            tcp_endpoint
                .receive(&icmp_frame[..n])
                .expect("TCP parse")
                .expect("TCP binding")
        }};
    }
    let mut tcp_conn = tcp::Connection::listen(udp_port(9100), udp_port(9101), 100, 0);
    tcp_conn.connect(0, tcp_tx!()).expect("TCP SYN");
    serial::line(&mut out, "INFO", format_args!("virtio tcp syn ready: OK"));
    let seg = tcp_rx!();
    assert_eq!(
        tcp_conn.receive(seg, 1, tcp_tx!()),
        Ok(tcp::Event::Connected)
    );
    tcp_conn.send(b"guest-tcp", 2, tcp_tx!()).expect("TCP data");
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp established data queued: OK bytes=9"),
    );
    let seg = tcp_rx!();
    assert_eq!(
        tcp_conn.receive(seg, 3, tcp_tx!()),
        Ok(tcp::Event::Data(&b"host-tcp"[..]))
    );
    assert!(!tcp_conn.has_pending());
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp data received: OK bytes=8"),
    );
    let seg = tcp_rx!();
    assert_eq!(tcp_conn.receive(seg, 4, tcp_tx!()), Ok(tcp::Event::Ack));
    assert_eq!(tcp_conn.receive_next(), 209);
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp duplicate ack: OK"),
    );
    let n = wait_icmp_frame(&mut interface, &mut icmp_frame);
    assert_eq!(
        tcp_endpoint.receive(&icmp_frame[..n]),
        Err(tcp::EndpointError::Tcp(tcp::CodecError::Checksum))
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp checksum rejected: OK"),
    );
    let seg = tcp_rx!();
    assert_eq!(tcp_conn.receive(seg, 5, tcp_tx!()), Ok(tcp::Event::Ack));
    assert_eq!(tcp_conn.receive_next(), 209);
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp gap rejected: OK"),
    );
    let seg = tcp_rx!();
    assert_eq!(tcp_conn.receive(seg, 6, tcp_tx!()), Ok(tcp::Event::Ack));
    assert_eq!(tcp_conn.receive_next(), 209);
    assert_eq!(tcp_conn.send_next(), 110);
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp future ack rejected: OK"),
    );
    let seg = tcp_rx!();
    assert_eq!(tcp_conn.receive(seg, 7, tcp_tx!()), Ok(tcp::Event::Ignored));
    assert_eq!(tcp_conn.state(), tcp::State::Established);
    tcp_conn.close(8, tcp_tx!()).expect("TCP FIN");
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp foreign reset rejected fin queued: OK"),
    );
    let seg = tcp_rx!();
    assert_eq!(
        tcp_conn.receive(seg, 9, tcp_tx!()),
        Ok(tcp::Event::PeerClosed(&[]))
    );
    assert_eq!(tcp_conn.state(), tcp::State::TimeWait);
    serial::line(&mut out, "INFO", format_args!("virtio tcp time wait: OK"));
    let seg = tcp_rx!();
    assert_eq!(tcp_conn.receive(seg, 10, tcp_tx!()), Ok(tcp::Event::Ack));
    assert_eq!(tcp_conn.tick(60010, tcp_tx!()), Ok(tcp::Event::Closed));
    assert_eq!(tcp_conn.state(), tcp::State::Closed);
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp duplicate fin ack closed: OK"),
    );
    let mut tcp_passive = tcp::Connection::listen(udp_port(9100), udp_port(9101), 500, 60010);
    let seg = tcp_rx!();
    assert_eq!(
        tcp_passive.receive(seg, 60011, tcp_tx!()),
        Ok(tcp::Event::Ack)
    );
    assert_eq!(tcp_passive.state(), tcp::State::SynReceived);
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp passive synack ready: OK"),
    );
    let seg = tcp_rx!();
    assert_eq!(
        tcp_passive.receive(seg, 60012, tcp_tx!()),
        Ok(tcp::Event::Connected)
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtio tcp passive established: OK"),
    );
    let seg = tcp_rx!();
    assert_eq!(
        tcp_passive.receive(seg, 60013, tcp_tx!()),
        Ok(tcp::Event::Reset)
    );
    assert_eq!(tcp_passive.state(), tcp::State::Reset);
    serial::line(&mut out, "INFO", format_args!("virtio tcp peer reset: OK"));

    let mut active_net = socket_virtual_probe(
        interface,
        arp,
        peer_ip,
        peer_mac,
        physical_memory_offset,
        &mut frames,
        &mut icmp_frame,
        &mut out,
        wait_icmp_frame,
    );
    active_net = dhcp_virtual_probe(active_net, &mut icmp_frame, &mut out, wait_icmp_frame);
    let mut completed = false;
    for _ in 0..120_000_000_u32 {
        if active_net
            .tx_complete()
            .expect("неверное завершение TX VirtIO-net")
        {
            completed = true;
            break;
        }
        core::hint::spin_loop();
    }
    assert!(completed, "не получено последнее завершение TX");
    let returned = active_net
        .shutdown(&mut page_table, &mut frames)
        .expect("небезопасное завершение VirtIO-net");
    assert_eq!(returned, 8);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "virtio net shutdown: OK pages={returned} tx=61 rx=119 wrap=1 arp=3 icmp=2 udp=2 tcp=2 sockets=3 loopback=1 netcfg=1 dhcp=1 dns=1 ipv6=2 ndp=2 icmpv6=2 slaac=1 dad_conflicts=2 dhcpv6_candidate=1 invalid_rx=53 wrong_port=1"
        ),
    );

    let (nvme_launch, nvme_cap) = unsafe { nvme_driver::probe(nvme, &mut page_table, &mut frames) }
        .expect("NVMe не прошёл выбор драйвера и проверку аппаратных регистров");
    assert_eq!(nvme_launch.name, "nvme");
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme driver registry probe: OK name={} version={}.{}.{}",
            nvme_launch.name,
            nvme_launch.version.major,
            nvme_launch.version.minor,
            nvme_launch.version.patch
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme mmio capabilities: OK version={}.{}.{} queues={} stride={} min_page={} max_page={} enabled={} ready={}",
            nvme_cap.version_major,
            nvme_cap.version_minor,
            nvme_cap.version_tertiary,
            nvme_cap.maximum_queue_entries,
            nvme_cap.doorbell_stride_bytes,
            nvme_cap.minimum_page_size,
            nvme_cap.maximum_page_size,
            nvme_cap.controller_enabled,
            nvme_cap.controller_ready
        ),
    );
    serial::line(&mut out, "INFO", format_args!("nvme read-only probe: OK"));

    // Отказы проверяются на синтетическом источнике регистров: никакие
    // ошибочные команды не отправляются на реальный накопитель.
    assert!(phoenix_pcie::nvme_wait::failure_model_checks());
    serial::line(&mut out, "INFO", format_args!("nvme fault model: OK"));

    // Запускаем собственные административные очереди после штатного
    // отключения контроллера, оставшегося в состоянии UEFI. Все шесть
    // закреплённых страниц DMA возвращаются до запуска xHCI.
    let nvme_admin = unsafe { nvme_admin::self_test(nvme, &mut page_table, &mut frames) }
        .expect("административные очереди NVMe не завершили аппаратные команды");
    assert_eq!(nvme_admin.queue_depth, 16);
    assert_eq!(nvme_admin.completed_commands, 2);
    assert_eq!(nvme_admin.controller_vendor, nvme.function.vendor_id);
    assert!(nvme_admin.namespace_blocks > 0);
    assert_eq!(nvme_admin.io_commands, 17);
    assert_eq!(nvme_admin.verified_blocks, 40);
    assert!(nvme_admin.filesystem_generation > 1);
    assert!(nvme_admin.filesystem_verified_bytes > 0);
    assert!(nvme_admin.filesystem_io_commands > 0);
    assert_eq!(nvme_admin.filesystem_region_start, 1024);
    assert_eq!(nvme_admin.filesystem_region_blocks, 2048);
    assert_eq!(nvme_admin.returned_dma_pages, 6);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme admin queues: OK depth={} completed={} dma_pages={}",
            nvme_admin.queue_depth, nvme_admin.completed_commands, nvme_admin.returned_dma_pages
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme identify controller: OK vendor={:04x}",
            nvme_admin.controller_vendor
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme identify namespace: OK blocks={}",
            nvme_admin.namespace_blocks
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme io queues: OK depth=16 completed={}",
            nvme_admin.io_commands
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme block read write restore: OK verified={} lba_start={} count=10",
            nvme_admin.verified_blocks,
            nvme_admin.namespace_blocks - 10
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme block device: OK read_write_flush=17 verified_blocks={} queue_wrap=1",
            nvme_admin.verified_blocks
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme phoenixfs: OK generation={} verified_bytes={} commands={} region_start={} region_blocks={}",
            nvme_admin.filesystem_generation,
            nvme_admin.filesystem_verified_bytes,
            nvme_admin.filesystem_io_commands,
            nvme_admin.filesystem_region_start,
            nvme_admin.filesystem_region_blocks
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "nvme admin shutdown: OK pages={}",
            nvme_admin.returned_dma_pages
        ),
    );

    // Сохраняем буфер GOP для раннего/аварийного экрана до перехода на
    // собственный видеодрайвер. В обычном режиме записи в GOP запрещены.
    let mut display_route = DisplayRoute::new();
    render_boot_banner(boot_info, &mut out, &display_route);
    let firmware_checkpoint = boot_info.framebuffer.as_ref().map(firmware_sample);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "graphics firmware boot: OK owner={}",
            display_route.owner().name()
        ),
    );

    // Действительное обновление виртуального экрана, выполненное собственным
    // драйвером VirtIO-GPU. Только QEMU: физические AMD/NVIDIA не трогаем.
    let gpu_controller = pcie
        .graphics
        .virtio_gpu
        .expect("в проверочном профиле QEMU требуется VirtIO-GPU");
    let started_gpu = unsafe {
        virtio_gpu::start(
            gpu_controller,
            &mut page_table,
            &mut frames,
            physical_memory_offset,
        )
    };
    let (gpu_launch, gpu_report, mut active_gpu) = match started_gpu {
        Ok(started) => started,
        Err(error) => {
            display_route.recover();
            render_firmware_emergency(boot_info, &mut out, &display_route);
            panic!("VirtIO-GPU не смог передать графику: {error:?}");
        }
    };
    assert_eq!(gpu_launch.name, "virtio-gpu-2d");
    assert_eq!(gpu_report.width, 128);
    assert_eq!(gpu_report.height, 128);
    assert_eq!(gpu_report.completed_commands, 6);
    assert_eq!(gpu_report.reserved_dma_pages, 20);
    assert!(active_gpu.is_running());
    assert!(gpu_report.pixel_checksum > 0);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "virtio gpu 2d: OK width={} height={} display={}x{} commands={} checksum={}",
            gpu_report.width,
            gpu_report.height,
            gpu_report.display_width,
            gpu_report.display_height,
            gpu_report.completed_commands,
            gpu_report.pixel_checksum
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "virtio gpu active: OK dma_pages={}",
            gpu_report.reserved_dma_pages
        ),
    );

    if let Err(error) =
        display_route.claim_native(active_gpu.is_running() && gpu_report.completed_commands == 6)
    {
        let _ = active_gpu.shutdown(&mut page_table, &mut frames);
        display_route.recover();
        render_firmware_emergency(boot_info, &mut out, &display_route);
        panic!("штатный экран не подтвердил готовность: {error:?}");
    }
    display_route
        .native_access()
        .expect("ошибка владения основным экраном");
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "graphics handoff: OK owner={} gop=reserved",
            display_route.owner().name()
        ),
    );

    let ready_commands = match active_gpu.present_scene(virtio_gpu::NativeScene::Ready) {
        Ok(commands) => commands,
        Err(error) => {
            let _ = active_gpu.shutdown(&mut page_table, &mut frames);
            display_route.recover();
            render_firmware_emergency(boot_info, &mut out, &display_route);
            panic!("первое обновление штатного экрана завершилось ошибкой: {error:?}");
        }
    };
    assert_eq!(ready_commands, 8);
    assert_eq!(
        boot_info.framebuffer.as_ref().map(firmware_sample),
        firmware_checkpoint,
        "загрузочный буфер GOP изменился при работе VirtIO-GPU"
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("graphics native present: OK phase=ready commands={ready_commands}"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("graphics gop preserved: OK phase=ready"),
    );

    // Реальный запуск выбранного драйвера с ресурсами ядра.
    let (launch, (capabilities, reset, command, second, ports, retained), mut active_xhci) =
        unsafe { xhci_driver::start(xhci, &mut page_table, &mut frames, physical_memory_offset) }
            .expect("штатный драйвер xHCI не смог инициализировать контроллер");
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci driver registry start: OK name={} version={}.{}.{}",
            launch.name, launch.version.major, launch.version.minor, launch.version.patch
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci mmio capabilities: OK version={:#x} slots={} ports={} context={} operational={:#x} doorbell={:#x} runtime={:#x}",
            capabilities.version,
            capabilities.max_slots,
            capabilities.max_ports,
            capabilities.context_size_bytes,
            capabilities.operational_offset,
            capabilities.doorbell_offset,
            capabilities.runtime_offset
        ),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci controller reset: OK halted_before={} status_after={:#x}",
            reset.halted_before, reset.status_after
        ),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci dma command completion: OK type={} code={} pages={}",
            command.event_type, command.completion_code, command.used_pages
        ),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci usb port discovery: OK total={} connected={} enabled={} reset={} first_port={} speed={}",
            ports.total,
            ports.connected,
            ports.enabled,
            ports.reset,
            ports.first_connected_port,
            ports.first_speed
        ),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci usb descriptor: OK port={} slot={} vid={:04x} pid={:04x} class={:02x}",
            ports.first_connected_port,
            command.slot_id,
            command.vendor_id,
            command.product_id,
            command.device_class
        ),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci usb second descriptor: OK port={} slot={} vid={:04x} pid={:04x} class={:02x}",
            ports.second_connected_port,
            second.slot_id,
            second.vendor_id,
            second.product_id,
            second.device_class
        ),
    );

    assert_ne!(
        command.slot_id, second.slot_id,
        "клавиатура и мышь не должны разделять один слот xHCI"
    );
    assert_eq!(retained.first_slot, command.slot_id);
    assert_eq!(retained.second_slot, second.slot_id);
    assert_eq!(retained.rechecked_slot, command.slot_id);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci usb persistent slots: OK first={} second={} rechecked={} pages={}",
            retained.first_slot, retained.second_slot, retained.rechecked_slot, retained.pages
        ),
    );

    assert_eq!(
        (command.interface_class, second.interface_class),
        (3, 3),
        "USB-клавиатура и мышь должны представлять HID-интерфейсы"
    );
    assert_eq!(
        (command.interface_protocol, second.interface_protocol),
        (1, 2),
        "QEMU-профиль ожидает загрузочные протоколы клавиатуры и мыши"
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci usb interfaces: OK first_protocol={} second_protocol={} endpoints={}/{} configuration={}/{}",
            command.interface_protocol,
            second.interface_protocol,
            command.endpoint_count,
            second.endpoint_count,
            command.configuration_length,
            second.configuration_length
        ),
    );

    let (dma_pages, page_table_frames) =
        dma_boot::self_test(&mut page_table, &mut frames, physical_memory_offset);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "dma kernel mapping self-test: OK pages={} page_table_frames={}",
            dma_pages, page_table_frames
        ),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!("dma cache alias guard: OK pat=read-only mtrr=read-only pages=2"),
    );

    serial::line(
        &mut out,
        "INFO",
        format_args!("dma direct address self-test: OK"),
    );

    virtual_memory_self_test(&mut page_table, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("virtual memory self-test: OK"),
    );

    inactive_page_table_self_test(physical_memory_offset, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("process page table root self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("process user mapping self-test: OK"),
    );

    process_region_mapping_self_test(physical_memory_offset, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("process region mapping self-test: OK"),
    );

    elf_process_loader_self_test(physical_memory_offset, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("elf process load self-test: OK"),
    );

    process_cr3_switch_self_test(physical_memory_offset, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("process cr3 switch self-test: OK"),
    );

    user_mode_syscall_self_test(physical_memory_offset, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("user mode syscall self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("user process exit self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("user process start arguments self-test: OK"),
    );

    elf_user_execution_self_test(physical_memory_offset, &mut frames);
    serial::line(
        &mut out,
        "INFO",
        format_args!("elf user execution self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("system service elf execution self-test: OK"),
    );

    let heap_stats =
        heap::init(&mut page_table, &mut frames).expect("не удалось инициализировать кучу ядра");

    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "kernel heap: size={} KiB free={} KiB",
            heap_stats.size / 1024,
            heap_stats.free / 1024
        ),
    );

    heap_self_test();
    serial::line(&mut out, "INFO", format_args!("kernel heap self-test: OK"));

    thread_context_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("thread context self-test: OK"),
    );

    kernel_thread_interrupt_frame_self_test();

    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread object self-test: OK"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread interrupt frame self-test: OK"),
    );

    kernel_thread_scheduler_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread scheduler self-test: OK"),
    );

    kernel_thread_frame_routing_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread frame routing self-test: OK"),
    );

    preemptive_thread_start_frame_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread initial irq frame self-test: OK"),
    );

    kernel_thread_preemptive_manager_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread preemptive manager self-test: OK"),
    );

    kernel_thread_preemptive_spawn_self_test();
    serial::line(
        &mut out,
        "INFO",
        format_args!("kernel thread preemptive spawn self-test: OK"),
    );

    init_apic_timer(&mut out);

    // Эталонный драйвер обращается только к виртуальному QEMU EDU:
    // настоящий PCIe, MSI на выделенном векторе и двусторонний DMA.
    let edu_function = pcie
        .first_edu
        .expect("профиль QEMU обязан содержать учебный контроллер EDU");
    let edu_report = unsafe {
        reference_edu::self_test(
            edu_function,
            &mut page_table,
            &mut frames,
            physical_memory_offset,
        )
    }
    .expect("эталонный EDU-драйвер не прошёл аппаратную проверку");
    assert_eq!(edu_report.driver_name, "qemu-edu-reference");
    assert_eq!(edu_report.verified_bytes, 256);
    assert_eq!(edu_report.returned_dma_pages, 1);
    assert_eq!(edu_report.irq_mask & 0x142, 0x142);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "reference edu driver: OK bus={} device={} bytes={} driver={}",
            edu_report.pci_bus,
            edu_report.pci_device,
            edu_report.verified_bytes,
            edu_report.driver_name
        ),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "reference edu irq dma: OK mask={:#x} returned_pages={}",
            edu_report.irq_mask, edu_report.returned_dma_pages
        ),
    );

    // GOP больше не используется для штатных графических обновлений.
    display_route
        .native_access()
        .expect("во время работы USB потерян штатный экран");

    // Контроллер пережил остальные самопроверки ядра. Эмулируемый USB
    // отключается и подключается во время работы службы через монитор QEMU.
    assert!(active_xhci.is_running(), "xHCI неожиданно остановился");
    assert_eq!(active_xhci.connected_count(), 2);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci resident service: OK first={} second={} dma_pages={}",
            retained.first_slot, retained.second_slot, retained.pages
        ),
    );
    serial::line(&mut out, "INFO", format_args!("xhci hotplug ready: OK"));

    let mut detached = false;
    let mut reattached = false;
    let mut keyboard_port = 0_u8;
    for _ in 0..120_000_000_u32 {
        let step = active_xhci
            .service_once()
            .expect("ошибка обслуживания USB-порта");
        match step {
            xhci_mmio::ServiceResult::Detached(binding) => {
                input_service::publish_device(binding.slot, false);
                assert_eq!(binding.protocol, 1, "должна отключиться клавиатура");
                assert_eq!(active_xhci.connected_count(), 1);
                assert_eq!(
                    active_xhci
                        .binding_for_port(ports.second_connected_port)
                        .unwrap()
                        .slot,
                    retained.second_slot,
                    "мышь потеряла слот при отключении клавиатуры"
                );
                detached = true;
                serial::line(
                    &mut out,
                    "INFO",
                    format_args!(
                        "xhci hotplug detached: OK port={} slot={}",
                        binding.port, binding.slot
                    ),
                );
            }
            xhci_mmio::ServiceResult::Attached(binding) => {
                input_service::publish_device(binding.slot, true);
                assert!(detached, "USB-устройство появилось до проверки отключения");
                assert_eq!(binding.protocol, 1, "должна подключиться клавиатура");
                assert_eq!(active_xhci.connected_count(), 2);
                assert_eq!(
                    active_xhci
                        .binding_for_port(ports.second_connected_port)
                        .unwrap()
                        .slot,
                    retained.second_slot,
                    "мышь потеряла слот при повторном подключении"
                );
                reattached = true;
                keyboard_port = binding.port;
                serial::line(
                    &mut out,
                    "INFO",
                    format_args!(
                        "xhci hotplug attached: OK port={} slot={}",
                        binding.port, binding.slot
                    ),
                );
            }
            xhci_mmio::ServiceResult::Idle
            | xhci_mmio::ServiceResult::Unchanged(_)
            | xhci_mmio::ServiceResult::Hid(_) => {}
        }
        if detached && reattached {
            break;
        }
        core::hint::spin_loop();
    }
    assert!(
        detached && reattached,
        "не получены обе проверки отключения/подключения"
    );
    assert!(
        active_xhci.is_running(),
        "xHCI остановился во время переподключения"
    );
    serial::line(&mut out, "INFO", format_args!("xhci hotplug service: OK"));

    // Конфигурируем обе точки прерываний после повторного подключения
    // клавиатуры. Монитор QEMU затем отправит реальные события HID.
    let keyboard_hid = active_xhci
        .configure_hid_for_port(keyboard_port)
        .expect("не удалось активировать HID-клавиатуру");
    let mouse_hid = active_xhci
        .configure_hid_for_port(ports.second_connected_port)
        .expect("не удалось активировать HID-мышь");
    assert_eq!((keyboard_hid.protocol, mouse_hid.protocol), (1, 2));
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci hid configured: OK keyboard_ep={:#x} mouse_ep={:#x}",
            keyboard_hid.endpoint_address, mouse_hid.endpoint_address
        ),
    );
    serial::line(&mut out, "INFO", format_args!("xhci hid ready: OK"));

    use phoenix_pcie::usb_hid::InputEvent;
    let mut pressed = false;
    let mut released = false;
    let mut mouse_move = false;
    for _ in 0..120_000_000_u32 {
        let step = active_xhci
            .service_once()
            .expect("ошибка чтения HID-отчёта в QEMU");
        match step {
            xhci_mmio::ServiceResult::Hid(InputEvent::Key(key)) => {
                let source = active_xhci
                    .binding_for_port(keyboard_port)
                    .expect("событие клавиатуры без действительного устройства")
                    .slot;
                input_service::publish_hid(source, InputEvent::Key(key));
                if key.usage != 4 {
                    continue;
                }
                if key.pressed && !pressed {
                    pressed = true;
                    serial::line(
                        &mut out,
                        "INFO",
                        format_args!("xhci hid key pressed: OK usage={}", key.usage),
                    );
                }
                if !key.pressed && pressed {
                    released = true;
                    serial::line(
                        &mut out,
                        "INFO",
                        format_args!("xhci hid key released: OK usage={}", key.usage),
                    );
                }
            }
            xhci_mmio::ServiceResult::Hid(InputEvent::Mouse(report)) => {
                input_service::publish_hid(retained.second_slot, InputEvent::Mouse(report));
                if report.delta_x != 0 || report.delta_y != 0 {
                    mouse_move = true;
                    serial::line(
                        &mut out,
                        "INFO",
                        format_args!(
                            "xhci hid mouse moved: OK dx={} dy={}",
                            report.delta_x, report.delta_y
                        ),
                    );
                }
            }
            _ => {}
        }
        if pressed && released && mouse_move {
            break;
        }
        core::hint::spin_loop();
    }
    assert!(
        pressed && released && mouse_move,
        "не получены отчёты клавиатуры и мыши"
    );
    serial::line(&mut out, "INFO", format_args!("xhci hid reports: OK"));
    if input_service::with_events(|queue| queue.len()) != 5 {
        panic!("общая очередь не сохранила пять реальных событий ввода");
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!("input queue from xhci: OK count=5"),
    );

    // Проверка чтения USB-событий в двух пользовательских процессах
    // проходит до передачи права владения контроллером другому потоку.
    input_elf_execution_self_test(physical_memory_offset, &mut frames);
    if input_service::with_events(|events| !events.is_empty()) {
        panic!("пользовательская программа оставила события во входной очереди");
    }
    serial::line(&mut out, "INFO", format_args!("input userspace app: OK"));

    // Поздний штатный кадр выводится до длительных USB-испытаний:
    // монитор QEMU успевает снять его, пока GPU остаётся активным.
    display_route
        .native_access()
        .expect("штатный вывод отключён до завершения испытаний");
    let complete_commands = match active_gpu.present_scene(virtio_gpu::NativeScene::Complete) {
        Ok(commands) => commands,
        Err(error) => {
            let _ = active_gpu.shutdown(&mut page_table, &mut frames);
            display_route.recover();
            render_firmware_emergency(boot_info, &mut out, &display_route);
            panic!("повторное обновление штатного экрана завершилось ошибкой: {error:?}");
        }
    };
    assert_eq!(complete_commands, 10);
    assert_eq!(
        boot_info.framebuffer.as_ref().map(firmware_sample),
        firmware_checkpoint,
        "буфер GOP изменился во время штатного вывода"
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("graphics native present: OK phase=complete commands={complete_commands}"),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("graphics gop preserved: OK phase=complete"),
    );

    let keyboard_slot = active_xhci
        .binding_for_port(keyboard_port)
        .expect("перед запуском службы клавиатура должна быть подключена")
        .slot;
    let scheduled =
        xhci_scheduled_service_self_test(&mut active_xhci, keyboard_slot, retained.second_slot);
    assert_eq!(scheduled.detached, 1);
    assert_eq!(scheduled.attached, 1);
    assert_eq!(scheduled.pressed, 1);
    assert_eq!(scheduled.released, 1);
    assert_eq!(scheduled.moved, 1);
    assert_eq!(scheduled.fault, 0);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "xhci scheduled concurrent: OK worker_polls={} supervisor_ticks={} idle={}",
            scheduled.worker_polls, scheduled.supervisor_ticks, scheduled.idle_polls
        ),
    );
    assert_eq!(
        input_service::with_events(|events| events.len()),
        5,
        "планируемая USB-служба не доставила вторую серию событий"
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("xhci scheduled input queue: OK count=5"),
    );

    let free_before_shutdown = frames.free_frames();
    active_xhci
        .shutdown(&mut page_table, &mut frames)
        .expect("не удалось безопасно остановить xHCI после работы потоков");
    assert_eq!(
        frames.free_frames(),
        free_before_shutdown + retained.pages,
        "при остановке xHCI не возвращены закреплённые DMA-страницы"
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("xhci resident shutdown: OK pages={}", retained.pages),
    );
    serial::line(
        &mut out,
        "INFO",
        format_args!("xhci scheduled dma shutdown: OK pages={}", retained.pages),
    );

    // После проверки реального экрана монитором QEMU завершаем сессию
    // GPU. В отличие от обычного объекта драйвер обязан подтвердить сброс
    // до возврата страниц памяти устройства в системный распределитель.
    let gpu_shutdown = match active_gpu.shutdown(&mut page_table, &mut frames) {
        Ok(report) => report,
        Err(error) => {
            // Даже если сброс не подтверждён и память GPU нельзя
            // освобождать, сохранившийся GOP даёт аварийное изображение.
            display_route.recover();
            render_firmware_emergency(boot_info, &mut out, &display_route);
            panic!("не удалось безопасно остановить VirtIO-GPU: {error:?}");
        }
    };
    assert_eq!(gpu_shutdown.completed_commands, 13);
    assert_eq!(gpu_shutdown.returned_dma_pages, 20);
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "virtio gpu shutdown: OK pages={} commands={}",
            gpu_shutdown.returned_dma_pages, gpu_shutdown.completed_commands
        ),
    );

    // Аварийный путь проверяется только после полного отключения GPU:
    // в штатной фазе GOP не получает никаких записей.
    display_route.recover();
    render_firmware_emergency(boot_info, &mut out, &display_route);
    if let Some(previous) = firmware_checkpoint {
        let recovered = boot_info
            .framebuffer
            .as_ref()
            .map(firmware_sample)
            .expect("ранее доступный GOP исчез после остановки GPU");
        assert_ne!(
            recovered, previous,
            "запасной буфер GOP не получил аварийное изображение"
        );
    }
    serial::line(
        &mut out,
        "INFO",
        format_args!(
            "graphics gop recovery: OK owner={}",
            display_route.owner().name()
        ),
    );

    serial::line(&mut out, "INFO", format_args!("bootstrap: OK"));
    qemu::exit(ExitCode::Success);
}

/// В течение работы аппаратно планируемых потоков только поток USB
/// обращается к ActiveXhci. Второй поток читает атомарные результаты и
/// запрашивает остановку после аппаратных событий монитора QEMU.
fn xhci_scheduled_service_self_test(
    controller: &mut xhci_mmio::ActiveXhci,
    keyboard_slot: u8,
    mouse_slot: u8,
) -> xhci_service::RuntimeReport {
    use phoenix_pcie::xhci_runtime::RuntimePhase;

    let control = Box::new(xhci_service::UsbServiceControl::new(
        controller,
        keyboard_slot,
        mouse_slot,
    ));
    let argument = &*control as *const xhci_service::UsbServiceControl as usize;
    let mut manager =
        thread_manager::ThreadManager::<{ thread_manager::KERNEL_THREAD_CAPACITY }>::new();
    let worker = manager
        .spawn_preemptive_returning(xhci_service::service_thread, argument, 1)
        .expect("не удалось создать поток USB-службы");
    let observer = manager
        .spawn_preemptive_returning(xhci_service::supervisor_thread, argument, 1)
        .expect("не удалось создать поток управления USB-службой");
    assert_ne!(worker, observer);
    assert_eq!(manager.live_count(), 2);

    let installed = x86_64::instructions::interrupts::without_interrupts(|| {
        let manager_installed = unsafe { thread_manager::install_preemptive_manager(&mut manager) };
        if !manager_installed {
            return false;
        }
        if arch::x86_64::apic::install_timer_hook(thread_manager::timer_tick_hook).is_err() {
            thread_manager::remove_preemptive_manager();
            return false;
        }
        true
    });
    assert!(installed, "не удалось включить аппаратное планирование USB");

    // В отличие от загрузочной проверки служба не ограничена числом
    // опросов. Возврат возможен после сообщения об отказе либо после
    // запроса остановки от отдельного потока управления.
    while !matches!(
        control.phase(),
        RuntimePhase::Stopped | RuntimePhase::Faulted
    ) {
        x86_64::instructions::interrupts::enable_and_hlt();
    }

    let report = x86_64::instructions::interrupts::without_interrupts(|| {
        thread_manager::remove_preemptive_manager();
        arch::x86_64::apic::remove_timer_hook();
        assert!(
            manager.current_thread().is_none(),
            "аппаратный поток ещё активен при завершении службы"
        );
        manager.collect_finished_preemptive();
        assert_eq!(
            manager.live_count(),
            0,
            "потоки USB не завершились перед освобождением памяти"
        );
        control.report()
    });

    assert_eq!(
        control.phase(),
        RuntimePhase::Stopped,
        "служба USB не подтвердила остановку: {:?}",
        control.phase()
    );
    assert!(
        !thread_manager::preemptive_scheduler_failed(),
        "ошибка аппаратного планировщика USB"
    );
    assert!(report.worker_polls > 4);
    assert!(
        report.idle_polls > 0,
        "служба не выполняла экономного ожидания"
    );
    assert!(
        report.supervisor_ticks >= 64,
        "второй поток не выполнялся одновременно со службой USB"
    );
    serial::emergency(format_args!(
        "[INFO] xhci scheduled lifecycle: OK stopped=1\n"
    ));
    report
}

fn process_capability_self_test() {
    use phoenix_capability::{Capability, CapabilityError, ObjectId, ObjectKind, Rights};
    use phoenix_process::{ProcessCapabilitySet, ProcessId};

    let mut source = ProcessCapabilitySet::<4>::new(ProcessId(100));
    let mut target = ProcessCapabilitySet::<4>::new(ProcessId(200));
    let rights = Rights::READ
        .union(Rights::TRANSFER)
        .union(Rights::DUPLICATE);

    let original = source
        .insert(Capability {
            object: ObjectId(0x4341_5041_4249_4c49),
            kind: ObjectKind::Endpoint,
            rights,
        })
        .expect("не удалось выдать исходную возможность процессу");

    let read_only = source
        .derive(original, Rights::READ)
        .expect("не удалось создать возможность с уменьшенными правами");

    if source.require(read_only, Rights::READ).is_err()
        || source.require(read_only, Rights::WRITE) != Err(CapabilityError::MissingRight)
    {
        panic!("производная возможность получила неверные права");
    }

    source
        .revoke(read_only)
        .expect("не удалось отозвать производную возможность");

    if source.get(read_only) != Err(CapabilityError::InvalidHandle) {
        panic!("отозванный дескриптор остался действительным");
    }

    let received = source
        .transfer_to(&mut target, original)
        .expect("не удалось передать возможность другому процессу");

    if source.get(original) != Err(CapabilityError::InvalidHandle) {
        panic!("исходный дескриптор остался действительным после передачи");
    }

    let capability = target
        .require(received, Rights::READ)
        .expect("получатель не получил переданную возможность");

    if target.owner() != ProcessId(200)
        || capability.object != ObjectId(0x4341_5041_4249_4c49)
        || capability.kind != ObjectKind::Endpoint
    {
        panic!("переданная возможность повреждена");
    }
}

fn ipc_self_test() {
    use phoenix_ipc::{
        Endpoint, EndpointId, EndpointRegistry, EndpointRegistryError, IpcError, Message,
    };
    use phoenix_process::ProcessId;

    let endpoint_id = EndpointId(0x4950_435f_5445_5354);
    let mut registry = EndpointRegistry::<2, 2>::new();
    registry
        .insert(Endpoint::new(endpoint_id))
        .expect("не удалось зарегистрировать IPC endpoint");
    if registry.insert(Endpoint::new(endpoint_id)) != Err(EndpointRegistryError::DuplicateId)
        || !matches!(
            registry.get(EndpointId(endpoint_id.0 + 1)),
            Err(EndpointRegistryError::NotFound)
        )
    {
        panic!("реестр IPC endpoint не проверяет идентификаторы");
    }

    let endpoint = registry
        .get_mut(endpoint_id)
        .expect("зарегистрированный IPC endpoint не найден");
    let first = Message::new(ProcessId(100), &[0x11, 0x22])
        .expect("не удалось создать первое IPC-сообщение");
    let second =
        Message::new(ProcessId(200), &[0x33]).expect("не удалось создать второе IPC-сообщение");

    endpoint
        .send(first)
        .expect("не удалось отправить первое IPC-сообщение");
    endpoint
        .send(second)
        .expect("не удалось отправить второе IPC-сообщение");

    if !endpoint.is_full()
        || endpoint.receive() != Ok(first)
        || endpoint.receive() != Ok(second)
        || endpoint.receive() != Err(IpcError::QueueEmpty)
    {
        panic!("кольцевая очередь IPC нарушила порядок или состояние");
    }
}

fn log_boot_start(out: &mut serial::Com1) {
    serial::line(out, "INFO", format_args!("PhoenixOS bootstrap kernel"));
    serial::line(out, "INFO", format_args!("architecture: x86_64"));
    serial::line(out, "INFO", format_args!("firmware target: UEFI"));
}

fn log_memory_summary(out: &mut serial::Com1, memory: MemorySummary) {
    serial::line(
        out,
        "INFO",
        format_args!(
            "memory: regions={} usable_regions={} total={} MiB usable={} MiB",
            memory.region_count,
            memory.usable_region_count,
            memory.total_bytes / (1024 * 1024),
            memory.usable_bytes / (1024 * 1024)
        ),
    );
}

struct ThreadContextTestState {
    main: *mut arch::x86_64::context::Context,
    worker: *mut arch::x86_64::context::Context,
    completed: bool,
}

fn thread_context_self_test() {
    let mut main = arch::x86_64::context::Context::empty();
    let mut state = ThreadContextTestState {
        main: &mut main,
        worker: core::ptr::null_mut(),
        completed: false,
    };

    let argument = &mut state as *mut ThreadContextTestState as usize;
    let mut worker = thread::KernelThread::new(
        thread::ThreadId(1),
        THREAD_CONTEXT_TEST_STACK_SIZE,
        thread_context_test_entry,
        argument,
    )
    .expect("не удалось создать тестовый поток");

    if worker.id() != thread::ThreadId(1)
        || worker.state() != thread::ThreadState::Ready
        || worker.stack_size() != THREAD_CONTEXT_TEST_STACK_SIZE
    {
        panic!("объект тестового потока создан с неверными свойствами");
    }

    state.worker = worker.context_mut();
    worker.start().expect("не удалось запустить тестовый поток");

    unsafe {
        arch::x86_64::context::switch(&mut main, worker.context());
    }

    if !state.completed {
        panic!("тестовый поток не вернул управление основному контексту");
    }

    worker
        .finish()
        .expect("не удалось завершить тестовый поток");
    if worker.state() != thread::ThreadState::Finished {
        panic!("тестовый поток не перешёл в завершённое состояние");
    }
}

extern "C" fn thread_context_test_entry(argument: usize) -> ! {
    let state = unsafe { &mut *(argument as *mut ThreadContextTestState) };
    state.completed = true;

    unsafe {
        arch::x86_64::context::switch(&mut *state.worker, &*state.main);
    }

    loop {
        core::hint::spin_loop();
    }
}

fn kernel_thread_interrupt_frame_self_test() {
    let mut thread = thread::KernelThread::new(
        thread::ThreadId(0x1f),
        THREAD_CONTEXT_TEST_STACK_SIZE,
        thread_context_test_entry,
        0,
    )
    .expect("не удалось создать поток для проверки IRQ-кадра");

    if thread.interrupt_frame().is_some() {
        panic!("новый поток неожиданно содержит IRQ-кадр");
    }
    if thread.save_interrupt_frame(0).is_ok() || thread.save_interrupt_frame(3).is_ok() {
        panic!("поток принял некорректный адрес IRQ-кадра");
    }

    const FRAME: u64 = 0x8000;
    thread
        .save_interrupt_frame(FRAME)
        .expect("не удалось сохранить IRQ-кадр потока");
    if thread.interrupt_frame() != Some(FRAME) || thread.take_interrupt_frame() != Some(FRAME) {
        panic!("IRQ-кадр потока не прошёл полный жизненный цикл");
    }
    if thread.interrupt_frame().is_some() {
        panic!("изъятый IRQ-кадр остался привязан к потоку");
    }
}

fn kernel_thread_preemptive_spawn_self_test() {
    let mut manager = thread_manager::ThreadManager::<2>::new();
    let id = manager
        .spawn_preemptive(preemptive_spawn_test_entry, 0x42, 1)
        .expect("не удалось создать preemptive-поток через ThreadManager");

    let frame = manager
        .interrupt_frame(id)
        .expect("ThreadManager не сохранил стартовый IRQ-кадр");
    if manager.state(id) != Some(thread::ThreadState::Ready) {
        panic!("новый preemptive-поток имеет неверное состояние");
    }

    if manager
        .schedule_interrupt_frame(0)
        .expect("ошибка первого выбора preemptive-потока")
        != Some(frame)
    {
        panic!("round-robin не выбрал стартовый кадр preemptive-потока");
    }

    if manager.interrupt_frame(id).is_some() {
        panic!("выбранный стартовый кадр не был изъят у потока");
    }
}

extern "C" fn preemptive_spawn_test_entry(_argument: usize) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

fn preemptive_thread_start_frame_self_test() {
    const ARGUMENT: usize = 0x1234;
    const EXIT_ARGUMENT: usize = 0x5678;

    let thread = thread::KernelThread::new_preemptive_returning(
        thread::ThreadId(0x20),
        THREAD_CONTEXT_TEST_STACK_SIZE,
        scheduled_thread_test_entry,
        ARGUMENT,
        preemptive_start_test_exit,
        EXIT_ARGUMENT,
    )
    .expect("не удалось создать preemptive kernel thread");

    let frame = thread
        .interrupt_frame()
        .expect("preemptive kernel thread не получил стартовый IRQ-кадр");
    if !thread.interrupt_frame_is_on_stack() {
        panic!("стартовый IRQ-кадр находится вне стека потока");
    }

    let registers = arch::x86_64::exceptions::prepared_kernel_timer_frame_registers(frame);
    let (instruction_pointer, _, _) =
        arch::x86_64::exceptions::prepared_kernel_timer_frame_words(frame);

    if instruction_pointer != arch::x86_64::context::returning_thread_trampoline_address()
        || registers.r12 != scheduled_thread_test_entry as usize as u64
        || registers.r13 != ARGUMENT as u64
        || registers.r14 != preemptive_start_test_exit as usize as u64
        || registers.r15 != EXIT_ARGUMENT as u64
    {
        panic!("стартовый IRQ-кадр не содержит trampoline-контекст потока");
    }
}

extern "C" fn preemptive_start_test_exit(_argument: usize) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

fn kernel_thread_preemptive_manager_self_test() {
    const FIRST_ARGUMENT: usize = 0x1111;
    const SECOND_ARGUMENT: usize = 0x2222;
    const FIRST_SAVED: u64 = 0x9000;
    const SECOND_SAVED: u64 = 0xa000;

    let mut manager = thread_manager::ThreadManager::<4>::new();
    let first = manager
        .spawn_preemptive(preemptive_spawn_test_entry, FIRST_ARGUMENT, 1)
        .expect("не удалось создать первый preemptive-поток менеджера");
    let second = manager
        .spawn_preemptive(preemptive_spawn_test_entry, SECOND_ARGUMENT, 1)
        .expect("не удалось создать второй preemptive-поток менеджера");

    let first_frame = manager
        .interrupt_frame(first)
        .expect("первый preemptive-поток не получил стартовый IRQ-кадр");
    let second_frame = manager
        .interrupt_frame(second)
        .expect("второй preemptive-поток не получил стартовый IRQ-кадр");

    if first_frame == second_frame {
        panic!("preemptive-потоки получили один и тот же IRQ-кадр");
    }

    if manager
        .schedule_interrupt_frame(0)
        .expect("не удалось выбрать первый preemptive IRQ-кадр")
        != Some(first_frame)
        || manager.state(first) != Some(thread::ThreadState::Running)
    {
        panic!("первый preemptive-поток не стартовал через менеджер");
    }

    if manager
        .schedule_interrupt_frame(FIRST_SAVED)
        .expect("не удалось выбрать второй preemptive IRQ-кадр")
        != Some(second_frame)
        || manager.interrupt_frame(first) != Some(FIRST_SAVED)
        || manager.state(second) != Some(thread::ThreadState::Running)
    {
        panic!("менеджер не переключил preemptive IRQ-кадр на второй поток");
    }

    if manager
        .schedule_interrupt_frame(SECOND_SAVED)
        .expect("не удалось вернуть первый preemptive IRQ-кадр")
        != Some(FIRST_SAVED)
        || manager.interrupt_frame(second) != Some(SECOND_SAVED)
    {
        panic!("менеджер не сохранил round-robin состояние preemptive-потоков");
    }
}

fn kernel_thread_frame_routing_self_test() {
    let mut first_value = 0_u64;
    let mut second_value = 0_u64;
    let mut manager = thread_manager::ThreadManager::<4>::new();

    let first = manager
        .spawn(
            scheduled_thread_test_entry,
            &mut first_value as *mut u64 as usize,
            1,
        )
        .expect("не удалось создать первый поток проверки IRQ-маршрутизации");
    let second = manager
        .spawn(
            scheduled_thread_test_entry,
            &mut second_value as *mut u64 as usize,
            1,
        )
        .expect("не удалось создать второй поток проверки IRQ-маршрутизации");

    const FIRST_INITIAL: u64 = 0x1000;
    const SECOND_INITIAL: u64 = 0x2000;
    const FIRST_SAVED: u64 = 0x1100;
    const SECOND_SAVED: u64 = 0x2200;

    manager
        .save_interrupt_frame(first, FIRST_INITIAL)
        .expect("не удалось установить первый IRQ-кадр");
    manager
        .save_interrupt_frame(second, SECOND_INITIAL)
        .expect("не удалось установить второй IRQ-кадр");

    if manager
        .schedule_interrupt_frame(0)
        .expect("ошибка первого выбора IRQ-кадра")
        != Some(FIRST_INITIAL)
    {
        panic!("планировщик не выбрал первый подготовленный IRQ-кадр");
    }

    if manager
        .schedule_interrupt_frame(FIRST_SAVED)
        .expect("ошибка переключения на второй IRQ-кадр")
        != Some(SECOND_INITIAL)
        || manager.interrupt_frame(first) != Some(FIRST_SAVED)
    {
        panic!("IRQ-кадр первого потока не сохранён перед переключением");
    }

    if manager
        .schedule_interrupt_frame(SECOND_SAVED)
        .expect("ошибка возврата к первому IRQ-кадру")
        != Some(FIRST_SAVED)
        || manager.interrupt_frame(second) != Some(SECOND_SAVED)
    {
        panic!("round-robin не выполнил ротацию IRQ-кадров 1-2-1");
    }
}

fn kernel_thread_scheduler_self_test() {
    let mut first = 0_u64;
    let mut second = 0_u64;
    let mut manager = thread_manager::ThreadManager::<4>::new();

    let first_id = manager
        .spawn(
            scheduled_thread_test_entry,
            &mut first as *mut u64 as usize,
            1,
        )
        .expect("не удалось создать первый планируемый поток");

    let second_id = manager
        .spawn(
            scheduled_thread_test_entry,
            &mut second as *mut u64 as usize,
            1,
        )
        .expect("не удалось создать второй планируемый поток");

    manager
        .set_blocked(second_id, true)
        .expect("не удалось заблокировать второй поток");

    if manager.state(second_id) != Some(thread::ThreadState::Blocked) {
        panic!("заблокированный поток имеет неверное состояние");
    }

    let first_result = manager
        .dispatch_tick()
        .expect("ошибка диспетчеризации первого потока");

    if first_result != thread_manager::DispatchResult::Completed(first_id) || first != 1 {
        panic!("первый планируемый поток завершился некорректно");
    }

    manager
        .set_blocked(second_id, false)
        .expect("не удалось пробудить второй поток");

    let second_result = manager
        .dispatch_tick()
        .expect("ошибка диспетчеризации второго потока");

    if second_result != thread_manager::DispatchResult::Completed(second_id) || second != 1 {
        panic!("второй планируемый поток завершился некорректно");
    }

    if manager.live_count() != 0 {
        panic!("завершённые потоки остались в менеджере");
    }

    if manager.dispatch_tick().expect("ошибка проверки простоя")
        != thread_manager::DispatchResult::Idle
    {
        panic!("пустой менеджер потоков не перешёл в простой");
    }
}

extern "C" fn scheduled_thread_test_entry(argument: usize) {
    let value = unsafe { &mut *(argument as *mut u64) };
    *value += 1;
}

extern "C" fn preemption_test_entry() -> ! {
    PREEMPTION_TEST_ENTERED.store(true, core::sync::atomic::Ordering::Release);
    x86_64::instructions::interrupts::enable();
    loop {
        core::hint::spin_loop();
    }
}

extern "C" fn hardware_preemption_returning_entry(argument: usize) {
    let seen = unsafe { &*(argument as *const core::sync::atomic::AtomicBool) };
    seen.store(true, core::sync::atomic::Ordering::Release);
}

extern "C" fn hardware_preemption_thread_entry(argument: usize) -> ! {
    let seen = unsafe { &*(argument as *const core::sync::atomic::AtomicBool) };
    seen.store(true, core::sync::atomic::Ordering::Release);
    x86_64::instructions::interrupts::enable();

    loop {
        core::hint::spin_loop();
    }
}

fn hardware_scheduler_preemption_self_test() {
    HARDWARE_PREEMPTION_FIRST_SEEN.store(false, core::sync::atomic::Ordering::Relaxed);
    HARDWARE_PREEMPTION_SECOND_SEEN.store(false, core::sync::atomic::Ordering::Relaxed);
    HARDWARE_PREEMPTION_THIRD_SEEN.store(false, core::sync::atomic::Ordering::Relaxed);

    let mut manager =
        thread_manager::ThreadManager::<{ thread_manager::KERNEL_THREAD_CAPACITY }>::new();

    let returning = manager
        .spawn_preemptive_returning(
            hardware_preemption_returning_entry,
            &HARDWARE_PREEMPTION_FIRST_SEEN as *const _ as usize,
            1,
        )
        .expect("не удалось создать возвращающийся аппаратно вытесняемый поток");
    manager
        .spawn_preemptive(
            hardware_preemption_thread_entry,
            &HARDWARE_PREEMPTION_SECOND_SEEN as *const _ as usize,
            1,
        )
        .expect("не удалось создать второй аппаратно вытесняемый поток");
    manager
        .spawn_preemptive(
            hardware_preemption_thread_entry,
            &HARDWARE_PREEMPTION_THIRD_SEEN as *const _ as usize,
            1,
        )
        .expect("не удалось создать третий аппаратно вытесняемый поток");

    let installed = unsafe { thread_manager::install_preemptive_manager(&mut manager) };
    if !installed {
        panic!("постоянный контроллер вытеснения уже занят");
    }
    if !thread_manager::arm_hardware_preemption_test() {
        thread_manager::remove_preemptive_manager();
        panic!("не удалось включить аппаратную проверку контроллера вытеснения");
    }

    while !thread_manager::hardware_preemption_test_completed() {
        core::hint::spin_loop();
    }

    thread_manager::disarm_hardware_preemption_test();
    thread_manager::remove_preemptive_manager();

    if thread_manager::hardware_preemption_test_failed()
        || thread_manager::preemptive_scheduler_failed()
        || thread_manager::hardware_preemption_test_switches() < 4
        || !HARDWARE_PREEMPTION_FIRST_SEEN.load(core::sync::atomic::Ordering::Acquire)
        || !HARDWARE_PREEMPTION_SECOND_SEEN.load(core::sync::atomic::Ordering::Acquire)
        || !HARDWARE_PREEMPTION_THIRD_SEEN.load(core::sync::atomic::Ordering::Acquire)
        || manager.state(returning).is_some()
        || manager.live_count() != 2
    {
        panic!("аппаратный round-robin потоков завершился некорректно");
    }
}

fn init_apic_timer(out: &mut serial::Com1) {
    let report = arch::x86_64::apic::init_periodic_timer()
        .expect("x2APIC и проверенная маска наследуемого PIC обязательны");

    serial::line(out, "INFO", format_args!("local APIC: mode=x2APIC"));
    serial::line(
        out,
        "INFO",
        format_args!(
            "modern interrupt mode: OK apic=x2APIC pic_mask={:02x}{:02x}",
            report.pic_primary_mask, report.pic_secondary_mask
        ),
    );

    let mut preemption_stack = alloc::vec![0u8; PREEMPTION_TEST_STACK_SIZE].into_boxed_slice();
    let preemption_frame = arch::x86_64::exceptions::prepare_kernel_timer_frame(
        &mut preemption_stack,
        preemption_test_entry as *const () as u64,
    )
    .expect("не удалось подготовить кадр вытесняемого потока");
    let (prepared_rip, prepared_cs, prepared_rflags) =
        arch::x86_64::exceptions::prepared_kernel_timer_frame_words(preemption_frame);
    serial::line(
        out,
        "INFO",
        format_args!(
            "prepared timer frame: address={preemption_frame:#x} rip={prepared_rip:#x} cs={prepared_cs:#x} rflags={prepared_rflags:#x}"
        ),
    );
    thread_manager::arm_preemption_frame_test(preemption_frame);

    arch::x86_64::apic::install_timer_hook(thread_manager::timer_tick_hook)
        .expect("не удалось установить обработчик планировочного тика");

    let target_tick = arch::x86_64::apic::ticks()
        .checked_add(APIC_TIMER_TEST_TICKS)
        .expect("счётчик системных тиков переполнен");

    arch::x86_64::apic::wait_for_ticks(target_tick);

    let observed_tick = thread_manager::last_timer_tick();
    let observed_context = thread_manager::last_timer_context()
        .expect("планировочный слой не получил прерываемый контекст таймера");
    thread_manager::disarm_preemption_frame_test();

    if !PREEMPTION_TEST_ENTERED.load(core::sync::atomic::Ordering::Acquire)
        || !thread_manager::preemption_frame_test_completed()
    {
        panic!("таймер не выполнил iretq-переход на отдельный стек и обратно");
    }

    if observed_tick < target_tick {
        panic!("планировочный слой не получил ожидаемые аппаратные тики");
    }

    if observed_context.instruction_pointer == 0 || observed_context.stack_pointer == 0 {
        panic!("таймерный IRQ передал неполный аппаратный контекст");
    }

    if observed_context.register_capture_marker != arch::x86_64::apic::TIMER_REGISTER_CAPTURE_MARKER
    {
        panic!("таймерный IRQ не прошёл через вход сохранения регистров");
    }

    if core::mem::size_of::<arch::x86_64::apic::TimerGeneralRegisters>() != 15 * 8 {
        panic!("снимок регистров таймера имеет неожиданный размер");
    }

    if observed_context.stack_frame_address == 0
        || observed_context.stack_frame_address >= observed_context.stack_pointer
    {
        panic!("таймерный IRQ не передал стековый кадр прерывания");
    }

    hardware_scheduler_preemption_self_test();
    arch::x86_64::apic::remove_timer_hook();

    serial::line(
        out,
        "INFO",
        format_args!(
            "apic timer self-test: OK ticks={}",
            arch::x86_64::apic::ticks()
        ),
    );

    serial::line(
        out,
        "INFO",
        format_args!("thread preemption hook self-test: OK tick={observed_tick}"),
    );

    serial::line(
        out,
        "INFO",
        format_args!(
            "thread interrupt frame self-test: OK rip={:#x} rsp={:#x} rflags={:#x}",
            observed_context.instruction_pointer,
            observed_context.stack_pointer,
            observed_context.cpu_flags
        ),
    );

    serial::line(
        out,
        "INFO",
        format_args!("thread general register frame self-test: OK"),
    );

    serial::line(
        out,
        "INFO",
        format_args!("thread stack interrupt frame self-test: OK"),
    );

    serial::line(
        out,
        "INFO",
        format_args!("thread resumable interrupt frame self-test: OK"),
    );

    serial::line(
        out,
        "INFO",
        format_args!("thread iretq stack switch self-test: OK"),
    );

    serial::line(
        out,
        "INFO",
        format_args!(
            "kernel thread hardware round robin self-test: OK switches={}",
            thread_manager::hardware_preemption_test_switches()
        ),
    );

    serial::line(
        out,
        "INFO",
        format_args!("kernel thread preemptive return self-test: OK"),
    );

    serial::line(
        out,
        "INFO",
        format_args!("kernel thread preemption controller self-test: OK"),
    );
}

fn inactive_page_table_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    let free_before = frames.free_frames();
    let before = root_registry::snapshot().expect("не удалось прочитать реестр CR3");
    let mut root = unsafe { InactivePageTable::new(physical_memory_offset, frames) }
        .expect("не удалось выделить корень таблиц страниц процесса");
    let root_address = root.root_frame().start_address().as_u64();
    let during = root_registry::snapshot().expect("новый CR3 не зарегистрирован");
    if during.roots().len() != before.roots().len() + 1
        || !during.roots().contains(&root_address)
        || during.boot_root() != before.boot_root()
        || during.physical_coverage_verified()
    {
        panic!("реестр CR3 неверно зарегистрировал новое адресное пространство");
    }

    if root.is_active() {
        panic!("новый корень адресного пространства неожиданно стал активным");
    }

    if !root.is_empty() {
        panic!("новый корень адресного пространства не обнулён");
    }

    if frames.free_frames() + 1 != free_before {
        panic!("создание корня адресного пространства заняло неверное число страниц");
    }

    unsafe {
        root.inherit_kernel_mappings(physical_memory_offset);
    }

    if !root.user_space_is_empty()
        || !root.shared_kernel_mappings_match_active(physical_memory_offset)
    {
        panic!("корень процесса неверно унаследовал отображения ядра");
    }

    let process_page = Page::<Size4KiB>::containing_address(VirtAddr::new(PROCESS_VM_TEST_ADDRESS));
    let process_frame = root
        .map_owned_user_4k(process_page, PageTableFlags::WRITABLE, frames)
        .expect("не удалось создать пользовательское отображение процесса");

    let translated = root
        .translate_user_addr(VirtAddr::new(PROCESS_VM_TEST_ADDRESS))
        .expect("пользовательское отображение процесса не транслируется");

    if translated != process_frame.start_address() {
        panic!("пользовательское отображение процесса указывает на неверный кадр");
    }

    let physical_ptr =
        (physical_memory_offset + process_frame.start_address().as_u64()).as_mut_ptr::<u64>();
    unsafe {
        physical_ptr.write_volatile(PROCESS_VM_TEST_VALUE);
    }

    if unsafe { physical_ptr.read_volatile() } != PROCESS_VM_TEST_VALUE {
        panic!("физическая страница процесса повредила контрольное значение");
    }

    let released = root
        .destroy_user_space(frames)
        .expect("не удалось уничтожить пользовательскую половину адресного пространства");

    if released < 4 || !root.user_space_is_empty() {
        panic!("пользовательские страницы процесса освобождены некорректно");
    }

    // Разделяемые ядерные записи не принадлежат процессу, поэтому очищаем их
    // перед возвратом самой страницы P4 распределителю.
    unsafe {
        root.clear_shared_kernel_mappings();
    }

    root.release_empty(frames)
        .expect("не удалось освободить пустой корень адресного пространства");

    let after = root_registry::snapshot().expect("не удалось проверить освобождение CR3");
    if after.roots().len() != before.roots().len()
        || after.roots().contains(&root_address)
        || after.boot_root() != before.boot_root()
    {
        panic!("освобождённый CR3 остался в доверенном реестре");
    }

    if frames.free_frames() != free_before {
        panic!("корень адресного пространства не вернул физическую страницу");
    }
}

fn process_region_mapping_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use phoenix_process::{AddressSpaceId, MemoryPermissions, RegionKind, VirtualRegion};

    let free_before = frames.free_frames();
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<4>::new(
            AddressSpaceId(42),
            physical_memory_offset,
            frames,
        )
    }
    .expect("не удалось создать адресное пространство процесса");

    let region = VirtualRegion::new(
        PROCESS_VM_TEST_ADDRESS,
        2 * phoenix_process::PAGE_SIZE,
        MemoryPermissions::USER_READ_WRITE,
        RegionKind::Program,
    )
    .expect("не удалось описать тестовый пользовательский регион");

    space
        .map_region(region, frames)
        .expect("не удалось отобразить пользовательский регион процесса");

    if space.id() != AddressSpaceId(42) || space.region_count() != 1 {
        panic!("модель адресного пространства процесса рассинхронизирована");
    }

    for offset in [0, phoenix_process::PAGE_SIZE] {
        if space
            .translate_addr(VirtAddr::new(PROCESS_VM_TEST_ADDRESS + offset))
            .is_none()
        {
            panic!("страница зарегистрированного региона не отображена");
        }
    }

    let image_start = PROCESS_VM_TEST_ADDRESS + phoenix_process::PAGE_SIZE - 3;
    let image = [0x48, 0x31, 0xc0, 0x48, 0xff, 0xc0, 0xc3];
    space
        .write_user_bytes(VirtAddr::new(image_start), &image)
        .expect("не удалось загрузить байты в пользовательский регион");

    for (index, expected) in image.iter().copied().enumerate() {
        let address = VirtAddr::new(image_start + index as u64);
        let physical = space
            .translate_addr(address)
            .expect("байт загруженного образа потерял отображение");
        let actual = unsafe {
            (physical_memory_offset + physical.as_u64())
                .as_ptr::<u8>()
                .read_volatile()
        };

        if actual != expected {
            panic!("байты пользовательского образа записаны неверно");
        }
    }

    serial::emergency(format_args!(
        "[INFO] process user image write self-test: OK\n"
    ));

    let mut copied_image = [0_u8; 7];
    space
        .read_user_bytes(VirtAddr::new(image_start), &mut copied_image)
        .expect("не удалось скопировать байты из пользовательского региона");
    if copied_image != image {
        panic!("копирование из пользовательского региона повредило данные");
    }
    serial::emergency(format_args!("[INFO] process user copy-in self-test: OK\n"));

    let ipc_words_address = PROCESS_VM_TEST_ADDRESS + phoenix_process::PAGE_SIZE - 8;
    let send_words = [0x1111_2222_3333_4444_u64, 0xaaaa_bbbb_cccc_dddd_u64];
    for (index, word) in send_words.iter().enumerate() {
        space
            .write_user_bytes(
                VirtAddr::new(ipc_words_address + (index as u64) * 8),
                &word.to_le_bytes(),
            )
            .expect("не удалось подготовить IPC-слова в пользовательской памяти");
    }

    let copied = ipc_user_memory::copy_send_words(
        &mut space,
        phoenix_syscall_abi::IpcSendArguments {
            endpoint: phoenix_syscall_abi::PackedCapabilityHandle::new(1, 1),
            words_address: ipc_words_address,
            word_count: send_words.len() as u64,
            transferred_capability: None,
            flags: 0,
        },
    )
    .expect("checked IPC copy-in отклонил отображённый буфер");

    let file_path_address = PROCESS_VM_TEST_ADDRESS + phoenix_process::PAGE_SIZE - 5;
    let file_path = b"/tmp/phoenix.log";
    space
        .write_user_bytes(VirtAddr::new(file_path_address), file_path)
        .expect("не удалось подготовить путь файлового системного вызова");
    let mut copied_path = [0_u8; 64];
    let copied_path = file_user_memory::copy_path(
        &mut space,
        file_path_address,
        file_path.len() as u64,
        &mut copied_path,
    )
    .expect("checked file copy-in отклонил отображённый путь");
    if copied_path.as_bytes() != file_path {
        panic!("checked file copy-in повредил путь");
    }

    let file_output_address = PROCESS_VM_TEST_ADDRESS + 0x280;
    let file_output = b"phoenix-file-buffer";
    file_user_memory::copy_to_user(
        &mut space,
        file_output_address,
        file_output.len() as u64,
        file_output,
    )
    .expect("checked file copy-out отклонил отображённый буфер");
    let mut copied_file_output = [0_u8; 19];
    space
        .read_user_bytes(VirtAddr::new(file_output_address), &mut copied_file_output)
        .expect("не удалось проверить файловый copy-out");
    if copied_file_output != *file_output {
        panic!("checked file copy-out повредил данные");
    }
    serial::emergency(format_args!(
        "[INFO] file syscall user memory self-test: OK\n"
    ));

    if copied.as_slice() != send_words {
        panic!("checked IPC copy-in повредил слова сообщения");
    }

    let receive_words = [0x0123_4567_89ab_cdef_u64, 0xfedc_ba98_7654_3210_u64];
    ipc_user_memory::copy_receive_words(
        &mut space,
        phoenix_syscall_abi::IpcReceiveArguments {
            endpoint: phoenix_syscall_abi::PackedCapabilityHandle::new(1, 1),
            words_address: ipc_words_address,
            word_capacity: 2,
            metadata_address: PROCESS_VM_TEST_ADDRESS + 0x100,
            flags: 0,
        },
        &receive_words,
    )
    .expect("checked IPC copy-out отклонил отображённый буфер");

    let mut copied_back = [0_u8; 16];
    space
        .read_user_bytes(VirtAddr::new(ipc_words_address), &mut copied_back)
        .expect("не удалось проверить IPC copy-out");
    let first = u64::from_le_bytes(copied_back[..8].try_into().unwrap());
    let second = u64::from_le_bytes(copied_back[8..].try_into().unwrap());
    if [first, second] != receive_words {
        panic!("checked IPC copy-out повредил слова сообщения");
    }
    serial::emergency(format_args!("[INFO] ipc user word copy self-test: OK\n"));

    let unmapped = space
        .unmap_region(region.start, region.length, frames)
        .expect("не удалось снять пользовательский регион процесса");

    if unmapped != region || space.region_count() != 0 {
        panic!("реестр региона не синхронизирован после снятия отображения");
    }

    space
        .destroy(frames)
        .expect("не удалось уничтожить адресное пространство процесса");

    if frames.free_frames() != free_before {
        panic!("адресное пространство процесса не вернуло всю физическую память");
    }
}

fn elf_process_loader_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use phoenix_process::AddressSpaceId;

    const IMAGE_SIZE: usize = 4096;
    const LOAD_ADDRESS: u64 = 0x0000_0000_4200_0000;
    const ENTRY_OFFSET: u64 = 0x80;
    const FILE_SIZE: u64 = 0x100;
    const MEMORY_SIZE: u64 = 0x1000;

    let free_before = frames.free_frames();
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<4>::new(
            AddressSpaceId(46),
            physical_memory_offset,
            frames,
        )
    }
    .expect("не удалось создать адресное пространство ELF self-test");

    let mut image = [0_u8; IMAGE_SIZE];
    image[0..4].copy_from_slice(b"\x7fELF");
    image[4] = 2;
    image[5] = 1;
    image[6] = 1;
    image[16..18].copy_from_slice(&2_u16.to_le_bytes());
    image[18..20].copy_from_slice(&62_u16.to_le_bytes());
    image[20..24].copy_from_slice(&1_u32.to_le_bytes());
    image[24..32].copy_from_slice(&(LOAD_ADDRESS + ENTRY_OFFSET).to_le_bytes());
    image[32..40].copy_from_slice(&64_u64.to_le_bytes());
    image[52..54].copy_from_slice(&64_u16.to_le_bytes());
    image[54..56].copy_from_slice(&56_u16.to_le_bytes());
    image[56..58].copy_from_slice(&1_u16.to_le_bytes());

    let ph = 64_usize;
    image[ph..ph + 4].copy_from_slice(&1_u32.to_le_bytes());
    image[ph + 4..ph + 8].copy_from_slice(&5_u32.to_le_bytes());
    image[ph + 8..ph + 16].copy_from_slice(&0_u64.to_le_bytes());
    image[ph + 16..ph + 24].copy_from_slice(&LOAD_ADDRESS.to_le_bytes());
    image[ph + 32..ph + 40].copy_from_slice(&FILE_SIZE.to_le_bytes());
    image[ph + 40..ph + 48].copy_from_slice(&MEMORY_SIZE.to_le_bytes());
    image[ph + 48..ph + 56].copy_from_slice(&0x1000_u64.to_le_bytes());
    image[ENTRY_OFFSET as usize] = 0xc3;

    let loaded = elf_user_loader::load_elf(&image, &mut space, frames)
        .expect("не удалось загрузить тестовый ELF64 в адресное пространство");
    if loaded.entry_point != LOAD_ADDRESS + ENTRY_OFFSET
        || loaded.segment_count != 1
        || space.region_count() != 1
    {
        panic!("ELF-загрузчик вернул неверный план пользовательского образа");
    }

    let mut magic = [0_u8; 4];
    space
        .read_user_bytes(VirtAddr::new(LOAD_ADDRESS), &mut magic)
        .expect("не удалось прочитать загруженный ELF-заголовок");
    if magic != *b"\x7fELF" {
        panic!("ELF-загрузчик повредил файловую часть PT_LOAD");
    }

    let mut entry_byte = [0_u8; 1];
    space
        .read_user_bytes(VirtAddr::new(loaded.entry_point), &mut entry_byte)
        .expect("не удалось прочитать точку входа ELF");
    if entry_byte != [0xc3] {
        panic!("точка входа ELF не совпадает с загруженными данными");
    }

    let mut bss = [0xff_u8; 32];
    space
        .read_user_bytes(VirtAddr::new(LOAD_ADDRESS + FILE_SIZE), &mut bss)
        .expect("не удалось прочитать нулевую часть PT_LOAD");
    if bss.iter().any(|byte| *byte != 0) {
        panic!("ELF-загрузчик не обнулил диапазон memsz - filesz");
    }

    space
        .destroy(frames)
        .expect("не удалось уничтожить адресное пространство ELF self-test");
    if frames.free_frames() != free_before {
        panic!("ELF self-test не вернул физические страницы распределителю");
    }
}

fn process_cr3_switch_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use phoenix_process::{AddressSpaceId, MemoryPermissions, RegionKind, VirtualRegion};

    let kernel_code = process_cr3_switch_self_test as *const () as usize as u64;
    let kernel_stack: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, rsp",
            out(reg) kernel_stack,
            options(nomem, nostack, preserves_flags),
        );
    }

    if physical_memory_offset.as_u64() < phoenix_vm::USER_SPACE_END_EXCLUSIVE
        || kernel_code < phoenix_vm::USER_SPACE_END_EXCLUSIVE
        || kernel_stack < phoenix_vm::USER_SPACE_END_EXCLUSIVE
    {
        panic!("ядро, стек или physical-memory map пересекаются с пользовательским P4-окном");
    }

    let free_before = frames.free_frames();
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<2>::new(
            AddressSpaceId(43),
            physical_memory_offset,
            frames,
        )
    }
    .expect("не удалось создать адресное пространство для CR3 self-test");

    let region = VirtualRegion::new(
        PROCESS_VM_TEST_ADDRESS,
        phoenix_process::PAGE_SIZE,
        MemoryPermissions::USER_READ_WRITE,
        RegionKind::Program,
    )
    .expect("не удалось описать регион CR3 self-test");

    space
        .map_region(region, frames)
        .expect("не удалось отобразить регион CR3 self-test");

    let physical = space
        .translate_addr(VirtAddr::new(PROCESS_VM_TEST_ADDRESS))
        .expect("регион CR3 self-test не транслируется до активации");

    let observed = x86_64::instructions::interrupts::without_interrupts(|| {
        let guard = unsafe { space.activate() };
        let ptr = VirtAddr::new(PROCESS_VM_TEST_ADDRESS).as_mut_ptr::<u64>();

        unsafe {
            ptr.write_volatile(PROCESS_CR3_TEST_VALUE);
        }
        let value = unsafe { ptr.read_volatile() };

        drop(guard);
        value
    });

    if observed != PROCESS_CR3_TEST_VALUE {
        panic!("пользовательская страница недоступна после CR3 switch");
    }

    if space.is_active() {
        panic!("guard не восстановил системный CR3");
    }

    let physical_ptr = (physical_memory_offset + physical.as_u64()).as_ptr::<u64>();
    if unsafe { physical_ptr.read_volatile() } != PROCESS_CR3_TEST_VALUE {
        panic!("данные пользовательской страницы потеряны после возврата CR3");
    }

    space
        .unmap_region(region.start, region.length, frames)
        .expect("не удалось снять регион после CR3 self-test");
    space
        .destroy(frames)
        .expect("не удалось уничтожить адресное пространство после CR3 self-test");

    if frames.free_frames() != free_before {
        panic!("CR3 self-test не вернул всю физическую память");
    }
}

/// Keep the large socket table and all temporary CPL3 mappings in their own
/// stack frame. The subsequent NVMe/PhoenixFS acceptance already uses most
/// of the guarded 256 KiB boot stack; keeping this frame in kernel_main
/// would permanently consume another 8 KiB until boot completes.
#[inline(never)]
fn socket_virtual_probe(
    mut interface: phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
    arp: phoenix_network::arp::Resolver<2>,
    peer_ip: phoenix_network::arp::Ipv4Address,
    peer_mac: phoenix_network::MacAddress,
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
) -> virtio_net::ActiveNet {
    // Host releases gate only after the previous TCP reset no-output proof.
    // No new traffic can obscure that earlier negative assertion.
    let gate_len = wait_frame(&mut interface, input);
    assert_eq!(gate_len, 60);
    assert_eq!(
        &input[..14],
        &[
            0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5
        ]
    );
    assert_eq!(&input[14..25], b"socket-gate");
    assert!(input[25..60].iter().all(|b| *b == 0));
    let mut socket_service = match phoenix_network::socket::Service::new(
        interface, arp, peer_ip, peer_mac, 1000, 0x2601,
    ) {
        Ok(service) => service,
        Err(_) => panic!("socket service binding"),
    };
    socket_abi_self_test(&mut socket_service, physical_memory_offset, frames);
    socket_loopback_self_test(&mut socket_service, physical_memory_offset, frames);
    network_console_self_test(&mut socket_service, physical_memory_offset, frames);
    let active_net = match socket_service.into_device() {
        Ok(device) => device,
        Err(_) => panic!("socket service still owns descriptors"),
    };
    // Keep adapter live until host has independently proven that owner cleanup
    // generated no extra bytes. A socket EOF at device reset is not a frame.
    let mut interface = phoenix_network::NetworkInterface::new(active_net);
    let gate_len = wait_frame(&mut interface, input);
    assert_eq!(gate_len, 60);
    assert_eq!(
        &input[..14],
        &[
            0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5
        ]
    );
    assert_eq!(&input[14..24], b"socket-end");
    assert!(input[24..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("socket final quiet gate: OK"));
    // Independent host checks no loopback TX while adapter remains live.
    let len = wait_frame(&mut interface, input);
    assert_eq!(len, 60);
    assert_eq!(
        &input[..14],
        &[
            0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5
        ]
    );
    assert_eq!(&input[14..22], b"loop-end");
    assert!(input[22..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("loopback final quiet gate: OK"));
    let len = wait_frame(&mut interface, input);
    assert_eq!(len, 60);
    assert_eq!(
        &input[..14],
        &[
            0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5
        ]
    );
    assert_eq!(&input[14..24], b"netcfg-end");
    assert!(input[24..60].iter().all(|b| *b == 0));
    serial::line(
        out,
        "INFO",
        format_args!("network console final quiet gate: OK"),
    );
    interface.into_device()
}

/// DHCP bootstrap only against the existing isolated QEMU host fixture.
/// Keep temporary wire buffers outside the guarded kernel_main/NVMe frame.
#[inline(never)]
fn dhcp_virtual_probe(
    device: virtio_net::ActiveNet,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
) -> virtio_net::ActiveNet {
    use core::num::NonZeroU32;
    use phoenix_network::{
        NetworkInterface,
        dhcpv4::{Client, Error, Event, Scratch, State, TIMEOUT_MS},
    };
    let mut interface = NetworkInterface::new(device);
    let mac = interface.info().mac_address();
    let mut scratch = Scratch::new();
    let mut client = Client::new(mac, NonZeroU32::new(0x10203040).unwrap(), 0);
    client
        .discover(&mut interface, 0, 0x2701, &mut scratch)
        .expect("DHCP DISCOVER");
    serial::line(out, "INFO", format_args!("dhcp discover sent: OK"));
    let len = wait_frame(&mut interface, input);
    assert_eq!(client.receive(&input[..len], 1), Err(Error::Identity));
    assert_eq!(client.state(), State::Selecting);
    serial::line(out, "INFO", format_args!("dhcp foreign xid rejected: OK"));
    let len = wait_frame(&mut interface, input);
    assert_eq!(client.receive(&input[..len], 2), Err(Error::Options));
    serial::line(out, "INFO", format_args!("dhcp bad options rejected: OK"));
    let len = wait_frame(&mut interface, input);
    let Ok(Event::Offered(configuration)) = client.receive(&input[..len], 3) else {
        panic!("DHCP OFFER");
    };
    assert_eq!(configuration.address.octets(), [192, 0, 2, 10]);
    assert_eq!(configuration.server.octets(), [192, 0, 2, 2]);
    assert_eq!(configuration.subnet_mask, [255, 255, 255, 0]);
    assert_eq!(client.lease(3), Ok(None));
    client
        .request(&mut interface, 4, 0x2702, &mut scratch)
        .expect("DHCP REQUEST");
    serial::line(
        out,
        "INFO",
        format_args!("dhcp offer selected request sent: OK"),
    );
    let len = wait_frame(&mut interface, input);
    assert_eq!(client.receive(&input[..len], 5), Err(Error::Server));
    serial::line(
        out,
        "INFO",
        format_args!("dhcp foreign server rejected: OK"),
    );
    let len = wait_frame(&mut interface, input);
    assert_eq!(client.receive(&input[..len], 6), Err(Error::Server));
    serial::line(out, "INFO", format_args!("dhcp foreign mac rejected: OK"));
    let len = wait_frame(&mut interface, input);
    assert_eq!(client.receive(&input[..len], 7), Err(Error::Address));
    assert_eq!(client.lease(7), Ok(None));
    serial::line(
        out,
        "INFO",
        format_args!("dhcp substituted address rejected: OK"),
    );
    let len = wait_frame(&mut interface, input);
    let Ok(Event::Bound(lease)) = client.receive(&input[..len], 8) else {
        panic!("DHCP ACK");
    };
    assert_eq!(lease.configuration, configuration);
    assert_eq!(lease.expires_at_ms, 60_008);
    assert_eq!(client.lease(60_007), Ok(Some(lease)));
    assert_eq!(client.lease(60_008), Err(Error::Expired));
    assert_eq!(client.lease(60_008), Ok(None));
    assert_eq!(client.state(), State::Expired);
    let mut next = Client::new(mac, NonZeroU32::new(0x10203041).unwrap(), 60_008);
    next.discover(&mut interface, 60_008, 0x2703, &mut scratch)
        .expect("DHCP second DISCOVER");
    serial::line(
        out,
        "INFO",
        format_args!("dhcp lease expired fresh discover: OK"),
    );
    assert_eq!(next.advance(60_008 + TIMEOUT_MS), Err(Error::Expired));
    let len = wait_frame(&mut interface, input);
    assert_eq!(
        next.receive(&input[..len], 60_008 + TIMEOUT_MS),
        Err(Error::State)
    );
    assert_eq!(next.lease(60_008 + TIMEOUT_MS), Ok(None));
    assert_eq!(next.state(), State::Failed);
    serial::line(
        out,
        "INFO",
        format_args!("dhcp timeout late reply rejected: OK"),
    );
    // Independent host must observe no unwanted transmission while adapter live.
    let len = wait_frame(&mut interface, input);
    assert_eq!(len, 60);
    assert_eq!(
        &input[..14],
        &[
            0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5
        ]
    );
    assert_eq!(&input[14..22], b"dhcp-end");
    assert!(input[22..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("dhcp final quiet gate: OK"));
    // Keep the second ownership transfer inside this isolated probe, not
    // kernel_main. The embedded UEFI artifact (build dependency profile)
    // otherwise retains another ActiveNet temporary on the boot stack.
    dns_virtual_probe(interface.into_device(), input, out, wait_frame)
}

/// DNS A lookup through the same virtual Ethernet and existing ARP/UDP.
/// Static TEST-NET pair is deliberately separate from the DHCP lease value:
/// DHCP has not configured the interface. Release this stack before NVMe.
#[inline(never)]
fn dns_virtual_probe(
    device: virtio_net::ActiveNet,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
) -> virtio_net::ActiveNet {
    use core::num::NonZeroU16;
    use phoenix_network::{
        MacAddress, NetworkInterface,
        arp::{Ipv4Address, ReceiveOutcome, Resolution, Resolver},
        dns::{Address, Client, Error, Name, State, TIMEOUT_MS},
        udp,
    };
    let mut interface = NetworkInterface::new(device);
    let local_mac = interface.info().mac_address();
    let local_ip = Ipv4Address::new([192, 0, 2, 1]).unwrap();
    let server = Ipv4Address::new([192, 0, 2, 2]).unwrap();
    let server_mac = MacAddress::new([2, 0, 0, 0, 0, 2]).unwrap();
    let mut arp = Resolver::<2>::new(local_ip, local_mac);
    let mut scratch = udp::Scratch::new();
    let mut arp_scratch = [0; 60];
    let name = Name::from_ascii("example.test").unwrap();
    let new_client = |port, id, now| {
        Client::new(
            local_ip,
            local_mac,
            NonZeroU16::new(port).unwrap(),
            server,
            server_mac,
            name,
            NonZeroU16::new(id).unwrap(),
            now,
        )
        .unwrap()
    };
    let mut client = new_client(53000, 0x3412, 0);
    assert_eq!(
        client.send(&mut interface, &mut arp, 0, 0x2801, &mut scratch),
        Ok(udp::SendOutcome::Arp(Resolution::RequestSent))
    );
    serial::line(out, "INFO", format_args!("dns arp request sent: OK"));
    let len = wait_frame(&mut interface, input);
    assert_eq!(
        arp.handle_frame(&mut interface, &input[..len], 1, &mut arp_scratch),
        Ok(ReceiveOutcome::Resolved {
            ip: server,
            mac: server_mac
        })
    );
    assert_eq!(
        client.send(&mut interface, &mut arp, 2, 0x2801, &mut scratch),
        Ok(udp::SendOutcome::Sent)
    );
    serial::line(out, "INFO", format_args!("dns query sent: OK"));
    for (time, error, marker) in [
        (3, Error::WrongPeer, "dns wrong peer rejected: OK"),
        (4, Error::Transaction, "dns foreign id rejected: OK"),
        (5, Error::Question, "dns question rejected: OK"),
        (6, Error::Header, "dns truncated flag rejected: OK"),
        (7, Error::Compression, "dns compression rejected: OK"),
        (8, Error::Answer, "dns owner rejected: OK"),
    ] {
        let len = wait_frame(&mut interface, input);
        assert_eq!(client.receive(&input[..len], time), Err(error));
        assert_eq!(client.state(), State::Waiting);
        serial::line(out, "INFO", format_args!("{marker}"));
    }
    let len = wait_frame(&mut interface, input);
    let answer = client
        .receive(&input[..len], 9)
        .expect("DNS exact compressed answer");
    let mut addresses = answer.addresses();
    assert_eq!(
        addresses.next(),
        Some(Address {
            ip: Ipv4Address::new([192, 0, 2, 20]).unwrap(),
            ttl_seconds: 60
        })
    );
    assert_eq!(
        addresses.next(),
        Some(Address {
            ip: Ipv4Address::new([192, 0, 2, 21]).unwrap(),
            ttl_seconds: 120
        })
    );
    assert_eq!(addresses.next(), None);
    assert_eq!(client.state(), State::Complete);
    let mut second = new_client(53001, 0x3413, 10);
    assert_eq!(
        second.send(&mut interface, &mut arp, 10, 0x2802, &mut scratch),
        Ok(udp::SendOutcome::Sent)
    );
    serial::line(
        out,
        "INFO",
        format_args!("dns answer accepted next query: OK"),
    );
    let len = wait_frame(&mut interface, input);
    assert_eq!(
        second.receive(&input[..len], 11),
        Err(Error::ResponseCode(3))
    );
    assert_eq!(second.state(), State::Failed);
    let mut third = new_client(53002, 0x3414, 12);
    assert_eq!(
        third.send(&mut interface, &mut arp, 12, 0x2803, &mut scratch),
        Ok(udp::SendOutcome::Sent)
    );
    serial::line(
        out,
        "INFO",
        format_args!("dns negative reply third query: OK"),
    );
    assert_eq!(third.advance(12 + TIMEOUT_MS), Err(Error::Timeout));
    let len = wait_frame(&mut interface, input);
    assert_eq!(
        third.receive(&input[..len], 12 + TIMEOUT_MS),
        Err(Error::State)
    );
    assert_eq!(third.state(), State::TimedOut);
    serial::line(
        out,
        "INFO",
        format_args!("dns timeout late reply rejected: OK"),
    );
    let len = wait_frame(&mut interface, input);
    assert_eq!(len, 60);
    assert_eq!(
        &input[..14],
        &[
            0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5
        ]
    );
    assert_eq!(&input[14..21], b"dns-end");
    assert!(input[21..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("dns final quiet gate: OK"));
    ipv6_virtual_probe(interface.into_device(), input, out, wait_frame)
}

/// Только изолированная QEMU socketpair со статическим IPv6 unicast-соседом.
/// Передача экспериментальной полезной нагрузки не включает transport stack.
#[inline(never)]
fn ipv6_virtual_probe(
    device: virtio_net::ActiveNet,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
) -> virtio_net::ActiveNet {
    use phoenix_network::{
        MacAddress, NetworkInterface,
        ipv6::{Address, Error, NEXT_HEADER_EXPERIMENTAL, Peer, PeerError},
    };
    let mut interface = NetworkInterface::new(device);
    let local = Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap();
    let remote = Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap();
    let peer = Peer::new(
        local,
        interface.info().mac_address(),
        remote,
        MacAddress::new([2, 0, 0, 0, 0, 2]).unwrap(),
    )
    .unwrap();
    let mut packet = [0; 64];
    let mut frame = [0; 80];
    peer.send(
        &mut interface,
        NEXT_HEADER_EXPERIMENTAL,
        0xab,
        0x54321,
        64,
        b"phx-v6",
        &mut packet,
        &mut frame,
    )
    .expect("IPv6 request");
    serial::line(out, "INFO", format_args!("ipv6 request sent: OK"));
    for (error, marker) in [
        (PeerError::WrongPeer, "ipv6 wrong mac rejected: OK"),
        (PeerError::WrongPeer, "ipv6 wrong address rejected: OK"),
        (
            PeerError::Packet(Error::Version),
            "ipv6 version rejected: OK",
        ),
        (
            PeerError::Packet(Error::Truncated),
            "ipv6 length rejected: OK",
        ),
        (
            PeerError::Packet(Error::UnsupportedNextHeader),
            "ipv6 extension rejected: OK",
        ),
        (PeerError::Padding, "ipv6 padding rejected: OK"),
    ] {
        let len = wait_frame(&mut interface, input);
        assert_eq!(peer.receive(&input[..len]), Err(error));
        serial::line(out, "INFO", format_args!("{marker}"));
    }
    let len = wait_frame(&mut interface, input);
    let reply = peer.receive(&input[..len]).expect("IPv6 reply");
    assert_eq!(reply.header.source, remote);
    assert_eq!(reply.header.destination, local);
    assert_eq!(reply.header.traffic_class, 0x3c);
    assert_eq!(reply.header.flow_label, 0x12345);
    assert_eq!(reply.header.next_header, NEXT_HEADER_EXPERIMENTAL);
    assert_eq!(reply.header.hop_limit, 32);
    assert_eq!(reply.payload, b"peer6");
    serial::line(out, "INFO", format_args!("ipv6 exact reply accepted: OK"));
    let len = wait_frame(&mut interface, input);
    let request = peer.receive(&input[..len]).expect("IPv6 host request");
    assert_eq!(request.header.next_header, NEXT_HEADER_EXPERIMENTAL);
    assert_eq!(request.payload, b"hello-v6");
    peer.send(
        &mut interface,
        NEXT_HEADER_EXPERIMENTAL,
        0x12,
        0xabcde,
        48,
        b"echo-v6",
        &mut packet,
        &mut frame,
    )
    .expect("IPv6 guest response");
    serial::line(out, "INFO", format_args!("ipv6 host request answered: OK"));
    let len = wait_frame(&mut interface, input);
    assert_eq!(len, 60);
    // Type-check the complete Ethernet header; the synthetic destination MAC
    // contains a zero octet between 54 and 12.
    const QUIET_GATE_HEADER: [u8; 14] = [
        0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5,
    ];
    assert_eq!(&input[..14], &QUIET_GATE_HEADER);
    assert_eq!(&input[14..22], b"ipv6-end");
    assert!(input[22..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("ipv6 final quiet gate: OK"));
    icmpv6_ndp_virtual_probe(interface.into_device(), input, out, wait_frame)
}

#[inline(never)]
fn icmpv6_ndp_virtual_probe(
    device: virtio_net::ActiveNet,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
) -> virtio_net::ActiveNet {
    use phoenix_network::{
        MacAddress, NetworkInterface,
        icmpv6::{self, Echo, Kind},
        ipv6::Address,
        ndp::{Error as NdError, Outcome, Resolver},
    };
    let mut interface = NetworkInterface::new(device);
    let local = Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap();
    let remote = Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap();
    let remote_mac = MacAddress::new([2, 0, 0, 0, 0, 2]).unwrap();
    let mut resolver = Resolver::new(local, interface.info().mac_address(), remote).unwrap();
    serial::line(out, "INFO", format_args!("ndp initial ready: OK"));
    let n = wait_frame(&mut interface, input);
    assert_eq!(
        resolver.receive(&mut interface, &input[..n]),
        Err(NdError::Unexpected)
    );
    assert!(matches!(resolver.peer(), Err(NdError::NotResolved)));
    resolver.solicit(&mut interface).expect("NDP NS");
    serial::line(
        out,
        "INFO",
        format_args!("ndp unsolicited rejected and solicitation sent: OK"),
    );
    for (error, marker) in [
        (NdError::Checksum, "ndp checksum rejected: OK"),
        (NdError::Hop, "ndp hop rejected: OK"),
        (NdError::Option, "ndp option rejected: OK"),
        (NdError::WrongPeer, "ndp target rejected: OK"),
        (
            NdError::Packet(phoenix_network::ipv6::Error::Truncated),
            "ndp truncated rejected: OK",
        ),
        (NdError::Option, "ndp mac mismatch rejected: OK"),
        (NdError::Flags, "ndp flags rejected: OK"),
    ] {
        let n = wait_frame(&mut interface, input);
        assert_eq!(resolver.receive(&mut interface, &input[..n]), Err(error));
        assert!(matches!(resolver.peer(), Err(NdError::NotResolved)));
        serial::line(out, "INFO", format_args!("{marker}"));
    }
    let n = wait_frame(&mut interface, input);
    assert_eq!(
        resolver.receive(&mut interface, &input[..n]),
        Ok(Outcome::Resolved(remote_mac))
    );
    let peer = resolver.peer().expect("NDP resolved peer");
    serial::line(
        out,
        "INFO",
        format_args!("ndp solicited neighbor accepted: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(
        resolver.receive(&mut interface, &input[..n]),
        Ok(Outcome::Replied)
    );
    assert_eq!(resolver.peer(), Ok(peer));
    serial::line(
        out,
        "INFO",
        format_args!("ndp multicast solicitation answered: OK"),
    );
    let mut msg = [0; 64];
    let mut packet = [0; 128];
    let mut frame = [0; 160];
    let n = wait_frame(&mut interface, input);
    let incoming = peer.receive(&input[..n]).expect("ICMPv6 frame");
    assert_eq!(incoming.header.next_header, icmpv6::NEXT_HEADER);
    let echo = Echo::parse(remote, local, incoming.payload).expect("ICMPv6 request");
    assert_eq!(
        echo,
        Echo {
            kind: Kind::Request,
            identifier: 0x4321,
            sequence: 2,
            data: b"even"
        }
    );
    let n = Echo {
        kind: Kind::Reply,
        ..echo
    }
    .write(local, remote, &mut msg)
    .unwrap();
    peer.send(
        &mut interface,
        icmpv6::NEXT_HEADER,
        0,
        0,
        64,
        &msg[..n],
        &mut packet,
        &mut frame,
    )
    .unwrap();
    serial::line(out, "INFO", format_args!("icmpv6 host echo answered: OK"));
    let n = wait_frame(&mut interface, input);
    const GATE_HEADER: [u8; 14] = [
        0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5,
    ];
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE_HEADER);
    assert_eq!(&input[14..22], b"ndp-ping");
    assert!(input[22..60].iter().all(|b| *b == 0));
    let n = Echo {
        kind: Kind::Request,
        identifier: 0x1234,
        sequence: 1,
        data: b"odd",
    }
    .write(local, remote, &mut msg)
    .unwrap();
    peer.send(
        &mut interface,
        icmpv6::NEXT_HEADER,
        0,
        0,
        64,
        &msg[..n],
        &mut packet,
        &mut frame,
    )
    .unwrap();
    serial::line(out, "INFO", format_args!("icmpv6 guest echo sent: OK"));
    let n = wait_frame(&mut interface, input);
    let incoming = peer.receive(&input[..n]).unwrap();
    assert_eq!(incoming.header.next_header, icmpv6::NEXT_HEADER);
    assert_eq!(
        Echo::parse(remote, local, incoming.payload),
        Err(icmpv6::Error::Checksum)
    );
    serial::line(out, "INFO", format_args!("icmpv6 checksum rejected: OK"));
    let n = wait_frame(&mut interface, input);
    let incoming = peer.receive(&input[..n]).unwrap();
    assert_eq!(incoming.header.next_header, icmpv6::NEXT_HEADER);
    assert_eq!(
        Echo::parse(remote, local, incoming.payload),
        Ok(Echo {
            kind: Kind::Reply,
            identifier: 0x1234,
            sequence: 1,
            data: b"odd"
        })
    );
    serial::line(out, "INFO", format_args!("icmpv6 exact echo received: OK"));
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE_HEADER);
    assert_eq!(&input[14..21], b"ndp-end");
    assert!(input[21..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("icmpv6 ndp final quiet gate: OK"));
    slaac_virtual_probe(interface.into_device(), input, out, wait_frame)
}

#[inline(never)]
fn slaac_virtual_probe(
    device: virtio_net::ActiveNet,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
) -> virtio_net::ActiveNet {
    use phoenix_network::{
        MacAddress, NetworkInterface,
        ipv6::Address,
        slaac::{Client, Error, State, Status},
    };
    let mut interface = NetworkInterface::new(device);
    let router = Address::new([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap();
    let router_mac = MacAddress::new([2, 0, 0, 0, 0, 2]).unwrap();
    let iid = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0];
    let mut c = Client::new(interface.info().mac_address(), iid, router, router_mac, 0).unwrap();
    c.start_link(&mut interface, 0).unwrap();
    assert_eq!(c.link_local(0).unwrap(), None);
    serial::line(out, "INFO", format_args!("slaac link DAD sent: OK"));
    let n = wait_frame(&mut interface, input);
    c.receive_conflict(&input[..n], 1).unwrap();
    assert_eq!(c.state(), State::Duplicate);
    assert_eq!(c.link_local(1).unwrap(), None);
    c.reset(2).unwrap();
    c.start_link(&mut interface, 2).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("slaac link conflict rejected and DAD retried: OK"),
    );
    const GATE: [u8; 14] = [
        0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5,
    ];
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE);
    assert_eq!(&input[14..22], b"slaac-l1");
    assert!(input[22..60].iter().all(|b| *b == 0));
    assert_eq!(c.link_local(1002).unwrap(), None);
    assert_eq!(c.advance(1002).unwrap(), State::LinkReady);
    let link = Address::new([
        0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0,
    ])
    .unwrap();
    assert_eq!(c.link_local(1002).unwrap(), Some(link));
    c.solicit_router(&mut interface, 1002).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("slaac link ready and RS sent: OK"),
    );
    for (i, (error, marker)) in [
        (Error::Peer, "slaac wrong router rejected: OK"),
        (Error::Type, "slaac hop rejected: OK"),
        (Error::Checksum, "slaac checksum rejected: OK"),
        (Error::Options, "slaac option rejected: OK"),
        (Error::Prefix, "slaac prefix rejected: OK"),
        (Error::Lifetime, "slaac lifetime rejected: OK"),
    ]
    .into_iter()
    .enumerate()
    {
        let n = wait_frame(&mut interface, input);
        assert_eq!(c.receive_ra(&input[..n], 1003 + i as u64), Err(error));
        assert_eq!(c.state(), State::AwaitRa);
        assert_eq!(c.configuration(1003 + i as u64).unwrap(), None);
        serial::line(out, "INFO", format_args!("{marker}"));
    }
    let n = wait_frame(&mut interface, input);
    c.receive_ra(&input[..n], 1009).unwrap();
    assert_eq!(c.configuration(1009).unwrap(), None);
    c.start_global(&mut interface, 1009).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("slaac RA accepted and global DAD sent: OK"),
    );
    let n = wait_frame(&mut interface, input);
    c.receive_conflict(&input[..n], 1010).unwrap();
    assert_eq!(c.state(), State::Duplicate);
    assert_eq!(c.configuration(1010).unwrap(), None);
    c.reset(1011).unwrap();
    c.start_link(&mut interface, 1011).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("slaac global conflict rejected and reset: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE);
    assert_eq!(&input[14..22], b"slaac-l2");
    assert!(input[22..60].iter().all(|b| *b == 0));
    assert_eq!(c.link_local(2011).unwrap(), None);
    assert_eq!(c.advance(2011).unwrap(), State::LinkReady);
    c.solicit_router(&mut interface, 2011).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("slaac retry link ready and RS sent: OK"),
    );
    let n = wait_frame(&mut interface, input);
    c.receive_ra(&input[..n], 2012).unwrap();
    c.start_global(&mut interface, 2012).unwrap();
    assert_eq!(c.configuration(2012).unwrap(), None);
    serial::line(
        out,
        "INFO",
        format_args!("slaac retry RA accepted and global DAD sent: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(c.receive_conflict(&input[..n], 2013), Err(Error::Type));
    assert_eq!(c.state(), State::GlobalTentative);
    assert_eq!(c.configuration(2013).unwrap(), None);
    serial::line(
        out,
        "INFO",
        format_args!("slaac foreign conflict rejected: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE);
    assert_eq!(&input[14..22], b"slaac-g2");
    assert!(input[22..60].iter().all(|b| *b == 0));
    assert_eq!(c.configuration(3012).unwrap(), None);
    assert_eq!(c.advance(3012).unwrap(), State::Bound);
    let cfg = c.configuration(3012).unwrap().unwrap();
    assert_eq!(
        cfg.address,
        Address::new([
            0x20, 1, 0x0d, 0xb8, 0, 0, 0, 2, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0
        ])
        .unwrap()
    );
    assert_eq!(
        (cfg.preferred_until_ms, cfg.valid_until_ms, cfg.status),
        (22012, 62012, Status::Preferred)
    );
    assert_eq!(
        c.configuration(22011).unwrap().unwrap().status,
        Status::Preferred
    );
    assert_eq!(
        c.configuration(22012).unwrap().unwrap().status,
        Status::Deprecated
    );
    assert_eq!(
        c.configuration(62011).unwrap().unwrap().status,
        Status::Deprecated
    );
    assert_eq!(c.configuration(62012).unwrap(), None);
    assert_eq!(c.state(), State::Expired);
    serial::line(
        out,
        "INFO",
        format_args!("slaac preferred deprecated expired lifecycle: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE);
    assert_eq!(&input[14..23], b"slaac-end");
    assert!(input[23..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("slaac final quiet gate: OK"));
    let link = c
        .link_local(62012)
        .unwrap()
        .expect("DAD verified link-local");
    dhcpv6_virtual_probe(interface.into_device(), input, out, wait_frame, link)
}

#[inline(never)]
fn dhcpv6_virtual_probe(
    device: virtio_net::ActiveNet,
    input: &mut [u8],
    out: &mut serial::Com1,
    wait_frame: fn(
        &mut phoenix_network::NetworkInterface<virtio_net::ActiveNet>,
        &mut [u8],
    ) -> usize,
    link: phoenix_network::ipv6::Address,
) -> virtio_net::ActiveNet {
    use phoenix_network::{
        MacAddress, NetworkInterface,
        dhcpv6::{Client, Duid, Error, State},
        ipv6::Address,
    };
    let mut interface = NetworkInterface::new(device);
    let server = Address::new([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap();
    let server_mac = MacAddress::new([2, 0, 0, 0, 0, 2]).unwrap();
    let mac = interface.info().mac_address();
    let mut c = Client::new(
        link,
        mac,
        server,
        server_mac,
        Duid::ethernet(mac),
        Duid::ethernet(server_mac),
        0x12345678,
        [1, 2, 3],
        [4, 5, 6],
        0,
    )
    .unwrap();
    c.solicit(&mut interface, 0).unwrap();
    assert_eq!(c.candidate(0).unwrap(), None);
    serial::line(out, "INFO", format_args!("dhcpv6 solicit sent: OK"));
    for (i, (error, marker)) in [
        (Error::Xid, "dhcpv6 wrong xid rejected: OK"),
        (Error::Checksum, "dhcpv6 zero checksum rejected: OK"),
        (Error::Checksum, "dhcpv6 checksum rejected: OK"),
        (Error::Ports, "dhcpv6 ports rejected: OK"),
        (Error::Peer, "dhcpv6 mac rejected: OK"),
        (Error::Peer, "dhcpv6 ip rejected: OK"),
        (Error::Identity, "dhcpv6 client duid rejected: OK"),
        (Error::Identity, "dhcpv6 server duid rejected: OK"),
        (Error::Iaid, "dhcpv6 iaid rejected: OK"),
        (Error::Options, "dhcpv6 options rejected: OK"),
        (Error::Address, "dhcpv6 address rejected: OK"),
    ]
    .into_iter()
    .enumerate()
    {
        let n = wait_frame(&mut interface, input);
        assert_eq!(c.receive(&input[..n], 1 + i as u64), Err(error));
        assert_eq!(c.state(), State::Selecting);
        assert_eq!(c.candidate(1 + i as u64).unwrap(), None);
        serial::line(out, "INFO", format_args!("{marker}"));
    }
    let n = wait_frame(&mut interface, input);
    c.receive(&input[..n], 12).unwrap();
    assert_eq!(c.state(), State::Offered);
    assert_eq!(c.candidate(12).unwrap(), None);
    c.request(&mut interface, 12).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("dhcpv6 advertise accepted and request sent: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(c.receive(&input[..n], 13), Err(Error::Address));
    serial::line(
        out,
        "INFO",
        format_args!("dhcpv6 reply address rejected: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(c.receive(&input[..n], 14), Err(Error::Lifetime));
    assert_eq!(c.candidate(14).unwrap(), None);
    serial::line(out, "INFO", format_args!("dhcpv6 lifetime rejected: OK"));
    const GATE: [u8; 14] = [
        0x52, 0x54, 0, 0x12, 0x34, 0x56, 2, 0, 0, 0, 0, 2, 0x88, 0xb5,
    ];
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE);
    assert_eq!(&input[14..27], b"dhcp6-timeout");
    assert!(input[27..60].iter().all(|b| *b == 0));
    assert_eq!(c.candidate(4011).unwrap(), None);
    assert_eq!(c.advance(4012), Err(Error::Expired));
    assert_eq!(c.state(), State::Failed);
    serial::line(out, "INFO", format_args!("dhcpv6 request timeout: OK"));
    let n = wait_frame(&mut interface, input);
    assert_eq!(c.receive(&input[..n], 4013), Err(Error::State));
    assert_eq!(c.candidate(4013).unwrap(), None);
    let mut c = Client::new(
        link,
        mac,
        server,
        server_mac,
        Duid::ethernet(mac),
        Duid::ethernet(server_mac),
        0x12345678,
        [7, 8, 9],
        [10, 11, 12],
        4013,
    )
    .unwrap();
    c.solicit(&mut interface, 4013).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("dhcpv6 late reply rejected and new solicit sent: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(c.receive(&input[..n], 4014), Err(Error::Xid));
    assert_eq!(c.candidate(4014).unwrap(), None);
    serial::line(
        out,
        "INFO",
        format_args!("dhcpv6 stale advertise rejected: OK"),
    );
    let n = wait_frame(&mut interface, input);
    c.receive(&input[..n], 4015).unwrap();
    c.request(&mut interface, 4015).unwrap();
    serial::line(
        out,
        "INFO",
        format_args!("dhcpv6 retry advertise accepted and request sent: OK"),
    );
    let n = wait_frame(&mut interface, input);
    c.receive(&input[..n], 4016).unwrap();
    assert_eq!(c.state(), State::Candidate);
    let candidate = c.candidate(4016).unwrap().unwrap();
    assert_eq!(
        candidate.address,
        Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 3]).unwrap()
    );
    assert_eq!(
        (
            candidate.renew_at_ms,
            candidate.rebind_at_ms,
            candidate.preferred_until_ms,
            candidate.valid_until_ms
        ),
        (24016, 44016, 54016, 64016)
    );
    assert_eq!(c.candidate(64015).unwrap(), Some(candidate));
    assert_eq!(c.candidate(64016), Err(Error::Expired));
    assert_eq!(c.state(), State::Expired);
    assert_eq!(c.candidate(64017).unwrap(), None);
    serial::line(
        out,
        "INFO",
        format_args!("dhcpv6 unassigned candidate expiry: OK"),
    );
    let n = wait_frame(&mut interface, input);
    assert_eq!(n, 60);
    assert_eq!(&input[..14], &GATE);
    assert_eq!(&input[14..23], b"dhcp6-end");
    assert!(input[23..60].iter().all(|b| *b == 0));
    serial::line(out, "INFO", format_args!("dhcpv6 final quiet gate: OK"));
    interface.into_device()
}

/// Реальный CPL3 probe на том же работающем VirtIO-net; до штатного reset,
/// без запуска внешнего сетевого сервиса. Два независимых process contexts.
fn socket_abi_self_test(
    service: &mut arch::x86_64::syscall::KernelSocketService,
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use phoenix_process::ProcessId;
    use phoenix_syscall_abi::PackedSocketDescriptor;
    const OWNER_A: ProcessId = ProcessId(701);
    const OWNER_B: ProcessId = ProcessId(702);
    let foreign = service
        .create(OWNER_B.0, phoenix_network::socket::Kind::Datagram)
        .expect("reserved owner");
    let foreign = PackedSocketDescriptor::new(foreign.slot, foreign.generation)
        .unwrap()
        .raw();
    run_socket_cpl3_probe(
        service,
        physical_memory_offset,
        frames,
        OWNER_A,
        b"--socket-probe",
        true,
        &[foreign],
        1,
    );
    serial::emergency(format_args!(
        "[INFO] socket user process exit cleanup: OK\n"
    ));
    run_socket_cpl3_probe(
        service,
        physical_memory_offset,
        frames,
        OWNER_B,
        b"--socket-owner",
        false,
        &[foreign],
        0,
    );
    assert_eq!(service.count(), 0);
    serial::emergency(format_args!(
        "[INFO] socket CPL3 owner isolation cleanup: OK\n"
    ));
}

/// Reuse exactly the prior CPL3 context/permission/ELF/exit path for both
/// network and software loopback; every invocation destroys its own space.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_socket_cpl3_probe(
    service: &mut arch::x86_64::syscall::KernelSocketService,
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
    owner: phoenix_process::ProcessId,
    mode: &[u8],
    include_cap: bool,
    handles: &[u64],
    expected_remaining: usize,
) {
    run_network_cpl3_program(
        service,
        physical_memory_offset,
        frames,
        owner,
        NetworkCpl3Program::Smoke {
            mode,
            include_cap,
            handles,
        },
        expected_remaining,
    );
}
#[derive(Clone, Copy)]
enum NetworkConsoleGrant {
    SocketOnly,
    ReadOnly,
    ReadWrite,
}
#[derive(Clone, Copy)]
enum NetworkCpl3Program<'a> {
    Smoke {
        mode: &'a [u8],
        include_cap: bool,
        handles: &'a [u64],
    },
    Shell {
        command: &'a [u8],
        grant: NetworkConsoleGrant,
        expected_exit: u64,
    },
}

#[inline(never)]
fn run_network_cpl3_program(
    service: &mut arch::x86_64::syscall::KernelSocketService,
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
    owner: phoenix_process::ProcessId,
    program: NetworkCpl3Program<'_>,
    expected_remaining: usize,
) {
    use phoenix_capability::{Capability, ObjectId, ObjectKind, Rights};
    use phoenix_process::{
        AddressSpaceId, MemoryPermissions, ProcessCapabilitySet, RegionKind, VirtualRegion,
    };
    use phoenix_syscall_abi::{PackedCapabilityHandle, ProcessStartInfo, ProcessStartString};
    const STACK: u64 = 0x4600_0000;
    const STACK_LEN: u64 = 4 * phoenix_process::PAGE_SIZE;
    const NOW_MS: u64 = 6;
    let before = frames.free_frames();
    fn hex(v: u64) -> [u8; 16] {
        let mut out = [0; 16];
        for (i, b) in out.iter_mut().enumerate() {
            let n = ((v >> (4 * (15 - i))) & 15) as u8;
            *b = if n < 10 { b'0' + n } else { b'a' + n - 10 };
        }
        out
    }
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<{ process_space::PROCESS_REGION_CAPACITY }>::new(
            AddressSpaceId(owner.0),
            physical_memory_offset,
            frames,
        )
    }
    .expect("socket process space");
    let (image, object, rights, expected_exit) = match program {
        NetworkCpl3Program::Smoke { .. } => (
            USERSPACE_SMOKE_ELF,
            arch::x86_64::syscall::SOCKET_CAPABILITY_OBJECT,
            Rights::READ.union(Rights::WRITE),
            arch::x86_64::syscall::USER_SELF_TEST_SUCCESS,
        ),
        NetworkCpl3Program::Shell {
            grant,
            expected_exit,
            ..
        } => {
            let (object, rights) = match grant {
                NetworkConsoleGrant::SocketOnly => (
                    arch::x86_64::syscall::SOCKET_CAPABILITY_OBJECT,
                    Rights::READ.union(Rights::WRITE),
                ),
                NetworkConsoleGrant::ReadOnly => (
                    arch::x86_64::syscall::NETWORK_CONFIG_CAPABILITY_OBJECT,
                    Rights::READ,
                ),
                NetworkConsoleGrant::ReadWrite => (
                    arch::x86_64::syscall::NETWORK_CONFIG_CAPABILITY_OBJECT,
                    Rights::READ.union(Rights::WRITE),
                ),
            };
            (USERSPACE_SHELL_ELF, object, rights, expected_exit)
        }
    };
    let loaded =
        elf_user_loader::load_elf(image, &mut space, frames).expect("network CPL3 probe ELF");
    space
        .map_region(
            VirtualRegion::new(
                STACK,
                STACK_LEN,
                MemoryPermissions::USER_READ_WRITE,
                RegionKind::Stack,
            )
            .unwrap(),
            frames,
        )
        .unwrap();
    let mut caps =
        ProcessCapabilitySet::<{ arch::x86_64::syscall::PROCESS_CAPABILITY_CAPACITY }>::new(owner);
    let capability = caps
        .insert(Capability {
            object: ObjectId(object),
            kind: ObjectKind::Device,
            rights,
        })
        .unwrap();
    let cap = hex(PackedCapabilityHandle::new(capability.slot, capability.generation).raw());
    let mut extra_hex = [[0; 16]; 3];
    let mut args: [&[u8]; 5] = [&[]; 5];
    let mut argc = 1;
    let mut envc = 0;
    let mut env_text = [0; 39];
    let env_vector = STACK + 0x180;
    let env_data = STACK + 0x400;
    match program {
        NetworkCpl3Program::Smoke {
            mode,
            include_cap,
            handles,
        } => {
            assert!(handles.len() <= extra_hex.len());
            for (entry, handle) in extra_hex.iter_mut().zip(handles) {
                *entry = hex(*handle);
            }
            args[0] = mode;
            if include_cap {
                args[argc] = &cap;
                argc += 1;
            }
            for entry in &extra_hex[..handles.len()] {
                args[argc] = entry;
                argc += 1;
            }
        }
        NetworkCpl3Program::Shell { command, .. } => {
            assert!(command.len() <= 32);
            args[0] = b"phxsh";
            args[1] = b"-c";
            args[2] = command;
            argc = 3;
            let prefix = b"PHOENIX_NET_CONFIG_CAP=";
            assert_eq!(prefix.len() + cap.len(), env_text.len());
            env_text[..prefix.len()].copy_from_slice(prefix);
            env_text[prefix.len()..].copy_from_slice(&cap);
            space
                .write_user_bytes(VirtAddr::new(env_data), &env_text)
                .unwrap();
            let entry = ProcessStartString::new(env_data, env_text.len() as u64);
            space
                .write_user_bytes(VirtAddr::new(env_vector), &entry.address.to_le_bytes())
                .unwrap();
            space
                .write_user_bytes(VirtAddr::new(env_vector + 8), &entry.length.to_le_bytes())
                .unwrap();
            envc = 1;
        }
    }
    let args = &args[..argc];
    let vector = STACK + 0x100;
    let info = ProcessStartInfo::new(
        args.len() as u64,
        vector,
        envc,
        if envc == 0 { 0 } else { env_vector },
    )
    .unwrap();
    for (i, word) in info.words().iter().enumerate() {
        space
            .write_user_bytes(VirtAddr::new(STACK + i as u64 * 8), &word.to_le_bytes())
            .unwrap();
    }
    for (i, arg) in args.iter().enumerate() {
        let addr = STACK + 0x200 + i as u64 * 32;
        space.write_user_bytes(VirtAddr::new(addr), arg).unwrap();
        let entry = ProcessStartString::new(addr, arg.len() as u64);
        space
            .write_user_bytes(
                VirtAddr::new(vector + i as u64 * 16),
                &entry.address.to_le_bytes(),
            )
            .unwrap();
        space
            .write_user_bytes(
                VirtAddr::new(vector + i as u64 * 16 + 8),
                &entry.length.to_le_bytes(),
            )
            .unwrap();
    }
    let mut endpoints = arch::x86_64::syscall::KernelEndpointRegistry::new();
    let mut registry = arch::x86_64::syscall::KernelProcessCapabilityRegistry::new();
    let result = x86_64::instructions::interrupts::without_interrupts(|| {
        let process_guard = unsafe {
            arch::x86_64::syscall::install_current_process_context(
                &mut space,
                &mut caps,
                &mut endpoints,
                &mut registry,
            )
        }
        .unwrap();
        let sockets_guard =
            unsafe { arch::x86_64::syscall::install_current_socket_context(service, NOW_MS) }
                .unwrap();
        let address_guard = unsafe { space.activate() };
        let result = arch::x86_64::syscall::run_user_process_with_start_info(
            loaded.entry_point,
            STACK + STACK_LEN - 16,
            STACK,
        );
        drop(address_guard);
        // Before guard fallback, verify process_exit itself released only this owner's sockets.
        assert_eq!(sockets_guard.remaining(), expected_remaining);
        drop(sockets_guard);
        drop(process_guard);
        result
    });
    assert_eq!(result, Ok(expected_exit), "network CPL3 owner {}", owner.0);
    space.destroy(frames).unwrap();
    assert_eq!(frames.free_frames(), before);
}

/// Real CPL3 loopback: one self-socket process, then two distinct owner
/// address spaces using pre-provisioned receiver and stream endpoints.
/// Sequential early boot, not a simultaneous user scheduler.
#[inline(never)]
fn socket_loopback_self_test(
    service: &mut arch::x86_64::syscall::KernelSocketService,
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use core::num::NonZeroU16;
    use phoenix_network::socket::Kind;
    use phoenix_process::ProcessId;
    use phoenix_syscall_abi::PackedSocketDescriptor;
    const A: ProcessId = ProcessId(704);
    const B: ProcessId = ProcessId(705);
    let port = |n| NonZeroU16::new(n).unwrap();
    let pack = |h: phoenix_network::socket::Handle| {
        PackedSocketDescriptor::new(h.slot, h.generation)
            .unwrap()
            .raw()
    };
    run_socket_cpl3_probe(
        service,
        physical_memory_offset,
        frames,
        ProcessId(703),
        b"--loop-self",
        true,
        &[],
        0,
    );
    assert_eq!(service.count(), 0);
    let udp_b = service.create(B.0, Kind::Datagram).unwrap();
    service.bind(B.0, udp_b, port(9601)).unwrap();
    service.connect_loopback(B.0, udp_b, port(9600)).unwrap();
    let stream_b = service.create(B.0, Kind::Stream).unwrap();
    let stream_a = service.create(A.0, Kind::Stream).unwrap();
    service.bind(B.0, stream_b, port(9701)).unwrap();
    service.bind(A.0, stream_a, port(9700)).unwrap();
    service.listen_loopback(B.0, stream_b, port(9700)).unwrap();
    service.connect_loopback(A.0, stream_a, port(9701)).unwrap();
    let stream_b = service.accept(B.0, stream_b, 6).unwrap();
    run_socket_cpl3_probe(
        service,
        physical_memory_offset,
        frames,
        A,
        b"--loop-send",
        true,
        &[pack(udp_b), pack(stream_a)],
        2,
    );
    assert_eq!(service.count(), 2);
    serial::emergency(format_args!("[INFO] loopback sender exit cleanup: OK\n"));
    run_socket_cpl3_probe(
        service,
        physical_memory_offset,
        frames,
        B,
        b"--loop-recv",
        false,
        &[pack(udp_b), pack(stream_b)],
        0,
    );
    assert_eq!(service.count(), 0);
    serial::emergency(format_args!(
        "[INFO] loopback CPL3 owner delivery cleanup: OK\n"
    ));
}

/// Local phxsh configuration proof on the existing live socket service.
/// No real interface settings or external traffic; restore software route on.
#[inline(never)]
fn network_console_self_test(
    service: &mut arch::x86_64::syscall::KernelSocketService,
    offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use core::num::NonZeroU16;
    use phoenix_network::socket::Kind;
    use phoenix_process::ProcessId;
    let mut id = 710_u64;
    let mut shell = |service: &mut arch::x86_64::syscall::KernelSocketService,
                     frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
                     command: &[u8],
                     grant,
                     expected_exit,
                     remaining| {
        id += 1;
        run_network_cpl3_program(
            service,
            offset,
            frames,
            ProcessId(id),
            NetworkCpl3Program::Shell {
                command,
                grant,
                expected_exit,
            },
            remaining,
        );
    };
    assert!(service.loopback_enabled());
    shell(
        service,
        frames,
        b"net status",
        NetworkConsoleGrant::ReadOnly,
        0,
        0,
    );
    shell(
        service,
        frames,
        b"net loopback off",
        NetworkConsoleGrant::SocketOnly,
        1,
        0,
    );
    assert!(service.loopback_enabled());
    serial::emergency(format_args!(
        "[INFO] network console socket cap denied: OK\n"
    ));
    shell(
        service,
        frames,
        b"net loopback off",
        NetworkConsoleGrant::ReadOnly,
        1,
        0,
    );
    assert!(service.loopback_enabled());
    serial::emergency(format_args!(
        "[INFO] network console readonly cap denied: OK\n"
    ));
    shell(
        service,
        frames,
        b"net loopback maybe",
        NetworkConsoleGrant::ReadWrite,
        2,
        0,
    );
    assert!(service.loopback_enabled());
    let busy = service.create(799, Kind::Datagram).unwrap();
    let port = NonZeroU16::new(9900).unwrap();
    service.bind(799, busy, port).unwrap();
    service.connect_loopback(799, busy, port).unwrap();
    assert_eq!(service.send(799, busy, b"busy", 6), Ok(4));
    shell(
        service,
        frames,
        b"net loopback off",
        NetworkConsoleGrant::ReadWrite,
        1,
        1,
    );
    assert!(service.loopback_enabled());
    let mut buf = [0; 4];
    assert_eq!(service.peek(799, busy, &mut buf, 6), Ok(4));
    assert_eq!(&buf, b"busy");
    service.consume(799, busy, 4).unwrap();
    service.close(799, busy, 6).unwrap();
    serial::emergency(format_args!("[INFO] network console busy retained: OK\n"));
    shell(
        service,
        frames,
        b"net loopback off",
        NetworkConsoleGrant::ReadWrite,
        0,
        0,
    );
    assert!(!service.loopback_enabled());
    shell(
        service,
        frames,
        b"net status",
        NetworkConsoleGrant::ReadOnly,
        0,
        0,
    );
    run_socket_cpl3_probe(
        service,
        offset,
        frames,
        ProcessId(720),
        b"--net-disabled",
        true,
        &[],
        0,
    );
    assert!(!service.loopback_enabled());
    shell(
        service,
        frames,
        b"net loopback on",
        NetworkConsoleGrant::ReadWrite,
        0,
        0,
    );
    assert!(service.loopback_enabled());
    shell(
        service,
        frames,
        b"net status",
        NetworkConsoleGrant::ReadOnly,
        0,
        0,
    );
    run_socket_cpl3_probe(
        service,
        offset,
        frames,
        ProcessId(721),
        b"--net-restored",
        true,
        &[],
        0,
    );
    assert_eq!(service.count(), 0);
    assert!(service.loopback_enabled());
    serial::emergency(format_args!(
        "[INFO] network console CPL3 config restored: OK\n"
    ));
}

fn user_mode_syscall_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use phoenix_capability::{Capability, ObjectId, ObjectKind, Rights};
    use phoenix_process::{
        MemoryPermissions, ProcessCapabilitySet, ProcessId, ProcessState, RegionKind, VirtualRegion,
    };
    use phoenix_process_manager::{ProcessManager, ProcessScheduleDecision};

    let free_before = frames.free_frames();
    let mut process_manager = ProcessManager::<1>::new();
    let process = process_manager
        .create_runnable(1)
        .expect("не удалось создать готовый пользовательский процесс");
    if process_manager.on_tick()
        != (ProcessScheduleDecision::Switch {
            from: None,
            to: process.id,
        })
    {
        panic!("планировщик не выбрал пользовательский процесс");
    }
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<{ process_space::PROCESS_REGION_CAPACITY }>::new(
            process.address_space,
            physical_memory_offset,
            frames,
        )
    }
    .expect("не удалось создать адресное пространство пользовательской самопроверки");

    let code_region = VirtualRegion::new(
        USER_MODE_TEST_CODE_ADDRESS,
        phoenix_process::PAGE_SIZE,
        MemoryPermissions::USER_READ_EXECUTE,
        RegionKind::Program,
    )
    .expect("не удалось описать пользовательский код");

    let stack_region = VirtualRegion::new(
        USER_MODE_TEST_STACK_ADDRESS,
        phoenix_process::PAGE_SIZE,
        MemoryPermissions::USER_READ_WRITE,
        RegionKind::Stack,
    )
    .expect("не удалось описать пользовательский стек");

    space
        .map_region(code_region, frames)
        .expect("не удалось отобразить пользовательский код");
    space
        .map_region(stack_region, frames)
        .expect("не удалось отобразить пользовательский стек");

    let image = arch::x86_64::syscall::user_mode_test_image();
    if image.is_empty() || image.len() > phoenix_process::PAGE_SIZE as usize {
        panic!("пользовательская самопроверка имеет недопустимый размер");
    }

    space
        .write_user_bytes(VirtAddr::new(USER_MODE_TEST_CODE_ADDRESS), image)
        .expect("не удалось загрузить пользовательскую самопроверку");
    let start_info_address = write_process_start_info(&mut space, USER_MODE_TEST_STACK_ADDRESS);

    let ipc_words_address = USER_MODE_TEST_STACK_ADDRESS;
    let send_words = [0x1122_3344_5566_7788_u64, 0x8877_6655_4433_2211_u64];
    for (index, word) in send_words.iter().enumerate() {
        space
            .write_user_bytes(
                VirtAddr::new(ipc_words_address + index as u64 * 8),
                &word.to_le_bytes(),
            )
            .expect("не удалось подготовить IPC send-буфер системного вызова");
    }

    let endpoint_id = phoenix_ipc::EndpointId(0x5359_5343_414c_4c49);
    let transfer_endpoint_id = phoenix_ipc::EndpointId(0x5452_414e_5346_4552);
    let mut endpoint_registry = arch::x86_64::syscall::KernelEndpointRegistry::new();
    endpoint_registry
        .insert(phoenix_ipc::Endpoint::new(endpoint_id))
        .expect("не удалось зарегистрировать endpoint системного вызова");
    let mut capabilities = ProcessCapabilitySet::<
        { arch::x86_64::syscall::PROCESS_CAPABILITY_CAPACITY },
    >::new(process.id);
    let mut receiver_capabilities = ProcessCapabilitySet::<
        { arch::x86_64::syscall::PROCESS_CAPABILITY_CAPACITY },
    >::new(ProcessId(45));
    endpoint_registry
        .insert(phoenix_ipc::Endpoint::new_owned(
            transfer_endpoint_id,
            receiver_capabilities.owner(),
        ))
        .expect("не удалось зарегистрировать endpoint получателя capability");
    let mut process_capability_registry =
        arch::x86_64::syscall::KernelProcessCapabilityRegistry::new();
    let endpoint_handle = capabilities
        .insert(Capability {
            object: ObjectId(endpoint_id.0),
            kind: ObjectKind::Endpoint,
            rights: Rights::READ.union(Rights::WRITE),
        })
        .expect("не удалось выдать endpoint-возможность пользовательскому процессу");
    let read_only_handle = capabilities
        .insert(Capability {
            object: ObjectId(endpoint_id.0),
            kind: ObjectKind::Endpoint,
            rights: Rights::READ,
        })
        .expect("не удалось выдать read-only endpoint-возможность");
    let transfer_endpoint_handle = capabilities
        .insert(Capability {
            object: ObjectId(transfer_endpoint_id.0),
            kind: ObjectKind::Endpoint,
            rights: Rights::WRITE,
        })
        .expect("не удалось выдать возможность отправки в endpoint получателя");
    let transferred_handle = capabilities
        .insert(Capability {
            object: ObjectId(0x4d45_4d4f_5259),
            kind: ObjectKind::Memory,
            rights: Rights::READ.union(Rights::TRANSFER),
        })
        .expect("не удалось создать передаваемую возможность");
    process_capability_registry
        .register(&mut capabilities)
        .expect("не удалось зарегистрировать таблицу возможностей отправителя");
    process_capability_registry
        .register(&mut receiver_capabilities)
        .expect("не удалось зарегистрировать таблицу возможностей получателя");
    let packed_endpoint = phoenix_syscall_abi::PackedCapabilityHandle::new(
        endpoint_handle.slot,
        endpoint_handle.generation,
    );
    let packed_read_only = phoenix_syscall_abi::PackedCapabilityHandle::new(
        read_only_handle.slot,
        read_only_handle.generation,
    );
    let packed_transfer_endpoint = phoenix_syscall_abi::PackedCapabilityHandle::new(
        transfer_endpoint_handle.slot,
        transfer_endpoint_handle.generation,
    );
    let packed_transferred = phoenix_syscall_abi::PackedCapabilityHandle::new(
        transferred_handle.slot,
        transferred_handle.generation,
    );

    let file_path = b"/syscall";
    let file_path_address = USER_MODE_TEST_STACK_ADDRESS + 0x180;
    let file_input = b"phoenix-file-io";
    let file_input_address = USER_MODE_TEST_STACK_ADDRESS + 0x400;
    let file_output_address = USER_MODE_TEST_STACK_ADDRESS + 0x440;
    space
        .write_user_bytes(VirtAddr::new(file_path_address), file_path)
        .expect("не удалось подготовить путь файловой syscall-проверки");
    space
        .write_user_bytes(VirtAddr::new(file_input_address), file_input)
        .expect("не удалось подготовить входной буфер файловой syscall-проверки");
    space
        .write_user_bytes(VirtAddr::new(file_output_address), &[0; 15])
        .expect("не удалось подготовить выходной буфер файловой syscall-проверки");
    let mut filesystem = arch::x86_64::syscall::KernelFileSystem::new();
    filesystem
        .create_file("/syscall")
        .expect("не удалось создать файл syscall-проверки");
    let root_node = filesystem
        .resolve("/")
        .expect("не удалось получить корень файловой syscall-проверки");
    let mut filesystems = arch::x86_64::syscall::KernelFileSystemRegistry::new();
    filesystems
        .register(arch::x86_64::syscall::ROOT_FILESYSTEM_ID, &mut filesystem)
        .expect("не удалось зарегистрировать корневую файловую систему");
    let mut mounts = arch::x86_64::syscall::KernelMountTable::new(phoenix_vfs::VfsNode::new(
        arch::x86_64::syscall::ROOT_FILESYSTEM_ID,
        root_node,
    ));
    let mut file_descriptors = arch::x86_64::syscall::KernelDescriptorTable::new();
    let file_context_guard = unsafe {
        arch::x86_64::syscall::install_current_file_context(
            &mut filesystems,
            &mut mounts,
            &mut file_descriptors,
        )
    }
    .expect("файловый контекст текущего процесса уже установлен");

    let context_guard = unsafe {
        arch::x86_64::syscall::install_current_process_context(
            &mut space,
            &mut capabilities,
            &mut endpoint_registry,
            &mut process_capability_registry,
        )
    }
    .expect("контекст текущего процесса уже установлен");
    let context_ok = arch::x86_64::syscall::ipc_endpoint_operations_self_test(
        phoenix_syscall_abi::IpcSendArguments {
            endpoint: packed_endpoint,
            words_address: ipc_words_address,
            word_count: send_words.len() as u64,
            transferred_capability: None,
            flags: 0,
        },
        phoenix_syscall_abi::IpcSendArguments {
            endpoint: packed_endpoint,
            words_address: USER_MODE_TEST_STACK_ADDRESS + phoenix_process::PAGE_SIZE,
            word_count: 1,
            transferred_capability: None,
            flags: 0,
        },
        phoenix_syscall_abi::IpcSendArguments {
            endpoint: packed_read_only,
            words_address: ipc_words_address,
            word_count: send_words.len() as u64,
            transferred_capability: None,
            flags: 0,
        },
        phoenix_syscall_abi::IpcReceiveArguments {
            endpoint: packed_endpoint,
            words_address: ipc_words_address,
            word_capacity: send_words.len() as u64,
            metadata_address: USER_MODE_TEST_STACK_ADDRESS + 0x100,
            flags: 0,
        },
        endpoint_id,
    );
    let capability_transfer_ok = arch::x86_64::syscall::ipc_capability_transfer_self_test(
        phoenix_syscall_abi::IpcSendArguments {
            endpoint: packed_transfer_endpoint,
            words_address: ipc_words_address,
            word_count: send_words.len() as u64,
            transferred_capability: Some(packed_transferred),
            flags: 0,
        },
    );
    let file_context_ok = arch::x86_64::syscall::file_context_operations_self_test(
        file_path_address,
        file_path.len() as u64,
        file_input_address,
        file_output_address,
        file_input.len() as u64,
    );
    drop(context_guard);
    drop(file_context_guard);

    let mut copied_back = [0_u8; 16];
    space
        .read_user_bytes(VirtAddr::new(ipc_words_address), &mut copied_back)
        .expect("не удалось проверить IPC copy-out из контекста системного вызова");
    let copied_receive_words = [
        u64::from_le_bytes(copied_back[..8].try_into().unwrap()),
        u64::from_le_bytes(copied_back[8..].try_into().unwrap()),
    ];
    let mut copied_metadata = [0_u8; 24];
    space
        .read_user_bytes(
            VirtAddr::new(USER_MODE_TEST_STACK_ADDRESS + 0x100),
            &mut copied_metadata,
        )
        .expect("не удалось прочитать IPC-метаданные из пользовательской памяти");
    let metadata_sender = u64::from_le_bytes(copied_metadata[..8].try_into().unwrap());
    let metadata_word_count = u64::from_le_bytes(copied_metadata[8..16].try_into().unwrap());
    let metadata_capability = u64::from_le_bytes(copied_metadata[16..].try_into().unwrap());
    if !context_ok
        || copied_receive_words != send_words
        || metadata_sender != capabilities.owner().0
        || metadata_word_count != send_words.len() as u64
        || metadata_capability != phoenix_syscall_abi::NO_TRANSFERRED_CAPABILITY
    {
        panic!("IPC syscall не сохранил payload или метаданные сообщения");
    }
    let transfer_message = endpoint_registry
        .get(transfer_endpoint_id)
        .expect("endpoint переноса capability исчез из реестра")
        .peek()
        .expect("ipc_send не поставил сообщение с capability в очередь");
    let received_handle = transfer_message
        .transferred_capability()
        .expect("сообщение потеряло переданную capability");
    let received_capability = receiver_capabilities
        .get(received_handle)
        .expect("получатель не получил переданную capability");
    if !capability_transfer_ok
        || capabilities.get(transferred_handle).is_ok()
        || transfer_message.sender != capabilities.owner()
        || transfer_message.words() != send_words
        || received_capability.object != ObjectId(0x4d45_4d4f_5259)
        || received_capability.kind != ObjectKind::Memory
        || !received_capability.rights.contains(Rights::TRANSFER)
    {
        panic!("атомарная передача capability через ipc_send нарушена");
    }
    let mut file_output = [0_u8; 15];
    space
        .read_user_bytes(VirtAddr::new(file_output_address), &mut file_output)
        .expect("не удалось прочитать результат файловой syscall-проверки");
    if !file_context_ok || !file_descriptors.is_empty() || file_output != *file_input {
        panic!("файловый syscall-контекст нарушил жизненный цикл дескриптора");
    }
    serial::emergency(format_args!(
        "[INFO] ipc syscall memory context self-test: OK\n"
    ));
    serial::emergency(format_args!(
        "[INFO] ipc capability endpoint self-test: OK\n"
    ));
    serial::emergency(format_args!(
        "[INFO] ipc endpoint syscall operations self-test: OK\n"
    ));
    serial::emergency(format_args!(
        "[INFO] ipc capability transfer self-test: OK\n"
    ));
    serial::emergency(format_args!(
        "[INFO] file syscall context operations self-test: OK\n"
    ));

    let stack_pointer = USER_MODE_TEST_STACK_ADDRESS + phoenix_process::PAGE_SIZE - 16;

    let exit_status = x86_64::instructions::interrupts::without_interrupts(|| {
        let file_context_guard = unsafe {
            arch::x86_64::syscall::install_current_file_context(
                &mut filesystems,
                &mut mounts,
                &mut file_descriptors,
            )
        }
        .expect("файловый контекст пользовательского процесса уже установлен");
        let context_guard = unsafe {
            arch::x86_64::syscall::install_current_process_context(
                &mut space,
                &mut capabilities,
                &mut endpoint_registry,
                &mut process_capability_registry,
            )
        }
        .expect("контекст пользовательского системного вызова уже установлен");
        let guard = unsafe { space.activate() };
        let result = arch::x86_64::syscall::run_user_process_with_start_info(
            USER_MODE_TEST_CODE_ADDRESS,
            stack_pointer,
            start_info_address,
        );
        drop(guard);
        drop(context_guard);
        drop(file_context_guard);
        result
    });

    let Ok(exit_status) = exit_status else {
        panic!("пользовательский цикл CPL3/SYSCALL/SYSRET завершился ошибкой");
    };
    if exit_status != arch::x86_64::syscall::USER_SELF_TEST_SUCCESS {
        let stage = arch::x86_64::syscall::user_self_test_failure_stage(exit_status)
            .unwrap_or("неизвестный этап");
        panic!(
            "пользовательский процесс вернул неожиданный статус {exit_status:#x}, этап: {stage}"
        );
    }
    process_manager
        .exit(process.id, exit_status)
        .expect("не удалось завершить и снять пользовательский процесс с планирования");
    let exited = process_manager
        .record(process.id)
        .expect("завершённый пользовательский процесс исчез из таблицы");
    if exited.state != ProcessState::Exited
        || exited.exit_status != Some(exit_status)
        || process_manager.current().is_some()
        || process_manager.scheduled_len() != 0
        || process_manager.on_tick() != ProcessScheduleDecision::Idle
    {
        panic!("завершённый процесс остался доступен планировщику");
    }

    space
        .unmap_region(code_region.start, code_region.length, frames)
        .expect("не удалось снять пользовательский код");
    space
        .unmap_region(stack_region.start, stack_region.length, frames)
        .expect("не удалось снять пользовательский стек");
    space
        .destroy(frames)
        .expect("не удалось уничтожить адресное пространство пользовательской самопроверки");

    let reaped = process_manager
        .reap(process.id)
        .expect("не удалось очистить завершённый пользовательский процесс");
    if reaped.exit_status != Some(exit_status) || process_manager.len() != 0 {
        panic!("очистка процесса потеряла статус завершения");
    }

    if frames.free_frames() != free_before {
        panic!("пользовательская самопроверка не вернула всю физическую память");
    }
}

fn system_service_lifecycle_self_test() {
    use phoenix_process_manager::ProcessScheduleDecision;
    use phoenix_service_manager::{
        RestartPolicy, ServiceId, ServiceManager, ServiceManifest, ServiceState,
    };

    let manifest = ServiceManifest {
        id: ServiceId(1),
        image_id: 0x5048_4f45_4e49_5849,
        quantum_ticks: 2,
        restart_policy: RestartPolicy::OnFailure,
    };
    let mut manager = ServiceManager::<1, 1>::new();
    manager
        .register(manifest)
        .expect("не удалось зарегистрировать начальную системную службу");
    let first_process = manager
        .start(manifest.id)
        .expect("не удалось запустить начальную системную службу");
    if !matches!(
        manager.on_tick(),
        ProcessScheduleDecision::Switch { to, .. } if to == first_process
    ) {
        panic!("процесс системной службы не попал в планировщик");
    }

    let failed = manager
        .complete(manifest.id, 1)
        .expect("не удалось обработать аварийное завершение системной службы");
    let restarted_process = failed
        .restarted_as
        .expect("аварийная системная служба не была перезапущена");
    if failed.exited_process != first_process || restarted_process == first_process {
        panic!("перезапуск системной службы не заменил завершённый процесс");
    }

    let completed = manager
        .complete(manifest.id, 0)
        .expect("не удалось обработать штатное завершение системной службы");
    let record = manager
        .record(manifest.id)
        .expect("запись системной службы исчезла из реестра");
    if completed.restarted_as.is_some()
        || record.state != ServiceState::Exited
        || record.process.is_some()
        || record.last_exit_status != Some(0)
        || record.restart_count != 1
        || manager.process_count() != 0
    {
        panic!("политика жизненного цикла системной службы нарушена");
    }
}

fn write_process_start_info(
    space: &mut process_space::ProcessAddressSpace<{ process_space::PROCESS_REGION_CAPACITY }>,
    stack_address: u64,
) -> u64 {
    use phoenix_syscall_abi::{ProcessStartInfo, ProcessStartString};

    const ARGUMENT_ZERO: &[u8] = b"phoenix-test";
    const ARGUMENT_ONE: &[u8] = b"--self-test";
    const ENVIRONMENT_ZERO: &[u8] = b"MODE=qemu";

    let info_address = stack_address + 0x200;
    let argument_vector = stack_address + 0x300;
    let environment_vector = stack_address + 0x340;
    let argument_zero_address = stack_address + 0x380;
    let argument_one_address = stack_address + 0x390;
    let environment_zero_address = stack_address + 0x3a0;

    let info = ProcessStartInfo::new(2, argument_vector, 1, environment_vector)
        .expect("не удалось описать аргументы запуска процесса");
    let arguments = [
        ProcessStartString::new(argument_zero_address, ARGUMENT_ZERO.len() as u64),
        ProcessStartString::new(argument_one_address, ARGUMENT_ONE.len() as u64),
    ];
    let environment = [ProcessStartString::new(
        environment_zero_address,
        ENVIRONMENT_ZERO.len() as u64,
    )];

    for (index, word) in info.words().iter().enumerate() {
        space
            .write_user_bytes(
                VirtAddr::new(info_address + index as u64 * 8),
                &word.to_le_bytes(),
            )
            .expect("не удалось записать блок запуска процесса");
    }
    for (index, entry) in arguments.iter().enumerate() {
        let address = argument_vector + index as u64 * 16;
        space
            .write_user_bytes(VirtAddr::new(address), &entry.address.to_le_bytes())
            .expect("не удалось записать адрес аргумента процесса");
        space
            .write_user_bytes(VirtAddr::new(address + 8), &entry.length.to_le_bytes())
            .expect("не удалось записать длину аргумента процесса");
    }
    for (index, entry) in environment.iter().enumerate() {
        let address = environment_vector + index as u64 * 16;
        space
            .write_user_bytes(VirtAddr::new(address), &entry.address.to_le_bytes())
            .expect("не удалось записать адрес окружения процесса");
        space
            .write_user_bytes(VirtAddr::new(address + 8), &entry.length.to_le_bytes())
            .expect("не удалось записать длину окружения процесса");
    }
    space
        .write_user_bytes(VirtAddr::new(argument_zero_address), ARGUMENT_ZERO)
        .expect("не удалось записать первый аргумент процесса");
    space
        .write_user_bytes(VirtAddr::new(argument_one_address), ARGUMENT_ONE)
        .expect("не удалось записать второй аргумент процесса");
    space
        .write_user_bytes(VirtAddr::new(environment_zero_address), ENVIRONMENT_ZERO)
        .expect("не удалось записать окружение процесса");

    info_address
}

fn elf_user_execution_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    use phoenix_process::{
        AddressSpaceId, MemoryPermissions, ProcessCapabilitySet, RegionKind, VirtualRegion,
    };
    use phoenix_service_manager::{
        RestartPolicy, ServiceId, ServiceManager, ServiceManifest, ServiceState,
    };

    const STACK_ADDRESS: u64 = 0x0000_0000_4500_0000;
    const SERVICE_ID: ServiceId = ServiceId(2);
    const SERVICE_IMAGE_ID: u64 = 0x5048_4f45_4e49_5853;

    if USERSPACE_SMOKE_ELF.is_empty() {
        panic!("собранный пользовательский ELF пуст");
    }

    let manifest = ServiceManifest {
        id: SERVICE_ID,
        image_id: SERVICE_IMAGE_ID,
        quantum_ticks: 1,
        restart_policy: RestartPolicy::Never,
    };
    let mut service_manager = ServiceManager::<1, 1>::new();
    service_manager
        .register(manifest)
        .expect("не удалось зарегистрировать ELF-службу");
    let launch = service_manager
        .launch(SERVICE_ID)
        .expect("не удалось создать процесс ELF-службы");
    if launch.image_id != SERVICE_IMAGE_ID {
        panic!("менеджер служб выбрал неверный ELF-образ");
    }

    let free_before = frames.free_frames();
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<{ process_space::PROCESS_REGION_CAPACITY }>::new(
            AddressSpaceId(47),
            physical_memory_offset,
            frames,
        )
    }
    .expect("не удалось создать адресное пространство для запуска ELF");

    let loaded = elf_user_loader::load_elf(USERSPACE_SMOKE_ELF, &mut space, frames)
        .expect("не удалось загрузить собранную пользовательскую программу");
    if loaded.segment_count == 0 {
        panic!("пользовательский ELF не содержит загружаемых сегментов");
    }

    let stack_region = VirtualRegion::new(
        STACK_ADDRESS,
        phoenix_process::PAGE_SIZE,
        MemoryPermissions::USER_READ_WRITE,
        RegionKind::Stack,
    )
    .expect("не удалось описать стек ELF-процесса");
    space
        .map_region(stack_region, frames)
        .expect("не удалось отобразить стек ELF-процесса");
    let start_info_address = write_process_start_info(&mut space, STACK_ADDRESS);

    let mut capabilities = ProcessCapabilitySet::<
        { arch::x86_64::syscall::PROCESS_CAPABILITY_CAPACITY },
    >::new(launch.process);
    let mut endpoint_registry = arch::x86_64::syscall::KernelEndpointRegistry::new();
    let mut process_capability_registry =
        arch::x86_64::syscall::KernelProcessCapabilityRegistry::new();

    let stack_pointer = STACK_ADDRESS + phoenix_process::PAGE_SIZE - 16;
    let passed = x86_64::instructions::interrupts::without_interrupts(|| {
        let context_guard = unsafe {
            arch::x86_64::syscall::install_current_process_context(
                &mut space,
                &mut capabilities,
                &mut endpoint_registry,
                &mut process_capability_registry,
            )
        }
        .expect("контекст ELF-процесса уже установлен");
        let address_space_guard = unsafe { space.activate() };
        let result = arch::x86_64::syscall::run_user_process_with_start_info(
            loaded.entry_point,
            stack_pointer,
            start_info_address,
        );
        drop(address_space_guard);
        drop(context_guard);
        result
    });

    let Ok(exit_status) = passed else {
        panic!("собранная пользовательская программа не завершила SYSCALL-цикл");
    };
    if exit_status != arch::x86_64::syscall::USER_SELF_TEST_SUCCESS {
        panic!("собранная пользовательская программа вернула неожиданный статус");
    }

    let completion = service_manager
        .complete(SERVICE_ID, exit_status)
        .expect("не удалось завершить ELF-службу");
    let record = service_manager
        .record(SERVICE_ID)
        .expect("ELF-служба исчезла из реестра");
    if completion.exited_process != launch.process
        || completion.restarted_as.is_some()
        || record.state != ServiceState::Exited
        || record.last_exit_status != Some(exit_status)
        || service_manager.process_count() != 0
    {
        panic!("жизненный цикл ELF-службы завершён несогласованно");
    }

    space
        .destroy(frames)
        .expect("не удалось уничтожить адресное пространство ELF-процесса");
    if frames.free_frames() != free_before {
        panic!("запуск ELF не вернул физические страницы распределителю");
    }
}

#[derive(Clone, Copy)]
enum InputTestProgram {
    Probe,
    Shell,
}

/// Действительный путь: USB xHCI → очередь ядра → CPL3 → два разных
/// пользовательских процесса. Все пять событий пришли от модели QEMU.
fn input_elf_execution_self_test(
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    let probe = run_input_test_program(InputTestProgram::Probe, physical_memory_offset, frames);
    assert_eq!(
        probe, 0x5553_4552_5f4f_4b21,
        "пользовательская программа ввода вернула ошибку {probe:#x}"
    );
    assert_eq!(
        input_service::with_events(|events| events.len()),
        1,
        "после проверки клавиатуры должен остаться один отчёт мыши"
    );
    let shell = run_input_test_program(InputTestProgram::Shell, physical_memory_offset, frames);
    assert_eq!(
        shell, 0,
        "оболочка не прочитала реальное событие мыши: {shell:#x}"
    );
    serial::emergency(format_args!("[INFO] input shell event: OK\n"));
}

/// Предоставляет строго одно право Device/READ, переданное через блок запуска
/// в аргументе теста либо в окружении штатной оболочки.
fn run_input_test_program(
    program: InputTestProgram,
    physical_memory_offset: VirtAddr,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) -> u64 {
    use phoenix_capability::{Capability, ObjectId, ObjectKind, Rights};
    use phoenix_process::{
        AddressSpaceId, MemoryPermissions, ProcessCapabilitySet, ProcessId, RegionKind,
        VirtualRegion,
    };
    use phoenix_syscall_abi::{PackedCapabilityHandle, ProcessStartInfo, ProcessStartString};

    const STACK_ADDRESS: u64 = 0x0000_0000_4800_0000;
    const INFO_ADDRESS: u64 = STACK_ADDRESS + 0x100;
    const VECTOR_ADDRESS: u64 = STACK_ADDRESS + 0x200;
    const ENV_VECTOR_ADDRESS: u64 = STACK_ADDRESS + 0x300;
    const DATA_ADDRESS: u64 = STACK_ADDRESS + 0x500;

    let (image, space_id, process_id) = match program {
        InputTestProgram::Probe => (USERSPACE_INPUT_PROBE_ELF, 49, 900),
        InputTestProgram::Shell => (USERSPACE_SHELL_ELF, 50, 901),
    };
    assert!(!image.is_empty(), "проверочный пользовательский ELF пуст");
    let free_before = frames.free_frames();
    let mut space = unsafe {
        process_space::ProcessAddressSpace::<{ process_space::PROCESS_REGION_CAPACITY }>::new(
            AddressSpaceId(space_id),
            physical_memory_offset,
            frames,
        )
    }
    .expect("не удалось создать адресное пространство программы ввода");

    let loaded = elf_user_loader::load_elf(image, &mut space, frames)
        .expect("не удалось загрузить пользовательский ELF");
    assert!(
        loaded.segment_count > 0,
        "загруженный ELF не содержит сегментов"
    );
    let stack_region = VirtualRegion::new(
        STACK_ADDRESS,
        phoenix_process::PAGE_SIZE,
        MemoryPermissions::USER_READ_WRITE,
        RegionKind::Stack,
    )
    .expect("некорректное описание пользовательского стека ввода");
    space
        .map_region(stack_region, frames)
        .expect("не удалось отобразить стек программы ввода");

    let mut capabilities = ProcessCapabilitySet::<
        { arch::x86_64::syscall::PROCESS_CAPABILITY_CAPACITY },
    >::new(ProcessId(process_id));
    let handle = capabilities
        .insert(Capability {
            object: ObjectId(input_service::INPUT_CAPABILITY_OBJECT),
            kind: ObjectKind::Device,
            rights: Rights::READ,
        })
        .expect("не удалось выдать право на системную очередь ввода");
    let token = PackedCapabilityHandle::new(handle.slot, handle.generation).raw();
    let hex = b"0123456789abcdef";
    let mut token_text = [0_u8; 16];
    for (index, byte) in token_text.iter_mut().enumerate() {
        *byte = hex[((token >> ((15 - index) * 4)) & 0x0f) as usize];
    }

    let mut environment_text = [0_u8; 34];
    environment_text[..18].copy_from_slice(b"PHOENIX_INPUT_CAP=");
    environment_text[18..].copy_from_slice(&token_text);
    let probe_arguments: [&[u8]; 1] = [&token_text];
    let shell_arguments: [&[u8]; 3] = [b"phxsh", b"-c", b"input"];
    let shell_environment: [&[u8]; 1] = [&environment_text];
    let (arguments, environment): (&[&[u8]], &[&[u8]]) = match program {
        InputTestProgram::Probe => (&probe_arguments, &[]),
        InputTestProgram::Shell => (&shell_arguments, &shell_environment),
    };
    let env_vector = if environment.is_empty() {
        0
    } else {
        ENV_VECTOR_ADDRESS
    };
    let info = ProcessStartInfo::new(
        arguments.len() as u64,
        VECTOR_ADDRESS,
        environment.len() as u64,
        env_vector,
    )
    .expect("некорректная схема запуска пользовательской программы ввода");
    for (index, word) in info.words().iter().enumerate() {
        space
            .write_user_bytes(
                VirtAddr::new(INFO_ADDRESS + index as u64 * 8),
                &word.to_le_bytes(),
            )
            .expect("не удалось записать ABI запуска программы ввода");
    }
    let mut data_address = DATA_ADDRESS;
    for (vector, entries) in [
        (VECTOR_ADDRESS, arguments),
        (ENV_VECTOR_ADDRESS, environment),
    ] {
        for (index, text) in entries.iter().enumerate() {
            let entry = ProcessStartString::new(data_address, text.len() as u64);
            let slot = vector + index as u64 * 16;
            space
                .write_user_bytes(VirtAddr::new(slot), &entry.address.to_le_bytes())
                .expect("не удалось записать адрес строкового параметра");
            space
                .write_user_bytes(VirtAddr::new(slot + 8), &entry.length.to_le_bytes())
                .expect("не удалось записать длину строкового параметра");
            space
                .write_user_bytes(VirtAddr::new(data_address), text)
                .expect("не удалось записать параметр процесса");
            data_address += text.len() as u64;
        }
    }

    let mut endpoint_registry = arch::x86_64::syscall::KernelEndpointRegistry::new();
    let mut capability_registry = arch::x86_64::syscall::KernelProcessCapabilityRegistry::new();
    let stack_pointer = STACK_ADDRESS + phoenix_process::PAGE_SIZE - 16;
    let result = x86_64::instructions::interrupts::without_interrupts(|| {
        let context_guard = unsafe {
            arch::x86_64::syscall::install_current_process_context(
                &mut space,
                &mut capabilities,
                &mut endpoint_registry,
                &mut capability_registry,
            )
        }
        .expect("контекст пользовательской программы ввода уже установлен");
        let guard = unsafe { space.activate() };
        let exit = arch::x86_64::syscall::run_user_process_with_start_info(
            loaded.entry_point,
            stack_pointer,
            INFO_ADDRESS,
        );
        drop(guard);
        drop(context_guard);
        exit
    });
    let exit = result.expect("программа ввода не завершила пользовательский цикл");
    space
        .destroy(frames)
        .expect("не удалось освободить адресное пространство программы ввода");
    assert_eq!(
        frames.free_frames(),
        free_before,
        "проверочная программа ввода не вернула физические страницы"
    );
    exit
}

fn virtual_memory_self_test(
    page_table: &mut ActivePageTable,
    frames: &mut SystemFrameAllocator<SYSTEM_MEMORY_RANGE_CAPACITY>,
) {
    let address = VirtAddr::new(VM_TEST_ADDRESS);
    let page = Page::<Size4KiB>::containing_address(address);

    if page_table.translate_addr(address).is_some() {
        panic!("виртуальный адрес самопроверки уже занят");
    }

    let frame = frames
        .allocate_4k()
        .expect("нет физической страницы для проверки виртуальной памяти");

    unsafe {
        page_table
            .map_4k(page, frame, PageTableFlags::WRITABLE, frames)
            .expect("не удалось отобразить тестовую виртуальную страницу");
    }

    let ptr = address.as_mut_ptr::<u64>();

    unsafe {
        ptr.write_volatile(VM_TEST_VALUE);
    }

    let value = unsafe { ptr.read_volatile() };
    if value != VM_TEST_VALUE {
        panic!("контрольное значение виртуальной памяти повреждено");
    }

    let translated = page_table
        .translate_addr(address)
        .expect("отображённый адрес не преобразуется в физический");

    if translated != frame.start_address() {
        panic!("виртуальный адрес преобразован в неверную физическую страницу");
    }

    let unmapped = page_table
        .unmap_4k(page)
        .expect("не удалось снять тестовое отображение");

    if unmapped != frame {
        panic!("при снятии отображения возвращена неверная физическая страница");
    }

    frames
        .release_4k(frame)
        .expect("не удалось вернуть тестовую физическую страницу");
}

fn heap_self_test() {
    let before = heap::stats();

    let boxed = Box::new(HEAP_TEST_VALUE);
    if *boxed != HEAP_TEST_VALUE {
        panic!("куча вернула повреждённое значение Box");
    }

    let mut values = Vec::with_capacity(128);
    for value in 0_u64..128 {
        values.push(value);
    }

    let expected_sum = (0_u64..128).sum::<u64>();
    if values.iter().copied().sum::<u64>() != expected_sum {
        panic!("куча повредила содержимое Vec");
    }

    let during = heap::stats();
    if during.used <= before.used {
        panic!("самопроверка кучи не зафиксировала выделение памяти");
    }

    drop(values);
    drop(boxed);

    let after = heap::stats();
    if after.used != before.used {
        panic!("куча не вернула память после освобождения тестовых объектов");
    }
}

fn render_boot_banner(boot_info: &mut BootInfo, out: &mut serial::Com1, route: &DisplayRoute) {
    route
        .firmware_access(FirmwarePurpose::Boot)
        .expect("буфер GOP недоступен для штатного вывода");
    let Some(framebuffer) = boot_info.framebuffer.as_mut() else {
        serial::line(out, "WARN", format_args!("framebuffer: unavailable"));
        return;
    };

    let Ok(info) = draw_boot_banner(framebuffer) else {
        serial::line(out, "WARN", format_args!("framebuffer banner unavailable"));
        return;
    };

    serial::line(
        out,
        "INFO",
        format_args!(
            "framebuffer: {}x{} {} B/px",
            info.width, info.height, info.bytes_per_pixel
        ),
    );
}

fn render_firmware_emergency(
    boot_info: &mut BootInfo,
    out: &mut serial::Com1,
    route: &DisplayRoute,
) {
    route
        .firmware_access(FirmwarePurpose::Emergency)
        .expect("аварийный вывод GOP не разрешён");

    let Some(framebuffer) = boot_info.framebuffer.as_mut() else {
        serial::line(
            out,
            "WARN",
            format_args!("graphics gop emergency: unavailable"),
        );
        return;
    };

    let info =
        draw_emergency_banner(framebuffer).expect("сохранённый буфер GOP имеет неверный формат");
    serial::line(
        out,
        "INFO",
        format_args!(
            "graphics emergency banner: OK width={} height={}",
            info.width, info.height
        ),
    );
}

#[alloc_error_handler]
fn allocation_error(layout: Layout) -> ! {
    serial::emergency(format_args!(
        "\n[OOM] не удалось выделить {} байт с выравниванием {}\n",
        layout.size(),
        layout.align()
    ));
    qemu::exit(ExitCode::Failure);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    serial::emergency(format_args!("\n[PANIC] {info}\n"));
    qemu::exit(ExitCode::Failure);
}
