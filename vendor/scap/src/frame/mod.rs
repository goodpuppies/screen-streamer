mod audio;
#[cfg(target_os = "linux")]
mod dmabuf;
mod video;

pub use audio::*;
#[cfg(target_os = "linux")]
pub use dmabuf::*;
pub use video::*;

pub enum Frame {
    Audio(AudioFrame),
    Video(VideoFrame),
    /// Linux, with `Options::dmabuf`: the compositor's buffer, never mapped.
    #[cfg(target_os = "linux")]
    DmaBuf(DmaBufFrame),
}
