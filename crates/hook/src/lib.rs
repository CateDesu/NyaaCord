//! Function hooks and signature scanning for phoenix.
//!
//! - [`Image`](image::Image) views a loaded ELF module, scans it for
//!   [`Pattern`](pattern::Pattern)s, and swaps pointers in its read-only data.

pub mod image;
pub mod pattern;
#[cfg(target_arch = "x86_64")]
pub mod x86;

#[derive(Debug, flub::Error)]
pub enum Error {
   #[error("{backend} could not hook {target:#x}: {message}")]
   Attach {
      backend: &'static str,
      target: usize,
      message: String,
   },
   #[error("{addr:#x} is not in any mapping")]
   Unmapped { addr: usize },
   #[error("mprotect {addr:#x}")]
   Protect {
      addr: usize,
      #[source]
      source: std::io::Error,
   },
}
