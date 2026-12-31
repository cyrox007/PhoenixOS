//! Общие ресурсы современных VirtIO-устройств проверочного QEMU.
//! Вызов допустим только в изолированном виртуальном профиле DMA без IOMMU.

use phoenix_dma::DmaLayout;
use phoenix_dma::mapping::{DeviceMapping, DirectDmaAperture, PhysicalAddress, QemuDirectDma};
use phoenix_memory::SystemFrameAllocator;
use phoenix_pcie::{ConfigAccess, PcieFunction};
use phoenix_vm::dma_window::{ActiveDmaPageAccess, DmaCachePolicy};
use phoenix_vm::kernel_reservations::{KernelVirtualRanges, ManagedDmaHandle, ManagedDmaWindows};
use phoenix_vm::{ActivePageTable, PAGE_SIZE};
use x86_64::{
    PhysAddr, VirtAddr,
    structures::paging::{Page, PageTableFlags, PhysFrame, Size4KiB},
};

const MMIO_PAGES: u64 = 4;
const DEVICE_MAX_ADDRESS: u64 = 0x1_0000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VirtioMemoryError {
    InvalidMmio,
    MmioOccupied,
    MmioMapping,
    MmioUnmapping,
    DmaUnavailable,
    DmaMapping,
    DmaRelease,
    DeviceMapping,
}

pub(crate) struct PciRegisters {
    pub(crate) physical_memory_offset: VirtAddr,
}

impl ConfigAccess for PciRegisters {
    fn read_u32(&self, address: u64) -> u32 {
        let pointer = (self.physical_memory_offset + address).as_ptr::<u32>();
        unsafe { pointer.read_volatile() }
    }
}

impl PciRegisters {
    pub(crate) fn command(&self, function: PcieFunction) -> u16 {
        self.read_u32(function.config_address + 4) as u16
    }

    pub(crate) fn write_command(&self, function: PcieFunction, command: u16) {
        let address = self.physical_memory_offset + function.config_address + 4;
        unsafe { address.as_mut_ptr::<u16>().write_volatile(command) };
    }
}

pub(crate) struct MmioWindow {
    base: VirtAddr,
    pages: u64,
}

impl MmioWindow {
    pub(crate) fn map<const N: usize>(
        physical: u64,
        virtual_base: u64,
        table: &mut ActivePageTable,
        frames: &mut SystemFrameAllocator<N>,
    ) -> Result<Self, VirtioMemoryError> {
        let end = physical
            .checked_add(MMIO_PAGES * PAGE_SIZE - 1)
            .ok_or(VirtioMemoryError::InvalidMmio)?;
        if physical & (PAGE_SIZE - 1) != 0
            || PhysAddr::try_new(physical).is_err()
            || PhysAddr::try_new(end).is_err()
        {
            return Err(VirtioMemoryError::InvalidMmio);
        }
        let base = VirtAddr::new(virtual_base);
        for index in 0..MMIO_PAGES {
            if table.translate_addr(base + index * PAGE_SIZE).is_some() {
                return Err(VirtioMemoryError::MmioOccupied);
            }
        }
        let mut window = Self { base, pages: 0 };
        let flags = PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE
            | PageTableFlags::NO_CACHE
            | PageTableFlags::WRITE_THROUGH;
        for index in 0..MMIO_PAGES {
            let virtual_page = Page::<Size4KiB>::containing_address(base + index * PAGE_SIZE);
            let physical_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(
                physical + index * PAGE_SIZE,
            ));
            if unsafe { table.map_4k(virtual_page, physical_frame, flags, frames) }.is_err() {
                window.unmap(table)?;
                return Err(VirtioMemoryError::MmioMapping);
            }
            window.pages += 1;
        }
        Ok(window)
    }

    pub(crate) fn read_u8(&self, offset: u64) -> u8 {
        unsafe { (self.base + offset).as_ptr::<u8>().read_volatile() }
    }

    pub(crate) fn read_u16(&self, offset: u64) -> u16 {
        unsafe { (self.base + offset).as_ptr::<u16>().read_volatile() }
    }

    pub(crate) fn read_u32(&self, offset: u64) -> u32 {
        unsafe { (self.base + offset).as_ptr::<u32>().read_volatile() }
    }

    pub(crate) fn write_u8(&self, offset: u64, value: u8) {
        unsafe {
            (self.base + offset)
                .as_mut_ptr::<u8>()
                .write_volatile(value)
        };
    }

    pub(crate) fn write_u16(&self, offset: u64, value: u16) {
        unsafe {
            (self.base + offset)
                .as_mut_ptr::<u16>()
                .write_volatile(value)
        };
    }

    pub(crate) fn write_u32(&self, offset: u64, value: u32) {
        unsafe {
            (self.base + offset)
                .as_mut_ptr::<u32>()
                .write_volatile(value)
        };
    }

    pub(crate) fn write_u64(&self, offset: u64, value: u64) {
        self.write_u32(offset, value as u32);
        self.write_u32(offset + 4, (value >> 32) as u32);
    }

    pub(crate) fn unmap(&mut self, table: &mut ActivePageTable) -> Result<(), VirtioMemoryError> {
        while self.pages > 0 {
            let index = self.pages - 1;
            let page = Page::<Size4KiB>::containing_address(self.base + index * PAGE_SIZE);
            table
                .unmap_4k(page)
                .map_err(|_| VirtioMemoryError::MmioUnmapping)?;
            self.pages -= 1;
        }
        Ok(())
    }
}

pub(crate) struct DmaArena {
    first_frame: PhysFrame<Size4KiB>,
    pages: u64,
    virtual_start: VirtAddr,
    backend: QemuDirectDma<1>,
    mapping: DeviceMapping,
    ranges: KernelVirtualRanges<1>,
    windows: ManagedDmaWindows<1>,
    handle: ManagedDmaHandle,
}

impl DmaArena {
    pub(crate) fn allocate<const N: usize>(
        virtual_base: u64,
        pages: u64,
        table: &mut ActivePageTable,
        frames: &mut SystemFrameAllocator<N>,
    ) -> Result<Self, VirtioMemoryError> {
        let first_frame = frames
            .allocate_contiguous_below_4k(pages, 1, u32::MAX as u64)
            .ok_or(VirtioMemoryError::DmaUnavailable)?;
        let physical = first_frame.start_address().as_u64();
        let aperture = DirectDmaAperture::new(0, DEVICE_MAX_ADDRESS)
            .map_err(|_| VirtioMemoryError::DeviceMapping)?;
        let mut backend = unsafe { QemuDirectDma::<1>::new(aperture) };
        let layout = DmaLayout::new((pages * PAGE_SIZE) as usize, PAGE_SIZE as usize)
            .map_err(|_| VirtioMemoryError::DeviceMapping)?;
        let mut mapping =
            match DeviceMapping::establish(&mut backend, PhysicalAddress::new(physical), layout) {
                Ok(mapping) => mapping,
                Err(_) => {
                    frames
                        .release_contiguous_4k(first_frame, pages)
                        .map_err(|_| VirtioMemoryError::DmaRelease)?;
                    return Err(VirtioMemoryError::DeviceMapping);
                }
            };
        let mut ranges = KernelVirtualRanges::<1>::new(virtual_base, pages)
            .map_err(|_| VirtioMemoryError::DmaMapping)?;
        let mut windows = ManagedDmaWindows::<1>::new();
        let handle = match windows.reserve(&mut ranges, physical, pages) {
            Ok(handle) => handle,
            Err(_) => {
                mapping
                    .close(&mut backend)
                    .map_err(|_| VirtioMemoryError::DeviceMapping)?;
                frames
                    .release_contiguous_4k(first_frame, pages)
                    .map_err(|_| VirtioMemoryError::DmaRelease)?;
                return Err(VirtioMemoryError::DmaMapping);
            }
        };
        let virtual_start = VirtAddr::new(
            windows
                .virtual_start(&ranges, handle)
                .map_err(|_| VirtioMemoryError::DmaMapping)?,
        );
        let result = {
            let mut access = unsafe {
                ActiveDmaPageAccess::with_cache_policy(table, frames, DmaCachePolicy::WriteBack)
            };
            windows.map_all(handle, &mut access)
        };
        if result.is_err() {
            let mut access = unsafe {
                ActiveDmaPageAccess::with_cache_policy(table, frames, DmaCachePolicy::WriteBack)
            };
            windows
                .unmap_all(handle, &mut access)
                .map_err(|_| VirtioMemoryError::DmaMapping)?;
            windows
                .release(&mut ranges, handle)
                .map_err(|_| VirtioMemoryError::DmaRelease)?;
            mapping
                .close(&mut backend)
                .map_err(|_| VirtioMemoryError::DeviceMapping)?;
            frames
                .release_contiguous_4k(first_frame, pages)
                .map_err(|_| VirtioMemoryError::DmaRelease)?;
            return Err(VirtioMemoryError::DmaMapping);
        }
        let arena = Self {
            first_frame,
            pages,
            virtual_start,
            backend,
            mapping,
            ranges,
            windows,
            handle,
        };
        for index in 0..pages * PAGE_SIZE / 4 {
            arena.write_u32(index as usize * 4, 0);
        }
        Ok(arena)
    }

    pub(crate) fn device_address(&self, offset: usize) -> u64 {
        self.mapping.device_address().value() + offset as u64
    }

    fn ptr<T>(&self, offset: usize) -> *mut T {
        (self.virtual_start + offset as u64).as_mut_ptr::<T>()
    }

    pub(crate) fn write_u8(&self, offset: usize, value: u8) {
        unsafe { self.ptr::<u8>(offset).write_volatile(value) }
    }

    pub(crate) fn read_u8(&self, offset: usize) -> u8 {
        unsafe { self.ptr::<u8>(offset).read_volatile() }
    }

    pub(crate) fn write_u16(&self, offset: usize, value: u16) {
        unsafe { self.ptr::<u16>(offset).write_volatile(value.to_le()) }
    }

    pub(crate) fn read_u16(&self, offset: usize) -> u16 {
        u16::from_le(unsafe { self.ptr::<u16>(offset).read_volatile() })
    }

    pub(crate) fn write_u32(&self, offset: usize, value: u32) {
        unsafe { self.ptr::<u32>(offset).write_volatile(value.to_le()) }
    }

    pub(crate) fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le(unsafe { self.ptr::<u32>(offset).read_volatile() })
    }

    pub(crate) fn write_u64(&self, offset: usize, value: u64) {
        self.write_u32(offset, value as u32);
        self.write_u32(offset + 4, (value >> 32) as u32);
    }

    pub(crate) fn release<const N: usize>(
        &mut self,
        table: &mut ActivePageTable,
        frames: &mut SystemFrameAllocator<N>,
    ) -> Result<(), VirtioMemoryError> {
        {
            let mut access = unsafe {
                ActiveDmaPageAccess::with_cache_policy(table, frames, DmaCachePolicy::WriteBack)
            };
            self.windows
                .unmap_all(self.handle, &mut access)
                .map_err(|_| VirtioMemoryError::DmaMapping)?;
        }
        self.windows
            .release(&mut self.ranges, self.handle)
            .map_err(|_| VirtioMemoryError::DmaRelease)?;
        self.mapping
            .close(&mut self.backend)
            .map_err(|_| VirtioMemoryError::DeviceMapping)?;
        frames
            .release_contiguous_4k(self.first_frame, self.pages)
            .map_err(|_| VirtioMemoryError::DmaRelease)
    }
}
