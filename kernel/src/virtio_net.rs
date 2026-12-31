//! QEMU-only modern VirtIO-net; two split queues, one owned descriptor each.
//! No offloads, mergeable buffers, interrupts, protocol stack or physical NIC.

use crate::virtio_memory::{DmaArena, MmioWindow, PciRegisters, VirtioMemoryError};
use core::sync::atomic::{Ordering, fence};
use phoenix_driver_registry::{
    ContextRegisteredDriver, DriverDescriptor, DriverLaunch, DriverRegistry, DriverRegistryError,
    DriverStartError, DriverVersion, PcieMatchRule,
};
use phoenix_memory::SystemFrameAllocator;
use phoenix_network::virtio_net::{
    BUFFER_LEN, HEADER_LEN, MAX_FRAME_LEN, QUEUE_DEPTH, SingleDescriptor, received_frame_len,
};
use phoenix_network::{LinkState, MacAddress, NetworkDevice, NetworkDeviceInfo, NetworkError};
use phoenix_pcie::{
    PcieFunction,
    graphics::VIRTIO_VENDOR_ID,
    virtio_pci::{self, VIRTIO_NET_DEVICE_ID, VirtioPciError, VirtioPciLayout},
};
use phoenix_vm::ActivePageTable;
use x86_64::VirtAddr;

const MMIO_BASE: u64 = 0xffff_b000_0000_0000;
const DMA_BASE: u64 = 0xffff_b100_0000_0000;
const DMA_PAGES: u64 = 8;
const PAGE: usize = 4096;
const RX_RING: usize = 0;
const TX_RING: usize = 3 * PAGE;
const RX_BUFFER: usize = 6 * PAGE;
const TX_BUFFER: usize = 7 * PAGE;
const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_NEEDS_RESET: u8 = 64;
const STATUS_FAILED: u8 = 128;
const STATUS_READY: u8 = STATUS_ACK | STATUS_DRIVER | STATUS_DRIVER_OK | STATUS_FEATURES_OK;
const FEATURE_MAC: u32 = 1 << 5;
const POLL_LIMIT: usize = 5_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetRuntimeError {
    UnsafeDevice,
    Pci(VirtioPciError),
    Memory(VirtioMemoryError),
    Registry(DriverRegistryError),
    MissingDriver,
    Feature,
    Queue,
    Status,
    Mac,
    Reset,
    Release,
}
impl From<VirtioPciError> for NetRuntimeError {
    fn from(error: VirtioPciError) -> Self {
        Self::Pci(error)
    }
}
impl From<VirtioMemoryError> for NetRuntimeError {
    fn from(error: VirtioMemoryError) -> Self {
        Self::Memory(error)
    }
}

struct Queue {
    index: u16,
    ring: usize,
    notify: u64,
    state: SingleDescriptor,
}
impl Queue {
    fn configure(
        registers: &MmioWindow,
        layout: VirtioPciLayout,
        arena: &DmaArena,
        index: u16,
        ring: usize,
    ) -> Result<Self, NetRuntimeError> {
        let c = u64::from(layout.common.offset);
        registers.write_u16(c + 0x16, index);
        if registers.read_u16(c + 0x18) < QUEUE_DEPTH || registers.read_u16(c + 0x1c) != 0 {
            return Err(NetRuntimeError::Queue);
        }
        registers.write_u16(c + 0x18, QUEUE_DEPTH);
        registers.write_u16(c + 0x1a, u16::MAX); // no MSI-X vector
        let notify = layout.notify_address(registers.read_u16(c + 0x1e))?;
        registers.write_u64(c + 0x20, arena.device_address(ring));
        registers.write_u64(c + 0x28, arena.device_address(ring + PAGE));
        registers.write_u64(c + 0x30, arena.device_address(ring + 2 * PAGE));
        arena.write_u16(ring + PAGE, 1); // VIRTQ_AVAIL_F_NO_INTERRUPT
        fence(Ordering::SeqCst);
        registers.write_u16(c + 0x1c, 1);
        if registers.read_u16(c + 0x1c) != 1 {
            return Err(NetRuntimeError::Queue);
        }
        Ok(Self {
            index,
            ring,
            notify,
            state: SingleDescriptor::default(),
        })
    }

    fn submit(
        &mut self,
        registers: &MmioWindow,
        arena: &DmaArena,
        buffer: usize,
        len: usize,
        device_writes: bool,
    ) -> Result<(), NetworkError> {
        let (slot, index) = self.state.submit()?;
        arena.write_u64(self.ring, arena.device_address(buffer));
        arena.write_u32(self.ring + 8, len as u32);
        arena.write_u16(self.ring + 12, if device_writes { 2 } else { 0 });
        arena.write_u16(self.ring + 14, 0);
        arena.write_u16(self.ring + PAGE + 4 + slot * 2, 0);
        fence(Ordering::SeqCst);
        arena.write_u16(self.ring + PAGE + 2, index);
        fence(Ordering::SeqCst);
        registers.write_u16(self.notify, self.index);
        Ok(())
    }

    fn peek(&self, arena: &DmaArena) -> Result<Option<(u16, u32)>, NetworkError> {
        let index = arena.read_u16(self.ring + 2 * PAGE + 2);
        fence(Ordering::Acquire);
        let Some(slot) = self.state.completion_slot(index)? else {
            return Ok(None);
        };
        let offset = self.ring + 2 * PAGE + 4 + slot * 8;
        if arena.read_u32(offset) != 0 {
            return Err(NetworkError::InvalidDeviceFrame);
        }
        Ok(Some((index, arena.read_u32(offset + 4))))
    }
}

pub struct ActiveNet {
    registers: MmioWindow,
    arena: Option<DmaArena>,
    rx: Queue,
    tx: Queue,
    layout: VirtioPciLayout,
    info: NetworkDeviceInfo,
    function: PcieFunction,
    physical_memory_offset: VirtAddr,
    original_command: u16,
    faulted: bool,
}

impl ActiveNet {
    fn health(&mut self) -> Result<(), NetworkError> {
        if self.faulted || self.arena.is_none() {
            return Err(NetworkError::DeviceFailure);
        }
        let status = self
            .registers
            .read_u8(u64::from(self.layout.common.offset) + 0x14);
        if status & STATUS_READY != STATUS_READY
            || status & (STATUS_FAILED | STATUS_NEEDS_RESET) != 0
        {
            self.faulted = true;
            return Err(NetworkError::DeviceFailure);
        }
        Ok(())
    }

    pub fn tx_complete(&mut self) -> Result<bool, NetworkError> {
        self.health()?;
        let arena = self.arena.as_ref().ok_or(NetworkError::DeviceFailure)?;
        let result = match self.tx.peek(arena) {
            Ok(Some((index, 0))) => self.tx.state.complete(index, 0),
            Ok(Some(_)) => Err(NetworkError::InvalidDeviceFrame),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if result.is_err() {
            self.faulted = true;
        }
        result.map(|_| !self.tx.state.pending())
    }

    pub fn shutdown<const N: usize>(
        &mut self,
        table: &mut ActivePageTable,
        frames: &mut SystemFrameAllocator<N>,
    ) -> Result<u64, NetRuntimeError> {
        if self.arena.is_none() {
            return Err(NetRuntimeError::Status);
        }
        self.faulted = true;
        // If reset is not observed, DMA pages remain owned and inaccessible for reuse.
        reset(&self.registers, self.layout)?;
        let pci = PciRegisters {
            physical_memory_offset: self.physical_memory_offset,
        };
        pci.write_command(self.function, self.original_command & !4);
        if pci.command(self.function) & 4 != 0 {
            return Err(NetRuntimeError::Reset);
        }
        let before = frames.free_frames();
        self.arena
            .as_mut()
            .ok_or(NetRuntimeError::Status)?
            .release(table, frames)?;
        self.arena = None;
        if frames.free_frames() != before + DMA_PAGES {
            return Err(NetRuntimeError::Release);
        }
        self.registers.unmap(table)?;
        pci.write_command(self.function, self.original_command & !4);
        Ok(DMA_PAGES)
    }
}

impl NetworkDevice for ActiveNet {
    fn info(&self) -> NetworkDeviceInfo {
        self.info
    }
    fn link_state(&self) -> LinkState {
        LinkState::Unknown
    }
    fn transmit(&mut self, frame: &[u8]) -> Result<(), NetworkError> {
        self.info.validate_frame_length(frame.len())?;
        if !self.tx_complete()? {
            return Err(NetworkError::WouldBlock);
        }
        let arena = self.arena.as_ref().ok_or(NetworkError::DeviceFailure)?;
        for index in 0..HEADER_LEN {
            arena.write_u8(TX_BUFFER + index, 0);
        }
        for (index, byte) in frame.iter().enumerate() {
            arena.write_u8(TX_BUFFER + HEADER_LEN + index, *byte);
        }
        self.tx.submit(
            &self.registers,
            arena,
            TX_BUFFER,
            HEADER_LEN + frame.len(),
            false,
        )
    }
    fn poll_receive(&mut self, destination: &mut [u8]) -> Result<Option<usize>, NetworkError> {
        self.health()?;
        let arena = self.arena.as_ref().ok_or(NetworkError::DeviceFailure)?;
        let candidate = (|| {
            let Some((index, used_len)) = self.rx.peek(arena)? else {
                return Ok(None);
            };
            let mut header = [0; HEADER_LEN];
            for (i, byte) in header.iter_mut().enumerate() {
                *byte = arena.read_u8(RX_BUFFER + i);
            }
            let length = received_frame_len(&header, used_len)?;
            if destination.len() < length {
                return Err(NetworkError::BufferTooSmall { required: length });
            }
            for (i, byte) in destination[..length].iter_mut().enumerate() {
                *byte = arena.read_u8(RX_BUFFER + HEADER_LEN + i);
            }
            self.rx.state.complete(index, 0)?;
            self.rx
                .submit(&self.registers, arena, RX_BUFFER, BUFFER_LEN, true)?;
            Ok(Some(length))
        })();
        if matches!(
            candidate,
            Err(NetworkError::InvalidDeviceFrame | NetworkError::DeviceFailure)
        ) {
            self.faulted = true;
        }
        candidate
    }
}

fn reset(registers: &MmioWindow, layout: VirtioPciLayout) -> Result<(), NetRuntimeError> {
    let c = u64::from(layout.common.offset);
    registers.write_u8(c + 0x14, 0);
    for _ in 0..POLL_LIMIT {
        if registers.read_u8(c + 0x14) == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(NetRuntimeError::Reset)
}

fn initialize(
    registers: &MmioWindow,
    layout: VirtioPciLayout,
    arena: &DmaArena,
    pci: &PciRegisters,
    function: PcieFunction,
    original_command: u16,
) -> Result<(NetworkDeviceInfo, Queue, Queue), NetRuntimeError> {
    let c = u64::from(layout.common.offset);
    registers.write_u8(c + 0x14, STATUS_ACK | STATUS_DRIVER);
    registers.write_u32(c, 0);
    if registers.read_u32(c + 4) & FEATURE_MAC == 0 {
        return Err(NetRuntimeError::Feature);
    }
    registers.write_u32(c, 1);
    if registers.read_u32(c + 4) & 1 == 0 {
        return Err(NetRuntimeError::Feature);
    } // VERSION_1
    registers.write_u32(c + 8, 0);
    registers.write_u32(c + 12, FEATURE_MAC);
    registers.write_u32(c + 8, 1);
    registers.write_u32(c + 12, 1);
    registers.write_u8(c + 0x14, STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK);
    let status = registers.read_u8(c + 0x14);
    if status & STATUS_FEATURES_OK == 0 || status & (STATUS_FAILED | STATUS_NEEDS_RESET) != 0 {
        return Err(NetRuntimeError::Feature);
    }
    if registers.read_u16(c + 0x12) < 2 {
        return Err(NetRuntimeError::Queue);
    }
    let mut address = [0; 6];
    let mut stable = false;
    for _ in 0..16 {
        let generation = registers.read_u8(c + 0x15);
        for (i, byte) in address.iter_mut().enumerate() {
            *byte = registers.read_u8(u64::from(layout.device.offset) + i as u64);
        }
        if generation == registers.read_u8(c + 0x15) {
            stable = true;
            break;
        }
    }
    if !stable {
        return Err(NetRuntimeError::Mac);
    }
    let info = NetworkDeviceInfo::new(
        MacAddress::new(address).map_err(|_| NetRuntimeError::Mac)?,
        MAX_FRAME_LEN,
    )
    .map_err(|_| NetRuntimeError::Mac)?;
    let mut rx = Queue::configure(registers, layout, arena, 0, RX_RING)?;
    let tx = Queue::configure(registers, layout, arena, 1, TX_RING)?;
    pci.write_command(function, original_command | 6 | (1 << 10)); // MMIO+bus master; INTx disabled
    if pci.command(function) & (6 | (1 << 10)) != (6 | (1 << 10)) {
        return Err(NetRuntimeError::UnsafeDevice);
    }
    registers.write_u8(c + 0x14, STATUS_READY);
    let status = registers.read_u8(c + 0x14);
    if status & STATUS_READY != STATUS_READY || status & (STATUS_FAILED | STATUS_NEEDS_RESET) != 0 {
        return Err(NetRuntimeError::Status);
    }
    rx.submit(registers, arena, RX_BUFFER, BUFFER_LEN, true)
        .map_err(|_| NetRuntimeError::Queue)?;
    Ok((info, rx, tx))
}

fn run<const N: usize>(
    function: PcieFunction,
    table: &mut ActivePageTable,
    frames: &mut SystemFrameAllocator<N>,
    physical_memory_offset: VirtAddr,
) -> Result<ActiveNet, NetRuntimeError> {
    // The existing QEMU gate precedes any register or DMA operation.
    if !crate::arch::x86_64::smp_probe::is_qemu() || !virtio_pci::is_modern_net(function) {
        return Err(NetRuntimeError::UnsafeDevice);
    }
    let pci = PciRegisters {
        physical_memory_offset,
    };
    let layout = virtio_pci::discover_net(&pci, function)?;
    let original_command = pci.command(function);
    pci.write_command(function, (original_command | 2 | (1 << 10)) & !4);
    if pci.command(function) & (2 | 4) != 2 {
        pci.write_command(function, original_command & !4);
        return Err(NetRuntimeError::UnsafeDevice);
    }
    let mut registers = match MmioWindow::map(layout.mmio_base, MMIO_BASE, table, frames) {
        Ok(value) => value,
        Err(error) => {
            pci.write_command(function, original_command & !4);
            return Err(error.into());
        }
    };
    if let Err(error) = reset(&registers, layout) {
        registers.unmap(table)?;
        return Err(error);
    }
    let mut arena = match DmaArena::allocate(DMA_BASE, DMA_PAGES, table, frames) {
        Ok(value) => value,
        Err(error) => {
            registers.unmap(table)?;
            pci.write_command(function, original_command & !4);
            return Err(error.into());
        }
    };
    match initialize(&registers, layout, &arena, &pci, function, original_command) {
        Ok((info, rx, tx)) => Ok(ActiveNet {
            registers,
            arena: Some(arena),
            rx,
            tx,
            layout,
            info,
            function,
            physical_memory_offset,
            original_command,
            faulted: false,
        }),
        Err(error) => {
            reset(&registers, layout)?;
            pci.write_command(function, original_command & !4);
            if pci.command(function) & 4 != 0 {
                return Err(NetRuntimeError::Reset);
            }
            arena.release(table, frames)?;
            registers.unmap(table)?;
            pci.write_command(function, original_command & !4);
            Err(error)
        }
    }
}

struct Context<'a, const N: usize> {
    table: &'a mut ActivePageTable,
    frames: &'a mut SystemFrameAllocator<N>,
    physical_memory_offset: VirtAddr,
    active: Option<ActiveNet>,
    failure: Option<NetRuntimeError>,
}
fn start_registered<const N: usize>(
    function: PcieFunction,
    context: &mut Context<'_, N>,
) -> Result<(), DriverStartError> {
    match run(
        function,
        context.table,
        context.frames,
        context.physical_memory_offset,
    ) {
        Ok(active) => {
            context.active = Some(active);
            Ok(())
        }
        Err(error) => {
            context.failure = Some(error);
            Err(DriverStartError::InitializationFailed)
        }
    }
}

pub fn start<const N: usize>(
    function: PcieFunction,
    table: &mut ActivePageTable,
    frames: &mut SystemFrameAllocator<N>,
    physical_memory_offset: VirtAddr,
) -> Result<(DriverLaunch, ActiveNet), NetRuntimeError> {
    let mut registry = DriverRegistry::<1, ContextRegisteredDriver<Context<'_, N>>>::new();
    registry
        .register(ContextRegisteredDriver {
            descriptor: DriverDescriptor::new(
                "virtio-net-qemu",
                DriverVersion::new(0, 4, 0),
                100,
                PcieMatchRule {
                    vendor_id: Some(VIRTIO_VENDOR_ID),
                    device_id: Some(VIRTIO_NET_DEVICE_ID),
                    class_code: Some(0x02),
                    subclass: Some(0),
                    ..PcieMatchRule::any()
                },
            ),
            start: start_registered::<N>,
        })
        .map_err(NetRuntimeError::Registry)?;
    let mut context = Context {
        table,
        frames,
        physical_memory_offset,
        active: None,
        failure: None,
    };
    let launch = registry.start_best_with_context(function, &mut context);
    if let Some(error) = context.failure {
        return Err(error);
    }
    Ok((
        launch.map_err(NetRuntimeError::Registry)?,
        context.active.ok_or(NetRuntimeError::MissingDriver)?,
    ))
}
