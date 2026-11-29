//! A captured frame that stays in GPU memory: the compositor's DMA-BUF, lent to the consumer.
//!
//! The PipeWire buffer behind it is held (not requeued) for as long as the frame lives, so the
//! compositor cannot render into it while the consumer reads it. Dropping the frame gives the
//! buffer back. A consumer that hands the descriptors to another process keeps the frame until
//! that process has finished its GPU reads.
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::time::SystemTime;

/// One memory plane: its own descriptor (a dup the frame owns), offset and row pitch in bytes.
pub struct DmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

pub struct DmaBufFrame {
    pub display_time: SystemTime,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc: `AR24` (ARGB8888, BGRA in memory) or `XR24` (XRGB8888).
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: Vec<DmaBufPlane>,
    pub(crate) release: Option<DmaBufRelease>,
}

/// Tells the PipeWire thread which buffer to requeue.
pub(crate) struct DmaBufRelease {
    pub(crate) sink: Arc<UnixDatagram>,
    pub(crate) buffer: usize,
}

impl Drop for DmaBufFrame {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.sink.send(&release.buffer.to_ne_bytes());
        }
    }
}

pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
