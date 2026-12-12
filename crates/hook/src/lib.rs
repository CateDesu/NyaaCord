//! Function hooks and signature scanning for phoenix.
//!
//! - [`Image`](image::Image) views a loaded ELF module, scans it for
//!   [`Pattern`](pattern::Pattern)s, and swaps pointers in its read-only data.

use std::{ffi::c_void, ptr::NonNull};

pub mod image;
pub mod pattern;
#[cfg(target_arch = "x86_64")]
pub mod x86;

#[derive(Debug, flub::Error)]
pub enum Error {
   #[error("{backend} failed to initialize: {message}")]
   Init {
      backend: &'static str,
      message: String,
   },
   #[error("{backend} could not hook {target:#x}: {message}")]
   Attach {
      backend: &'static str,
      target: usize,
      message: String,
   },
   #[error("{backend} could not unhook {target:#x}: {message}")]
   Detach {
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

/// An installed inline hook. Dropping it leaves the hook in place, use
/// [`Hook::detach`] to restore the original code.
pub trait Hook: Sized + Send + Sync {
   /// Redirects calls to `target` into `detour`.
   ///
   /// # Safety
   ///
   /// `target` is the first instruction of a function, and `detour` has the
   /// same ABI.
   unsafe fn attach(target: NonNull<c_void>, detour: NonNull<c_void>) -> Result<Self, Error>;

   /// Entry point that runs the original function body.
   fn original(&self) -> NonNull<c_void>;

   /// # Safety
   ///
   /// No thread is inside the detour or holds the [`Hook::original`]
   /// trampoline.
   unsafe fn detach(self) -> Result<(), Error>;
}
