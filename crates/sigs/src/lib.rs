//! Where Phoenix's gateway handlers live and how they are called.
//!
//! The event set is never compiled in.
//! [`GatewayRegistry`](registry::GatewayRegistry) walks the target's registry
//! at load time by event name, so a new Discord build brings its own events and
//! needs no table entry. `cargo run -p sigscan -- discord-phoenix`
//! dumps what it finds.

use std::ffi::c_void;

#[cfg(target_arch = "x86_64")]
pub mod desktop;
#[cfg(feature = "file")]
pub mod file;
#[cfg(target_arch = "x86_64")]
pub mod http;
pub mod registry;

/// What a locator found, or why this build does not match it.
pub type Found<T> = Result<T, String>;

/// The only match, or how many there were.
fn one<T: Copy>(what: &str, found: &[T]) -> Found<T> {
   match found {
      [only] => Ok(*only),
      _ => Err(format!("{what} matched {} times", found.len())),
   }
}

/// `flag_override: Option<_>` in the store state, as the byte offsets of its
/// tag and value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StaffField {
   pub tag: usize,
   pub value: usize,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const LIBRARIES: &[&str] = &["discord-phoenix"];
#[cfg(target_os = "windows")]
pub const LIBRARIES: &[&str] = &["Discord.exe"];

pub const PLUGIN_BUNDLE: &str = "libplm.plugins.so";

/// Offset of the handler pointer in a gateway registry entry `{name ptr, name
/// len, handler}`.
pub const GATEWAY_HANDLER_FIELD: usize = 2 * size_of::<usize>();

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawStr {
   pub ptr: *const u8,
   pub len: usize,
}

pub const REST_WORDS: usize = 0;

/// Phoenix's gateway event, `name` and `data` are borrowed UTF-8 with `data`
/// holding the raw dispatch JSON. `rest` is opaque and copied through
/// unchanged.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GatewayEvent {
   pub name: RawStr,
   pub data: RawStr,
   pub rest: [u64; REST_WORDS],
}

const _: () = assert!(size_of::<GatewayEvent>() == 2 * size_of::<RawStr>());

pub const RESULT_WORDS: usize = 12;
const OK_TAG: u64 = u64::MAX - 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HandlerResult(pub [u64; RESULT_WORDS]);

impl HandlerResult {
   pub const OK: Self = {
      let mut words = [0; RESULT_WORDS];
      words[0] = OK_TAG;
      Self(words)
   };

   #[must_use]
   pub const fn is_ok(&self) -> bool {
      self.0[0] == OK_TAG
   }
}

/// A gateway registry handler, `handler(store, event, ctx)`.
pub type GatewayHandler =
   unsafe extern "C" fn(*mut c_void, *const GatewayEvent, *mut c_void) -> HandlerResult;

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn handler_result_abi_matches_target() {
      assert!(HandlerResult::OK.is_ok());
      let mut err = HandlerResult::OK;
      err.0[0] = 0;
      assert!(!err.is_ok());
      assert_eq!(size_of::<HandlerResult>(), 96);
      assert_eq!(HandlerResult::OK.0[0], 0xFFFF_FFFF_FFFF_FFFE);
   }
}
