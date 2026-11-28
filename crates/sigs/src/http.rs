//! Build-independent discovery of Desktop Phoenix's `libdiscord/crates/http`
//! `ReqwestTransport` and `SendFuture` vtable slots.
//!
//! Desktop Phoenix routes all Discord REST traffic through a single-method
//! `dyn Transport` trait (`ReqwestTransport::send(&self, req) -> Pin<Box<dyn
//! Future>>`). Swapping the `send` and `poll` vtable slots in `.rdata`
//! intercepts every outgoing request and incoming response without any inline
//! code patching.

use std::collections::HashMap;

use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
use memchr::memchr_iter;
use phoenix_hook::{
   image::Image,
   x86::{Abi, FieldArg, Register, call_target, jump_target},
};

use crate::Found;

/// Unique error string inside `ReqwestTransport::send` when handed a mobile
/// host-file body.
const HOST_FILE_ANCHOR: &[u8] = b"a host file body needs the host's transport";

/// Size of Windows `Discord.exe`'s `TransportRequest`, which
/// [`RequestLayout::WINDOWS`] describes. Linux build 2233 passes a larger one
/// with its fields moved, so a larger one is read from `send` instead.
pub const TRANSPORT_REQUEST_SIZE: usize = 0xF0;

/// A `http::HeaderMap`, the request's first field in every layout seen.
const HEADER_MAP_SIZE: usize = 0x60;
/// The request's `Body` enum, a tag and a `bytes::Bytes`.
const BODY_SIZE: usize = 0x38;
/// A `String` or an `http::Method`.
const THREE_WORDS: usize = 0x18;

/// Discriminants of `libdiscord_http`'s `Body` enum decoded from
/// `ReqwestTransport::send`'s body jump table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyTags {
   /// `Body::Empty`.
   pub empty: u64,
   /// `Body::Bytes(Bytes)`.
   pub bytes: u64,
   /// `Body::BytesWithProgress(Bytes, ..)`, chunked in 64 KiB slices.
   pub chunked: Option<u64>,
}

/// Where the send detour finds a `TransportRequest`'s fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestLayout {
   pub headers: usize,
   pub body: usize,
   pub url: usize,
   pub method: usize,
   pub body_tags: BodyTags,
}

impl RequestLayout {
   /// Windows `Discord.exe`'s field offsets, paired with decoded `body_tags`.
   #[must_use]
   pub const fn windows(body_tags: BodyTags) -> Self {
      Self {
         headers: 0,
         body: 0x60,
         url: 0x98,
         method: 0xC0,
         body_tags,
      }
   }
}

/// The size of `poll`'s result while it carries the body in a `Vec`.
pub const BUFFERED_RESULT_SIZE: usize = 0x80;
/// The size of `poll`'s result once it carries the body as a stream, on
/// build 2233.
pub const STREAMED_RESULT_SIZE: usize = 0x1C8;
/// Where a streamed result keeps its body's kind, then the boxed
/// `dyn Stream`.
pub const STREAMED_BODY: usize = 0x178;

/// How `poll` hands back a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseLayout {
   /// The whole body in a `Vec`, in a [`BUFFERED_RESULT_SIZE`] result.
   Buffered,
   /// The body as a stream at [`STREAMED_BODY`], read after `poll` returns.
   Streamed {
      /// The `u16` status.
      status: usize,
   },
}

/// Located vtable slots and host allocator entry points for Desktop Phoenix's
/// `libdiscord/crates/http` transport.
#[derive(Debug, Clone)]
pub struct DesktopHttpTransport {
   /// All `.rdata` vtable slots holding `ReqwestTransport::send` (may be
   /// duplicated across LLVM CGUs).
   pub send_slots: Vec<usize>,
   /// Original `ReqwestTransport::send` function address.
   pub send_fn: usize,
   /// Bytes `send_fn` reaches into the request it is handed.
   pub send_input: usize,
   /// The request's fields, when they decode.
   pub request: Found<RequestLayout>,
   /// All `.rdata` vtable slots holding `SendFuture::poll`.
   pub poll_slots: Vec<usize>,
   /// Original `SendFuture::poll` function address.
   pub poll_fn: usize,
   /// How `poll`'s result holds the response.
   pub response: Found<ResponseLayout>,
   /// Host's `__rust_alloc(size, align)` if located.
   pub host_alloc: Option<usize>,
   /// Host's `__rust_dealloc(ptr, size, align)` if located.
   pub host_dealloc: Option<usize>,
}

impl DesktopHttpTransport {
   /// Scans a 64-bit PE or ELF `Image` for `ReqwestTransport::send`, its
   /// returned `SendFuture::poll` vtable, and the host's Rust allocator
   /// functions.
   pub fn locate(image: &Image<'_>) -> Found<Self> {
      if let Some(cached) = crate::desktop::cached_http(image) {
         return Ok(cached);
      }
      Self::locate_uncached(image)
   }

   pub(crate) fn locate_uncached(image: &Image<'_>) -> Found<Self> {
      if image.pointer_width != 8 {
         return Err("not a 64-bit image".to_owned());
      }
      let abi = Abi::of(image);

      // 1. The unique anchor string inside `ReqwestTransport::send`.
      let anchor = crate::one("transport anchor", &image.find_bytes(HOST_FILE_ANCHOR))?;
      let lea = *crate::desktop::lea_refs(image, anchor)
         .first()
         .ok_or("transport anchor is never loaded")?;
      let (send_fn, send_end) = image
         .function_bounds(lea)
         .ok_or("ReqwestTransport::send has no unwind entry")?;
      let send_input = image.read(send_fn, send_end - send_fn).map_or(0, |code| {
         extent(&phoenix_hook::x86::arg_accesses(abi, code, send_fn, 1))
      });
      let request = if send_input <= TRANSPORT_REQUEST_SIZE {
         body_tags(image, (send_fn, send_end), 0x60, lea).map(RequestLayout::windows)
      } else {
         request_layout(image, abi, (send_fn, send_end), lea, send_input)
      };

      // 2. Every `dyn Transport` vtable slot in `.rdata` pointing to `send_fn`.
      let send_slots = find_vtable_method_slots(image, send_fn, 1..=0x2000);
      if send_slots.is_empty() {
         return Err("no Transport vtable holds ReqwestTransport::send".to_owned());
      }

      // 3. The `Box::pin` of the async state machine returns `(ptr, poll_vtable)`,
      //    from `send_fn` itself or a small helper it calls.
      let (poll_fn, poll_vtable, box_future) = find_poll_vtable(image, send_fn, send_end)?;
      let mut poll_slots = find_vtable_method_slots(image, poll_fn, 0x100..=0x4000);
      let direct_slot = poll_vtable + 24;
      if !poll_slots.contains(&direct_slot) {
         poll_slots.push(direct_slot);
      }
      let response = image
         .function_bounds(poll_fn)
         .and_then(|(start, end)| image.read(start, end - start).map(|code| (start, code)))
         .ok_or_else(|| "SendFuture::poll is unreadable".to_owned())
         .and_then(|(start, code)| response_layout(abi, code, start));

      // 4. The host's own `__rust_alloc` and `__rust_dealloc`, so response body
      //    growth stays allocator-compatible. Both hand the same global allocator
      //    static to its implementation.
      let host_alloc = box_future.and_then(|box_future| find_host_alloc(image, abi, box_future));
      let host_dealloc = find_host_dealloc(image, abi, send_fn, send_end)
         .or_else(|| host_alloc.and_then(|alloc| dealloc_sharing(image, abi, alloc)));
      let (host_alloc, host_dealloc) = match (host_alloc, host_dealloc) {
         (Some(alloc), Some(dealloc))
            if allocator_static(image, abi, alloc).is_none()
               || allocator_static(image, abi, alloc) != allocator_static(image, abi, dealloc) =>
         {
            (None, None)
         },
         pair => pair,
      };

      Ok(Self {
         send_slots,
         send_fn,
         send_input,
         request,
         poll_slots,
         poll_fn,
         response,
         host_alloc,
         host_dealloc,
      })
   }
}

/// Reads how `poll` at `ip` returns its response from the stores through its
/// result pointer.
fn response_layout(abi: Abi, code: &[u8], ip: usize) -> Found<ResponseLayout> {
   let stores = phoenix_hook::x86::sret_stores(abi, code, ip);
   let extent = extent(&stores);
   if (1..=BUFFERED_RESULT_SIZE).contains(&extent) {
      return Ok(ResponseLayout::Buffered);
   }
   let body = [STREAMED_BODY, STREAMED_BODY + 8, STREAMED_BODY + 16]
      .iter()
      .all(|&offset| stores.contains(&(offset, 8)));
   let mut statuses = stores
      .iter()
      .filter(|&&(_, size)| size == 2)
      .map(|&(offset, _)| offset)
      .collect::<Vec<_>>();
   statuses.sort_unstable();
   statuses.dedup();
   match statuses[..] {
      [status] if body && extent <= STREAMED_RESULT_SIZE && status + 2 <= STREAMED_RESULT_SIZE => {
         Ok(ResponseLayout::Streamed { status })
      },
      _ => Err(format!("poll writes {extent:#x} bytes of its result")),
   }
}

/// The fields of the request `send` is handed, when it is not Windows'.
///
/// The body is the field `send` switches on with a jump table one of whose
/// cases loads [`HOST_FILE_ANCHOR`]. The URL and method are what `send` hands
/// the request builder, `&request.url` as its fourth argument and a copy of
/// `request.method` as its third.
fn request_layout(
   image: &Image<'_>,
   abi: Abi,
   (send_fn, send_end): (usize, usize),
   anchor_lea: usize,
   size: usize,
) -> Found<RequestLayout> {
   /// A `Body` has a handful of variants.
   const CASES: usize = 16;
   /// The case sets a flag or two before loading the anchor.
   const NEAR: usize = 0x10;
   let code = image
      .read(send_fn, send_end - send_fn)
      .ok_or("ReqwestTransport::send is unmapped")?;

   let mut bodies: Vec<usize> = phoenix_hook::x86::arg_jump_tables(abi, code, send_fn, 1)
      .into_iter()
      .filter(|&(_, table)| {
         (0..CASES).any(|case| {
            image
               .read_u32(table + 4 * case)
               .and_then(|entry| table.checked_add_signed(entry.cast_signed() as isize))
               .is_some_and(|target| target <= anchor_lea && anchor_lea - target <= NEAR)
         })
      })
      .map(|(offset, _)| offset)
      .collect();
   bodies.sort_unstable();
   bodies.dedup();
   let body = crate::one("request body switch", &bodies)?;

   let mut builders: Vec<(usize, usize)> =
      phoenix_hook::x86::arg_field_calls(abi, code, send_fn, 1)
         .into_iter()
         .filter_map(|call| match (call.args[2], call.args[3]) {
            (Some(FieldArg::Copy(method)), Some(FieldArg::Field(url))) => Some((url, method)),
            _ => None,
         })
         .collect();
   builders.sort_unstable();
   builders.dedup();
   let (url, method) = crate::one("request builder call", &builders)?;

   let body_tags = body_tags(image, (send_fn, send_end), body, anchor_lea)?;
   let layout = RequestLayout {
      headers: 0,
      body,
      url,
      method,
      body_tags,
   };
   let mut fields = [
      (layout.headers, HEADER_MAP_SIZE),
      (body, BODY_SIZE),
      (url, THREE_WORDS),
      (method, THREE_WORDS),
   ];
   fields.sort_unstable();
   let overlap = fields
      .windows(2)
      .any(|pair| pair[0].0 + pair[0].1 > pair[1].0);
   if overlap || fields.iter().any(|&(at, len)| at + len > size) {
      return Err(format!(
         "request fields overlap or pass {size:#x}: {layout:x?}"
      ));
   }
   Ok(layout)
}

/// Decodes the `Body` enum tags (`Empty`, `Bytes`, and chunked `Bytes`) from
/// `ReqwestTransport::send`'s body jump table anchored by [`HOST_FILE_ANCHOR`].
fn body_tags(
   image: &Image<'_>,
   bounds: (usize, usize),
   body_offset: usize,
   anchor_lea: usize,
) -> Found<BodyTags> {
   let cases = find_body_switch_cases(image, bounds, anchor_lea)?;
   let mut starts: Vec<usize> = cases.iter().map(|&(_, target)| target).collect();
   starts.sort_unstable();
   starts.dedup();

   let mut empty = Vec::new();
   let mut bytes = Vec::new();
   let mut chunked = Vec::new();
   for &(tag, target) in &cases {
      let next_start = starts
         .iter()
         .copied()
         .find(|&start| start > target)
         .unwrap_or(bounds.1);
      match classify_body_case(
         image,
         target,
         next_start.min(bounds.1),
         body_offset,
         anchor_lea,
      ) {
         Some(BodyCase::Empty) => empty.push(tag),
         Some(BodyCase::Bytes) => bytes.push(tag),
         Some(BodyCase::Chunked) => chunked.push(tag),
         None => {},
      }
   }

   let empty = crate::one("empty body tag", &empty)?;
   let bytes = crate::one("bytes body tag", &bytes)?;
   let chunked = match chunked.as_slice() {
      [] => None,
      [only] => Some(*only),
      many => return Err(format!("chunked body tag matched {} times", many.len())),
   };
   Ok(BodyTags {
      empty,
      bytes,
      chunked,
   })
}

fn find_body_switch_cases(
   image: &Image<'_>,
   (send_fn, send_end): (usize, usize),
   anchor_lea: usize,
) -> Found<Vec<(u64, usize)>> {
   const MAX_CASES: usize = 16;
   const ANCHOR_WINDOW: usize = 0x40;

   let code = image
      .read(send_fn, send_end - send_fn)
      .ok_or("ReqwestTransport::send is unmapped")?;
   let mut tables: HashMap<Register, usize> = HashMap::new();
   let mut switch_tables = Vec::new();
   let mut decoder = Decoder::with_ip(64, code, send_fn as u64, DecoderOptions::NONE);
   while decoder.can_decode() {
      let ins = decoder.decode();
      if ins.is_invalid() {
         continue;
      }
      let dst = (ins.op_count() > 0 && ins.op0_kind() == OpKind::Register)
         .then(|| ins.op0_register().full_register());
      if ins.mnemonic() == Mnemonic::Movsxd
         && ins.op1_kind() == OpKind::Memory
         && ins.memory_index_scale() == 4
         && ins.memory_displacement64() == 0
         && let Some(&table) = tables.get(&ins.memory_base().full_register())
      {
         switch_tables.push(table);
      }
      if ins.mnemonic() == Mnemonic::Lea
         && ins.is_ip_rel_memory_operand()
         && let Some(reg) = dst
         && let Ok(target) = usize::try_from(ins.ip_rel_memory_address())
      {
         tables.insert(reg, target);
      } else if let Some(reg) = dst {
         tables.remove(&reg);
      }
   }
   switch_tables.sort_unstable();
   switch_tables.dedup();

   let mut matched = Vec::new();
   for (idx, &table) in switch_tables.iter().enumerate() {
      let next_table = switch_tables.get(idx + 1).copied().unwrap_or(usize::MAX);
      let mut cases = Vec::new();
      for case in 0..MAX_CASES {
         let slot = table + 4 * case;
         if slot >= next_table {
            break;
         }
         let Some(target) = image
            .read_u32(slot)
            .and_then(|entry| table.checked_add_signed(entry.cast_signed() as isize))
            .filter(|&target| (send_fn..send_end).contains(&target))
         else {
            break;
         };
         cases.push((case as u64, target));
      }
      if cases
         .iter()
         .any(|&(_, target)| target <= anchor_lea && anchor_lea - target <= ANCHOR_WINDOW)
      {
         matched.push(cases);
      }
   }
   match matched.as_slice() {
      [only] => Ok(only.clone()),
      other => Err(format!("body switch table matched {} times", other.len())),
   }
}

#[derive(Clone, Copy)]
enum BodyCase {
   Empty,
   Bytes,
   Chunked,
}

fn classify_body_case(
   image: &Image<'_>,
   target: usize,
   limit: usize,
   body_offset: usize,
   anchor_lea: usize,
) -> Option<BodyCase> {
   const CHUNK_SIZE: u64 = 0x10000;
   const CASE_SPAN: usize = 0x140;

   let end = limit.min(target + CASE_SPAN);
   let slice = image.read(target, end.checked_sub(target)?)?;
   let mut loads_chunk_size = false;
   let mut reads_bytes_head = false;
   let mut reads_bytes_mid = false;
   let mut reads_tail = false;

   let mut dec = Decoder::with_ip(64, slice, target as u64, DecoderOptions::NONE);
   while dec.can_decode() {
      let ins = dec.decode();
      if ins.is_invalid() {
         break;
      }
      if usize::try_from(ins.ip()).ok() == Some(anchor_lea) {
         return None;
      }
      if ins.mnemonic() == Mnemonic::Mov
         && ins.op_count() >= 2
         && ins.try_immediate(1).ok() == Some(CHUNK_SIZE)
      {
         loads_chunk_size = true;
      }
      if ins.op_count() >= 2
         && ins.op1_kind() == OpKind::Memory
         && ins.memory_index() == Register::None
         && !ins.is_ip_rel_memory_operand()
         && !matches!(ins.memory_base(), Register::RSP | Register::RBP)
         && let Ok(disp) = usize::try_from(ins.memory_displacement64().cast_signed())
      {
         if disp == body_offset + 0x08 {
            reads_bytes_head = true;
         } else if disp == body_offset + 0x18 {
            reads_bytes_mid = true;
         } else if disp == body_offset + 0x28 || disp == body_offset + 0x30 {
            reads_tail = true;
         }
      }
      if matches!(ins.mnemonic(), Mnemonic::Ret | Mnemonic::Jmp) {
         break;
      }
   }

   if loads_chunk_size && reads_bytes_head {
      Some(BodyCase::Chunked)
   } else if reads_bytes_head && reads_bytes_mid && !reads_tail {
      Some(BodyCase::Bytes)
   } else if !reads_bytes_head && !reads_bytes_mid && !reads_tail {
      Some(BodyCase::Empty)
   } else {
      None
   }
}

/// The end of the furthest `(offset, size)` access, 0 when there is none.
fn extent(accesses: &[(usize, usize)]) -> usize {
   accesses
      .iter()
      .map(|&(field, len)| field + len)
      .max()
      .unwrap_or(0)
}

/// Finds all `.rdata` vtable method-0 slots (`vtable + 24`) holding `method_fn`
/// where `[drop_fn, size, align, method_fn]` passes Rust trait vtable checks.
fn find_vtable_method_slots(
   image: &Image<'_>,
   method_fn: usize,
   size_range: std::ops::RangeInclusive<usize>,
) -> Vec<usize> {
   let mut slots = Vec::new();
   for slot in image.pointers_to(method_fn) {
      let Some(vtable) = slot.checked_sub(24) else {
         continue;
      };
      let (Some(drop_fn), Some(size), Some(align)) = (
         image.read_usize(vtable),
         image.read_usize(vtable + 8),
         image.read_usize(vtable + 16),
      ) else {
         continue;
      };
      if image.is_function(drop_fn)
         && size_range.contains(&size)
         && align.is_power_of_two()
         && align <= 64
      {
         slots.push(slot);
      }
   }
   slots.sort_unstable();
   slots.dedup();
   slots
}

/// The functions called inside `[start, end)`.
fn calls(image: &Image<'_>, start: usize, end: usize) -> Vec<usize> {
   crate::desktop::callees(image, start, end)
      .into_iter()
      .filter(|&callee| image.is_function(callee))
      .collect()
}

/// The bounds of `func` when it is at most `max` bytes long.
fn small(image: &Image<'_>, func: usize, max: usize) -> Option<(usize, usize)> {
   image
      .function_bounds(func)
      .filter(|&(start, end)| end - start <= max)
}

/// The `SendFuture` vtable loaded with `lea rdx, [rip + disp32]` (`48 8D 15`),
/// the high half of the returned fat pointer, in a small callee of `send_fn`
/// that boxes the future, or else in `send_fn`. Returns `(poll_fn, vtable,
/// box_future)`, where `box_future` is the callee that boxes it, when one does.
///
/// `lea rdx` also passes an argument, so the vtable must be the only one in
/// whichever of the two places has any.
fn find_poll_vtable(
   image: &Image<'_>,
   send_fn: usize,
   send_end: usize,
) -> Found<(usize, usize, Option<usize>)> {
   let boxers: Vec<(usize, usize)> = calls(image, send_fn, send_end)
      .into_iter()
      .filter_map(|callee| small(image, callee, 0x80))
      .collect();
   for group in [boxers, vec![(send_fn, send_end)]] {
      let mut found: Vec<(usize, usize, usize)> = group
         .into_iter()
         .flat_map(|(cs, ce)| {
            future_vtables(image, cs, ce).map(move |(vtable, poll_fn)| (vtable, poll_fn, cs))
         })
         .collect();
      found.sort_unstable();
      found.dedup_by_key(|&mut (vtable, ..)| vtable);
      match found[..] {
         [] => {},
         [(vtable, poll_fn, cs)] => return Ok((poll_fn, vtable, (cs != send_fn).then_some(cs))),
         _ => return Err(format!("{} SendFuture vtable candidates", found.len())),
      }
   }
   Err("SendFuture vtable not found".to_owned())
}

/// `(vtable, poll_fn)` for each `lea rdx, [rip + vtable]` in `[cs, ce)` whose
/// target reads as a future's vtable.
fn future_vtables(image: &Image<'_>, cs: usize, ce: usize) -> impl Iterator<Item = (usize, usize)> {
   let code = image.read(cs, ce - cs).unwrap_or_default();
   memchr_iter(0x8D, code)
      .filter(move |&pos| {
         pos > 0 && pos + 6 <= code.len() && code[pos - 1] == 0x48 && code[pos + 1] == 0x15
      })
      .filter_map(move |pos| {
         let disp = i32::from_le_bytes(code[pos + 2..pos + 6].try_into().ok()?);
         let vtable = (cs + pos + 6).checked_add_signed(disp as isize)?;
         let (drop_fn, size, align, poll_fn) = (
            image.read_usize(vtable)?,
            image.read_usize(vtable + 8)?,
            image.read_usize(vtable + 16)?,
            image.read_usize(vtable + 24)?,
         );
         (image.is_function(drop_fn)
            && image.is_function(poll_fn)
            && (0x100..=0x4000).contains(&size)
            && align == 8)
            .then_some((vtable, poll_fn))
      })
      .collect::<Vec<_>>()
      .into_iter()
}

/// `__rust_alloc(size, align)`, reached from `box_future`.
///
/// Some call in `box_future` or a small callee passes the future's alignment,
/// a constant 8, in an argument register. Win64 builds make that the call to
/// `__rust_alloc`, System V ones a call to `Layout` wrappers that forward to
/// it, so small callees are followed breadth-first to the first function
/// shaped like `__rust_alloc`: its first call, whether the allocator is set
/// up, is followed by `test al, al`. Bool helpers share that shape, so the
/// first level with any must have exactly one.
fn find_host_alloc(image: &Image<'_>, abi: Abi, box_future: usize) -> Option<usize> {
   let (bs, be) = image.function_bounds(box_future)?;
   let align_8: Vec<Vec<u8>> = (0..2)
      .flat_map(|index| crate::desktop::imm_loads(abi.arg(index), 8))
      .collect();
   let mut frontier = Vec::new();
   for (ws, we) in std::iter::once((bs, be)).chain(
      calls(image, bs, be)
         .into_iter()
         .filter_map(|f| small(image, f, 0x60)),
   ) {
      let code = image.read(ws, we - ws)?;
      for pos in 0..code.len() {
         let Some((_, callee)) = call_target(image, &code[pos..], ws + pos) else {
            continue;
         };
         let before = &code[pos.saturating_sub(12)..pos];
         if align_8
            .iter()
            .any(|load| before.windows(load.len()).any(|w| w == load))
            && image.is_function(callee)
         {
            frontier.push(callee);
         }
      }
   }
   for _ in 0..3 {
      let mut found: Vec<usize> = frontier
         .iter()
         .copied()
         .filter(|&func| checks_allocator(image, func))
         .collect();
      found.sort_unstable();
      found.dedup();
      match found[..] {
         [] => {},
         [alloc] => return Some(alloc),
         _ => return None,
      }
      frontier = frontier
         .iter()
         .filter_map(|&func| small(image, func, 0x60))
         .flat_map(|(start, end)| calls(image, start, end))
         .collect();
   }
   None
}

/// Whether the first call in `func` is followed by `test al, al`. Linux
/// builds since 2026-11-26 put a one-byte `ret` shim right before
/// `__rust_alloc`, so the read stops at the function's end.
fn checks_allocator(image: &Image<'_>, func: usize) -> bool {
   let len = image
      .function_bounds(func)
      .map_or(0x20, |(_, end)| end.saturating_sub(func).min(0x20));
   let Some(code) = image.read(func, len) else {
      return false;
   };
   let mut decoder = Decoder::with_ip(64, code, func as u64, DecoderOptions::NONE);
   for _ in 0..12 {
      if !decoder.can_decode() {
         break;
      }
      let ins = decoder.decode();
      if ins.is_invalid() {
         break;
      }
      if ins.mnemonic() == Mnemonic::Call {
         return usize::try_from(ins.next_ip())
            .ok()
            .and_then(|after| image.read(after, 2))
            == Some(&[0x84, 0xC0]);
      }
   }
   false
}

/// Follows `send_fn` → request builder helper → leaf `Method::drop`, a tail
/// call `__rust_dealloc(ptr, size, 1)` that sets only the alignment
/// argument. Leaf functions have no `.pdata` entry on Windows x64, so inner
/// call targets are checked via `is_code`. Other leaves end the same way, so
/// the target must also count the freed bytes down with `lock sub`.
fn find_host_dealloc(
   image: &Image<'_>,
   abi: Abi,
   send_fn: usize,
   send_end: usize,
) -> Option<usize> {
   let tails = crate::desktop::imm_loads(abi.arg(2), 1);
   let dealloc_in = |code: &[u8], ip: usize| {
      tails.iter().find_map(|tail| {
         memchr::memmem::find_iter(code, tail).find_map(|hit| {
            // A size-optimized leaf may load the pointer between the two.
            let after = hit + tail.len();
            (after..code.len().min(after + 8)).find_map(|at| {
               jump_target(image, &code[at..], ip + at)
                  .filter(|&dealloc| image.is_function(dealloc) && counts_down(image, dealloc))
            })
         })
      })
   };
   for callee in calls(image, send_fn, send_end) {
      let Some((cs, ce)) = small(image, callee, 0x400) else {
         continue;
      };
      let Some(callee_code) = image.read(cs, ce - cs) else {
         continue;
      };
      for pos in 0..callee_code.len() {
         let Some((_, inner)) = call_target(image, &callee_code[pos..], cs + pos) else {
            continue;
         };
         if let Some(code) = image.read(inner, 0x30).filter(|_| image.is_code(inner))
            && let Some(dealloc) = dealloc_in(code, inner)
         {
            return Some(dealloc);
         }
      }
   }
   None
}

/// Whether `func` counts freed bytes down with `lock sub` near its start.
fn counts_down(image: &Image<'_>, func: usize) -> bool {
   let len = image
      .function_bounds(func)
      .map_or(0x40, |(_, end)| end.saturating_sub(func).min(0x40));
   image.read(func, len).is_some_and(|body| {
      body
         .windows(3)
         .any(|w| w == [0xF0, 0x48, 0x29] || w == [0xF0, 0x4C, 0x29])
   })
}

/// `__rust_dealloc`, from the other allocator shims that load `alloc`'s
/// global allocator static.
///
/// System V builds free request bodies through wrappers the leaf search in
/// [`find_host_dealloc`] does not reach. `alloc` hands the global allocator
/// static to its implementation with `lea rdi, [rip + disp32]`, and so does
/// `__rust_dealloc`, without `alloc`'s set-up check and counting the freed
/// bytes down after. Linux build 2233 emits the two 0x45 bytes apart, later
/// builds 0x2ce8.
fn dealloc_sharing(image: &Image<'_>, abi: Abi, alloc: usize) -> Option<usize> {
   let global = allocator_static(image, abi, alloc)?;
   let mut found: Vec<usize> = crate::desktop::lea_refs(image, global)
      .into_iter()
      .filter(|&lea| {
         image
            .read(lea, 7)
            .is_some_and(|code| lea_arg0(abi, code, lea).next().is_some())
      })
      .filter_map(|lea| Some(image.function_bounds(lea)?.0))
      .filter(|&func| func != alloc && !checks_allocator(image, func) && counts_down(image, func))
      .collect();
   found.sort_unstable();
   found.dedup();
   match found[..] {
      [dealloc] => Some(dealloc),
      _ => None,
   }
}

/// The global allocator static an allocator shim hands its implementation:
/// the first `lea` of it into the first argument register.
fn allocator_static(image: &Image<'_>, abi: Abi, shim: usize) -> Option<usize> {
   lea_arg0(abi, image.read(shim, 0x40)?, shim)
      .next()
      .map(|(_, target)| target)
}

/// Each `lea <first argument>, [rip + disp32]` in `code` at `ip`, as
/// (instruction, target).
fn lea_arg0(abi: Abi, code: &[u8], ip: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
   let lea: &'static [u8] = match abi {
      Abi::Win64 => &[0x48, 0x8D, 0x0D],
      Abi::SysV => &[0x48, 0x8D, 0x3D],
   };
   memchr::memmem::find_iter(code, lea).filter_map(move |pos| {
      let disp = i32::from_le_bytes(code.get(pos + 3..pos + 7)?.try_into().ok()?);
      Some((ip + pos, (ip + pos + 7).checked_add_signed(disp as isize)?))
   })
}
