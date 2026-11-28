//! Native custom badge URL unwrapping for Desktop Phoenix.
//!
//! Plugins like `global-badges` inject custom badges into `/users/{id}/profile`
//! (as `icon: "phx_u_<hex>"`, which Desktop Phoenix turns into
//! `{cdn}/badge-icons/phx_u_<hex>.png`) and `/users/{id}/badges` (as
//! `simple_icon_url: "https://cdn.discordapp.com/badge-icons/phx_u_<hex>.png"`).
//!
//! On Desktop Phoenix, image fetches run through `libdiscord_media::fetch`
//! (building its own `reqwest::RequestBuilder`, separate from
//! `ReqwestTransport::send`). Hooking `libdiscord_media::fetch` and unwrapping
//! `/badge-icons/phx_u_<hex>` back to the real `https://` URL makes custom
//! badges render natively in both profile popouts and the Badge Directory.

use std::{
   collections::HashSet,
   ffi::c_void,
   panic::{self, AssertUnwindSafe},
   slice, str,
   sync::{
      LazyLock, OnceLock, PoisonError, RwLock,
      atomic::{AtomicBool, Ordering},
   },
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop;

const MARKER: &str = "/badge-icons/phx_u_";
const MAX_PINNED_URLS: usize = 4096;
const MAX_PINNED_BYTES: usize = 1024 * 1024;

/// Bounded process-lifetime badge URL interner.
///
/// `libdiscord_media::fetch` takes a borrowed `&str` and captures it inside an
/// opaque returned `Future` whose drop we cannot observe. Pinned entries must
/// never be freed, so memory stays bounded via hard entry and byte caps.
#[derive(Default)]
struct BadgeUrlPool {
   urls: HashSet<&'static str>,
   bytes: usize,
}

impl BadgeUrlPool {
   fn intern_with_limits(
      &mut self,
      url: &str,
      max_urls: usize,
      max_bytes: usize,
   ) -> Option<&'static str> {
      if let Some(&existing) = self.urls.get(url) {
         return Some(existing);
      }
      if self.urls.len() >= max_urls || self.bytes.saturating_add(url.len()) > max_bytes {
         return None;
      }
      let leaked: &'static str = Box::leak(url.to_owned().into_boxed_str());
      self.bytes += leaked.len();
      self.urls.insert(leaked);
      Some(leaked)
   }
}

static BADGE_URLS: LazyLock<RwLock<BadgeUrlPool>> =
   LazyLock::new(|| RwLock::new(BadgeUrlPool::default()));
static WARNED_POOL_FULL: AtomicBool = AtomicBool::new(false);

fn pin_badge_url(url: &str) -> Option<(*const u8, usize)> {
   if let Some(&existing) = BADGE_URLS
      .read()
      .unwrap_or_else(PoisonError::into_inner)
      .urls
      .get(url)
   {
      return Some((existing.as_ptr(), existing.len()));
   }
   let pinned = BADGE_URLS
      .write()
      .unwrap_or_else(PoisonError::into_inner)
      .intern_with_limits(url, MAX_PINNED_URLS, MAX_PINNED_BYTES);
   if let Some(pinned) = pinned {
      return Some((pinned.as_ptr(), pinned.len()));
   }
   if !WARNED_POOL_FULL.swap(true, Ordering::Relaxed) {
      log::warn!(
         "desktop badges: URL pool cap reached ({MAX_PINNED_URLS} urls / {MAX_PINNED_BYTES} bytes)"
      );
   }
   None
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawPinnedFuture {
   data: *mut c_void,
   vtable: *const c_void,
}

/// Rust-ABI signature of `libdiscord_media::fetch`:
/// `fn(this, url_ptr, url_len, max_bytes) -> Pin<Box<dyn Future>>` in
/// `RAX:RDX`. The Linux build takes two more words in `R8`/`R9` (8 and 0 at
/// its one call site) and returns the box in `RAX` alone, so the detour
/// forwards six words. On Win64 the last two are caller stack slots the
/// original ignores.
type MediaFetchFn =
   unsafe fn(*const c_void, *const u8, usize, usize, usize, usize) -> RawPinnedFuture;

static ORIG_MEDIA_FETCH: OnceLock<MediaFetchFn> = OnceLock::new();

/// Locates and inline-hooks `libdiscord_media::fetch` during
/// [`crate::prepare`].
pub fn install(image: &Image<'static>) {
   let func = match desktop::media_fetch(image) {
      Ok(func) => func,
      Err(err) => {
         log::warn!("desktop badges: {err}, custom badge icons disabled");
         return;
      },
   };
   let pro = desktop::Prologues::of(phoenix_hook::x86::Abi::of(image)).media_fetch;
   // SAFETY: runs from `prepare` before Discord threads execute;
   // `media_fetch_detour` matches `libdiscord_media::fetch`'s exact Rust ABI
   // (`this, url.ptr, url.len, max_bytes -> Pin<Box<dyn Future>>`).
   let trampoline = match unsafe {
      image.hook_entry(
         func,
         pro.pattern,
         pro.len,
         media_fetch_detour as *const () as usize,
      )
   } {
      Ok(trampoline) => trampoline,
      Err(err) => {
         log::warn!("desktop badges: media_fetch hook failed: {err}");
         return;
      },
   };
   // SAFETY: `trampoline` replays the 15-byte prologue and jumps to `func + 15`.
   let orig = unsafe { std::mem::transmute::<usize, MediaFetchFn>(trampoline) };
   let _ = ORIG_MEDIA_FETCH.set(orig);
   log::info!("desktop badges: hooked libdiscord_media::fetch @ {func:#x}");
}

fn decode_hex_url(hex: &str) -> Option<String> {
   if hex.is_empty() || !hex.len().is_multiple_of(2) {
      return None;
   }
   let mut bytes = Vec::with_capacity(hex.len() / 2);
   for pair in hex.as_bytes().as_chunks::<2>().0 {
      let hi = (pair[0] as char).to_digit(16)?;
      let lo = (pair[1] as char).to_digit(16)?;
      bytes.push(u8::try_from((hi << 4) | lo).ok()?);
   }
   let url = String::from_utf8(bytes).ok()?;
   url.starts_with("https://").then_some(url)
}

fn unwrap_badge_url(url: &str) -> Option<String> {
   let pos = url.find(MARKER)?;
   let rest = &url[pos + MARKER.len()..];
   let hex = rest.split(['.', '?', '#']).next().unwrap_or(rest);
   decode_hex_url(hex)
}

unsafe fn media_fetch_detour(
   this: *const c_void,
   url_ptr: *const u8,
   url_len: usize,
   max_bytes: usize,
   extra0: usize,
   extra1: usize,
) -> RawPinnedFuture {
   let orig = ORIG_MEDIA_FETCH
      .get()
      .copied()
      .expect("media_fetch_detour only runs after install");

   let rewritten = if !url_ptr.is_null() && url_len > MARKER.len() && url_len <= 8192 {
      panic::catch_unwind(AssertUnwindSafe(|| {
         // SAFETY: `url_ptr..url_ptr + url_len` is a valid `&str` passed by
         // `libdiscord_media`.
         let bytes = unsafe { slice::from_raw_parts(url_ptr, url_len) };
         let url = str::from_utf8(bytes).ok()?;
         let decoded = unwrap_badge_url(url)?;
         // Pin as a bounded process-lifetime slice so the returned future can
         // safely borrow it across arbitrary awaits.
         pin_badge_url(&decoded)
      }))
      .ok()
      .flatten()
   } else {
      None
   };

   if let Some((real_ptr, real_len)) = rewritten {
      // SAFETY: `real_ptr..real_ptr + real_len` points to a `'static` string
      // pinned in `BADGE_URLS` for the process lifetime.
      return unsafe { orig(this, real_ptr, real_len, max_bytes, extra0, extra1) };
   }
   // SAFETY: forward untouched arguments to original `libdiscord_media::fetch`.
   unsafe { orig(this, url_ptr, url_len, max_bytes, extra0, extra1) }
}

#[cfg(test)]
mod tests {
   use std::fmt::Write as _;

   use super::*;

   fn to_hex(text: &str) -> String {
      let mut hex = String::with_capacity(text.len() * 2);
      for byte in text.bytes() {
         let _ = write!(hex, "{byte:02x}");
      }
      hex
   }

   #[test]
   fn unwraps_valid_https_badge_urls() {
      let real = "https://badges.equicord.org/icon.png";
      let hex = to_hex(real);
      let wrapped = format!("https://cdn.discordapp.com/badge-icons/phx_u_{hex}.png?size=64");
      assert_eq!(unwrap_badge_url(&wrapped).as_deref(), Some(real));
   }

   #[test]
   fn rejects_non_https_or_malformed_badge_urls() {
      let http = "http://example.com/a.png";
      let hex = to_hex(http);
      let wrapped = format!("https://cdn.discordapp.com/badge-icons/phx_u_{hex}.png");
      assert_eq!(unwrap_badge_url(&wrapped), None);
      assert_eq!(
         unwrap_badge_url("https://cdn.discordapp.com/badge-icons/phx_u_zz.png"),
         None
      );
      assert_eq!(
         unwrap_badge_url("https://cdn.discordapp.com/badge-icons/normal.png"),
         None
      );
   }

   #[test]
   fn badge_url_pool_deduplicates_and_enforces_static_caps() {
      let mut pool = BadgeUrlPool::default();
      let url0 = "https://badges.example/0.png";
      let url1 = "https://badges.example/1.png";
      let url2 = "https://badges.example/2.png";

      let first = pool
         .intern_with_limits(url0, 2, 128)
         .expect("first url fits");
      let repeat = pool
         .intern_with_limits(url0, 2, 128)
         .expect("repeat hits existing entry");
      assert_eq!(first.as_ptr(), repeat.as_ptr());
      assert_eq!(pool.urls.len(), 1);
      assert_eq!(pool.bytes, url0.len());

      let second = pool
         .intern_with_limits(url1, 2, 128)
         .expect("second url fits");
      assert_eq!(second, url1);
      assert_eq!(pool.urls.len(), 2);

      // URL count cap rejects new entries while keeping existing static slices valid.
      assert_eq!(pool.intern_with_limits(url2, 2, 128), None);
      assert_eq!(pool.intern_with_limits(url0, 2, 128), Some(first));

      // Byte cap also rejects oversized additions without evicting pinned pointers.
      let mut byte_pool = BadgeUrlPool::default();
      assert!(byte_pool.intern_with_limits(url0, 16, url0.len()).is_some());
      assert_eq!(byte_pool.intern_with_limits(url1, 16, url0.len()), None);
      assert_eq!(first, url0);
   }
}
