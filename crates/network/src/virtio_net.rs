//! Проверяемая граница современного VirtIO-net без offload и mergeable RX.
//! Только программный формат, без MMIO, DMA и аппаратных предположений.

use crate::{ETHERNET_HEADER_LEN, NetworkError};

pub const HEADER_LEN: usize = 12;
pub const MAX_FRAME_LEN: usize = 1514;
pub const BUFFER_LEN: usize = HEADER_LEN + MAX_FRAME_LEN;
pub const QUEUE_DEPTH: u16 = 8;

/// Одновременно используется только дескриптор 0. Повторное использование
/// разрешается только после следующей подтверждённой записи used ring.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SingleDescriptor {
    submitted: u16,
    completed: u16,
}

impl SingleDescriptor {
    pub const fn pending(self) -> bool {
        self.submitted != self.completed
    }

    pub fn submit(&mut self) -> Result<(usize, u16), NetworkError> {
        if self.pending() {
            return Err(NetworkError::WouldBlock);
        }
        let slot = usize::from(self.submitted % QUEUE_DEPTH);
        self.submitted = self.submitted.wrapping_add(1);
        Ok((slot, self.submitted))
    }

    pub fn completion_slot(self, used_index: u16) -> Result<Option<usize>, NetworkError> {
        if used_index == self.completed {
            return Ok(None);
        }
        if !self.pending() || used_index != self.completed.wrapping_add(1) {
            return Err(NetworkError::InvalidDeviceFrame);
        }
        Ok(Some(usize::from(self.completed % QUEUE_DEPTH)))
    }

    pub fn complete(&mut self, used_index: u16, id: u32) -> Result<(), NetworkError> {
        if id != 0 || self.completion_slot(used_index)?.is_none() {
            return Err(NetworkError::InvalidDeviceFrame);
        }
        self.completed = used_index;
        Ok(())
    }
}

/// Все поля offload должны быть нулевыми: такие features не согласованы.
/// num_buffers современного заголовка допускается 0/1 без mergeable RX.
pub fn received_frame_len(header: &[u8; HEADER_LEN], used_len: u32) -> Result<usize, NetworkError> {
    let size = used_len as usize;
    if !(HEADER_LEN + ETHERNET_HEADER_LEN..=BUFFER_LEN).contains(&size)
        || header[..10].iter().any(|byte| *byte != 0)
        || u16::from_le_bytes([header[10], header[11]]) > 1
    {
        return Err(NetworkError::InvalidDeviceFrame);
    }
    Ok(size - HEADER_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_stays_owned_until_exact_completion_and_wraps() {
        let mut state = SingleDescriptor::default();
        for i in 0..=u16::MAX as u32 + 3 {
            let (slot, index) = state.submit().unwrap();
            assert_eq!(slot, (i % u32::from(QUEUE_DEPTH)) as usize);
            assert_eq!(state.submit(), Err(NetworkError::WouldBlock));
            assert_eq!(state.completion_slot(index.wrapping_sub(1)), Ok(None));
            assert_eq!(state.completion_slot(index), Ok(Some(slot)));
            assert_eq!(
                state.complete(index, 1),
                Err(NetworkError::InvalidDeviceFrame)
            );
            assert!(state.pending());
            state.complete(index, 0).unwrap();
            assert!(!state.pending());
        }
    }

    #[test]
    fn unexpected_used_index_cannot_release_descriptor() {
        let mut state = SingleDescriptor::default();
        assert_eq!(
            state.completion_slot(1),
            Err(NetworkError::InvalidDeviceFrame)
        );
        state.submit().unwrap();
        assert_eq!(
            state.completion_slot(2),
            Err(NetworkError::InvalidDeviceFrame)
        );
        assert!(state.pending());
    }

    #[test]
    fn frame_bounds_and_unnegotiated_offloads_are_rejected() {
        let mut header = [0; HEADER_LEN];
        assert_eq!(received_frame_len(&header, 12 + 64), Ok(64));
        assert_eq!(
            received_frame_len(&header, BUFFER_LEN as u32),
            Ok(MAX_FRAME_LEN)
        );
        assert_eq!(
            received_frame_len(&header, 25),
            Err(NetworkError::InvalidDeviceFrame)
        );
        assert_eq!(
            received_frame_len(&header, BUFFER_LEN as u32 + 1),
            Err(NetworkError::InvalidDeviceFrame)
        );
        header[0] = 1;
        assert_eq!(
            received_frame_len(&header, 76),
            Err(NetworkError::InvalidDeviceFrame)
        );
        header[0] = 0;
        header[10] = 2;
        assert_eq!(
            received_frame_len(&header, 76),
            Err(NetworkError::InvalidDeviceFrame)
        );
    }
}
