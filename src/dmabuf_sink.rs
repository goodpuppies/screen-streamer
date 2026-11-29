//! Lend captured DMA-BUFs to a local consumer (PetPlay's VR desktop overlay) without copying.
//!
//! The consumer listens on an AF_UNIX SOCK_SEQPACKET path; this side connects. Each frame is one
//! 64-byte little-endian descriptor with the plane's DMA-BUF attached through SCM_RIGHTS:
//!
//! | Offset | Type | Value |
//! | --- | --- | --- |
//! | 0 | u32 | Magic `0x31445050` ("PPD1") |
//! | 4 | u32 | Version 1 |
//! | 8 | u64 | Sequence, increasing from 1 |
//! | 16 | u64 | Monotonic capture timestamp, nanoseconds |
//! | 24 | u32 | Width |
//! | 28 | u32 | Height |
//! | 32 | u32 | DRM fourcc: ARGB8888 or XRGB8888 (BGRA/BGRx in memory) |
//! | 36 | u32 | Plane count, 1 |
//! | 40 | u64 | DRM modifier, linear (0) |
//! | 48 | u32 | Plane offset in bytes |
//! | 52 | u32 | Plane pitch in bytes |
//! | 56 | u64 | Reserved, zero |
//!
//! The buffer is the compositor's: rows top-down, and it stays untouched until the consumer
//! returns it with a 16-byte acknowledgement (magic u32, zero u32, sequence u64) once its GPU
//! reads are complete (not merely submitted). Writes are implicitly synchronized: the
//! compositor's rendering fence is attached to the buffer, so the consumer's GPU work waits for it.
//! A consumer keeps the latest frame until a newer one replaces it, which lets it redraw (a
//! cursor) without a new capture. With `MAX_IN_FLIGHT` frames unacknowledged, newer frames are
//! dropped, so a stalled consumer cannot starve the compositor of buffers.
use scap::frame::DmaBufFrame;
use std::collections::VecDeque;
use std::io::{self, Error, ErrorKind};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

pub const MAGIC: u32 = 0x3144_5050;
const VERSION: u32 = 1;
const HEADER: usize = 64;
const ACK: usize = 16;
const MAX_IN_FLIGHT: usize = 3;

pub struct DmaBufSink {
  socket: OwnedFd,
  sequence: u64,
  in_flight: VecDeque<(u64, DmaBufFrame)>,
  pub sent: u64,
  pub dropped: u64,
}

fn monotonic_nanoseconds() -> u64 {
  let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
  now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

impl DmaBufSink {
  pub fn connect(path: &Path) -> io::Result<Self> {
    Ok(Self {
      socket: connect_seqpacket(path)?,
      sequence: 0,
      in_flight: VecDeque::new(),
      sent: 0,
      dropped: 0,
    })
  }

  /// Hand one frame over, or drop it (returning its buffer) while the consumer is behind.
  /// An error means the consumer is gone.
  pub fn publish(&mut self, frame: DmaBufFrame) -> io::Result<()> {
    self.collect_acknowledgements()?;
    if frame.planes.len() != 1 {
      self.dropped += 1;
      return Ok(());
    }
    if self.in_flight.len() >= MAX_IN_FLIGHT {
      self.dropped += 1;
      return Ok(());
    }
    let sequence = self.sequence + 1;
    let plane = &frame.planes[0];
    let mut header = [0u8; HEADER];
    header[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    header[4..8].copy_from_slice(&VERSION.to_le_bytes());
    header[8..16].copy_from_slice(&sequence.to_le_bytes());
    header[16..24].copy_from_slice(&monotonic_nanoseconds().to_le_bytes());
    header[24..28].copy_from_slice(&frame.width.to_le_bytes());
    header[28..32].copy_from_slice(&frame.height.to_le_bytes());
    header[32..36].copy_from_slice(&frame.fourcc.to_le_bytes());
    header[36..40].copy_from_slice(&1u32.to_le_bytes());
    header[40..48].copy_from_slice(&frame.modifier.to_le_bytes());
    header[48..52].copy_from_slice(&plane.offset.to_le_bytes());
    header[52..56].copy_from_slice(&plane.stride.to_le_bytes());
    send_descriptor(&self.socket, &header, plane.fd.as_raw_fd())?;
    self.sequence = sequence;
    self.sent += 1;
    self.in_flight.push_back((sequence, frame));
    Ok(())
  }

  /// Give back every buffer the consumer has finished with. Never blocks.
  pub fn collect_acknowledgements(&mut self) -> io::Result<()> {
    loop {
      let mut bytes = [0u8; ACK];
      let read = unsafe {
        libc::recv(self.socket.as_raw_fd(), bytes.as_mut_ptr().cast(), ACK, libc::MSG_DONTWAIT)
      };
      if read < 0 {
        let error = Error::last_os_error();
        return match error.kind() {
          ErrorKind::WouldBlock | ErrorKind::Interrupted => Ok(()),
          _ => Err(error),
        };
      }
      if read == 0 {
        return Err(Error::new(ErrorKind::BrokenPipe, "the frame consumer closed its socket"));
      }
      if read as usize != ACK || u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != MAGIC {
        return Err(Error::new(ErrorKind::InvalidData, "malformed frame release"));
      }
      let sequence = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
      // Dropping the frame requeues its PipeWire buffer.
      self.in_flight.retain(|(held, _)| *held != sequence);
    }
  }
}

fn connect_seqpacket(path: &Path) -> io::Result<OwnedFd> {
  use std::os::unix::ffi::OsStrExt;
  let bytes = path.as_os_str().as_bytes();
  let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
  if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
    return Err(Error::new(ErrorKind::InvalidInput, "invalid frame socket path"));
  }
  address.sun_family = libc::AF_UNIX as _;
  for (index, byte) in bytes.iter().enumerate() {
    address.sun_path[index] = *byte as _;
  }
  let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
  if raw < 0 {
    return Err(Error::last_os_error());
  }
  let socket = unsafe { OwnedFd::from_raw_fd(raw) };
  let connected = unsafe {
    libc::connect(
      socket.as_raw_fd(),
      &address as *const _ as *const _,
      size_of::<libc::sockaddr_un>() as _,
    )
  };
  if connected < 0 {
    return Err(Error::last_os_error());
  }
  Ok(socket)
}

fn send_descriptor(socket: &OwnedFd, header: &[u8; HEADER], fd: i32) -> io::Result<()> {
  let mut io_vector = libc::iovec { iov_base: header.as_ptr() as *mut _, iov_len: header.len() };
  let mut control = [0usize; 8];
  let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
  message.msg_iov = &raw mut io_vector;
  message.msg_iovlen = 1;
  message.msg_control = control.as_mut_ptr().cast();
  message.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<i32>() as u32) } as usize;
  unsafe {
    let cmsg = libc::CMSG_FIRSTHDR(&message);
    (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<i32>() as u32) as usize;
    (*cmsg).cmsg_level = libc::SOL_SOCKET;
    (*cmsg).cmsg_type = libc::SCM_RIGHTS;
    *libc::CMSG_DATA(cmsg).cast::<i32>() = fd;
  }
  let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const message, libc::MSG_NOSIGNAL) };
  if sent < 0 {
    return Err(Error::last_os_error());
  }
  if sent as usize != header.len() {
    return Err(Error::new(ErrorKind::WriteZero, "short frame descriptor"));
  }
  Ok(())
}
