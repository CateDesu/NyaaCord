//! Where Desktop Phoenix (`Discord.exe` on Windows, `discord-phoenix` on
//! Linux) keeps what the runtime patches.
//!
//! Found from strings, call graphs and instruction shapes, never fixed
//! addresses. The runtime installs from these, and `sigscan check` runs them on
//! a new build before anyone ships against it.
//!
//! Both builds compile the same Rust, so every locator runs on both. What
//! differs is isolated here: argument registers and prologues come from the
//! image's [`Abi`], [`call_target`] follows the GOT calls ELF builds make, and
//! [`literal`] finds strings ELF packs without a trailing NUL.

use std::{
   collections::{HashMap, HashSet},
   sync::{
      Arc, Mutex, PoisonError,
      atomic::{AtomicUsize, Ordering},
   },
};

use iced_x86::{Code, Decoder, DecoderOptions, Instruction, MemorySize, Mnemonic, OpKind};
use phoenix_hook::{
   image::Image,
   pattern::Pattern,
   x86::{Abi, Register, call_target, jump_target},
};

use crate::{Found, StaffField, http::DesktopHttpTransport, one, registry::GatewayRegistry};

/// Win64 `MessageRow::render` and `build_message_body` prologue: 8 pushes and
/// `mov eax, imm32`, before `call __chkstk`.
const ROW_PROLOGUE: Pattern = Pattern::new("55 41 57 41 56 41 55 41 54 56 57 53 B8 ?? ?? ?? ??");
const ROW_PROLOGUE_LEN: usize = 17;
/// Win64 `host::section`, `WindowRoot::render`, and `Store::delete_message`
/// prologue: 8 pushes and `sub rsp, imm32`.
const FRAME_PROLOGUE: Pattern =
   Pattern::new("55 41 57 41 56 41 55 41 54 56 57 53 48 81 EC ?? ?? ?? ??");
const FRAME_PROLOGUE_LEN: usize = 19;
/// Win64 `libdiscord_media::fetch` prologue: 6 pushes and `sub rsp, imm32`.
const MEDIA_FETCH_PROLOGUE: Pattern = Pattern::new("55 41 57 41 56 56 57 53 48 81 EC ?? ?? ?? ??");
const MEDIA_FETCH_PROLOGUE_LEN: usize = 15;

/// GPUI's Windows restart script.
pub const WINDOWS_RESTART_SCRIPT: &str = r#"
            $pidToWaitFor = $env:ZED_RESTART_PID
            $exePath = $env:ZED_RESTART_EXECUTABLE
            $argumentList = $env:ZED_RESTART_ARGUMENTS

            [Environment]::SetEnvironmentVariable("ZED_RESTART_PID", $null)
            [Environment]::SetEnvironmentVariable("ZED_RESTART_EXECUTABLE", $null)
            [Environment]::SetEnvironmentVariable("ZED_RESTART_ARGUMENTS", $null)

            while ($true) {
                $process = Get-Process -Id $pidToWaitFor -ErrorAction SilentlyContinue
                if (-not $process) {
                    if ([string]::IsNullOrEmpty($argumentList)) {
                        Start-Process -FilePath $exePath
                    } else {
                        Start-Process -FilePath $exePath -ArgumentList $argumentList
                    }
                    break
                }
                Start-Sleep -Seconds 0.1
            }
            "#;

pub fn windows_restart_script(image: &Image<'_>) -> Found<usize> {
   if let Some(hit) = preresolved(image, |s| s.windows_restart_script) {
      return Ok(hit);
   }
   one(
      "Windows restart script",
      &image.find_bytes(WINDOWS_RESTART_SCRIPT.as_bytes()),
   )
}

/// A function entry [`Image::hook_entry`] can displace: whole instructions
/// with no RIP-relative operand, at least 14 bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Prologue {
   pub pattern: Pattern,
   pub len: usize,
}

impl Prologue {
   #[must_use]
   pub fn at(self, image: &Image<'_>, func: usize) -> bool {
      image
         .read(func, self.len)
         .is_some_and(|head| self.pattern.matches_at(head, 0))
   }
}

/// The prologues of the functions the runtime hooks.
#[derive(Clone, Copy)]
pub struct Prologues {
   /// `MessageRow::render`, `build_message_body` and `MessageContextMenu`.
   pub row: Prologue,
   /// `host::section`, `Workspace::render_overlays`, `Store::delete_message`
   /// and `ReqwestTransport::send`.
   pub frame: Prologue,
   pub media_fetch: Prologue,
   /// `getEmojiUnavailableReason`, a leaf: its first four instructions on
   /// Win64, five on System V, up to the `jne`.
   pub emoji_check: Prologue,
}

impl Prologues {
   /// Win64 saves `rsi` and `rdi` too, and probes frames over a page with
   /// `__chkstk`. System V probes them inline after the same `sub rsp`.
   #[must_use]
   pub const fn of(abi: Abi) -> Self {
      const SYSV_FRAME: Prologue = Prologue {
         pattern: Pattern::new("55 41 57 41 56 41 55 41 54 53 48 81 EC ?? ?? ?? ??"),
         len: 17,
      };
      match abi {
         Abi::Win64 => Self {
            row: Prologue {
               pattern: ROW_PROLOGUE,
               len: ROW_PROLOGUE_LEN,
            },
            frame: Prologue {
               pattern: FRAME_PROLOGUE,
               len: FRAME_PROLOGUE_LEN,
            },
            media_fetch: Prologue {
               pattern: MEDIA_FETCH_PROLOGUE,
               len: MEDIA_FETCH_PROLOGUE_LEN,
            },
            emoji_check: Prologue {
               pattern: Pattern::new("44 0F B6 ?? ?? B0 03 45 89 ?? 41 83 ?? 02"),
               len: 14,
            },
         },
         Abi::SysV => Self {
            row: SYSV_FRAME,
            frame: SYSV_FRAME,
            media_fetch: SYSV_FRAME,
            emoji_check: Prologue {
               pattern: Pattern::new("0F B6 ?? ?? B0 03 89 ?? 83 ?? 02 83 ?? 0E"),
               len: 14,
            },
         },
      }
   }
}

const fn prologues(image: &Image<'_>) -> Prologues {
   Prologues::of(Abi::of(image))
}

/// The 3-bit register number and its REX extension bit.
fn reg(register: Register) -> (u8, u8) {
   let number = u8::try_from(register.number()).unwrap_or(0);
   (number & 7, number >> 3 & 1)
}

/// `mov r32, imm32`, up to the immediate.
fn mov_imm32(register: Register) -> Vec<u8> {
   match reg(register) {
      (number, 0) => vec![0xB8 | number],
      (number, _) => vec![0x41, 0xB8 | number],
   }
}

/// The two ways a register gets a small constant: `mov r32, imm32`, and
/// `push imm8; pop r64`, which size-optimized builds prefer.
pub(crate) fn imm_loads(register: Register, value: u8) -> [Vec<u8>; 2] {
   let mut mov = mov_imm32(register);
   mov.extend([value, 0, 0, 0]);
   let pop = match reg(register) {
      (number, 0) => vec![0x6A, value, 0x58 | number],
      (number, _) => vec![0x6A, value, 0x41, 0x58 | number],
   };
   [mov, pop]
}

/// `test r8, r8` on a register's low byte, and `test r32, r32`.
fn test_self(register: Register) -> [Vec<u8>; 2] {
   let (number, ext) = reg(register);
   let modrm = 0xC0 | number << 3 | number;
   match ext {
      1 => [vec![0x45, 0x84, modrm], vec![0x45, 0x85, modrm]],
      _ if number >= 4 => [vec![0x40, 0x84, modrm], vec![0x85, modrm]],
      _ => [vec![0x84, modrm], vec![0x85, modrm]],
   }
}

/// `cmp r8, imm8` on a register's low byte.
fn cmp_byte(register: Register, value: u8) -> Vec<u8> {
   match reg(register) {
      (number, 1) => vec![0x41, 0x80, 0xF8 | number, value],
      (number, _) if number >= 4 => vec![0x40, 0x80, 0xF8 | number, value],
      (number, _) => vec![0x80, 0xF8 | number, value],
   }
}

/// The `disp8` of `lea register, [base + disp8]` at the start of `code`,
/// whatever the base.
fn lea_disp8(code: &[u8], register: Register) -> Option<u8> {
   let (number, ext) = reg(register);
   let [rex, 0x8D, modrm, disp, ..] = *code else {
      return None;
   };
   // `rsp` and `rbp` bases address the stack, not a struct.
   (rex & 0xFC == 0x48 | ext << 2
      && modrm & 0xF8 == 0x40 | number << 3
      && !matches!(modrm & 7, 4 | 5))
   .then_some(disp)
}

/// The source register number of `mov register, src` at the start of
/// `code`, in either encoding.
fn mov_from(code: &[u8], register: Register) -> Option<u8> {
   let (number, ext) = reg(register);
   match *code {
      [rex, 0x89, modrm, ..] if rex & 0xF9 == 0x48 | ext && modrm & 0xC7 == 0xC0 | number => {
         Some((rex >> 2 & 1) << 3 | modrm >> 3 & 7)
      },
      [rex, 0x8B, modrm, ..]
         if rex & 0xFC == 0x48 | ext << 2 && modrm & 0xF8 == 0xC0 | number << 3 =>
      {
         Some((rex & 1) << 3 | modrm & 7)
      },
      _ => None,
   }
}

/// The `disp8` of `mov [base + disp8], src` (`REX.W 89 /r`) at the start of
/// `code`, for a source register number.
fn store_disp8(code: &[u8], src: u8) -> Option<u8> {
   let [rex, 0x89, modrm, disp, ..] = *code else {
      return None;
   };
   (rex & 0xFC == 0x48 | (src >> 3) << 2 && modrm & 0xF8 == 0x40 | (src & 7) << 3 && modrm & 7 != 4)
      .then_some(disp)
}

/// The size of the first `alloc(size, 8)` in `code`: `mov arg0, size` and
/// then the alignment into `arg1`.
fn alloc_size(abi: Abi, code: &[u8]) -> Option<usize> {
   let size = mov_imm32(abi.arg(0));
   let aligns = imm_loads(abi.arg(1), 8);
   (0..code.len()).find_map(|at| {
      let rest = code.get(at..)?;
      let imm = rest.strip_prefix(size.as_slice())?.get(..4)?;
      aligns
         .iter()
         .any(|align| rest[size.len() + 4..].starts_with(align))
         .then(|| u32::from_le_bytes(imm.try_into().unwrap_or_default()) as usize)
   })
}

/// `lea r64, [rip + disp32]`, up to the displacement.
fn lea_rip(register: Register) -> [u8; 3] {
   let (number, ext) = reg(register);
   [0x48 | ext << 2, 0x8D, 0x05 | number << 3]
}

/// `op r64, [base + disp8]` with `REX.W`, up to the displacement. `base` is
/// never `rsp` or `r12`, which need a SIB byte.
fn rm_disp8(op: u8, register: Register, base: Register) -> [u8; 3] {
   let ((number, ext), (base, base_ext)) = (reg(register), reg(base));
   [0x48 | ext << 2 | base_ext, op, 0x40 | number << 3 | base]
}

/// `mov dst, src` in its two encodings.
fn mov_rr(dst: Register, src: Register) -> [[u8; 3]; 2] {
   let ((dst, dst_ext), (src, src_ext)) = (reg(dst), reg(src));
   [
      [0x48 | src_ext << 2 | dst_ext, 0x89, 0xC0 | src << 3 | dst],
      [0x48 | dst_ext << 2 | src_ext, 0x8B, 0xC0 | dst << 3 | src],
   ]
}

/// Copies of the string literal `text`. COFF builds end each literal with a
/// NUL, which tells `text` from a longer literal starting with it. LLD packs
/// ELF literals back to back, so there every copy counts.
fn literal(image: &Image<'_>, text: &[u8]) -> Vec<usize> {
   match Abi::of(image) {
      Abi::Win64 => image.find_bytes(&[text, b"\0"].concat()),
      Abi::SysV => image.find_bytes(text),
   }
}

/// What the runtime fixes at compile time. Every Mana and GPUI struct it builds
/// is decoded from the binary instead, and must fit the scratch buffer it is
/// built in.
pub mod layout {
   /// Bytes reserved for a `gpui::Div`, which is moved by value everywhere.
   pub const DIV_CAP: usize = 0x100;
   /// Bytes reserved for each other Mana struct (`Switch`, `Button`, `Modal`,
   /// `TextInput`, `TextArea`, `MenuItem`).
   pub const SCRATCH_CAP: usize = 0x800;
   /// `gpui::AnyElement`, a boxed element and its vtable.
   pub const ANY_ELEMENT: usize = 0x20;
   /// `gpui::Entity<T>`: id, `Weak` and `TypeId`.
   pub const ENTITY: usize = 0x20;
   /// `MenuItem::Separator`, a variant with no payload.
   pub const MENU_ITEM_SEPARATOR_TAG: u64 = 4;
}

/// Code references as `target << 32 | site` RVAs sorted by target: every
/// [`call_target`] into code, or every RIP-relative `lea`. One parallel `.text`
/// pass builds both indexes together.
struct RefIndex {
   base: usize,
   refs: Vec<u64>,
}

struct RefIndexes {
   key: (usize, usize),
   calls: RefIndex,
   leas: RefIndex,
}

static REF_INDEXES: Mutex<Option<Arc<RefIndexes>>> = Mutex::new(None);

const REF_BUCKETS: usize = 64;
const REF_BUCKET_SHIFT: u32 = 23;

const fn ref_bucket(entry: u64) -> usize {
   let b = (entry >> (32 + REF_BUCKET_SHIFT)) as usize;
   if b < REF_BUCKETS { b } else { REF_BUCKETS - 1 }
}

fn image_key(image: &Image<'_>) -> (usize, usize) {
   let base = image.base();
   let code_len = image
      .segments
      .iter()
      .filter(|segment| segment.executable)
      .map(|segment| segment.bytes.len())
      .sum();
   (base, code_len)
}

fn scan_ref_chunk(
   image: &Image<'_>,
   exec_ranges: &[(usize, usize)],
   base: usize,
   seg_addr: usize,
   bytes: &[u8],
   chunk_start: usize,
   chunk_end: usize,
) -> (
   Vec<u64>,
   [usize; REF_BUCKETS],
   Vec<u64>,
   [usize; REF_BUCKETS],
) {
   let chunk_len = chunk_end.saturating_sub(chunk_start);
   let mut calls = Vec::with_capacity(chunk_len / 48);
   let mut leas = Vec::with_capacity(chunk_len / 72);
   let mut call_hist = [0usize; REF_BUCKETS];
   let mut lea_hist = [0usize; REF_BUCKETS];

   let rva = |addr: usize| {
      addr
         .checked_sub(base)
         .and_then(|rva| u32::try_from(rva).ok())
         .map(u64::from)
   };
   let is_exec = |addr: usize| {
      exec_ranges
         .iter()
         .any(|&(start, end)| addr >= start && addr < end)
   };

   for rel in memchr::memchr3_iter(0xE8, 0xFF, 0x8D, &bytes[chunk_start..chunk_end]) {
      let pos = chunk_start + rel;
      match bytes[pos] {
         0xE8 => {
            if let Some(disp) = bytes.get(pos + 1..pos + 5) {
               let rel32 = i32::from_le_bytes([disp[0], disp[1], disp[2], disp[3]]);
               if let Some(callee) = (seg_addr + pos + 5).checked_add_signed(rel32 as isize)
                  && is_exec(callee)
                  && let (Some(target), Some(site)) = (rva(callee), rva(seg_addr + pos))
               {
                  let entry = target << 32 | site;
                  call_hist[ref_bucket(entry)] += 1;
                  calls.push(entry);
               }
            }
         },
         0xFF => {
            if bytes.get(pos + 1) == Some(&0x15)
               && let Some(disp) = bytes.get(pos + 2..pos + 6)
            {
               let rel32 = i32::from_le_bytes([disp[0], disp[1], disp[2], disp[3]]);
               if let Some(slot) = (seg_addr + pos + 6).checked_add_signed(rel32 as isize)
                  && let Some(callee) = image.read_usize(slot)
                  && is_exec(callee)
                  && let (Some(target), Some(site)) = (rva(callee), rva(seg_addr + pos))
               {
                  let entry = target << 32 | site;
                  call_hist[ref_bucket(entry)] += 1;
                  calls.push(entry);
               }
            }
         },
         0x8D => {
            if pos >= 1
               && let (Some(&rex), Some(&modrm), Some(disp)) = (
                  bytes.get(pos - 1),
                  bytes.get(pos + 1),
                  bytes.get(pos + 2..pos + 6),
               )
               && rex & 0xF0 == 0x40
               && modrm & 0xC7 == 0x05
            {
               let rel32 = i32::from_le_bytes([disp[0], disp[1], disp[2], disp[3]]);
               if let Some(target_addr) = (seg_addr + pos + 6).checked_add_signed(rel32 as isize)
                  && let (Some(target), Some(site)) = (rva(target_addr), rva(seg_addr + pos - 1))
               {
                  let entry = target << 32 | site;
                  lea_hist[ref_bucket(entry)] += 1;
                  leas.push(entry);
               }
            }
         },
         _ => {},
      }
   }
   (calls, call_hist, leas, lea_hist)
}

fn scatter_and_sort(chunks: Vec<(Vec<u64>, [usize; REF_BUCKETS])>, workers: usize) -> Vec<u64> {
   let mut totals = [0usize; REF_BUCKETS];
   for (_, hist) in &chunks {
      for (total, &count) in totals.iter_mut().zip(hist.iter()) {
         *total += count;
      }
   }
   let grand_total: usize = totals.iter().sum();
   let mut buckets: Vec<Vec<u64>> = totals.iter().map(|&cap| Vec::with_capacity(cap)).collect();
   for (chunk, _) in chunks {
      for entry in chunk {
         buckets[ref_bucket(entry)].push(entry);
      }
   }
   if workers <= 1 || grand_total < 65_536 {
      for bucket in &mut buckets {
         bucket.sort_unstable();
      }
   } else {
      let locked: Vec<Mutex<Vec<u64>>> = buckets.into_iter().map(Mutex::new).collect();
      let next = AtomicUsize::new(0);
      std::thread::scope(|scope| {
         for _ in 0..workers {
            scope.spawn(|| {
               loop {
                  let idx = next.fetch_add(1, Ordering::Relaxed);
                  let Some(cell) = locked.get(idx) else {
                     break;
                  };
                  let mut bucket = cell.lock().unwrap_or_else(PoisonError::into_inner);
                  bucket.sort_unstable();
               }
            });
         }
      });
      buckets = locked
         .into_iter()
         .map(|cell| cell.into_inner().unwrap_or_else(PoisonError::into_inner))
         .collect();
   }
   let mut out = Vec::with_capacity(grand_total);
   for bucket in buckets {
      out.extend_from_slice(&bucket);
   }
   out
}

/// Builds both call and RIP-relative `lea` indexes in a single `.text` pass.
fn ref_indexes(image: &Image<'_>) -> Arc<RefIndexes> {
   let key = image_key(image);
   let (base, code_len) = key;
   {
      let cached = REF_INDEXES.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(indexes) = cached.as_ref().filter(|indexes| indexes.key == key) {
         return Arc::clone(indexes);
      }
   }

   let exec_ranges: Vec<(usize, usize)> = image
      .segments
      .iter()
      .filter(|segment| segment.executable)
      .map(|segment| (segment.addr, segment.addr + segment.bytes.len()))
      .collect();
   let workers = if code_len >= (1 << 20) {
      std::thread::available_parallelism()
         .map_or(1, usize::from)
         .clamp(1, 8)
   } else {
      1
   };

   let mut tasks: Vec<(usize, &[u8], usize, usize)> = Vec::new();
   let chunk_size = (code_len / workers).max(256 * 1024);
   for segment in image.segments.iter().filter(|segment| segment.executable) {
      let bytes = segment.bytes.as_ref();
      if bytes.is_empty() {
         continue;
      }
      if workers <= 1 || bytes.len() <= chunk_size {
         tasks.push((segment.addr, bytes, 0, bytes.len()));
      } else {
         let mut off = 0;
         while off < bytes.len() {
            let end = (off + chunk_size).min(bytes.len());
            tasks.push((segment.addr, bytes, off, end));
            off = end;
         }
      }
   }

   let chunk_results: Vec<_> =
      if tasks.len() <= 1 {
         tasks
            .into_iter()
            .map(|(seg_addr, bytes, start, end)| {
               scan_ref_chunk(image, &exec_ranges, base, seg_addr, bytes, start, end)
            })
            .collect()
      } else {
         std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(tasks.len());
            for (seg_addr, bytes, start, end) in tasks {
               let exec_ref = &exec_ranges;
               handles.push(scope.spawn(move || {
                  scan_ref_chunk(image, exec_ref, base, seg_addr, bytes, start, end)
               }));
            }
            handles
               .into_iter()
               .filter_map(|handle| handle.join().ok())
               .collect()
         })
      };

   let mut call_chunks = Vec::with_capacity(chunk_results.len());
   let mut lea_chunks = Vec::with_capacity(chunk_results.len());
   for (calls, call_hist, leas, lea_hist) in chunk_results {
      call_chunks.push((calls, call_hist));
      lea_chunks.push((leas, lea_hist));
   }

   let (calls, leas) = if workers <= 1 {
      (
         scatter_and_sort(call_chunks, 1),
         scatter_and_sort(lea_chunks, 1),
      )
   } else {
      let half = (workers / 2).max(1);
      std::thread::scope(|scope| {
         let call_handle = scope.spawn(move || scatter_and_sort(call_chunks, half));
         let leas = scatter_and_sort(lea_chunks, workers.saturating_sub(half).max(1));
         let calls = call_handle.join().unwrap_or_default();
         (calls, leas)
      })
   };

   let built = Arc::new(RefIndexes {
      key,
      calls: RefIndex { base, refs: calls },
      leas: RefIndex { base, refs: leas },
   });
   let mut cached = REF_INDEXES.lock().unwrap_or_else(PoisonError::into_inner);
   if let Some(existing) = cached.as_ref().filter(|indexes| indexes.key == key) {
      return Arc::clone(existing);
   }
   *cached = Some(Arc::clone(&built));
   drop(cached);
   built
}

/// Frees the shared indexes once every locator has run.
pub fn release_call_index() {
   *REF_INDEXES.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

impl RefIndex {
   /// The sites referencing a target in `targets`, as `(site, target)` in
   /// target then site order.
   fn range(&self, targets: std::ops::RangeInclusive<usize>) -> Vec<(usize, usize)> {
      if targets.is_empty()
         || *targets.end() < self.base
         || targets.start().saturating_sub(self.base) > u32::MAX as usize
      {
         return Vec::new();
      }
      let rva = |addr: usize| {
         u64::try_from(addr.saturating_sub(self.base))
            .unwrap_or(u64::MAX)
            .min(u64::from(u32::MAX))
      };
      let (low, high) = (rva(*targets.start()), rva(*targets.end()));
      let start = self.refs.partition_point(|&r| r >> 32 < low);
      let end = start + self.refs[start..].partition_point(|&r| r >> 32 <= high);
      self.refs[start..end]
         .iter()
         .map(|&r| {
            (
               self.base + (r & 0xFFFF_FFFF) as usize,
               self.base + (r >> 32) as usize,
            )
         })
         .collect()
   }

   /// The sites referencing `target`, in address order without allocating.
   fn sites(&self, target: usize) -> impl Iterator<Item = usize> + '_ {
      let (start, end) = target
         .checked_sub(self.base)
         .and_then(|rva| u32::try_from(rva).ok())
         .map_or((0, 0), |rva| {
            let key = u64::from(rva);
            let lo = self.refs.partition_point(|&r| r >> 32 < key);
            let hi = lo + self.refs[lo..].partition_point(|&r| r >> 32 == key);
            (lo, hi)
         });
      let base = self.base;
      self.refs[start..end]
         .iter()
         .map(move |&r| base + (r & 0xFFFF_FFFF) as usize)
   }
}

/// A verified single-instruction NOP patch site in Desktop Phoenix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodePatch {
   pub addr: usize,
   pub len: u8,
}

/// `MemberList` incomplete-range check and its decoded offsets and helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncompleteRangeCheck {
   pub func: usize,
   pub total_len_offset: usize,
   pub runs_offset: usize,
   pub count_populated: usize,
}

/// Patch sites for Desktop Phoenix's lazy member-list resync bugs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberListResync {
   /// The `ja` branch in `resync_throttle` that caps resyncs at 3 attempts.
   pub throttle_cap: CodePatch,
   /// The `ja` branch in `resync_delay` that stops scheduling sync watches
   /// after 3 attempts.
   pub delay_cap: CodePatch,
   /// The `mov byte ptr [ml + anchored], 0` store in `clear_anchored` that
   /// lets the dummy Op 37 `SYNC` wipe visible runs to placeholders.
   pub clear_anchored: CodePatch,
   /// The `jne` in `resync_incomplete` that aborts if `ml.anchored` stayed set.
   pub anchored_check: CodePatch,
   /// The `is_half_unsynced` check that ignores ranges with under 50% blanks.
   pub incomplete_check: IncompleteRangeCheck,
}

/// All desktop locator results that can be pre-resolved from disk cache or a
/// parallel cold scan during startup.
#[derive(Default)]
pub struct DesktopSigs {
   pub gateway: Option<GatewayRegistry>,
   pub http: Option<DesktopHttpTransport>,
   pub access_gate: Option<usize>,
   pub access_evaluator: Option<usize>,
   pub windows_restart_script: Option<usize>,
   pub pipewire_buffer: Option<PipeWireBuffer>,
   pub member_list_resync: Option<MemberListResync>,
   pub staff: Option<StaffField>,
   pub settings_label: Option<SettingsLabel>,
   pub settings_visibility: Option<usize>,
   pub settings_section: Option<Section>,
   pub gpui: Option<Gpui>,
   pub gpui_layouts: Option<GpuiLayout>,
   pub modal: Option<Modal>,
   pub text_fields: Option<TextFields>,
   pub settings_layer: Option<usize>,
   pub composer_gift: Option<usize>,
   pub composer: Option<Composer>,
   pub message_row: Option<MessageRow>,
   pub message_body: Option<MessageBody>,
   pub optimistic_delete: Option<usize>,
   pub message_context_menu: Option<MessageContextMenu>,
   pub message_json: Option<MessageJson>,
   pub media_fetch: Option<usize>,
   pub emoji_check: Option<EmojiCheck>,
   pub typing_start: Option<usize>,
   pub va_scaler_lookup: Option<VaScalerSkip>,
   pub linux_primary_display: Option<LinuxPrimaryDisplay>,
   pub wayland_frame: Option<WaylandFrame>,
   pub window_title: Option<WindowTitle>,
   pub tray_app_name: Option<TrayAppName>,
   pub sni_title: Option<SniTitle>,
   pub tray_tooltip: Option<TrayTooltip>,
   pub tray_header: Option<TrayHeader>,
}

struct PreResolved {
   key: (usize, usize),
   sigs: Arc<DesktopSigs>,
}

static PRE_RESOLVED: Mutex<Option<PreResolved>> = Mutex::new(None);

/// Installs pre-resolved signatures for `image` so every desktop locator
/// called during startup resolves directly from memory.
pub fn install_preresolved(image: &Image<'_>, sigs: DesktopSigs) {
   let key = image_key(image);
   *PRE_RESOLVED.lock().unwrap_or_else(PoisonError::into_inner) = Some(PreResolved {
      key,
      sigs: Arc::new(sigs),
   });
}

/// Drops any installed pre-resolved signatures after startup completes.
pub fn clear_preresolved() {
   *PRE_RESOLVED.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

fn preresolved<T>(image: &Image<'_>, pick: impl FnOnce(&DesktopSigs) -> Option<T>) -> Option<T> {
   let key = image_key(image);
   let sigs = {
      let guard = PRE_RESOLVED.lock().unwrap_or_else(PoisonError::into_inner);
      guard
         .as_ref()
         .filter(|entry| entry.key == key)
         .map(|entry| Arc::clone(&entry.sigs))
   }?;
   pick(&sigs)
}

pub(crate) fn cached_gateway(image: &Image<'_>) -> Option<GatewayRegistry> {
   preresolved(image, |s| s.gateway.clone())
}

pub(crate) fn cached_http(image: &Image<'_>) -> Option<DesktopHttpTransport> {
   preresolved(image, |s| s.http.clone())
}

/// `mov [base + d], ptr; lea vt, [rip + vtable]; mov [base + d + 8], vt`,
/// storing an `Rc<dyn Fn>`, and the `mov ecx, size` of the return copy that
/// may follow within 16 bytes.
fn rc_store(code: &[u8]) -> Option<(usize, Option<usize>)> {
   // `mov [base + disp], src` as `(base, src, disp, len)`.
   let mem = |at: usize| -> Option<(u8, u8, usize, usize)> {
      let (rex, op, modrm) = (*code.get(at)?, *code.get(at + 1)?, *code.get(at + 2)?);
      if rex & 0xFA != 0x48 || op != 0x89 || modrm & 7 == 4 {
         return None;
      }
      let (base, src) = (
         (rex & 1) << 3 | modrm & 7,
         (rex >> 2 & 1) << 3 | modrm >> 3 & 7,
      );
      match modrm >> 6 {
         1 => Some((base, src, usize::from(*code.get(at + 3)?), 4)),
         2 => {
            let disp = code.get(at + 3..at + 7)?;
            Some((
               base,
               src,
               u32::from_le_bytes(disp.try_into().ok()?) as usize,
               7,
            ))
         },
         _ => None,
      }
   };
   (0..code.len()).find_map(|at| {
      let (base, _, field, len) = mem(at)?;
      let lea = at + len;
      let [rex, 0x8D, modrm] = *code.get(lea..lea + 3)? else {
         return None;
      };
      if rex & 0xFB != 0x48 || modrm & 0xC7 != 0x05 {
         return None;
      }
      let vtable = (rex >> 2 & 1) << 3 | modrm >> 3 & 7;
      let (base2, src2, next, len2) = mem(lea + 7)?;
      if base2 != base || src2 != vtable || next != field + 8 {
         return None;
      }
      let tail = code.get(lea + 7 + len2..).unwrap_or_default();
      let tail = &tail[..tail.len().min(16)];
      let copy = tail
         .windows(5)
         .find(|w| w[0] == 0xB9)
         .filter(|_| tail.windows(2).any(|w| w == [0xF3, 0xA4]))
         .map(|w| u32::from_le_bytes([w[1], w[2], w[3], w[4]]) as usize);
      Some((field, copy))
   })
}

/// The main window options constructor and GPUI's borrowed title setter.
#[derive(Clone, Copy)]
pub struct WindowTitle {
   pub options: usize,
   pub options_head: Prologue,
   pub inline_title: usize,
   pub setter: usize,
   pub setter_head: Prologue,
}

/// Returns `(options_head, setter_head)` prologues for `abi`.
#[must_use]
pub const fn window_title_prologues(abi: Abi) -> (Prologue, Prologue) {
   let options_head = Prologues::of(abi).frame;
   let setter_head = match abi {
      Abi::SysV => Prologue {
         pattern: Pattern::new("41 57 41 56 41 55 41 54 53 48 83 EC ?? 49 89 D6"),
         len: 16,
      },
      Abi::Win64 => Prologue {
         pattern: Pattern::new("41 57 41 56 56 57 53 48 83 EC ?? 4C 89 C7"),
         len: 14,
      },
   };
   (options_head, setter_head)
}

fn initial_title_field(image: &Image<'_>, func: usize, abi: Abi) -> Option<usize> {
   let code = function_code(image, func, "window options").ok()?;
   let ins: Vec<_> = Decoder::with_ip(64, code, func as u64, DecoderOptions::NONE)
      .into_iter()
      .collect();
   let same_slot = |load: &Instruction, slot: &Instruction, offset: u64| {
      load.memory_base() == slot.memory_base()
         && load.memory_index() == Register::None
         && slot.memory_displacement64().checked_add(offset) == Some(load.memory_displacement64())
   };
   for args in ins.windows(7) {
      let [save, text, slot, length, pop, out, call] = args else {
         continue;
      };
      if save.mnemonic() != Mnemonic::Mov
         || save.op1_register() != abi.arg(0)
         || text.mnemonic() != Mnemonic::Lea
         || text.op0_register() != abi.arg(1)
         || !text.is_ip_rel_memory_operand()
         || length.mnemonic() != Mnemonic::Push
         || length.op0_kind() != OpKind::Immediate8to64
         || pop.mnemonic() != Mnemonic::Pop
         || pop.op0_register() != abi.arg(2)
         || slot.mnemonic() != Mnemonic::Lea
         || !matches!(slot.memory_base(), Register::RBP | Register::RSP)
         || slot.memory_index() != Register::None
         || out.mnemonic() != Mnemonic::Mov
         || out.op0_register() != abi.arg(0)
         || out.op1_register() != slot.op0_register()
         || call.mnemonic() != Mnemonic::Call
      {
         continue;
      }
      let len = usize::from(length.immediate8());
      if !matches!(len, 7 | 15)
         || !matches!(
            image.read(usize::try_from(text.ip_rel_memory_address()).ok()?, len),
            Some(b"Discord" | b"Discord Phoenix")
         )
      {
         continue;
      }
      // The constructor moves two adjacent vectors from that local into its return slot.
      let fields: Vec<_> = ins
         .windows(4)
         .skip_while(|copy| copy[0].ip() < call.next_ip())
         .filter_map(|copy| {
            let [a, b, x, y] = copy else { return None };
            if !copy.iter().all(|i| i.mnemonic() == Mnemonic::Movups)
               || a.op1_kind() != OpKind::Memory
               || b.op1_kind() != OpKind::Memory
               || !same_slot(a, slot, 0)
               || !same_slot(b, slot, 16)
               || x.op0_kind() != OpKind::Memory
               || y.op0_kind() != OpKind::Memory
               || a.op0_register() == b.op0_register()
               || x.op1_register() != a.op0_register()
               || y.op1_register() != b.op0_register()
               || x.memory_base() != save.op0_register()
               || x.memory_index() != Register::None
               || !same_slot(y, x, 16)
            {
               return None;
            }
            usize::try_from(x.memory_displacement64()).ok()
         })
         .collect();
      return one("inline window title", &fields).ok();
   }
   None
}

/// Locates the startup title beside the desktop ID and the platform dispatch
/// called by the dynamic window title formatter.
pub fn window_title(image: &Image<'_>) -> Found<WindowTitle> {
   if let Some(hit) = preresolved(image, |s| s.window_title) {
      return Ok(hit);
   }
   let abi = Abi::of(image);
   let (options_head, setter_head) = window_title_prologues(abi);
   let dispatch = match abi {
      Abi::SysV => Pattern::new(
         "49 89 F7 48 89 FB 48 8B BF ?? ?? ?? ?? 48 8B 83 ?? ?? ?? ?? FF 90 ?? ?? ?? ??",
      ),
      Abi::Win64 => Pattern::new(
         "48 89 D3 48 89 CE 48 8B 89 ?? ?? ?? ?? 48 8B 86 ?? ?? ?? ?? 48 8B 80 ?? ?? ?? ?? FF 15",
      ),
   };
   let functions = |text: &[u8]| -> HashSet<usize> {
      image
         .find_bytes(text)
         .into_iter()
         .flat_map(|ptr| lea_refs(image, ptr))
         .filter_map(|site| image.function_bounds(site).map(|bounds| bounds.0))
         .collect()
   };
   let options: Vec<_> = functions(b"com.discord.libdiscord")
      .into_iter()
      .filter(|&func| options_head.at(image, func))
      .filter_map(|func| Some((func, initial_title_field(image, func, abi)?)))
      .collect();
   let (options, inline_title) = one("main window title", &options)?;
   let mut setters = HashSet::new();
   for formatter in functions(b" - Discord") {
      for caller in callers(image, formatter) {
         let Ok(code) = function_code(image, caller, "window title update") else {
            continue;
         };
         for (_, target) in calls_in(image, caller, code.len()) {
            if setter_head.at(image, target)
               && image
                  .read(target + setter_head.len, 36)
                  .is_some_and(|code| dispatch.matches_at(code, 0))
            {
               setters.insert(target);
            }
         }
      }
   }
   let setter = one(
      "platform window title setter",
      &setters.into_iter().collect::<Vec<_>>(),
   )?;
   Ok(WindowTitle {
      options,
      options_head,
      inline_title,
      setter,
      setter_head,
   })
}

/// The field a `SharedString` setter replaces: `movzx eax, byte [reg + d];
/// cmp al, 0xff; ...; cmp al, 0x19`, the drop of the old value.
fn shared_string_setter(code: &[u8]) -> Option<usize> {
   (0..code.len()).find_map(|at| {
      let w = code.get(at..at + 9)?;
      if w[0..2] != [0x0F, 0xB6] || w[2] & 0xF8 != 0x80 || w[2] == 0x84 || w[7..9] != [0x3C, 0xFF] {
         return None;
      }
      let after = code.get(at + 9..(at + 21).min(code.len()))?;
      after
         .windows(2)
         .any(|w| w == [0x3C, 0x19])
         .then(|| u32::from_le_bytes([w[3], w[4], w[5], w[6]]) as usize)
   })
}

/// Offsets of `mov byte [reg + d8], 0xff` stores, a `None` written into an
/// `Option<SharedString>`.
fn none_stores(code: &[u8]) -> Vec<usize> {
   code
      .windows(4)
      .filter(|w| w[0] == 0xC6 && w[1] & 0xF8 == 0x40 && w[1] != 0x44 && w[3] == 0xFF)
      .map(|w| usize::from(w[2]))
      .collect()
}

/// Offsets of `lea reg, [base + d8]` followed within 16 bytes by
/// `mov byte [reg], 0xff`, the same `None` store where the build keeps the
/// slot's address to pass it to a drop call first.
fn none_stores_through(code: &[u8]) -> Vec<usize> {
   (0..code.len())
      .filter_map(|at| {
         let [rex, 0x8D, modrm, ..] = *code.get(at..at + 5)? else {
            return None;
         };
         if rex & 0xF8 != 0x48 || modrm & 0xC0 != 0x40 {
            return None;
         }
         let (disp, len) = if modrm & 7 == 4 {
            (code[at + 4], 5)
         } else {
            (code[at + 3], 4)
         };
         let dst = modrm >> 3 & 7;
         if dst == 4 || dst == 5 {
            return None;
         }
         let store: &[u8] = if rex & 4 == 0 {
            &[0xC6, dst, 0xFF]
         } else {
            &[0x41, 0xC6, dst, 0xFF]
         };
         let after = code.get(at + len..(at + len + 16).min(code.len()))?;
         after
            .windows(store.len())
            .enumerate()
            .any(|(pos, w)| {
               w == store && (rex & 4 != 0 || pos == 0 || after[pos - 1] & 0xF0 != 0x40)
            })
            .then_some(usize::from(disp))
      })
      .collect()
}

/// The 32-bit immediate after the first `prefix`.
fn imm_after(code: &[u8], prefix: &[u8]) -> Option<usize> {
   let at = code.windows(prefix.len()).position(|w| w == prefix)? + prefix.len();
   let imm = code.get(at..at + 4)?;
   Some(u32::from_le_bytes(imm.try_into().ok()?) as usize)
}

fn function_code<'a>(image: &'a Image<'_>, func: usize, name: &str) -> Found<&'a [u8]> {
   let (start, end) = image
      .function_bounds(func)
      .ok_or_else(|| format!("{name} has no unwind entry"))?;
   image
      .read(start, end - start)
      .ok_or_else(|| format!("{name} is unmapped"))
}

fn fits(name: &str, size: usize, cap: usize) -> Found<usize> {
   if size == 0 || size > cap {
      return Err(format!(
         "{name} is {size:#x} bytes, the runtime reserves {cap:#x}"
      ));
   }
   Ok(size)
}

fn imm32(image: &Image<'_>, at: usize) -> Option<usize> {
   image.read_u32(at).map(|value| value as usize)
}

fn rel32_target(image: &Image<'_>, field: usize) -> Option<usize> {
   let rel = image.read_u32(field)?.cast_signed();
   (field + 4).checked_add_signed(rel as isize)
}

/// Starts of the `lea reg, [rip + target]` instructions, in address order.
pub(crate) fn lea_refs(image: &Image<'_>, target: usize) -> Vec<usize> {
   ref_indexes(image).leas.sites(target).collect()
}

/// [`lea_refs`] for every target.
fn lea_refs_many(image: &Image<'_>, targets: &[usize]) -> HashMap<usize, Vec<usize>> {
   let indexes = ref_indexes(image);
   targets
      .iter()
      .map(|&target| (target, indexes.leas.sites(target).collect::<Vec<_>>()))
      .filter(|(_, sites)| !sites.is_empty())
      .collect()
}

/// The functions that call `callee`.
fn callers(image: &Image<'_>, callee: usize) -> HashSet<usize> {
   ref_indexes(image)
      .calls
      .sites(callee)
      .filter_map(|site| Some(image.function_bounds(site)?.0))
      .collect()
}

/// Calls in `[start, start + len)` to what looks like a function entry, in
/// order.
fn calls_in(image: &Image<'_>, start: usize, len: usize) -> Vec<(usize, usize)> {
   let Some(bytes) = image.read(start, len) else {
      return Vec::new();
   };
   // A `call rel32` decoded at the wrong offset lands anywhere in `.text`, so
   // its target must also open like a function, and not sit inside one the
   // unwind table bounds. Linux build 2233's TesterUpdates page holds such a
   // false call into the middle of a function right before `ActionRow`.
   let entry = |target: usize| {
      if image
         .function_bounds(target)
         .is_some_and(|(start, _)| start != target)
      {
         return false;
      }
      image.is_function(target)
         || image.read(target, 1).is_some_and(|first| {
            matches!(
               first[0],
               0xE9
                  | 0x48
                  | 0x4C
                  | 0x40
                  | 0x41
                  | 0x55
                  | 0x53
                  | 0x56
                  | 0x57
                  | 0x89
                  | 0x8B
                  | 0xB8
                  | 0x31
                  | 0x33
            )
         })
   };
   let mut out = Vec::new();
   let mut idx = 0;
   while idx < bytes.len() {
      if let Some((size, target)) = call_target(image, &bytes[idx..], start + idx)
         && image.is_code(target)
         && (bytes[idx] == 0xFF || entry(target))
      {
         out.push((start + idx, target));
         idx += size;
         continue;
      }
      idx += 1;
   }
   out
}

/// Target address of a RIP-relative memory operand or direct near branch.
fn instruction_target(ins: &Instruction) -> Option<usize> {
   if ins.is_ip_rel_memory_operand() {
      usize::try_from(ins.ip_rel_memory_address()).ok()
   } else if ins.near_branch_target() != 0 {
      usize::try_from(ins.near_branch_target()).ok()
   } else {
      None
   }
}

/// The calls `func` makes before its first `ret`, a tail jump to another
/// function counting as the last. ELF builds place their unwind landing pads
/// after the `ret`, where Win64 keeps them out of line.
fn straight_calls(image: &Image<'_>, func: usize) -> Vec<(usize, usize)> {
   let Ok(code) = function_code(image, func, "") else {
      return Vec::new();
   };
   let body = func..func + code.len();
   let mut decoder = Decoder::with_ip(64, code, func as u64, DecoderOptions::NONE);
   let mut end_addr = None;
   while decoder.can_decode() {
      let ins = decoder.decode();
      if ins.is_invalid() {
         break;
      }
      // A jump inside the function is a branch of it, not where it ends.
      let is_ret = ins.mnemonic() == Mnemonic::Ret && ins.op_count() == 0;
      let is_tail_jmp = ins.mnemonic() == Mnemonic::Jmp
         && instruction_target(&ins).is_none_or(|target| !body.contains(&target));
      if is_ret || is_tail_jmp {
         end_addr = usize::try_from(ins.ip()).ok();
         break;
      }
   }
   let mut calls = calls_in(image, func, end_addr.map_or(code.len(), |addr| addr - func));
   if let Some(addr) = end_addr
      && let Some(target) = jump_target(image, &code[addr - func..], addr)
      && image.is_function(target)
   {
      calls.push((addr, target));
   }
   calls
}

/// Whether `a` and `b` run the same instructions up to their first `ret`.
/// ELF builds fold no identical functions, so a generic can exist twice.
fn same_code(image: &Image<'_>, a: usize, b: usize) -> bool {
   #[derive(PartialEq, Eq)]
   enum Op {
      Local(Code, usize, usize),
      Inst(Instruction),
   }

   let body = |func: usize| -> Option<Vec<Op>> {
      let code = function_code(image, func, "").ok()?;
      // Branches inside the function compare by their offset from its start.
      let local = func..func + code.len();
      let mut decoder = Decoder::with_ip(64, code, func as u64, DecoderOptions::NONE);
      let mut ops = Vec::new();
      for _ in 0..0x100 {
         if !decoder.can_decode() {
            break;
         }
         let ins = decoder.decode();
         if ins.is_invalid() {
            return None;
         }
         if ins.mnemonic() == Mnemonic::Ret && ins.op_count() == 0 {
            return Some(ops);
         }
         if let Some(target) = instruction_target(&ins).filter(|target| local.contains(target)) {
            ops.push(Op::Local(ins.code(), ins.len(), target - func));
         } else {
            ops.push(Op::Inst(ins));
         }
      }
      None
   };
   body(a).is_some_and(|ops| Some(ops) == body(b))
}

/// The distinct code targets of calls in `[start, end)`.
pub(crate) fn callees(image: &Image<'_>, start: usize, end: usize) -> Vec<usize> {
   let Some(bytes) = image.read(start, end.saturating_sub(start)) else {
      return Vec::new();
   };
   let mut out = Vec::new();
   for idx in 0..bytes.len() {
      if let Some((_, target)) = call_target(image, &bytes[idx..], start + idx)
         && image.is_code(target)
         && !out.contains(&target)
      {
         out.push(target);
      }
   }
   out
}

/// The function `ClientAccessGate` reads through, which the runtime makes
/// answer "no gate". Its one small caller is `signed_in && access(..) != 2`.
pub fn access_gate(image: &Image<'_>) -> Found<usize> {
   if let Some(hit) = preresolved(image, |s| s.access_gate) {
      return Ok(hit);
   }
   // The `call`'s offset in each: SysV aligns the stack with `push rax` first.
   let (caller, call) = match Abi::of(image) {
      Abi::Win64 => (
         Pattern::new("83 79 ?? 03 75 0C E8 ?? ?? ?? ?? 3C 02 0F 95 C0 EB 02 31 C0"),
         6,
      ),
      Abi::SysV => (
         Pattern::new("83 7F ?? 03 75 ?? 50 E8 ?? ?? ?? ?? 3C 02 0F 95 C0 48 83 C4 08 C3"),
         7,
      ),
   };
   let caller = one("access gate caller", &image.scan(caller))?;
   let access = rel32_target(image, caller + call + 1).ok_or("access gate call does not decode")?;
   if image.is_code(access) {
      Ok(access)
   } else {
      Err(format!(
         "access gate call at {:#x} leaves the code",
         caller + call
      ))
   }
}

/// The client access evaluator referenced through the `2026-11-phoenix-app-access`
/// experiment table.
///
/// Returning `Some(true)` (`1`) keeps DM notifications and sounds active without
/// tripping the client access gate.
pub fn access_evaluator(image: &Image<'_>) -> Found<usize> {
   const EXPERIMENT: &[u8] = b"2026-11-phoenix-app-access";
   if let Some(hit) = preresolved(image, |s| s.access_evaluator) {
      return Ok(hit);
   }
   let width = image.pointer_width;
   let slots: Vec<usize> = image
      .find_bytes(EXPERIMENT)
      .into_iter()
      .flat_map(|string| image.pointers_to(string))
      .filter(|&slot| image.read_usize(slot + width) == Some(EXPERIMENT.len()))
      .collect();
   if slots.is_empty() {
      return Err("access evaluator experiment slot not found".to_owned());
   }

   let indexes = ref_indexes(image);
   let mut functions = Vec::new();
   for &slot in &slots {
      for site in indexes.leas.sites(slot) {
         if matches!(image.read(site, 1), Some(&[0x48 | 0x4C]))
            && let Some(func) = image.function_containing(site)
         {
            functions.push(func);
         }
      }
   }
   for segment in image.segments.iter().filter(|segment| segment.executable) {
      let bytes = &segment.bytes;
      for pos in memchr::memchr_iter(0x8B, bytes) {
         let Some(&modrm) = bytes.get(pos + 1) else {
            continue;
         };
         if modrm & 0xC7 != 0x05 {
            continue;
         }
         let (Some(&rex), Some(disp)) = (
            pos.checked_sub(1).and_then(|at| bytes.get(at)),
            bytes.get(pos + 2..pos + 6),
         ) else {
            continue;
         };
         if !matches!(rex, 0x48 | 0x4C) {
            continue;
         }
         let disp = i32::from_le_bytes([disp[0], disp[1], disp[2], disp[3]]);
         if let Some(target) = (segment.addr + pos + 6).checked_add_signed(disp as isize)
            && slots.contains(&target)
            && let Some(func) = image.function_containing(segment.addr + pos - 1)
         {
            functions.push(func);
         }
      }
   }
   functions.sort_unstable();
   functions.dedup();
   one("access evaluator", &functions)
}

/// Static `{ ptr, len }` slice holding the tray app name (`"Discord"` or
/// `"Discord Phoenix"`).
#[derive(Clone, Copy, Debug)]
pub struct TrayAppName {
   pub slot: usize,
   pub string: usize,
   pub len: usize,
   pub menu_fn: usize,
}

/// Linux `StatusNotifierItem::title` leaf thunk, its GOT slot, and Discord's
/// `String::from(&str)` helper it tail-calls.
#[derive(Clone, Copy, Debug)]
pub struct SniTitle {
   pub func: usize,
   pub got_slot: usize,
   pub clone_fn: usize,
}

/// Windows tray tooltip setter and Discord's `String::from(&str)` helper.
#[derive(Clone, Copy)]
pub struct TrayTooltip {
   pub setter: usize,
   pub prologue: Prologue,
   pub string_from: Option<usize>,
}

/// Windows tray menu `Vec::push` used to add the disabled header item.
#[derive(Clone, Copy)]
pub struct TrayHeader {
   pub menu_push: usize,
   pub prologue: Prologue,
}

const TRAY_APP_NAMES: [&[u8]; 2] = [b"Discord Phoenix", b"Discord"];

/// Locates the static `{ ptr, len }` app name slice loaded just before
/// `"SystemTray.SYSTEM_TRAY_QUIT_APP"`.
pub fn tray_app_name(image: &Image<'_>) -> Found<TrayAppName> {
   const QUIT_KEY: &[u8] = b"SystemTray.SYSTEM_TRAY_QUIT_APP";
   if let Some(hit) = preresolved(image, |s| s.tray_app_name) {
      return Ok(hit);
   }
   let width = image.pointer_width;
   let keys = image.find_bytes(QUIT_KEY);
   if keys.is_empty() {
      return Err("SystemTray.SYSTEM_TRAY_QUIT_APP not found".to_owned());
   }
   let mut found = Vec::new();
   for lea in lea_refs_many(image, &keys).into_values().flatten() {
      let Some((menu_fn, _)) = image.function_bounds(lea) else {
         continue;
      };
      let start = lea.saturating_sub(0x80).max(menu_fn);
      let Some(window) = image.read(start, lea - start) else {
         continue;
      };
      for (_, target) in rip_leas(window, start) {
         if target % width != 0 || image.is_code(target) {
            continue;
         }
         let (Some(ptr), Some(len)) = (image.read_usize(target), image.read_usize(target + width))
         else {
            continue;
         };
         if TRAY_APP_NAMES
            .iter()
            .any(|&name| len == name.len() && image.read(ptr, len) == Some(name))
         {
            found.push((target, ptr, len, menu_fn));
         }
      }
   }
   found.sort_unstable();
   found.dedup();
   let (slot, string, len, menu_fn) = one("tray app name", &found)?;
   Ok(TrayAppName {
      slot,
      string,
      len,
      menu_fn,
   })
}

/// Locates Linux `StatusNotifierItem::title` (`lea rsi, [name]; push len; pop
/// rdx; jmp clone_fn`) and its GOT slot.
pub fn sni_title(image: &Image<'_>, app_name: TrayAppName) -> Found<SniTitle> {
   if let Some(hit) = preresolved(image, |s| s.sni_title) {
      return Ok(hit);
   }
   let len_u8 = u8::try_from(app_name.len).map_err(|_| "tray app name too long")?;
   let rdx_loads = imm_loads(Register::RDX, len_u8);
   let lea_rsi = lea_rip(Register::RSI);
   let mut thunks = Vec::new();
   for lea in lea_refs(image, app_name.string) {
      let Some((start, end)) = image.function_bounds(lea) else {
         continue;
      };
      if start != lea || end - start > 0x20 {
         continue;
      }
      let Some(code) = image.read(start, end - start) else {
         continue;
      };
      if !code.starts_with(&lea_rsi) {
         continue;
      }
      let Some(load) = rdx_loads
         .iter()
         .find(|load| code[7..].starts_with(load.as_slice()))
      else {
         continue;
      };
      let jmp_off = 7 + load.len();
      if let Some(clone_fn) = jump_target(image, &code[jmp_off..], start + jmp_off)
         && image.is_code(clone_fn)
      {
         thunks.push((start, clone_fn));
      }
   }
   thunks.sort_unstable();
   thunks.dedup();
   let (func, clone_fn) = one("sni title thunk", &thunks)?;
   let got_slots: Vec<usize> = image
      .pointers_to(func)
      .into_iter()
      .filter(|&slot| {
         image
            .segments
            .iter()
            .any(|seg| seg.writable && seg.contains(slot))
      })
      .collect();
   let got_slot = one("sni title GOT slot", &got_slots)?;
   Ok(SniTitle {
      func,
      got_slot,
      clone_fn,
   })
}

/// `PipeWire` stream shrink policy and the audio pipeline's initial buffer target.
#[derive(Clone, Copy, Debug)]
pub struct PipeWireBuffer {
   pub shrink: usize,
   pub target: usize,
}

const RESYNC_COOLDOWN_MS: u64 = 30_000;
const MAX_MEMBER_LIST_OFFSET: usize = 0x1000;
/// Length of an indirect RIP-relative jump followed by its 64-bit destination.
pub const MEMBER_LIST_JUMP_LEN: usize = 14;

fn member_function<'a>(image: &'a Image<'_>, site: usize) -> Option<(usize, &'a [u8])> {
   let (start, end) = image.function_bounds(site)?;
   let len = end.checked_sub(start)?;
   // Limit scratch space when walking untrusted unwind entries.
   if start == 0 || len == 0 || len > 64 * 1024 || !(start..end).contains(&site) {
      return None;
   }
   let code = image.segments.iter().find_map(|seg| {
      let offset = start.checked_sub(seg.addr)?;
      if !seg.executable {
         return None;
      }
      seg.bytes.get(offset..offset.checked_add(len)?)
   })?;
   Some((start, code))
}

fn member_call(image: &Image<'_>, code: &[u8], start: usize, ins: &Instruction) -> Option<usize> {
   let ip = usize::try_from(ins.ip()).ok()?;
   let _ = ip.checked_add(ins.len().max(6))?;
   let body = code.get(ip.checked_sub(start)?..)?;
   let target = match ins.mnemonic() {
      Mnemonic::Call => {
         let (size, callee) = call_target(image, body, ip)?;
         (size == ins.len()).then_some(callee)?
      },
      Mnemonic::Jmp => {
         let target = jump_target(image, body, ip)?;
         if (start..start.checked_add(code.len())?).contains(&target) {
            return None;
         }
         target
      },
      _ => return None,
   };
   image.is_code(target).then(|| {
      target
         .checked_add(8)
         .map_or(target, |_| follow_jump(image, target))
   })
}

fn decoded(code: &[u8], start: usize) -> Vec<Instruction> {
   Decoder::with_ip(64, code, start as u64, DecoderOptions::NONE)
      .into_iter()
      .collect()
}

fn reg_imm(ins: &Instruction, mnemonic: Mnemonic, reg: Register, value: u64) -> bool {
   ins.mnemonic() == mnemonic
      && ins.op0_register() == reg
      && ins.try_immediate(1).ok() == Some(value)
}

fn reg_pair(ins: &Instruction, mnemonic: Mnemonic, dst: Register, src: Register) -> bool {
   ins.mnemonic() == mnemonic && ins.op0_register() == dst && ins.op1_register() == src
}

fn is_low_gpr8(reg: Register) -> bool {
   reg.is_gpr8()
      && !matches!(
         reg,
         Register::AH | Register::BH | Register::CH | Register::DH
      )
}

fn no_inner_refs(ins: &[Instruction], lo: u64, hi: u64) -> bool {
   ins.iter().all(|op| {
      let target = op.near_branch_target();
      let rip = op
         .is_ip_rel_memory_operand()
         .then(|| op.ip_rel_memory_address());
      !(lo..hi).contains(&target) && !rip.is_some_and(|addr| (lo..hi).contains(&addr))
   })
}

fn strip_some_tag(tail: &[Instruction]) -> Option<&[Instruction]> {
   match tail {
      [tag, rest @ ..] if reg_imm(tag, Mnemonic::Mov, Register::EAX, 1) => Some(rest),
      [push, pop, rest @ ..]
         if push.mnemonic() == Mnemonic::Push
            && push.try_immediate(0).ok() == Some(1)
            && pop.mnemonic() == Mnemonic::Pop
            && pop.op0_register() == Register::RAX =>
      {
         Some(rest)
      },
      _ => None,
   }
}

fn plain_field(ins: &Instruction, base: Register) -> Option<usize> {
   let offset = usize::try_from(ins.memory_displacement64()).ok()?;
   (ins.memory_base() == base
      && base.is_gpr64()
      && ins.memory_index() == Register::None
      && ins.segment_prefix() == Register::None
      && offset < MAX_MEMBER_LIST_OFFSET)
      .then_some(offset)
}

fn unique_patch<'a>(mut sites: impl Iterator<Item = &'a Instruction>) -> Option<CodePatch> {
   let site = sites.next()?;
   if sites.next().is_some() {
      return None;
   }
   let addr = usize::try_from(site.ip()).ok()?;
   let len = u8::try_from(site.len()).ok()?;
   ((1..=15).contains(&len) && addr.checked_add(usize::from(len)).is_some())
      .then_some(CodePatch { addr, len })
}

#[derive(Clone, Copy)]
enum RetryCap {
   Throttle,
   Delay,
}

fn decode_retry_cap(code: &[u8], start: usize, cap: RetryCap) -> Option<CodePatch> {
   let ins = decoded(code, start);
   if ins.iter().any(Instruction::is_invalid) {
      return None;
   }
   unique_patch(ins.iter().enumerate().filter_map(|(i, cmp)| {
      let reg = cmp.op0_register();
      let [branch, tail @ ..] = ins.get(i + 1..)? else {
         return None;
      };
      if !reg.is_gpr32()
         || !reg_imm(cmp, Mnemonic::Cmp, reg, 2)
         || branch.mnemonic() != Mnemonic::Ja
      {
         return None;
      }
      let (tagged_before, tail) = match cap {
         RetryCap::Throttle => (false, tail),
         RetryCap::Delay => strip_some_tag(tail).map_or((false, tail), |rest| (true, rest)),
      };
      let [test, zero, rest @ ..] = tail else {
         return None;
      };
      if !reg_pair(test, Mnemonic::Test, reg, reg) || zero.mnemonic() != Mnemonic::Je {
         return None;
      }
      let rest = match cap {
         RetryCap::Throttle => rest,
         RetryCap::Delay if tagged_before => rest,
         RetryCap::Delay => strip_some_tag(rest)?,
      };
      let last = match (cap, rest) {
         (RetryCap::Throttle, [clear, elapsed, clamp, ms, result, ..]) => {
            let dst = clear.op0_register();
            if dst.is_gpr32()
               && reg_pair(clear, Mnemonic::Xor, dst, dst)
               && elapsed.mnemonic() == Mnemonic::Sub
               && elapsed.op0_register().is_gpr64()
               && elapsed.op0_register() != dst.full_register()
               && elapsed.op1_kind() == OpKind::Memory
               && elapsed.memory_size() == MemorySize::UInt64
               && reg_pair(
                  clamp,
                  Mnemonic::Cmovae,
                  dst.full_register(),
                  elapsed.op0_register(),
               )
               && reg_imm(ms, Mnemonic::Cmp, dst.full_register(), RESYNC_COOLDOWN_MS)
               && result.mnemonic() == Mnemonic::Setae
               && result.op0_register() == Register::AL
            {
               result
            } else {
               return None;
            }
         },
         (RetryCap::Delay, [clear, ms, sub, clamp, ..])
            if reg_pair(clear, Mnemonic::Xor, Register::EDX, Register::EDX)
               && ms.op0_register().is_gpr32()
               && ms.op0_register() != Register::EDX
               && reg_imm(ms, Mnemonic::Mov, ms.op0_register(), RESYNC_COOLDOWN_MS)
               && sub.mnemonic() == Mnemonic::Sub
               && sub.op0_register() == ms.op0_register().full_register()
               && sub.op1_register().is_gpr64()
               && sub.op1_register() != sub.op0_register()
               && sub.op1_register() != Register::RDX
               && reg_pair(clamp, Mnemonic::Cmovae, Register::RDX, sub.op0_register()) =>
         {
            clamp
         },
         _ => return None,
      };
      let branch_dest = branch.near_branch_target();
      let zero_dest = zero.near_branch_target();
      (branch_dest != zero_dest
         && no_inner_refs(&ins, branch.ip().saturating_add(1), branch.next_ip())
         && [branch_dest, zero_dest].into_iter().all(|dest| {
            dest > last.ip() && ins.binary_search_by_key(&dest, Instruction::ip).is_ok()
         }))
      .then_some(branch)
   }))
}

fn decode_clear_anchored(code: &[u8], start: usize) -> Option<(CodePatch, usize)> {
   let ins = decoded(code, start);
   if ins.iter().any(Instruction::is_invalid) {
      return None;
   }
   let mut found = None;
   for pair in ins.windows(2) {
      let (load, store) = (&pair[0], &pair[1]);
      let base = load.memory_base();
      let Some(offset) = plain_field(load, base) else {
         continue;
      };
      let byte_load = match load.mnemonic() {
         Mnemonic::Movzx => load.op0_register().is_gpr32() || load.op0_register().is_gpr64(),
         Mnemonic::Mov => load.op0_register().is_gpr8(),
         _ => false,
      };
      if !(byte_load
         && load.op1_kind() == OpKind::Memory
         && offset != 0
         && load.memory_size() == MemorySize::UInt8
         && load.op0_register().full_register() != base
         && !matches!(base, Register::RBP | Register::RSP)
         && store.mnemonic() == Mnemonic::Mov
         && store.op0_kind() == OpKind::Memory
         && plain_field(store, base) == Some(offset)
         && store.memory_size() == MemorySize::UInt8
         && store.try_immediate(1).ok() == Some(0)
         && no_inner_refs(&ins, store.ip().saturating_add(1), store.next_ip()))
      {
         continue;
      }
      let patch = unique_patch(std::iter::once(store))?;
      if found.replace((patch, offset)).is_some() {
         return None;
      }
   }
   found
}

fn decode_anchored_check(code: &[u8], start: usize, anchored_offset: usize) -> Option<CodePatch> {
   let ins = decoded(code, start);
   if anchored_offset == 0 || ins.iter().any(Instruction::is_invalid) {
      return None;
   }
   unique_patch(ins.iter().enumerate().filter_map(|(i, cmp)| {
      let jne = ins.get(i + 1)?;
      let base = cmp.memory_base();
      if cmp.mnemonic() != Mnemonic::Cmp
         || cmp.op0_kind() != OpKind::Memory
         || cmp.memory_size() != MemorySize::UInt8
         || !base.is_gpr64()
         || matches!(base, Register::RBP | Register::RSP)
         || plain_field(cmp, base) != Some(anchored_offset)
         || cmp.try_immediate(1).ok() != Some(0)
         || jne.mnemonic() != Mnemonic::Jne
      {
         return None;
      }
      let abort = jne.near_branch_target();
      if ins.binary_search_by_key(&abort, Instruction::ip).is_err()
         || !no_inner_refs(&ins, jne.ip().saturating_add(1), jne.next_ip())
      {
         return None;
      }
      // Require the preceding null and epoch guards jumping to the same abort label.
      let rev_jne = ins.get(i.checked_sub(1)?)?;
      let rev_cmp = ins.get(i.checked_sub(2)?)?;
      let rev_mem = (rev_cmp.op0_kind() == OpKind::Memory
         && rev_cmp.op1_kind() == OpKind::Register)
         || (rev_cmp.op1_kind() == OpKind::Memory && rev_cmp.op0_kind() == OpKind::Register);
      let rev_off = plain_field(rev_cmp, base)?;
      if rev_jne.mnemonic() != Mnemonic::Jne
         || rev_jne.near_branch_target() != abort
         || rev_cmp.mnemonic() != Mnemonic::Cmp
         || !rev_mem
         || rev_cmp.memory_size() != MemorySize::UInt64
         || rev_off == anchored_offset
      {
         return None;
      }
      let lo = i.saturating_sub(8);
      let null_guard = (lo..i.saturating_sub(2)).any(|j| {
         reg_pair(&ins[j], Mnemonic::Test, base, base)
            && ins[j + 1..i.saturating_sub(2)]
               .iter()
               .take(2)
               .any(|op| op.mnemonic() == Mnemonic::Je && op.near_branch_target() == abort)
      });
      null_guard.then_some(jne)
   }))
}

fn tests_clear_result(tail: &[Instruction]) -> bool {
   let mut result = None;
   for ins in tail.iter().take(4) {
      match ins.mnemonic() {
         Mnemonic::Nop => {},
         Mnemonic::Mov
            if ins.op1_kind() == OpKind::Register
               && ((ins.op1_register() == Register::EAX && ins.op0_register().is_gpr32())
                  || (ins.op1_register() == Register::AL && is_low_gpr8(ins.op0_register()))) =>
         {
            result = Some(ins.op0_register().full_register());
         },
         Mnemonic::Movzx
            if ins.op1_kind() == OpKind::Register
               && ins.op1_register() == Register::AL
               && (ins.op0_register().is_gpr32() || ins.op0_register().is_gpr64()) =>
         {
            result = Some(ins.op0_register().full_register());
         },
         Mnemonic::Cmp => {
            let reg = ins.op0_register();
            return (reg == Register::AL
               || (is_low_gpr8(reg) && Some(reg.full_register()) == result))
               && ins.try_immediate(1).ok() == Some(2);
         },
         _ => return false,
      }
   }
   false
}

fn range_body(abi: Abi, ins: &[Instruction]) -> Option<(Register, &[Instruction])> {
   let [push, body @ .., pop, ret] = ins else {
      return None;
   };
   let span = push.op0_register();
   if push.mnemonic() != Mnemonic::Push
      || !span.is_gpr64()
      || span == Register::RSP
      || abi.volatile().contains(&span)
      || pop.mnemonic() != Mnemonic::Pop
      || pop.op0_register() != span
      || ret.code() != Code::Retnq
   {
      return None;
   }
   let body = match abi {
      Abi::SysV => body,
      Abi::Win64 => {
         let [enter, body @ .., leave] = body else {
            return None;
         };
         let frame = enter.try_immediate(1).ok()?;
         if frame < 32
            || frame % 16 != 0
            || !reg_imm(enter, Mnemonic::Sub, Register::RSP, frame)
            || !reg_imm(leave, Mnemonic::Add, Register::RSP, frame)
         {
            return None;
         }
         body
      },
   };
   Some((span, body))
}

fn decode_incomplete_check(
   abi: Abi,
   code: &[u8],
   start: usize,
   resolve_call: impl Fn(&[u8], usize, usize) -> Option<usize>,
) -> Option<IncompleteRangeCheck> {
   let end = start.checked_add(code.len())?;
   let jump_end = start.checked_add(MEMBER_LIST_JUMP_LEN)?;
   if code.len() < MEMBER_LIST_JUMP_LEN {
      return None;
   }
   let ins = decoded(code, start);
   let (obj, first, last) = (abi.arg(0), abi.arg(1), abi.arg(2));
   let (span, body) = range_body(abi, &ins)?;
   let [
      save,
      load,
      one,
      dec,
      limit,
      clamp,
      copy,
      sub,
      valid,
      empty,
      skip,
      runs,
      call,
      twice,
      cmp,
      set,
   ] = body
   else {
      return None;
   };
   let saved = save.op0_register();
   let total_len_offset = plain_field(load, obj)?;
   let clamps_min = (reg_pair(limit, Mnemonic::Cmp, last, saved)
      && (reg_pair(clamp, Mnemonic::Cmovae, last, saved)
         || reg_pair(clamp, Mnemonic::Cmova, last, saved)))
      || (reg_pair(limit, Mnemonic::Cmp, saved, last)
         && (reg_pair(clamp, Mnemonic::Cmovbe, last, saved)
            || reg_pair(clamp, Mnemonic::Cmovb, last, saved)));
   if !saved.is_gpr64()
      || [obj, first, last, Register::RSP].contains(&saved)
      || !reg_pair(save, Mnemonic::Mov, saved, last)
      || load.mnemonic() != Mnemonic::Mov
      || load.op0_register() != last
      || load.op1_kind() != OpKind::Memory
      || !reg_imm(one, Mnemonic::Cmp, last, 1)
      || !reg_imm(dec, Mnemonic::Adc, last, u64::MAX)
      || !clamps_min
      || !reg_pair(copy, Mnemonic::Mov, span, last)
      || !reg_pair(sub, Mnemonic::Sub, span, first)
      || valid.mnemonic() != Mnemonic::Jae
      || valid.near_branch_target() != runs.ip()
      || !reg_pair(empty, Mnemonic::Xor, Register::EAX, Register::EAX)
      || skip.mnemonic() != Mnemonic::Jmp
      || skip.near_branch_target() != set.next_ip()
      || !no_inner_refs(&ins, (start as u64).saturating_add(1), jump_end as u64)
   {
      return None;
   }
   let runs_offset = match runs.mnemonic() {
      Mnemonic::Add if runs.op0_register() == obj => {
         usize::try_from(runs.try_immediate(1).ok()?).ok()?
      },
      Mnemonic::Lea if runs.op0_register() == obj => plain_field(runs, obj)?,
      _ => return None,
   };
   let ip = usize::try_from(call.ip()).ok()?;
   let at_most_half = (reg_pair(cmp, Mnemonic::Cmp, Register::RAX, span)
      && set.mnemonic() == Mnemonic::Setbe)
      || (reg_pair(cmp, Mnemonic::Cmp, span, Register::RAX) && set.mnemonic() == Mnemonic::Setae);
   if runs_offset >= MAX_MEMBER_LIST_OFFSET
      || total_len_offset.abs_diff(runs_offset) < size_of::<usize>()
      || call.mnemonic() != Mnemonic::Call
      || (call.is_ip_rel_memory_operand()
         && (start as u64..end as u64).contains(&call.ip_rel_memory_address()))
      || !(reg_pair(twice, Mnemonic::Add, Register::RAX, Register::RAX)
         || reg_imm(twice, Mnemonic::Shl, Register::RAX, 1))
      || !at_most_half
      || set.op0_register() != Register::AL
   {
      return None;
   }
   Some(IncompleteRangeCheck {
      func: start,
      total_len_offset,
      runs_offset,
      count_populated: resolve_call(code.get(ip.checked_sub(start)?..)?, ip, call.len())?,
   })
}

fn live_range_check(image: &Image<'_>, func: usize) -> Option<IncompleteRangeCheck> {
   let (start, code) = member_function(image, func)?;
   let end = start.checked_add(code.len())?;
   if func != start || code.len() < MEMBER_LIST_JUMP_LEN {
      return None;
   }
   decode_incomplete_check(Abi::of(image), code, start, |bytes, ip, call_len| {
      let _ = ip.checked_add(call_len.max(6))?;
      let (size, raw) = call_target(image, bytes, ip)?;
      if size != call_len {
         return None;
      }
      let target = raw.checked_add(8).map_or(raw, |_| follow_jump(image, raw));
      (target != 0
         && !(start..end).contains(&target)
         && image.is_code(target)
         && image.is_function(target))
      .then_some(target)
   })
}

fn patch_words_mapped(image: &Image<'_>, addr: usize, len: usize) -> bool {
   let Some(end) = addr.checked_add(len) else {
      return false;
   };
   if len == 0 {
      return false;
   }
   let last = (end - 1) & !7;
   let mut slot = addr & !7;
   loop {
      if image.read(slot, 8).is_none() {
         return false;
      }
      if slot == last {
         return true;
      }
      let Some(next) = slot.checked_add(8) else {
         return false;
      };
      slot = next;
   }
}

impl MemberListResync {
   #[must_use]
   pub const fn patches(self) -> [CodePatch; 4] {
      [
         self.throttle_cap,
         self.delay_cap,
         self.clear_anchored,
         self.anchored_check,
      ]
   }

   /// Recheck live instructions and resolved helper calls before trusting cached RVAs.
   #[must_use]
   pub fn matches(self, image: &Image<'_>) -> bool {
      let mut funcs = HashSet::from([
         self.incomplete_check.func,
         self.incomplete_check.count_populated,
      ]);
      if image.pointer_width != 8
         || funcs.len() != 2
         || live_range_check(image, self.incomplete_check.func) != Some(self.incomplete_check)
      {
         return false;
      }
      let mut ranges = [(0usize, 0usize); 5];
      let Some(jump_end) = self.incomplete_check.func.checked_add(MEMBER_LIST_JUMP_LEN) else {
         return false;
      };
      if !patch_words_mapped(image, self.incomplete_check.func, MEMBER_LIST_JUMP_LEN) {
         return false;
      }
      ranges[4] = (self.incomplete_check.func, jump_end);
      let mut anchored_offset = None;
      for (i, patch) in self.patches().into_iter().enumerate() {
         let Some((start, code)) = member_function(image, patch.addr) else {
            return false;
         };
         let site = match i {
            0 => decode_retry_cap(code, start, RetryCap::Throttle),
            1 => decode_retry_cap(code, start, RetryCap::Delay),
            2 => decode_clear_anchored(code, start).map(|(clear, off)| {
               anchored_offset = Some(off);
               clear
            }),
            _ => anchored_offset.and_then(|off| decode_anchored_check(code, start, off)),
         };
         let len = usize::from(patch.len);
         let Some(end) = patch.addr.checked_add(len) else {
            return false;
         };
         if !funcs.insert(start)
            || site != Some(patch)
            || !patch_words_mapped(image, patch.addr, len)
         {
            return false;
         }
         ranges[i] = (patch.addr, end);
      }
      let helper = self.incomplete_check.count_populated;
      ranges.iter().enumerate().all(|(i, &(a_start, a_end))| {
         !(a_start..a_end).contains(&helper)
            && ranges[i + 1..]
               .iter()
               .all(|&(b_start, b_end)| a_end <= b_start || b_end <= a_start)
      })
   }
}

pub fn member_list_resync(image: &Image<'_>) -> Found<MemberListResync> {
   if image.pointer_width != 8 {
      return Err("member list resync requires x86-64".to_owned());
   }
   if let Some(hit) = preresolved(image, |s| s.member_list_resync) {
      return Ok(hit);
   }
   let anchor = |needle: &[u8], name| {
      let mut funcs: Vec<_> = needle_leas(image, needle)
         .into_iter()
         .filter_map(|site| Some(image.function_bounds(site)?.0))
         .collect();
      funcs.sort_unstable();
      funcs.dedup();
      one(name, &funcs)
   };
   let root = anchor(b"resyncing incomplete member list", "resync_incomplete")?;
   let (_, code) = member_function(image, root)
      .filter(|&(start, _)| start == root)
      .ok_or("resync_incomplete unreadable")?;
   let ins = decoded(code, root);
   let mut clear = HashSet::new();
   let mut delay = Vec::new();
   let mut frontier = HashSet::new();
   for (i, op) in ins.iter().enumerate() {
      if let Some(callee) = member_call(image, code, root, op) {
         frontier.insert(callee);
         if op.mnemonic() == Mnemonic::Call && tests_clear_result(&ins[i + 1..]) {
            clear.insert(callee);
         }
      }
   }
   let mut clear_hits = Vec::new();
   let mut throttle_hits = Vec::new();
   let mut visited = HashSet::from([root]);
   // The watch scheduler reaches the delay calculation through two wrappers.
   for depth in 1..=3 {
      let mut next = HashSet::new();
      for callee in frontier {
         if !visited.insert(callee) {
            continue;
         }
         let Some((start, body)) = member_function(image, callee) else {
            continue;
         };
         if callee != start {
            continue;
         }
         if depth == 1
            && clear.contains(&callee)
            && let Some(site) = decode_clear_anchored(body, start)
         {
            clear_hits.push(site);
         }
         if memchr::memmem::find(body, &RESYNC_COOLDOWN_MS.to_le_bytes()[..4]).is_some() {
            if depth == 1
               && let Some(site) = decode_retry_cap(body, start, RetryCap::Throttle)
            {
               throttle_hits.push(site);
            }
            if let Some(site) = decode_retry_cap(body, start, RetryCap::Delay) {
               delay.push(site);
            }
         }
         if depth < 3 {
            for op in Decoder::with_ip(64, body, start as u64, DecoderOptions::NONE) {
               if let Some(target) = member_call(image, body, start, &op) {
                  next.insert(target);
               }
            }
         }
      }
      frontier = next;
   }
   let reason = anchor(b"half_unsynced", "check_incomplete_reason")?;
   let (_, body) = member_function(image, reason)
      .filter(|&(start, _)| start == reason)
      .ok_or("check_incomplete_reason unreadable")?;
   let callees: HashSet<_> = Decoder::with_ip(64, body, reason as u64, DecoderOptions::NONE)
      .into_iter()
      .filter_map(|op| member_call(image, body, reason, &op))
      .collect();
   let checks: Vec<_> = callees
      .into_iter()
      .filter_map(|func| live_range_check(image, func))
      .collect();
   let (clear_anchored, anchored_offset) = one("clear_anchored", &clear_hits)?;
   let anchored_check = decode_anchored_check(code, root, anchored_offset)
      .ok_or("anchored re-check in resync_incomplete not found")?;
   let result = MemberListResync {
      throttle_cap: one("resync_throttle", &throttle_hits)?,
      delay_cap: one("resync_delay", &delay)?,
      clear_anchored,
      anchored_check,
      incomplete_check: one("is_half_unsynced", &checks)?,
   };
   result
      .matches(image)
      .then_some(result)
      .ok_or_else(|| "overlapping or invalid member list sites".to_owned())
}

#[derive(Clone, Copy)]
pub struct MemberListMetadata {
   pub lookup: usize,
   pub watch_return: usize,
   pub prologue: Prologue,
   pub channel_index: usize,
   pub channel_location: usize,
   pub guild_offset: usize,
   pub overwrites: usize,
   pub overwrites_base: usize,
   pub account_tag: usize,
   pub account_id: usize,
   pub sync_len_offset: usize,
}

/// Follows the missing SYNC watch to its member list lookup and the channel
/// location and overwrite lookups used to derive the list key.
pub fn member_list_metadata(image: &Image<'_>) -> Found<MemberListMetadata> {
   if image.pointer_width != 8 {
      return Err("member list metadata requires x86-64".to_owned());
   }
   let windows = Abi::of(image) == Abi::Win64;
   let watch = if windows {
      Pattern::new(
         "E8 ?? ?? ?? ?? 90 49 89 C7 48 8B 55 ?? 4C 8B 45 ?? C6 85 ?? ?? ?? ?? 01 C6 85 ?? ?? ?? ?? 01 48 89 C1 E8 ?? ?? ?? ?? 90 84 C0 0F 84 ?? ?? ?? ?? 4D 85 FF 0F 84 ?? ?? ?? ?? 49 83 7F ?? 00",
      )
   } else {
      Pattern::new(
         "FF 15 ?? ?? ?? ?? 49 89 C4 48 8B B4 24 ?? ?? ?? ?? 48 8B 94 24 ?? ?? ?? ?? B3 01 48 89 C7 FF 15 ?? ?? ?? ?? 84 C0 0F 84 ?? ?? ?? ?? 4D 85 E4 0F 84 ?? ?? ?? ?? 49 83 7C 24 ?? 00",
      )
   };
   let anchors = image.find_bytes(b"resyncing missing member list SYNC");
   let sites = image
      .scan(watch)
      .into_iter()
      .filter_map(|site| {
         let (start, code) = member_function(image, site)?;
         let refs_anchor = decoded(code, start).iter().any(|op| {
            op.mnemonic() == Mnemonic::Lea
               && op.is_ip_rel_memory_operand()
               && usize::try_from(op.ip_rel_memory_address())
                  .is_ok_and(|address| anchors.contains(&address))
         });
         refs_anchor.then_some(site)
      })
      .collect::<Vec<_>>();
   let site = one("missing member list lookup call", &sites)?;
   let sync_len_offset = image
      .read(site + if windows { 60 } else { 57 }, 1)
      .map(|bytes| usize::from(bytes[0]))
      .filter(|offset| (8..=0x78).contains(offset) && offset % 8 == 0)
      .ok_or("member list sync length offset")?;
   let (call_len, lookup) = call_target(image, image.read(site, 6).ok_or("watch call")?, site)
      .ok_or("invalid member list lookup call")?;
   let prologue = if windows {
      Prologue {
         pattern: Pattern::new("41 57 41 56 41 55 41 54 56 57 55 53 48 81 EC ?? ?? ?? ??"),
         len: 19,
      }
   } else {
      Prologue {
         pattern: Pattern::new("55 41 57 41 56 41 55 41 54 53 48 81 EC ?? ?? ?? ??"),
         len: 17,
      }
   };
   let (start, code) = member_function(image, lookup).ok_or("member list lookup bounds")?;
   if start != lookup || !prologue.pattern.matches_at(code, 0) {
      return Err("member list lookup prologue changed".to_owned());
   }
   let (location, location_call, calc_call) = if windows {
      (
         Pattern::new(
            "48 81 C1 ?? ?? ?? ?? 48 8D 54 24 ?? E8 ?? ?? ?? ?? 48 85 C0 0F 84 ?? ?? ?? ?? 80 38 00 0F 84 ?? ?? ?? ?? 48 8B 48 ??",
         ),
         12,
         Pattern::new("E8 ?? ?? ?? ?? 83 7C 24 ?? 02 75 ??"),
      )
   } else {
      (
         Pattern::new(
            "48 81 C7 ?? ?? ?? ?? 48 8D B4 24 ?? ?? ?? ?? FF 15 ?? ?? ?? ?? 48 85 C0 0F 84 ?? ?? ?? ?? 80 38 00 0F 84 ?? ?? ?? ?? 48 8B 48 ??",
         ),
         15,
         Pattern::new("FF 15 ?? ?? ?? ?? 83 7C 24 ?? 02 75 ??"),
      )
   };
   let (loc, after, channel_location) = metadata_call(image, code, start, location, location_call)
      .ok_or("channel location lookup changed")?;
   let channel_index = imm32(image, start + loc + 3).ok_or("channel index offset")?;
   let guild_offset = usize::from(*code.get(after + 21).ok_or("channel guild offset")?);
   if guild_offset != 8 {
      return Err("channel location guild offset changed".to_owned());
   }
   let (_, _, calc) =
      metadata_call(image, code, start, calc_call, 0).ok_or("member list key lookup")?;
   let (_, calc_body) = member_function(image, calc).ok_or("member list key lookup bounds")?;
   let (overwrites, overwrites_base) = metadata_overwrites(image, calc, calc_body, windows)?;
   let (account_tag, account_id) = metadata_account(image, calc, calc_body, windows)?;
   Ok(MemberListMetadata {
      lookup,
      watch_return: site + call_len,
      prologue,
      channel_index,
      channel_location,
      guild_offset,
      overwrites,
      overwrites_base,
      account_tag,
      account_id,
      sync_len_offset,
   })
}

fn metadata_call(
   image: &Image<'_>,
   body: &[u8],
   base: usize,
   pattern: Pattern,
   offset: usize,
) -> Option<(usize, usize, usize)> {
   let [found] = *pattern.find_in(body).as_slice() else {
      return None;
   };
   let at = found + offset;
   let (len, target) = call_target(image, body.get(at..)?, base + at)?;
   (image.function_bounds(target)?.0 == target).then_some((found, at + len, target))
}

fn metadata_overwrites(
   image: &Image<'_>,
   calc: usize,
   calc_body: &[u8],
   windows: bool,
) -> Found<(usize, usize)> {
   const OVERWRITE_STRIDE: Pattern = Pattern::new("48 83 C0 E0 F6 41 11 04 48 8D 49 20 74");
   let (overwrites_call, call_offset, base_offset) = if windows {
      (
         Pattern::new("48 8D 8F ?? ?? ?? ?? 48 8B 10 4C 8B 40 08 49 89 D9 E8 ?? ?? ?? ?? 48 85 C0"),
         17,
         3,
      )
   } else {
      (
         Pattern::new("48 8B 30 48 8B 50 08 4C 89 F7 4C 89 F9 E8 ?? ?? ?? ?? 48 85 C0"),
         13,
         0,
      )
   };
   let (at, _, overwrites) = metadata_call(image, calc_body, calc, overwrites_call, call_offset)
      .ok_or("channel overwrite lookup changed")?;
   let overwrites_base = if windows {
      imm32(image, calc + at + base_offset).ok_or("channel overwrite store offset")?
   } else {
      0
   };
   let (_, overwrite_body) = member_function(image, overwrites).ok_or("overwrite lookup bounds")?;
   let slice_return = if windows {
      Pattern::new("48 89 C8 48 89 F2 0F 28 74 24 ??")
   } else {
      Pattern::new("48 89 C8 48 89 DA 48 81 C4 ?? ?? ?? ??")
   };
   if slice_return.find_in(overwrite_body).len() != 1 {
      return Err("channel overwrite slice return changed".to_owned());
   }
   let (hash_call, offset) = if windows {
      (
         Pattern::new("4C 89 54 24 30 48 89 4C 24 28 48 89 44 24 20 48 89 F1 E8 ?? ?? ?? ?? E9"),
         18,
      )
   } else {
      (
         Pattern::new("48 83 C2 10 48 89 04 24 48 89 DF FF 15 ?? ?? ?? ?? E9"),
         11,
      )
   };
   let (_, _, hash) = metadata_call(image, calc_body, calc, hash_call, offset)
      .ok_or("member list visibility hash call")?;
   let (_, hash_body) = member_function(image, hash).ok_or("member list visibility hash bounds")?;
   if OVERWRITE_STRIDE.find_in(hash_body).len() != 1 {
      return Err("member list visibility overwrite layout changed".to_owned());
   }
   Ok((overwrites, overwrites_base))
}

fn metadata_account(
   image: &Image<'_>,
   calc: usize,
   calc_body: &[u8],
   windows: bool,
) -> Found<(usize, usize)> {
   let account_pattern = if windows {
      Pattern::new(
         "83 BF ?? ?? ?? ?? 02 75 ?? 48 C7 44 24 ?? 02 00 00 00 45 31 C9 E9 ?? ?? ?? ?? 49 8D 9E ?? ?? ?? ?? 4C 8B BF ?? ?? ?? ?? E8",
      )
   } else {
      Pattern::new(
         "41 83 BE ?? ?? ?? ?? 02 49 89 EF 75 ?? 48 C7 44 24 ?? 02 00 00 00 31 C9 E9 ?? ?? ?? ?? 4D 8D A7 ?? ?? ?? ?? 4D 8B AE ?? ?? ?? ?? FF 15",
      )
   };
   let [account_at] = *account_pattern.find_in(calc_body).as_slice() else {
      return Err("member list account lookup changed".to_owned());
   };
   let (tag_at, id_at) = if windows { (2, 36) } else { (3, 39) };
   let account_tag = imm32(image, calc + account_at + tag_at).ok_or("account tag offset")?;
   let account_id = imm32(image, calc + account_at + id_at).ok_or("account id offset")?;
   if account_tag.checked_add(0x40) != Some(account_id) {
      return Err("member list account fields changed".to_owned());
   }
   Ok((account_tag, account_id))
}

/// Finds the `PipeWire` output stream's initial shrink flag and the render
/// buffer reset that clears the initial quantum adjustment.
pub fn pipewire_buffer(image: &Image<'_>) -> Found<PipeWireBuffer> {
   if let Some(hit) = preresolved(image, |s| s.pipewire_buffer) {
      return Ok(hit);
   }
   if Abi::of(image) != Abi::SysV {
      return Err("not a Linux desktop image".to_owned());
   }
   let flags = Pattern::new("8A 87 ?? ?? ?? ?? C3 48 8B 47 ?? 48 8B 40 28 C3 8A 87 ?? ?? ?? ?? C3");
   let shrink = image
      .scan(flags)
      .into_iter()
      .filter(|&func| {
         image.pointers_to(func).iter().any(|&slot| {
            slot >= 0x20
               && image.read_usize(slot - 0x20) == Some(func + 7)
               && image.read_usize(slot - 0x10) == Some(func + 16)
         })
      })
      .collect::<Vec<_>>();
   let shrink = one("PipeWire stream flag", &shrink)?;
   let reset = Pattern::new(
      "41 C7 85 ?? ?? ?? ?? 00 00 00 00 41 C6 85 ?? ?? ?? ?? 00 49 8B 85 ?? ?? ?? ?? C7 80 ?? ?? ?? ?? C0 03 00 00",
   );
   let target = image
      .scan(reset)
      .into_iter()
      .map(|addr| addr + 32)
      .collect::<Vec<_>>();
   let target = one("audio render initial buffer target", &target)?;
   Ok(PipeWireBuffer { shrink, target })
}

/// Known Windows tray tooltip setter prologues, indexed for cache serialization.
pub const TRAY_TOOLTIP_PROLOGUES: [Prologue; 3] = [
   Prologue {
      pattern: Pattern::new("55 56 57 53 48 83 EC ?? 48 8D 6C 24 ?? 48 C7 45 ?? FE FF FF FF"),
      len: 21,
   },
   Prologue {
      pattern: Pattern::new("55 56 57 53 48 81 EC ?? ?? ?? ?? 48 8D 6C 24 ??"),
      len: 16,
   },
   Prologue {
      pattern: FRAME_PROLOGUE,
      len: FRAME_PROLOGUE_LEN,
   },
];

/// Known Windows tray menu push prologues, indexed for cache serialization.
pub const TRAY_HEADER_PROLOGUES: [Prologue; 3] = [
   Prologue {
      pattern: Pattern::new("55 56 57 48 83 EC ?? 48 8D 6C 24 ?? 48 C7 45 ?? FE FF FF FF"),
      len: 20,
   },
   Prologue {
      pattern: Pattern::new("55 56 57 48 81 EC ?? ?? ?? ?? 48 8D 6C 24 ??"),
      len: 15,
   },
   Prologue {
      pattern: FRAME_PROLOGUE,
      len: FRAME_PROLOGUE_LEN,
   },
];

/// Picks the first matching, relocatable prologue at `func`.
fn match_prologue(image: &Image<'_>, func: usize, candidates: &[Prologue]) -> Option<Prologue> {
   candidates.iter().copied().find(|pro| {
      pro.at(image, func)
         && image
            .read(func, pro.len)
            .is_some_and(|head| phoenix_hook::x86::relocatable(head, func))
   })
}

/// Locates Windows tray tooltip setter anchored on `"tray: icon registered"`.
pub fn tray_tooltip(image: &Image<'_>) -> Found<TrayTooltip> {
   if let Some(hit) = preresolved(image, |s| s.tray_tooltip) {
      return Ok(hit);
   }
   let anchors = image.find_bytes(b"tray: icon registered");
   if anchors.is_empty() {
      return Err("tray: icon registered string not found".to_owned());
   }
   let mut reg_fns: Vec<(usize, usize)> = lea_refs_many(image, &anchors)
      .into_values()
      .flatten()
      .filter_map(|lea| image.function_bounds(lea))
      .collect();
   reg_fns.sort_unstable();
   reg_fns.dedup();
   let (reg_start, reg_end) = one("tray registration function", &reg_fns)?;
   let body = image
      .read(reg_start, reg_end - reg_start)
      .ok_or("tray registration function unreadable")?;
   let lea_r8 = lea_rip(Register::R8);
   let mut setters = Vec::new();
   for (site, target) in rip_leas(body, reg_start) {
      if image.read(site, 3) != Some(&lea_r8[..]) {
         continue;
      }
      let Some(name) = TRAY_APP_NAMES
         .iter()
         .copied()
         .find(|name| image.read(target, name.len()) == Some(*name))
      else {
         continue;
      };
      let Ok(len_u8) = u8::try_from(name.len()) else {
         continue;
      };
      let after_len = (reg_end - (site + 7)).min(0x28);
      let Some(after) = image.read(site + 7, after_len) else {
         continue;
      };
      let r9_loads = imm_loads(Register::R9, len_u8);
      if !r9_loads
         .iter()
         .any(|load| after.windows(load.len()).any(|w| w == load.as_slice()))
      {
         continue;
      }
      if let Some(&(_, setter)) = calls_in(image, site + 7, after_len).first() {
         setters.push(setter);
      }
   }
   setters.sort_unstable();
   setters.dedup();
   let setter = one("tray tooltip setter", &setters)?;
   let prologue = match_prologue(image, setter, &TRAY_TOOLTIP_PROLOGUES)
      .ok_or("tray tooltip setter prologue changed")?;
   let string_from = calls_in(image, setter, 0x40)
      .first()
      .map(|&(_, callee)| callee)
      .filter(|&addr| image.is_code(addr));
   Ok(TrayTooltip {
      setter,
      prologue,
      string_from,
   })
}

/// Locates Windows tray menu `Vec::push` that inserts the disabled `"Discord"`
/// header item inside `menu_fn`.
pub fn tray_header(image: &Image<'_>, menu_fn: usize) -> Found<TrayHeader> {
   if let Some(hit) = preresolved(image, |s| s.tray_header) {
      return Ok(hit);
   }
   let head = image
      .read(menu_fn, 0x100)
      .ok_or("tray menu builder unreadable")?;
   let disc = head
      .windows(4)
      .position(|w| w == b"Disc")
      .ok_or("tray header literal not found")?;
   if !head[..head.len().min(disc + 12)]
      .windows(4)
      .any(|w| w == b"cord")
   {
      return Err("tray header literal incomplete".to_owned());
   }
   let after = &head[disc..];
   if !after[..after.len().min(0x40)]
      .windows(2)
      .any(|w| w == [0x00, 0x02])
   {
      return Err("tray header disabled flag not found".to_owned());
   }
   let menu_push = calls_in(image, menu_fn + disc, 0x60)
      .first()
      .ok_or("tray header menu push call not found")?
      .1;
   let push_code = function_code(image, menu_push, "tray menu push")?;
   // `imul reg, reg, 0x18`, 24-byte `TrayMenuItem` element stride.
   let has_stride = push_code
      .windows(4)
      .any(|w| w[0] & 0xF0 == 0x40 && w[1] == 0x6B && w[3] == 0x18);
   if !has_stride {
      return Err("tray menu push stride changed".to_owned());
   }
   let prologue = match_prologue(image, menu_push, &TRAY_HEADER_PROLOGUES)
      .ok_or("tray menu push prologue changed")?;
   Ok(TrayHeader {
      menu_push,
      prologue,
   })
}

/// Phoenix's `getEmojiUnavailableReason`, `u8 f(&Emoji, &EmojiContext)`,
/// where 0xFF is usable and 2 premium locked.
#[derive(Clone, Copy, Debug)]
pub struct EmojiCheck {
   pub func: usize,
   /// `EmojiContext.intention`, 3 (`CHAT`) for the message box.
   pub intention: usize,
}

/// The same leaf Android has, answering 3 for profiles first.
///
/// `movzx r, byte [ctx + intention]; mov al, 3; mov r2, r; or r2, 2;
/// cmp r2, 14; jne; ret`. The intention's offset is read back from the
/// `movzx`, which must address the context argument.
pub fn emoji_check(image: &Image<'_>) -> Found<EmojiCheck> {
   if let Some(hit) = preresolved(image, |s| s.emoji_check) {
      return Ok(hit);
   }
   let abi = Abi::of(image);
   // And where the `movzx`'s ModRM sits.
   let (check, modrm) = match abi {
      Abi::Win64 => (
         Pattern::new("44 0F B6 ?? ?? B0 03 45 89 ?? 41 83 ?? 02 41 83 ?? 0E 75 01 C3"),
         3,
      ),
      Abi::SysV => (
         Pattern::new("0F B6 ?? ?? B0 03 89 ?? 83 ?? 02 83 ?? 0E 75 01 C3"),
         2,
      ),
   };
   let func = one("emoji check", &image.scan(check))?;
   let (context, _) = reg(abi.arg(1));
   match image.read(func + modrm, 2) {
      Some(&[modrm, disp]) if modrm & 0xC7 == 0x40 | context => Ok(EmojiCheck {
         func,
         intention: usize::from(disp),
      }),
      _ => Err(format!("emoji check at {func:#x} reads no context byte")),
   }
}

/// Settings page 24's sidebar name, `Phoenix`, and the `PHOENIX` that ends
/// its id, both relabeled in place.
#[derive(Clone, Copy, Debug)]
pub struct SettingsLabel {
   pub name: usize,
   pub id: usize,
}

/// Page 24's label, from its one loader: `lea rax, [name]` with length 7,
/// then a load of the id.
///
/// The id is `DESKTOP_PHOENIX` through Linux build 2233 and `PHOENIX` after
/// it. COFF builds keep name and id as one literal, `PhoenixDESKTOP_PHOENIX`;
/// ELF builds place them apart.
pub fn settings_label_parts(image: &Image<'_>) -> Found<SettingsLabel> {
   const NAME: &[u8] = b"Phoenix";
   const ID: &[u8] = b"PHOENIX";
   const PREFIX: &[u8] = b"DESKTOP_";
   if let Some(hit) = preresolved(image, |s| s.settings_label) {
      return Ok(hit);
   }
   let suffixes = image.find_bytes(ID);
   let ids: Vec<usize> = suffixes
      .iter()
      .filter_map(|&suffix| {
         let start = suffix.checked_sub(PREFIX.len())?;
         (image.read(start, PREFIX.len())? == PREFIX).then_some(start)
      })
      .chain(suffixes.iter().copied())
      .collect();
   let mut found: Vec<(usize, usize)> = lea_refs_many(image, &ids)
      .into_iter()
      .flat_map(|(id, loads)| loads.into_iter().map(move |lea| (id, lea)))
      .filter_map(|(id, lea)| {
         let start = lea.checked_sub(0x30)?;
         let window = image.read(start, 0x30)?;
         let at = window
            .windows(3)
            .rposition(|w| w == lea_rip(Register::RAX))?;
         let name = rel32_target(image, start + at + 3)?;
         let suffix = if image.read(id, ID.len())? == ID {
            id
         } else {
            id + PREFIX.len()
         };
         (image.read(name, NAME.len())? == NAME).then_some((name, suffix))
      })
      .collect();
   found.sort_unstable();
   found.dedup();
   let (name, id) = one("settings label loader", &found)?;
   Ok(SettingsLabel { name, id })
}

/// The `cmp <arg2>, 0xf` immediate in `is_page_visible`, which the runtime
/// lowers so page 24 is always shown.
pub fn settings_visibility(image: &Image<'_>) -> Found<usize> {
   if let Some(hit) = preresolved(image, |s| s.settings_visibility) {
      return Ok(hit);
   }
   // `movzx ecx, <page>; mov al, 1; lea <arg2>, [rcx-9]; cmp <arg2>, 0xf; ja ...`
   let (guard, imm) = match Abi::of(image) {
      Abi::Win64 => (
         Pattern::new("0F B6 C9 B0 01 44 8D 41 F7 41 83 F8 0F 77"),
         12,
      ),
      Abi::SysV => (Pattern::new("40 0F B6 CF B0 01 8D 51 F7 83 FA 0F 77"), 11),
   };
   Ok(one("settings visibility guard", &image.scan(guard))? + imm)
}

/// `host::section`, which renders a settings page, and where its state keeps
/// the active page.
#[derive(Clone, Copy)]
pub struct Section {
   pub func: usize,
   pub page_offset: usize,
}

pub fn settings_section(image: &Image<'_>) -> Found<Section> {
   /// `mov bl, [r15 + disp32]`, loading `self.active_page`.
   const ACTIVE_PAGE_LOAD: Pattern = Pattern::new("41 8A 9F ?? ?? ?? ??");
   if let Some(hit) = preresolved(image, |s| s.settings_section) {
      return Ok(hit);
   }
   let anchor = one("account-loading", &image.find_bytes(b"account-loading"))?;
   let lea = one("account-loading load", &lea_refs(image, anchor))?;
   let (func, _) = image
      .function_bounds(lea)
      .ok_or("settings section has no unwind entry")?;
   if !prologues(image).frame.at(image, func) {
      return Err("settings section prologue changed".to_owned());
   }
   let head = image
      .read(func, 0x160)
      .ok_or("settings section is unmapped")?;
   let page_offset = ACTIVE_PAGE_LOAD
      .find_in(head)
      .into_iter()
      .filter_map(|at| imm32(image, func + at + 3))
      .find(|disp| (0x100..=0x2000).contains(disp))
      .ok_or("settings section active page load not found")?;
   Ok(Section { func, page_offset })
}

/// Discord's own GPUI and Mana builders the settings page calls.
#[derive(Clone, Copy)]
pub struct Gpui {
   /// The `Location` `div_new` takes, a static in `.rdata`.
   pub caller_loc: usize,
   pub div_new: usize,
   pub div_flex: usize,
   pub div_flex_col: usize,
   pub div_style_mut: usize,
   pub div_child_div: usize,
   pub div_child_button: usize,
   pub div_into_any: usize,
   pub div_push_any: Option<usize>,
   pub str_into_any: Option<usize>,
   pub text_block: usize,
   pub switch_new: usize,
   pub switch_into_div: usize,
   pub button_new: usize,
   pub action_row: usize,
   pub alloc_or_oom: usize,
   /// Discord's `Switch` label, description and `on_change` setters, and a
   /// `Button::on_click`, which the layouts are read from.
   pub switch_label: usize,
   pub switch_desc: usize,
   pub switch_on_change: usize,
   pub button_on_click: usize,
}

/// The builders, from the Developer Mode row of page 16 and the
/// `TesterUpdates` sign-in button, which call them in a fixed order.
#[expect(clippy::too_many_lines, reason = "one block per builder call site")]
pub fn gpui(image: &Image<'_>) -> Found<Gpui> {
   if let Some(hit) = preresolved(image, |s| s.gpui) {
      return Ok(hit);
   }
   let abi = Abi::of(image);
   let dev = one(
      "set-devmode",
      &image.find_bytes(b"set-devmodeDeveloper Mode"),
   )?;
   let lea_dev = one("set-devmode load", &lea_refs(image, dev))?;
   let before_dev = calls_in(image, lea_dev - 0x70, 0x70);
   let after_dev = calls_in(image, lea_dev, 0x240);
   if before_dev.len() < 3 || after_dev.len() < 9 {
      return Err(format!(
         "page 16 call counts changed ({}, {})",
         before_dev.len(),
         after_dev.len()
      ));
   }
   let (div_new_call, div_new) = before_dev[0];
   let caller_loc =
      arg1_lea_before(image, abi, div_new_call).ok_or("div_new Location not found")?;
   let switch_on_change = after_dev[7].1;
   let alloc_or_oom = calls_in(image, switch_on_change, 0x50)
      .first()
      .ok_or("alloc_or_oom not found in Switch::on_change")?
      .1;

   let btn = one(
      "tester-updates-sign-in",
      &literal(image, b"tester-updates-sign-in"),
   )?;
   let lea_btn = one("tester-updates-sign-in load", &lea_refs(image, btn))?;
   let after_btn = calls_in(image, lea_btn, 0x1D0);
   if after_btn.len() < 6 {
      return Err(format!(
         "TesterUpdates call count changed ({})",
         after_btn.len()
      ));
   }
   // `ActionRow` is the callee that opens with `div_new` and `flex`,
   // `Button::on_click` the call before it and `Div::into_any_element` the one
   // after. ELF builds drop a temporary in between, so the order is all that
   // holds.
   let div_flex = before_dev[1].1;
   let (row_at, ar_calls) = after_btn
      .iter()
      .enumerate()
      .skip(1)
      .find_map(|(at, &(_, callee))| {
         let (start, end) = image.function_bounds(callee)?;
         let calls = calls_in(image, start, end - start);
         (calls.first().map(|&(_, first)| first) == Some(div_new)
            && calls.iter().take(4).any(|&(_, callee)| callee == div_flex))
         .then_some((at, calls))
      })
      .ok_or("ActionRow no longer calls div_new and flex first")?;
   let action_row = after_btn[row_at].1;
   let div_into_any = after_btn
      .get(row_at + 1)
      .ok_or("Div::into_any_element not found after ActionRow")?
      .1;
   // Two blocks, a `div_new` each, that end in `div_child_div`. The first
   // builds its text column three calls before that; the second's child
   // before it is the button.
   let second = ar_calls[1..]
      .iter()
      .position(|&(_, callee)| callee == div_new)
      .ok_or("ActionRow builds one Div")?
      + 1;
   let div_child_div = ar_calls[second - 1].1;
   let last_child = ar_calls
      .iter()
      .rposition(|&(_, callee)| callee == div_child_div)
      .filter(|&at| at > second + 1 && second >= 4)
      .ok_or("ActionRow no longer adds its children with div_child_div")?;
   let div_child_button = ar_calls[last_child - 1].1;
   let text_block = ar_calls[second - 4].1;
   // Every style setter fetches the style first, so `div_style_mut` is the
   // first call most of the row's setters make.
   let mut firsts: HashMap<usize, usize> = HashMap::new();
   for &(_, callee) in &ar_calls[..second] {
      if let Some(&(_, first)) = calls_in(image, callee, 0x40).first() {
         *firsts.entry(first).or_default() += 1;
      }
   }
   let mut ranked: Vec<(usize, usize)> = firsts
      .into_iter()
      .filter(|&(first, count)| first != div_new && count >= 2)
      .map(|(first, count)| (count, first))
      .collect();
   ranked.sort_unstable_by(|a, b| b.cmp(a));
   let div_style_mut = clear_winner("div_style_mut", &ranked, 2)?;

   // `SmallVec::<[AnyElement; 2]>::push`, after `lea arg0, [div + 0x40]`.
   let child_calls = calls_in(image, div_child_div, 0x60);
   let div_push_any = (child_calls.len() >= 2
      && image.read(div_child_div, 0x50).is_some_and(|code| {
         (0..code.len()).any(|at| lea_disp8(&code[at..], abi.arg(0)) == Some(0x40))
      }))
   .then(|| child_calls[1].1);
   // `SharedString::into_any_element`, beside `div_child_div`, drops the
   // `SharedString` it moved: `cmp r8, 0xff; je ..; cmp r8, 0x19`, on whichever
   // register the compiler loaded the tag into.
   let tag_checks: Vec<(Vec<u8>, Vec<u8>)> = [
      Register::RAX,
      Register::RCX,
      Register::RDX,
      Register::RBX,
      Register::RSI,
      Register::RDI,
      Register::R8,
      Register::R9,
      Register::R10,
      Register::R11,
      Register::R12,
      Register::R13,
      Register::R14,
      Register::R15,
   ]
   .into_iter()
   .map(|register| (cmp_byte(register, 0xFF), cmp_byte(register, 0x19)))
   .collect();
   let str_into_any = calls_in(image, div_child_div, 0x400)
      .into_iter()
      .map(|(_, target)| target)
      .find(|&target| {
         image.read(target, 0x100).is_some_and(|body| {
            tag_checks.iter().any(|(none, arc)| {
               body
                  .windows(2 * none.len() + 2)
                  .any(|w| w.starts_with(none) && w.ends_with(arc))
            })
         })
      });

   Ok(Gpui {
      caller_loc,
      div_new,
      div_flex,
      div_flex_col: before_dev[2].1,
      div_style_mut,
      div_child_div,
      div_child_button,
      div_into_any,
      div_push_any,
      str_into_any,
      text_block,
      switch_new: after_dev[0].1,
      switch_into_div: after_dev[8].1,
      button_new: after_btn[0].1,
      action_row,
      alloc_or_oom,
      switch_label: after_dev[2].1,
      switch_desc: after_dev[5].1,
      switch_on_change,
      button_on_click: after_btn[row_at - 1].1,
   })
}

/// The target of the last `lea arg1, [rip + disp32]` in the 32 bytes before
/// `call`.
fn arg1_lea_before(image: &Image<'_>, abi: Abi, call: usize) -> Option<usize> {
   let start = call.checked_sub(0x20)?;
   let bytes = image.read(start, 0x20)?;
   let lea = lea_rip(abi.arg(1));
   (0..=bytes.len() - 7)
      .rev()
      .find(|&idx| bytes[idx..idx + 3] == lea)
      .and_then(|idx| rel32_target(image, start + idx + 3))
}

/// `StyleRefinement` field offsets, read by name from its derived `Debug`.
/// Edges are `[top, right, bottom, left]`, corners `[top_left, top_right,
/// bottom_right, bottom_left]` and sizes `[width, height]`.
#[derive(Debug, Clone, Copy)]
pub struct StyleOffsets {
   /// `StyleRefinement` bytes, from `Interactivity::default`'s box.
   pub bytes: usize,
   pub font_size: usize,
   pub line_height: usize,
   pub font_family: usize,
   pub text_color: usize,
   pub white_space: usize,
   pub flex_shrink: usize,
   pub background: usize,
   pub border_color: usize,
   pub overflow_x: usize,
   pub position: usize,
   pub flex_wrap: usize,
   pub display: usize,
   pub align_items: usize,
   pub justify_content: usize,
   pub border_widths: [usize; 4],
   pub corner_radii: [usize; 4],
   pub padding: [usize; 4],
   pub inset: [usize; 4],
   pub gap: [usize; 2],
   pub size: [usize; 2],
   pub min_size: [usize; 2],
}

/// `gpui::Div`: its size, `SmallVec<[AnyElement; 2]>` children, and boxed
/// `Interactivity`.
#[derive(Debug, Clone, Copy)]
pub struct DivLayout {
   pub size: usize,
   pub children: usize,
   pub interactivity: usize,
   pub interactivity_size: usize,
}

/// `mana_gpui::components::switch::Switch`.
#[derive(Debug, Clone, Copy)]
pub struct SwitchLayout {
   pub size: usize,
   pub label: usize,
   pub description: usize,
   pub on_change: usize,
}

/// `mana_gpui::components::button::Button`.
#[derive(Debug, Clone, Copy)]
pub struct ButtonLayout {
   pub size: usize,
   pub on_click: usize,
   pub variant: usize,
   /// The `ButtonSize` field.
   pub scale: usize,
}

/// What the settings page and accessories build by hand.
#[derive(Debug, Clone, Copy)]
pub struct GpuiLayout {
   pub style: StyleOffsets,
   pub div: DivLayout,
   pub switch: SwitchLayout,
   pub button: ButtonLayout,
}

/// Field name to offset in a derived `Debug::fmt`, with nested structs as
/// `outer.inner`, following each field's `&dyn Debug` vtable `depth` deep.
fn debug_offsets(image: &Image<'_>, func: usize, depth: usize) -> HashMap<String, usize> {
   let mut out = HashMap::new();
   let Some(code) = image
      .function_bounds(func)
      .and_then(|(start, end)| image.read(start, end - start))
   else {
      return out;
   };
   for field in phoenix_hook::x86::debug_fields(Abi::of(image), code, func) {
      let Some(name) = image
         .read(field.name, field.name_len)
         .and_then(|name| std::str::from_utf8(name).ok())
      else {
         continue;
      };
      if out.contains_key(name) {
         continue;
      }
      out.insert(name.to_owned(), field.offset);
      let fmt = field
         .vtable
         .and_then(|vtable| image.read_usize(vtable + 0x18));
      if depth > 0
         && let Some(fmt) = fmt.filter(|&fmt| image.is_code(fmt))
      {
         for (inner, offset) in debug_offsets(image, fmt, depth - 1) {
            if let Some(offset) = field.offset.checked_add(offset) {
               out.entry(format!("{name}.{inner}")).or_insert(offset);
            }
         }
      }
   }
   out
}

/// `<StyleRefinement as Debug>::fmt`, the one loader of a `StyleRefinement`
/// literal that prints `text`, `padding` and `gap`.
#[expect(clippy::too_many_lines, reason = "one line per decoded field")]
fn style_offsets(image: &Image<'_>, bytes: usize) -> Found<StyleOffsets> {
   let mut funcs: Vec<usize> = needle_leas(image, b"StyleRefinement")
      .into_iter()
      .filter_map(|lea| Some(image.function_bounds(lea)?.0))
      .collect();
   funcs.sort_unstable();
   funcs.dedup();
   let found: Vec<HashMap<String, usize>> = funcs
      .into_iter()
      .map(|func| debug_offsets(image, func, 1))
      .filter(|fields| {
         ["text", "padding", "gap"]
            .iter()
            .all(|field| fields.contains_key(*field))
      })
      .collect();
   let [fields] = &found[..] else {
      return Err(format!(
         "StyleRefinement Debug matched {} functions",
         found.len()
      ));
   };
   let get = |name: &str| -> Found<usize> {
      fields
         .get(name)
         .copied()
         .ok_or_else(|| format!("StyleRefinement Debug has no {name}"))
   };
   let edges = |name: &str| -> Found<[usize; 4]> {
      Ok([
         get(&format!("{name}.top"))?,
         get(&format!("{name}.right"))?,
         get(&format!("{name}.bottom"))?,
         get(&format!("{name}.left"))?,
      ])
   };
   let axes = |name: &str| -> Found<[usize; 2]> {
      Ok([
         get(&format!("{name}.width"))?,
         get(&format!("{name}.height"))?,
      ])
   };
   let style = StyleOffsets {
      bytes,
      font_size: get("text.font_size")?,
      line_height: get("text.line_height")?,
      font_family: get("text.font_family")?,
      text_color: get("text.color")?,
      white_space: get("text.white_space")?,
      flex_shrink: get("flex_shrink")?,
      background: get("background")?,
      border_color: get("border_color")?,
      overflow_x: get("overflow.x")?,
      position: get("position")?,
      flex_wrap: get("flex_wrap")?,
      display: get("display")?,
      align_items: get("align_items")?,
      justify_content: get("justify_content")?,
      border_widths: edges("border_widths")?,
      corner_radii: [
         get("corner_radii.top_left")?,
         get("corner_radii.top_right")?,
         get("corner_radii.bottom_right")?,
         get("corner_radii.bottom_left")?,
      ],
      padding: edges("padding")?,
      inset: edges("inset")?,
      gap: axes("gap")?,
      size: axes("size")?,
      min_size: axes("min_size")?,
   };
   // The widest value the runtime writes into each field: `Option<Hsla>` is
   // 20 bytes, `Option<Background>` 0x48, a `SharedString` 24, a length 8.
   let single = [
      (style.font_size, 8),
      (style.line_height, 8),
      (style.font_family, 24),
      (style.text_color, 20),
      (style.white_space, 1),
      (style.flex_shrink, 8),
      (style.background, 0x48),
      (style.border_color, 20),
      (style.overflow_x, 1),
      (style.position, 1),
      (style.flex_wrap, 1),
      (style.display, 1),
      (style.align_items, 1),
      (style.justify_content, 1),
   ];
   let lengths = [
      &style.border_widths[..],
      &style.corner_radii,
      &style.padding,
      &style.inset,
      &style.gap,
      &style.size,
      &style.min_size,
   ]
   .into_iter()
   .flatten()
   .map(|&at| (at, 8));
   if let Some(end) = single
      .into_iter()
      .chain(lengths)
      .map(|(at, len)| at.saturating_add(len))
      .max()
      && end > bytes
   {
      return Err(format!(
         "StyleRefinement is {bytes:#x} bytes, its fields reach {end:#x}"
      ));
   }
   Ok(style)
}

/// `Div::new` boxes `Interactivity` (`alloc(size, 8)`), copies it in
/// (`mov arg2, size; mov arg0, box; call memcpy`) and stores the box into the
/// `Div` (`mov [sret + d8], box`).
fn div_interactivity(image: &Image<'_>, div_new: usize) -> Found<(usize, usize)> {
   let abi = Abi::of(image);
   let code = image.read(div_new, 0x180).ok_or("Div::new is unmapped")?;
   let size = alloc_size(abi, code)
      .filter(|size| (0x100..0x2000).contains(size))
      .ok_or("Div::new Interactivity allocation not found")?;
   let size_le = u32::try_from(size)
      .map_err(|_| "Div::new Interactivity size overflows")?
      .to_le_bytes();
   let len = [mov_imm32(abi.arg(2)), size_le.to_vec()].concat();
   let copy = code
      .windows(len.len())
      .position(|w| w == len)
      .ok_or("Div::new Interactivity copy not found")?
      + len.len();
   // `mov arg0, box` right before the call. ELF builds call libc's `memcpy`
   // through a GOT slot only the loader fills.
   let (call, boxed) = (copy..copy + 0x20)
      .find_map(|at| {
         let src = mov_from(code.get(at..)?, abi.arg(0))?;
         matches!(code.get(at + 3..at + 5)?, [0xE8, _] | [0xFF, 0x15]).then_some((at + 3, src))
      })
      .ok_or("Div::new memcpy destination not found")?;
   let offset = (call..code.len())
      .find_map(|at| store_disp8(&code[at..], boxed))
      .map(usize::from)
      .ok_or("Div::new Interactivity store not found")?;
   Ok((offset, size))
}

/// The two in-struct fields Discord most often sets right after
/// `Button::new`, `variant` and then `size`, over every call site.
fn button_style_fields(image: &Image<'_>, button_new: usize, size: usize) -> Found<(usize, usize)> {
   let ranked = post_ctor_byte_stores(image, button_new, size);
   // 189, 20 and 4 stores on 2026-11 builds.
   match ranked[..] {
      [(top, variant), (second, scale), ref rest @ ..]
         if top >= 3 * second && rest.first().is_none_or(|&(third, _)| second >= 3 * third) =>
      {
         Ok((variant, scale))
      },
      _ => Err(format!(
         "Button variant and size stores are ambiguous ({:x?})",
         &ranked[..ranked.len().min(4)]
      )),
   }
}

/// Decodes the [`GpuiLayout`] from the builders.
///
/// Each constructor must still set the fields the runtime overwrites and fit
/// its buffer. A layout that does not decode turns the settings page and
/// accessories off.
#[expect(clippy::too_many_lines, reason = "one block per decoded struct")]
pub fn gpui_layouts(image: &Image<'_>, gpui: &Gpui) -> Found<GpuiLayout> {
   if let Some(hit) = preresolved(image, |s| s.gpui_layouts) {
      return Ok(hit);
   }
   let abi = Abi::of(image);
   let check = |name: &str, func: usize, size: usize, fields: &[usize]| -> Found<()> {
      let end = image
         .function_bounds(func)
         .map_or(func + 0x800, |(_, end)| end);
      let code = image
         .read(func, end - func)
         .ok_or_else(|| format!("{name} is unmapped"))?;
      let stores = phoenix_hook::x86::sret_stores(Abi::of(image), code, func);
      let extent = stores.iter().map(|&(at, len)| at + len).max().unwrap_or(0);
      if extent == 0 || extent > size {
         return Err(format!("{name} fills {extent:#x} bytes of {size:#x}"));
      }
      for field in fields {
         if !stores.iter().any(|&(at, _)| at == *field) {
            return Err(format!("{name} no longer sets +{field:#x}"));
         }
      }
      Ok(())
   };

   // `div_child_div`: `lea rcx, [div + children]; ...; call push`, then the
   // return copy `mov r8d, size; call memcpy`.
   let child = image
      .read(gpui.div_child_div, 0x80)
      .ok_or("div_child_div is unmapped")?;
   let children = (0..child.len())
      .find_map(|at| lea_disp8(&child[at..], abi.arg(0)))
      .map(usize::from)
      .ok_or("Div children SmallVec offset not found")?;
   let div_size = fits(
      "Div",
      imm_after(child, &mov_imm32(abi.arg(2))).ok_or("Div size not found")?,
      layout::DIV_CAP,
   )?;
   let (interactivity, interactivity_size) = div_interactivity(image, gpui.div_new)?;
   if children + 0x48 > div_size || interactivity + 8 > div_size {
      return Err("Div children or Interactivity sit past the Div".to_owned());
   }
   check("Div::new", gpui.div_new, div_size, &[interactivity])?;
   let div = DivLayout {
      size: div_size,
      children,
      interactivity,
      interactivity_size,
   };

   let (on_change, switch_size) = rc_store(function_code(
      image,
      gpui.switch_on_change,
      "Switch::on_change",
   )?)
   .ok_or("Switch::on_change Rc store not found")?;
   let switch_size = fits(
      "Switch",
      switch_size.ok_or("Switch::on_change return copy not found")?,
      layout::SCRATCH_CAP,
   )?;
   // ELF builds hand the `Switch`'s leading field struct, copied from offset
   // 0, to a setter of its own, so the offset holds one call down too.
   let setter_field = |func: usize, name: &str| -> Found<usize> {
      let code = function_code(image, func, name)?;
      shared_string_setter(code)
         .or_else(|| {
            let &(_, inner) = calls_in(image, func, code.len()).first()?;
            shared_string_setter(function_code(image, inner, name).ok()?)
         })
         .ok_or_else(|| format!("{name} setter not found"))
   };
   let label = setter_field(gpui.switch_label, "Switch::label")?;
   let description = setter_field(gpui.switch_desc, "Switch::description")?;
   if label.max(description) + 24 > switch_size || on_change + 16 > switch_size {
      return Err("Switch fields sit past the Switch".to_owned());
   }
   check("Switch::new", gpui.switch_new, switch_size, &[on_change])?;
   let switch = SwitchLayout {
      size: switch_size,
      label,
      description,
      on_change,
   };

   let (on_click, button_size) = rc_store(function_code(
      image,
      gpui.button_on_click,
      "Button::on_click",
   )?)
   .ok_or("Button::on_click Rc store not found")?;
   let button_size = fits(
      "Button",
      button_size.ok_or("Button::on_click return copy not found")?,
      layout::SCRATCH_CAP,
   )?;
   if on_click + 16 > button_size {
      return Err("Button on_click sits past the Button".to_owned());
   }
   let (variant, scale) = button_style_fields(image, gpui.button_new, button_size)?;
   check(
      "Button::new",
      gpui.button_new,
      button_size,
      &[on_click, variant, scale],
   )?;
   let button = ButtonLayout {
      size: button_size,
      on_click,
      variant,
      scale,
   };

   // `Interactivity::default` boxes `StyleRefinement` with `mov ecx, size; mov
   // edx, 8; call`.
   let box_alloc = |func: usize, limit: usize| alloc_size(abi, image.read(func, limit)?);
   let (_, div_end) = image
      .function_bounds(gpui.div_new)
      .ok_or("Div::new has no unwind entry")?;
   let style_bytes = callees(image, gpui.div_new, div_end)
      .into_iter()
      .filter_map(|callee| box_alloc(callee, 0xC0))
      .find(|&size| (0x200..=0x400).contains(&size))
      .ok_or("Interactivity::default StyleRefinement allocation not found")?;
   let style = style_offsets(image, style_bytes)?;

   Ok(GpuiLayout {
      style,
      div,
      switch,
      button,
   })
}

/// `MessageRow::render`, and where its message keeps the id.
#[derive(Clone, Copy)]
pub struct MessageRow {
   pub func: usize,
   pub msg_id_offset: usize,
}

/// The one function calling every helper that formats `message-content-{id}`.
pub fn message_row(image: &Image<'_>) -> Found<MessageRow> {
   /// `lea rax, [rcx + disp32]`, the id the template formats.
   const MSG_ID_LEA: Pattern = Pattern::new("48 8D 81 ?? ?? ?? ??");
   if let Some(hit) = preresolved(image, |s| s.message_row) {
      return Ok(hit);
   }
   let anchors = image.find_bytes(b"\x10message-content-\xc0\x00");
   if anchors.is_empty() {
      return Err("message-content template not found".to_owned());
   }
   let mut leas: Vec<usize> = lea_refs_many(image, &anchors)
      .into_values()
      .flatten()
      .collect();
   leas.sort_unstable();
   leas.dedup();
   if leas.is_empty() {
      return Err("nothing loads the message-content template".to_owned());
   }
   let msg_id_offset = leas
      .iter()
      .find_map(|&lea| {
         let start = lea.saturating_sub(0x60);
         let window = image.read(start, lea - start)?;
         MSG_ID_LEA
            .find_in(window)
            .into_iter()
            .rev()
            .filter_map(|at| imm32(image, start + at + 3))
            .find(|disp| (0x100..=0x2000).contains(disp))
      })
      .ok_or("message id load not found near the template")?;
   let helpers = leas
      .iter()
      .filter_map(|&lea| Some(image.function_bounds(lea)?.0))
      .collect::<HashSet<_>>();
   let common = helpers
      .iter()
      .map(|&helper| callers(image, helper))
      .filter(|parents| !parents.is_empty())
      .reduce(|common, parents| common.intersection(&parents).copied().collect())
      .unwrap_or_default();
   let func = one(
      "MessageRow::render",
      &common.into_iter().collect::<Vec<_>>(),
   )?;
   if !prologues(image).row.at(image, func) {
      return Err("MessageRow::render prologue changed".to_owned());
   }
   Ok(MessageRow {
      func,
      msg_id_offset,
   })
}

/// `build_message_body`, and where its message and row colors sit.
#[derive(Clone, Copy)]
pub struct MessageBody {
   pub func: usize,
   pub prologue: Prologue,
   pub msg_id_offset: usize,
   pub row_colors_offset: usize,
}

/// The function `MessageRow::render` calls that loads the `message-edited-`
/// template.
pub fn message_body(image: &Image<'_>, render_row: usize) -> Found<MessageBody> {
   if let Some(hit) = preresolved(image, |s| s.message_body) {
      return Ok(hit);
   }
   // `mov rcx, [arg0 + disp32]`, loading the message id.
   let mut msg_id_mov = rm_disp8(0x8B, Register::RCX, Abi::of(image).arg(0));
   msg_id_mov[2] += 0x40;
   let anchor = one(
      "message-edited template",
      &image.find_bytes(b"\x0fmessage-edited-\xc0\x00"),
   )?;
   let known = prologues(image);
   let match_body_prologue = |func: usize| {
      [known.row, known.frame]
         .into_iter()
         .find(|pro| pro.at(image, func))
   };
   let mut found = lea_refs(image, anchor)
      .into_iter()
      .filter_map(|lea| Some(image.function_bounds(lea)?.0))
      .filter(|&func| match_body_prologue(func).is_some())
      .filter(|&func| callers(image, func).contains(&render_row))
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   let func = one("message body builder", &found)?;
   let prologue = match_body_prologue(func).ok_or("message body prologue changed")?;
   let head = image
      .read(func, 0x120)
      .ok_or("message body builder is unmapped")?;
   let msg_id_offset = head[..0x100]
      .windows(3)
      .enumerate()
      .filter(|(_, w)| *w == msg_id_mov)
      .filter_map(|(at, _)| imm32(image, func + at + 3))
      .find(|disp| (0x100..=0x800).contains(disp))
      .ok_or("message body id load not found")?;
   // Three `mov r32, imm32` with consecutive `RowColors` field offsets
   // `+0xc`, `+0x8` and `+0x4`. Newer builds take `lea r64, [arg1 + RowColors]`
   // and pick the fields with `push imm8; pop`.
   let arg1 = number(Abi::of(image).arg(1));
   let row_colors_offset = head
      .windows(15)
      .enumerate()
      .filter(|(_, w)| [w[0], w[5], w[10]].iter().all(|&op| op & 0xF8 == 0xB8))
      .find_map(|(at, _)| {
         let (a, c, d) = (
            imm32(image, func + at + 1)?,
            imm32(image, func + at + 6)?,
            imm32(image, func + at + 11)?,
         );
         (a == c + 4 && c == d + 4 && (0x100..=0x400).contains(&d)).then(|| d - 4)
      })
      .or_else(|| {
         mem_operands(head, 0x8D)
            .find(|&(_, base, disp)| base == arg1 && (0x100..=0x400).contains(&disp))
            .map(|(_, _, disp)| disp)
      })
      .ok_or("message body row colors not found")?;
   Ok(MessageBody {
      func,
      prologue,
      msg_id_offset,
      row_colors_offset,
   })
}

/// `Store::delete_message`, the client's optimistic delete. It shares the map
/// and index deletes with the `MESSAGE_DELETE` handler and takes a lock.
pub fn optimistic_delete(image: &Image<'_>, message_delete: usize) -> Found<usize> {
   if let Some(hit) = preresolved(image, |s| s.optimistic_delete) {
      return Ok(hit);
   }
   let (del_start, del_end) = image
      .function_bounds(message_delete)
      .ok_or("MESSAGE_DELETE handler has no unwind entry")?;
   let del_callees = callees(image, del_start, del_end)
      .into_iter()
      .collect::<HashSet<_>>();
   let indexes = ref_indexes(image);
   let mut parents: HashMap<usize, HashSet<usize>> = HashMap::new();
   for &callee in &del_callees {
      for site in indexes.calls.sites(callee) {
         if let Some((parent, _)) = image.function_bounds(site) {
            parents.entry(callee).or_default().insert(parent);
         }
      }
   }
   let mut found = Vec::new();
   for parents in parents.values() {
      if parents.len() != 2 || !parents.contains(&del_start) {
         continue;
      }
      let Some(&other) = parents.iter().find(|&&parent| parent != del_start) else {
         continue;
      };
      if found.contains(&other) || !prologues(image).frame.at(image, other) {
         continue;
      }
      // `lock cmpxchg [..], r64` taking the store's write lock, inline or, in
      // ELF builds, in the first function the head calls.
      let cmpxchg = |at: usize| {
         image.read(at, 0x80).is_some_and(|head| {
            head
               .windows(4)
               .any(|w| w[0] == 0xF0 && w[1] & 0xF8 == 0x48 && w[2..] == [0x0F, 0xB1])
         })
      };
      let locks = cmpxchg(other)
         || calls_in(image, other, 0x40)
            .first()
            .is_some_and(|&(_, lock)| cmpxchg(lock));
      let Some((start, end)) = image.function_bounds(other) else {
         continue;
      };
      // 6 shared callees on the builds seen, at most 2 for unrelated callers.
      let shared = callees(image, start, end)
         .into_iter()
         .filter(|callee| del_callees.contains(callee))
         .count();
      if locks && shared >= 4 {
         found.push(other);
      }
   }
   one("optimistic delete", &found)
}

/// `flag_override` in `StoreState`, from the inlined
/// `(user.flags | flag_override) & 1`:
///
/// ```text
/// cmp dword ptr [base + tag], 1    ; (41) 83 B8..BF <tag> 01
/// jne +0x0e
/// mov r64, qword ptr [base + value] ; 48..4F 8B <modrm> <value>
/// cmp reg2, 1; je +9; jmp +0xe; xor r32, r32; cmp reg2, 1; jne +7
/// or r64, qword ptr [base + flags]  ; 48..4F 0B <modrm> <flags>
/// ```
///
/// The Linux build reads it off `r15`, behind REX prefixes, and lays
/// `StoreState` out differently, so the base register is decoded with them.
/// Reads off `&RwLock<StoreState>` sit 0x10 bytes higher, behind the lock, so
/// the lower pair is the one gateway handlers see.
pub fn staff(image: &Image<'_>) -> Found<StaffField> {
   const CHECK: Pattern = Pattern::new(
      "83 ?? ?? ?? ?? ?? 01 75 0E ?? 8B ?? ?? ?? ?? ?? 83 ?? 01 74 09 EB 0E 31 ?? 83 ?? 01 75 07 \
       ?? 0B ?? ?? ?? ?? ??",
   );
   const LOCK_HEADER: usize = 0x10;
   if let Some(hit) = preresolved(image, |s| s.staff) {
      return Ok(hit);
   }
   // `[base + disp32]` with no SIB byte, as `base` with REX.B folded in.
   let base = |rex: u8, modrm: u8| {
      (modrm >> 6 == 0b10 && modrm & 7 != 4).then_some(modrm & 7 | (rex & 1) << 3)
   };
   let rex_w = |byte: u8| (0x48..=0x4F).contains(&byte).then_some(byte);
   let mut found = image
      .scan(CHECK)
      .into_iter()
      .filter_map(|at| {
         let bytes = image.read(at, 37)?;
         let cmp_rex = match at.checked_sub(1).and_then(|before| image.read(before, 1)) {
            Some([0x41]) => 0x41,
            _ => 0x40,
         };
         let cmp = (bytes[1] & 0x38 == 0x38).then(|| base(cmp_rex, bytes[1]))??;
         let mov = base(rex_w(bytes[9])?, bytes[11])?;
         let or = base(rex_w(bytes[30])?, bytes[32])?;
         if cmp != mov || mov != or {
            return None;
         }
         let (tag, value) = (imm32(image, at + 2)?, imm32(image, at + 12)?);
         (value == tag + 8).then_some(StaffField { tag, value })
      })
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   match found[..] {
      [only] => Ok(only),
      [direct, locked]
         if locked.tag == direct.tag + LOCK_HEADER
            && locked.value == direct.value + LOCK_HEADER =>
      {
         Ok(direct)
      },
      _ => Err(format!(
         "staff flag reads disagree ({} variants)",
         found.len()
      )),
   }
}

/// `MessageContextMenu` builder and native `MenuItem` helpers for injecting
/// `phoenix.ui.addMessageAction` entries into right-click and `...` menus.
#[derive(Clone, Copy)]
pub struct MessageContextMenu {
   pub build_fn: usize,
   pub msg_ptr_offset: usize,
   pub msg_id_offset: usize,
   pub channel_id_offset: usize,
   pub props_new: usize,
   pub with_id: usize,
   pub with_icon: usize,
   pub with_color: usize,
   pub vec_push: usize,
   pub layout: MenuLayout,
}

/// `MenuItem` and its `Action` variant.
#[derive(Debug, Clone, Copy)]
pub struct MenuLayout {
   pub size: usize,
   /// `MenuItemProps` inside `MenuItem::Action`.
   pub props: usize,
   pub props_size: usize,
   pub action_tag: u64,
   /// The click handler `Rc<dyn Fn>`, and the word before it Discord zeroes.
   pub on_click: usize,
   pub on_click_tag: usize,
}

/// `(reg, base, disp)` of `op r64, [base + disp]` (`REX.W op /r` with a
/// `disp8` or `disp32`) at each offset of `bytes`, register numbers 0 to 15.
fn mem_operands(bytes: &[u8], op: u8) -> impl Iterator<Item = (u8, u8, usize)> + '_ {
   (0..bytes.len()).filter_map(move |at| {
      let [rex, code, modrm, ref rest @ ..] = *bytes.get(at..)? else {
         return None;
      };
      if rex & 0xF8 != 0x48 || code != op || modrm & 7 == 4 {
         return None;
      }
      let disp = match modrm >> 6 {
         1 => usize::from(*rest.first()?),
         2 => u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize,
         _ => return None,
      };
      Some((
         (rex >> 2 & 1) << 3 | modrm >> 3 & 7,
         (rex & 1) << 3 | modrm & 7,
         disp,
      ))
   })
}

/// A register's number, as [`mem_operands`] gives it.
fn number(register: Register) -> u8 {
   let (low, ext) = reg(register);
   ext << 3 | low
}

/// Locates `MessageContextMenu`'s item list builder (`build_fn`).
///
/// Also resolves the `message_id` / `channel_id` offsets in its input and the
/// `MenuItem` builders (`props_new`, `with_id`, `with_icon`, `with_color`,
/// `vec_push`).
#[expect(
   clippy::too_many_lines,
   reason = "cross-checks both Copy Message ID and Delete Message menu blocks"
)]
pub fn message_context_menu(image: &Image<'_>) -> Found<MessageContextMenu> {
   if let Some(hit) = preresolved(image, |s| s.message_context_menu) {
      return Ok(hit);
   }
   let anchor = one(
      "MessageContextMenu string",
      &literal(image, b"MessageContextMenu"),
   )?;
   let anchor_lea = one("MessageContextMenu xref", &lea_refs(image, anchor))?;
   let (build_fn, build_end) = image
      .function_bounds(anchor_lea)
      .ok_or("MessageContextMenu xref has no unwind entry")?;
   if !prologues(image).row.at(image, build_fn) {
      return Err("MessageContextMenu prologue changed".to_owned());
   }

   // Decode `msg_ptr_offset` (`lea arg0, [arg1 + disp]`) and `msg_id_offset`
   // (`mov reg, [rax + disp]`) from the head.
   let abi = Abi::of(image);
   let (arg0, arg1, rax) = (
      number(abi.arg(0)),
      number(abi.arg(1)),
      number(Register::RAX),
   );
   let head = image
      .read(build_fn, 0x160)
      .ok_or("MessageContextMenu head is unmapped")?;
   let msg_ptr_offset = mem_operands(head, 0x8D)
      .find(|&(reg, base, _)| reg == arg0 && base == arg1)
      .ok_or("MessageContextMenu message ptr offset not found")?
      .2;
   let msg_id_offset = mem_operands(head, 0x8B)
      .find(|&(reg, base, _)| reg != rax && base == rax)
      .ok_or("MessageContextMenu message id offset not found")?
      .2;
   if !(0x20..=0x200).contains(&msg_ptr_offset) || !(0x20..=0x200).contains(&msg_id_offset) {
      return Err(format!(
         "MessageContextMenu offsets out of range (msg={msg_ptr_offset:#x}, id={msg_id_offset:#x})"
      ));
   }

   // Soon after `MessageContextMenu`'s anchor call, a call computes message
   // permissions and reads `&message.channel_id` into its second argument,
   // `lea arg1, [msg + disp32]`, as far as anchor + 0x7D on Linux.
   let post_anchor_calls = calls_in(image, anchor_lea, 0xC0);
   let channel_id_offset = post_anchor_calls
      .iter()
      .find_map(|&(_, callee)| {
         let body = image.read(callee, 0x80)?;
         mem_operands(body, 0x8D)
            .find(|&(reg, _, disp)| reg == arg1 && (0x100..=0x300).contains(&disp))
            .map(|(.., disp)| disp)
      })
      .ok_or("MessageContextMenu channel_id offset not found")?;

   // Find the `Copy Message ID` and `Delete Message` `lea`s inside `build_fn`
   // directly (scanning only the ~19 KiB function instead of the whole `.text`).
   let build_bytes = image
      .read(build_fn, build_end - build_fn)
      .ok_or("MessageContextMenu body is unmapped")?;
   let find_in_build = |label: &[u8], name: &str| -> Found<usize> {
      let targets: HashSet<usize> = image.find_bytes(label).into_iter().collect();
      let mut hits = Vec::new();
      for idx in 0..build_bytes.len().saturating_sub(7) {
         if build_bytes[idx] & 0xF0 == 0x40
            && build_bytes[idx + 1] == 0x8D
            && build_bytes[idx + 2] & 0xC7 == 0x05
            && let Some(target) = rel32_target(image, build_fn + idx + 3)
            && targets.contains(&target)
         {
            hits.push(build_fn + idx);
         }
      }
      one(name, &hits)
   };
   let copy_id_lea = find_in_build(b"Copy Message ID", "Copy Message ID in MessageContextMenu")?;
   let delete_lea = find_in_build(b"Delete Message", "Delete Message in MessageContextMenu")?;

   let copy_calls = calls_in(image, copy_id_lea, 0x180);
   if copy_calls.len() < 5 {
      return Err(format!(
         "Copy Message ID block has only {} calls",
         copy_calls.len()
      ));
   }
   let copy_ctor = copy_calls[1].1;
   let with_id = copy_calls[2].1;
   let with_icon = copy_calls[3].1;
   let vec_push = copy_calls[4].1;

   let delete_calls = calls_in(image, delete_lea, 0x150);
   if delete_calls.len() < 6 {
      return Err(format!(
         "Delete Message block has only {} calls",
         delete_calls.len()
      ));
   }
   if delete_calls[2].1 != with_id
      || delete_calls[3].1 != with_icon
      || delete_calls[5].1 != vec_push
   {
      return Err("Copy Message ID and Delete Message helpers disagree".to_owned());
   }
   let with_color = delete_calls[4].1;

   // Walk `copy_ctor -> wrapper -> MenuItem::new_core -> MenuItemProps::new`
   // and verify the `MenuItemProps` size (`0x1C8`) and `Action` tag (`2`).
   let wrapper = straight_calls(image, copy_ctor)
      .last()
      .ok_or("copy-id ctor has no inner call")?
      .1;
   let core_ctor = straight_calls(image, wrapper)
      .last()
      .ok_or("MenuItem ctor wrapper has no core call")?
      .1;
   let core_bytes = function_code(image, core_ctor, "MenuItem core ctor")?;
   let props_new = calls_in(image, core_ctor, core_bytes.len())
      .first()
      .ok_or("MenuItem core ctor has no props_new call")?
      .1;
   let layout = menu_layout(image, core_bytes, vec_push)?;

   Ok(MessageContextMenu {
      build_fn,
      msg_ptr_offset,
      msg_id_offset,
      channel_id_offset,
      props_new,
      with_id,
      with_icon,
      with_color,
      vec_push,
      layout,
   })
}

/// Reads [`MenuLayout`] from the `MenuItem::Action` core constructor and
/// `Vec<MenuItem>::push`.
///
/// The constructor copies `MenuItemProps` in (`lea rdi, [sret + props];
/// lea rsi, ..; mov ecx, size; rep movsb`), clears the handler's tag (`and
/// qword [sret + d8], 0`), stores the `Rc<dyn Fn>` handler, and writes the
/// variant (`mov qword [sret], tag`). The push strides by the item size
/// (`imul reg, reg, size`).
fn menu_layout(image: &Image<'_>, core: &[u8], vec_push: usize) -> Found<MenuLayout> {
   let copy = core
      .windows(7)
      .position(|w| w[0] == 0xB9 && w[5..] == [0xF3, 0xA4])
      .ok_or("MenuItemProps copy not found")?;
   let props_size = imm_after(&core[copy..], &[0xB9]).ok_or("MenuItemProps size not found")?;
   let props = core[copy.saturating_sub(12)..copy]
      .windows(4)
      .find(|w| w[..2] == [0x48, 0x8D] && w[2] & 0xF8 == 0x78 && w[2] != 0x7C)
      .map(|w| usize::from(w[3]))
      .ok_or("MenuItemProps offset not found")?;
   let tail = &core[copy..];
   let (on_click, _) = rc_store(tail).ok_or("MenuItem handler store not found")?;
   let on_click_tag = tail
      .windows(5)
      .find(|w| w[..2] == [0x48, 0x83] && w[2] & 0xF8 == 0x60 && w[2] != 0x64 && w[4] == 0)
      .map(|w| usize::from(w[3]))
      .ok_or("MenuItem handler tag not found")?;
   let action_tag = tail
      .windows(7)
      .find(|w| w[..2] == [0x48, 0xC7] && w[2] < 8 && w[2] != 4 && w[2] != 5)
      .map(|w| u64::from(u32::from_le_bytes([w[3], w[4], w[5], w[6]])))
      .filter(|&tag| tag < 0x10)
      .ok_or("MenuItem::Action tag not found")?;
   let push = function_code(image, vec_push, "Vec<MenuItem>::push")?;
   let size = push
      .windows(7)
      .find(|w| w[0] & 0xF0 == 0x40 && w[1] == 0x69 && w[2] >= 0xC0)
      .map(|w| u32::from_le_bytes([w[3], w[4], w[5], w[6]]) as usize)
      .ok_or("Vec<MenuItem>::push stride not found")?;
   let size = fits("MenuItem", size, layout::SCRATCH_CAP)?;
   if props + props_size > size || on_click + 16 > size || on_click_tag + 8 > size {
      return Err("MenuItem fields sit past the MenuItem".to_owned());
   }
   Ok(MenuLayout {
      size,
      props,
      props_size,
      action_tag,
      on_click,
      on_click_tag,
   })
}

/// A `<T as IntoElement>::into_any_element` wrapper, the one small loader of
/// the type name `T` that copies `T` once (`mov arg2, size; call memcpy`), and
/// that size.
fn find_into_any(image: &Image<'_>, leas: &RefIndex, type_name: &[u8]) -> Found<(usize, usize)> {
   let len = mov_imm32(Abi::of(image).arg(2));
   let mut found = Vec::new();
   for addr in image.find_bytes(type_name) {
      for lea in leas.sites(addr) {
         let Some((start, end)) = image.function_bounds(lea) else {
            continue;
         };
         if end.saturating_sub(start) >= 0x100 || found.iter().any(|&(f, _)| f == start) {
            continue;
         }
         let Some(code) = image.read(start, end - start) else {
            continue;
         };
         // Whole instructions only: a `mov edx, imm32` is one `BA` byte, which
         // a displacement can hold too.
         let mut copies = Vec::new();
         let mut decoder = Decoder::with_ip(64, code, start as u64, DecoderOptions::NONE);
         while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
               break;
            }
            if ins.len() == len.len() + 4
               && let Ok(ip) = usize::try_from(ins.ip())
               && let Some(bytes) = code.get(ip - start..ip - start + ins.len())
               && let Some(size) = imm_after(bytes, &len)
            {
               copies.push(size);
            }
         }
         if let [size] = copies[..] {
            found.push((start, size));
         }
      }
   }
   let label = std::str::from_utf8(type_name).unwrap_or("into_any");
   let (func, size) = one(label, &found)?;
   Ok((func, fits(label, size, layout::SCRATCH_CAP)?))
}

/// Every RIP-relative `lea` loading any occurrence of `needle`, scanning the
/// image bytes once.
fn needle_leas(image: &Image<'_>, needle: &[u8]) -> Vec<usize> {
   let indexes = ref_indexes(image);
   image
      .find_bytes(needle)
      .into_iter()
      .flat_map(|addr| indexes.leas.sites(addr))
      .collect()
}

/// What the native modal overlay builds and hooks.
///
/// `Workspace::render_overlays`, the `mana_html::hosted::modal::Modal`
/// builders, `Vec<AnyElement>::push`, `Div::id` (required for mouse-wheel
/// scrolling), GPUI's `WM_USER+5` force-redraw validation-number offset, and
/// the backdrop's click-outside wiring.
#[derive(Clone, Copy)]
pub struct Modal {
   pub overlay_render: usize,
   pub vec_push_any: usize,
   pub modal_new: usize,
   pub modal_into_any: usize,
   pub modal_child_div: usize,
   pub modal_footer_button: usize,
   pub div_id: usize,
   pub window_validation_offset: usize,
   pub dismiss: Dismiss,
   pub layout: ModalLayout,
}

/// `mana_html::hosted::modal::Modal`.
#[derive(Debug, Clone, Copy)]
pub struct ModalLayout {
   pub size: usize,
   /// `Vec<AnyElement>` of body children and of footer buttons.
   pub children: usize,
   pub footer: usize,
   /// `Option<SharedString>`.
   pub subtitle: usize,
   /// `Option<Rc<dyn Fn(&mut Window, &mut App)>>`.
   pub on_close: usize,
   /// The `ModalSize` field.
   pub scale: usize,
}

/// What Discord's overlay `backdrop` uses to close on a press outside the
/// dialog.
///
/// `Interactivity::on_mouse_down` pushes a `Box<dyn Fn(&MouseDownEvent,
/// DispatchPhase, &Hitbox, &mut Window, &mut App)>`, whose wrapper checks
/// `Hitbox::is_hovered` and calls `cx.stop_propagation()`.
#[derive(Debug, Clone, Copy)]
pub struct Dismiss {
   /// `Interactivity` offset of the mouse-down listener `Vec`.
   pub mouse_down_listeners: usize,
   /// `Vec<Box<dyn ..>>::push(vec, data, vtable)`.
   pub listener_push: usize,
   /// `Hitbox::is_hovered(&Hitbox, &Window) -> bool`.
   pub hitbox_is_hovered: usize,
   /// `App` offset of `propagate_event`.
   pub propagate_event: usize,
}

/// Locates `Workspace::render_overlays` (`nav-overlay-popout-layer`), `Modal`
/// builders, `Vec<AnyElement>::push`, `Div::id`, and GPUI's
/// `WM_GPUI_FORCE_UPDATE_WINDOW` (`0x405`) validation offset.
#[expect(
   clippy::too_many_lines,
   reason = "one locator per modal builder, cross-checked"
)]
pub fn modal(image: &Image<'_>, div_into_any: usize, div: &DivLayout) -> Found<Modal> {
   const MODAL_TYPE: &[u8] = b"mana_html::hosted::modal::Modal";
   const BUTTON_TYPE: &[u8] = b"mana_gpui::components::button::Button";
   if let Some(hit) = preresolved(image, |s| s.modal) {
      return Ok(hit);
   }
   // `Modal::child::<Div>` and `Modal::footer_button` push an `AnyElement`
   // into one of the `Modal`'s `Vec`s (`lea arg0, [modal + vec]; lea arg1,
   // [element]; call push`) and return it by copy (`mov ecx, size`), Win64
   // with its SEH `nop` between. The child pusher is the `Div` one whose
   // `Vec` is not the footer's.
   let indexes = ref_indexes(image);

   let overlay_str = one(
      "nav-overlay-popout-layer",
      &image.find_bytes(b"nav-overlay-popout-layer"),
   )?;
   let overlay_leas: Vec<usize> = indexes.leas.sites(overlay_str).collect();
   let overlay_lea = one("nav-overlay-popout-layer load", &overlay_leas)?;
   let (overlay_render, overlay_end) = image
      .function_bounds(overlay_lea)
      .ok_or("Workspace::render_overlays has no unwind entry")?;
   if !prologues(image).frame.at(image, overlay_render) {
      return Err("Workspace::render_overlays prologue changed".to_owned());
   }

   // `Modal::new` (about 1 KiB) shares a `mana-modal` literal with the large
   // `Modal::render` (> 0x4000, frame prologue). ELF builds keep a copy of it
   // per codegen unit, so the most called one is taken.
   let mut ranked = Vec::new();
   for addr in literal(image, b"mana-modal") {
      let mut funcs: Vec<(usize, usize)> = indexes
         .leas
         .sites(addr)
         .filter_map(|lea| image.function_bounds(lea))
         .collect();
      funcs.sort_unstable();
      funcs.dedup();
      let rendered = funcs
         .iter()
         .any(|&(start, end)| end - start > 0x4000 && prologues(image).frame.at(image, start));
      if !rendered {
         continue;
      }
      ranked.extend(
         funcs
            .into_iter()
            .filter(|&(start, end)| end - start <= 0x800)
            .map(|(start, _)| (indexes.calls.sites(start).count(), start)),
      );
   }
   ranked.sort_unstable_by(|a, b| b.cmp(a));
   ranked.dedup();
   let modal_new = clear_winner("Modal::new", &ranked, 4)?;

   let (modal_into_any, modal_size) = find_into_any(image, &indexes.leas, MODAL_TYPE)?;
   let (button_into_any, _) = find_into_any(image, &indexes.leas, BUTTON_TYPE)?;

   let arg0 = Abi::of(image).arg(0);
   let copy = [
      &[0xB9][..],
      &u32::try_from(modal_size).unwrap_or(0).to_le_bytes(),
   ]
   .concat();
   let copy_hits = image.find_code_bytes(&copy);
   let mut pushers: Vec<(usize, usize, usize, usize)> = Vec::new();
   for &at in &copy_hits {
      let Some(call) = at.checked_sub(5 + usize::from(image.read(at - 1, 1) == Some(&[0x90])))
      else {
         continue;
      };
      let Some((start, end)) = image.function_bounds(call) else {
         continue;
      };
      if image.read(call, 1) != Some(&[0xE8]) || pushers.iter().any(|p| p.0 == start) {
         continue;
      }
      let vec = image
         .read(call - 12, 12)
         .and_then(|before| (0..before.len()).find_map(|at| lea_disp8(&before[at..], arg0)));
      let (Some(first), Some(push_fn), Some(vec)) = (
         calls_in(image, start, end - start)
            .first()
            .map(|&(_, callee)| callee),
         rel32_target(image, call + 1),
         vec.map(usize::from),
      ) else {
         continue;
      };
      pushers.push((start, first, push_fn, vec));
   }
   let footers: Vec<(usize, usize, usize)> = pushers
      .iter()
      .filter(|p| p.1 == button_into_any)
      .map(|p| (p.0, p.2, p.3))
      .collect();
   let (modal_footer_button, push_b, footer) = one("Modal::footer_button", &footers)?;
   let childs: Vec<(usize, usize, usize)> = pushers
      .iter()
      .filter(|p| p.1 == div_into_any && p.3 != footer)
      .map(|p| (p.0, p.2, p.3))
      .collect();
   let (modal_child_div, vec_push_any, children) = one("Modal::child<Div>", &childs)?;
   if vec_push_any != push_b {
      return Err("Modal child/footer Vec<AnyElement>::push disagree".to_owned());
   }
   if !callees(image, overlay_render, overlay_end)
      .into_iter()
      .any(|callee| callee == vec_push_any || same_code(image, callee, vec_push_any))
   {
      return Err(
         "Workspace::render_overlays no longer pushes via Vec<AnyElement>::push".to_owned(),
      );
   }

   // `Div::id` is the first call after `lea` of `"game-server-shop-carousel"`,
   // checking `ElementId::None` in `Interactivity` (`cmp byte ptr [rcx +
   // disp32], 0xff`). Multiple CGUs may duplicate the literal, so filter loads
   // by `Div::id`'s third-argument register across all copies.
   let abi = Abi::of(image);
   let carousel_leas: Vec<usize> = image
      .find_bytes(b"game-server-shop-carousel")
      .into_iter()
      .flat_map(|addr| indexes.leas.sites(addr))
      .filter(|&lea| image.read(lea, 3) == Some(&lea_rip(abi.arg(2))[..]))
      .collect();
   let carousel_lea = one("game-server-shop-carousel load", &carousel_leas)?;
   let div_id = calls_in(image, carousel_lea, 0x30)
      .first()
      .ok_or("Div::id call after carousel anchor not found")?
      .1;
   // `cmp byte [interactivity + disp32], 0xff`, `ElementId::None`.
   if !image.read(div_id, 0x200).is_some_and(|code| {
      code
         .windows(7)
         .any(|w| w[0] == 0x80 && w[1] & 0xF8 == 0xB8 && !matches!(w[1] & 7, 4 | 5) && w[6] == 0xFF)
   }) {
      return Err("Div::id element_id offset check failed".to_owned());
   }

   let window_validation_offset = match abi {
      Abi::Win64 => window_validation(image)?,
      Abi::SysV => 0,
   };

   Ok(Modal {
      overlay_render,
      vec_push_any,
      modal_new,
      modal_into_any,
      modal_child_div,
      modal_footer_button,
      div_id,
      window_validation_offset,
      dismiss: backdrop_dismiss(image, overlay_render, overlay_end, div)?,
      layout: ModalLayout {
         size: modal_size,
         children,
         footer,
         subtitle: modal_subtitle(image, modal_size, &copy_hits)?,
         on_close: modal_on_close(image, modal_size, &copy_hits)?,
         scale: modal_scale(image, modal_new, modal_size)?,
      },
   })
}

/// GPUI's Wayland frame scheduling, which [`wayland_frame`] locates.
///
/// Each `WaylandWindow` is `{state, callbacks, status, ping, requested}`:
/// `status` an `Rc<Cell<u8>>` (7 idle, 5 requested, 1 in flight, 2 again),
/// `ping` the calloop `Ping` whose callback calls [`Self::frame`] on every
/// requested window, and `requested` an `Rc<Cell<Option<Instant>>>`.
#[derive(Debug, Clone, Copy)]
pub struct WaylandFrame {
   /// `WaylandWindowStatePtr::frame(&window, requested, force)`, which hands
   /// the window's `request_frame` callback `state + force_render` as its
   /// `force_render`.
   pub frame: usize,
   pub force_render: usize,
   /// calloop's `Ping::ping(&ping)`, safe from any thread.
   pub ping: usize,
}

/// Locates [`WaylandFrame`] from `frame`'s start and the `request_frame` that
/// moves `status` from idle to requested and pings, on System V builds.
///
/// `frame` loads `force_render` with the first `movzx r8d, byte [state +
/// disp32]`, whose state register changed from r13 to r12 after build 2233.
pub fn wayland_frame(image: &Image<'_>) -> Found<WaylandFrame> {
   const FRAME: Pattern = Pattern::new(
      "55 41 57 41 56 41 55 41 54 53 48 81 EC ?? ?? ?? ?? 48 8B 6F 10 C6 45 10 01 4C 8B",
   );
   /// `status` at +0x10, idle 7 to requested 5, `requested` at +0x20 set to
   /// `Instant::now()`, then a tail call to `Ping::ping(&self.ping)` at +0x18.
   const REQUEST: Pattern = Pattern::new(
      "48 8B 47 10 0F B6 48 10 83 F9 07 74 ?? 83 F9 01 75 ?? C6 40 10 02 48 83 C4 08 5B 41 5E C3 \
       C6 40 10 05 4C 8B 77 20 48 89 FB FF 15 ?? ?? ?? ?? 49 89 46 10 41 89 56 18 48 83 C3 18 48 \
       89 DF 48 83 C4 08 5B 41 5E FF 25",
   );
   const REQUEST_LEN: usize = 71;
   if let Some(hit) = preresolved(image, |s| s.wayland_frame) {
      return Ok(hit);
   }
   let frame = one("Wayland frame", &image.scan(FRAME))?;
   let force_render = image
      .read(frame, 0x80)
      .and_then(|code| {
         let mut decoder = Decoder::with_ip(64, code, frame as u64, DecoderOptions::NONE);
         for _ in 0..24 {
            if !decoder.can_decode() {
               break;
            }
            let ins = decoder.decode();
            if ins.is_invalid() {
               break;
            }
            if ins.mnemonic() == Mnemonic::Movzx
               && ins.op0_kind() == OpKind::Register
               && ins.op0_register() == Register::R8D
               && ins.op1_kind() == OpKind::Memory
               && !ins.is_ip_rel_memory_operand()
               && ins.memory_base() != Register::None
               && ins.memory_size() == MemorySize::UInt8
               && ins.memory_displ_size() >= 4
            {
               return usize::try_from(ins.memory_displacement64()).ok();
            }
         }
         None
      })
      .ok_or("Wayland frame force_render did not decode")?;
   let request = one("Wayland request_frame", &image.scan(REQUEST))?;
   let ping = rel32_target(image, request + REQUEST_LEN)
      .and_then(|slot| image.read_usize(slot))
      .filter(|&ping| image.is_code(ping))
      .ok_or("Wayland request_frame ping did not decode")?;
   Ok(WaylandFrame {
      frame,
      force_render,
      ping,
   })
}

/// The branch that skips looking up `vapostproc` for a clip pipeline, and the
/// bytes that make it unconditional.
#[derive(Clone, Copy, Debug)]
pub struct VaScalerSkip {
   pub at: usize,
   pub patch: &'static [u8],
}

/// The `jne` before the `vapostproc` lookup that jumps where a failed lookup
/// goes.
///
/// With Mesa's radeonsi, `vapostproc` fails every frame after the first with
/// `vaBeginPicture: invalid VASurfaceID` (build 2233), freezing the clip.
pub fn va_scaler_lookup(image: &Image<'_>) -> Found<VaScalerSkip> {
   if let Some(hit) = preresolved(image, |s| s.va_scaler_lookup) {
      return Ok(hit);
   }
   if Abi::of(image) != Abi::SysV {
      return Err("the VA scaler lookup is decoded on Linux builds only".to_owned());
   }
   let skips = image
      .find_bytes(b"\0vapostproc\0")
      .into_iter()
      .flat_map(|text| lea_refs(image, text + 1))
      .filter_map(|lea| {
         let (start, end) = image.function_bounds(lea)?;
         let code = image.read(start, end - start)?;
         let mut decoder = Decoder::with_ip(64, code, start as u64, DecoderOptions::NONE);
         let mut insns = Vec::new();
         while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
               break;
            }
            insns.push(ins);
         }
         let at = insns
            .iter()
            .position(|ins| usize::try_from(ins.ip()).ok() == Some(lea))?;
         let skip = insns[at.saturating_sub(4)..at]
            .iter()
            .rfind(|ins| ins.mnemonic() == Mnemonic::Jne)?;
         let fails = insns[at..insns.len().min(at + 6)]
            .iter()
            .find(|ins| ins.mnemonic() == Mnemonic::Je)?;
         let skip_target = skip.near_branch_target();
         if skip_target == 0 || skip_target != fails.near_branch_target() {
            return None;
         }
         let skip_addr = usize::try_from(skip.ip()).ok()?;
         // `jne rel8` becomes `jmp rel8`, `jne rel32` a `nop` and `jmp rel32`.
         let patch: &'static [u8] = match image.read(skip_addr, 2)? {
            [0x75, _] => &[0xEB],
            [0x0F, 0x85] => &[0x90, 0xE9],
            _ => return None,
         };
         Some(VaScalerSkip {
            at: skip_addr,
            patch,
         })
      })
      .collect::<Vec<_>>();
   one("VA scaler lookup", &skips)
}

/// GPUI's `LinuxPlatform::primary_display` and `displays`, the slot before
/// it in the `Platform` vtable.
#[derive(Debug, Clone, Copy)]
pub struct LinuxPrimaryDisplay {
   pub primary_display: usize,
   pub displays: usize,
}

pub const LINUX_PRIMARY_DISPLAY_PROLOGUE: Prologue = Prologue {
   pattern: Pattern::new("41 57 41 56 53 48 83 EC ?? 48 B8 FF FF FF FF FF FF FF 7F"),
   len: 19,
};

pub fn linux_primary_display(image: &Image<'_>) -> Found<LinuxPrimaryDisplay> {
   const PRIMARY: Pattern = Pattern::new(
      "41 57 41 56 53 48 83 EC ?? 48 B8 FF FF FF FF FF FF FF 7F 48 8B 4F ?? 48 39 C1 0F 83 ?? ?? \
       ?? ?? 48 89 FB 48 8D 51 01 48 89 57 ?? 83 7F ?? 02 0F 85",
   );
   if let Some(hit) = preresolved(image, |s| s.linux_primary_display) {
      return Ok(hit);
   }
   if Abi::of(image) != Abi::SysV {
      return Err("the Linux primary display is decoded on Linux builds only".to_owned());
   }
   let primary_display = one("Linux primary_display", &image.scan(PRIMARY))?;
   let code_at = |slot: usize| image.read_usize(slot).filter(|&func| image.is_code(func));
   // Skips the `.rela.dyn` addend `sigscan` also sees.
   let slots: Vec<usize> = image
      .pointers_to(primary_display)
      .into_iter()
      .filter(|&slot| slot >= 8 && code_at(slot - 8).is_some() && code_at(slot + 8).is_some())
      .collect();
   let slot = one("Linux primary_display vtable slot", &slots)?;
   let displays = code_at(slot - 8).ok_or("Linux displays vtable slot did not decode")?;
   Ok(LinuxPrimaryDisplay {
      primary_display,
      displays,
   })
}

/// GPUI's `Zed::Window` `WndProc` checks `wParam == *(rc + disp32)` for
/// `WM_USER+5` (`0x405`, `WM_GPUI_FORCE_UPDATE_WINDOW`), a Win32 message.
fn window_validation(image: &Image<'_>) -> Found<usize> {
   const VALIDATION_PAT: Pattern = Pattern::new(
      "8D 83 FF FB FF FF 83 F8 13 0F 87 ?? ?? ?? ?? B9 ?? ?? ?? ?? 0F A3 C1 0F 83 ?? ?? ?? ?? 4C \
       3B B2",
   );
   let val_hit = one("GPUI window validation check", &image.scan(VALIDATION_PAT))?;
   let offset = imm32(image, val_hit + 32).ok_or("GPUI window validation offset did not decode")?;
   if !(0x400..=0x4000).contains(&offset) {
      return Err(format!(
         "GPUI window validation offset out of range ({offset:#x})"
      ));
   }
   Ok(offset)
}

/// The best of `ranked` (`(count, value)`, sorted down) if it beats the
/// runner-up `margin` times over.
fn clear_winner(what: &str, ranked: &[(usize, usize)], margin: usize) -> Found<usize> {
   match ranked {
      [(top, value), rest @ ..] if rest.first().is_none_or(|&(next, _)| *top >= margin * next) => {
         Ok(*value)
      },
      _ => Err(format!(
         "{what} is ambiguous ({:x?})",
         &ranked[..ranked.len().min(4)]
      )),
   }
}

/// Small functions that return a `size`-byte struct by copy, `mov arg2,
/// size; call memcpy` or `mov ecx, size; rep movsb`.
fn copy_returners(
   image: &Image<'_>,
   size: usize,
   max_len: usize,
   b9_hits: &[usize],
) -> Vec<(usize, usize)> {
   let Ok(size) = u32::try_from(size) else {
      return Vec::new();
   };
   let le = size.to_le_bytes();
   let arg2_pat = [mov_imm32(Abi::of(image).arg(2)), le.to_vec()].concat();
   let mut funcs: Vec<(usize, usize)> = image
      .find_code_bytes(&arg2_pat)
      .into_iter()
      .chain(b9_hits.iter().copied())
      .filter_map(|at| image.function_bounds(at))
      .filter(|&(start, end)| end - start <= max_len)
      .collect();
   funcs.sort_unstable();
   funcs.dedup();
   funcs
}

/// `Modal::subtitle`, the most called small `SharedString` setter on a
/// `Modal` (160 callers to 2 for the next on 2026-11 builds).
fn modal_subtitle(image: &Image<'_>, size: usize, b9_hits: &[usize]) -> Found<usize> {
   let indexes = ref_indexes(image);
   let mut setters: Vec<(usize, usize)> = copy_returners(image, size, 0x180, b9_hits)
      .into_iter()
      .filter_map(|(start, end)| {
         let field = shared_string_setter(image.read(start, end - start)?)?;
         Some((indexes.calls.sites(start).count(), field))
      })
      .filter(|&(_, field)| field + 24 <= size)
      .collect();
   setters.sort_unstable_by(|a, b| b.cmp(a));
   clear_winner("Modal subtitle setter", &setters, 4)
}

/// `Modal::on_close`, the `Rc<dyn Fn>` most often stored into a `Modal` right
/// before it is returned by copy (344 stores, the only field on 2026-11
/// builds).
fn modal_on_close(image: &Image<'_>, size: usize, b9_hits: &[usize]) -> Found<usize> {
   let mut votes: HashMap<usize, usize> = HashMap::new();
   for &at in b9_hits {
      let Some(window) = image.read(at.saturating_sub(0x24), 0x24 + 0x10) else {
         continue;
      };
      if let Some((field, Some(copy))) = rc_store(window)
         && copy == size
         && field + 16 <= size
      {
         *votes.entry(field).or_default() += 1;
      }
   }
   let mut ranked: Vec<(usize, usize)> = votes.into_iter().map(|(at, n)| (n, at)).collect();
   ranked.sort_unstable_by(|a, b| b.cmp(a));
   clear_winner("Modal on_close store", &ranked, 4)
}

/// How often each byte of a `size`-byte struct is set right after `ctor`
/// returns it, over every call site, most set first.
fn post_ctor_byte_stores(image: &Image<'_>, ctor: usize, size: usize) -> Vec<(usize, usize)> {
   let mut counts: HashMap<usize, usize> = HashMap::new();
   let abi = Abi::of(image);
   let indexes = ref_indexes(image);
   for site in indexes.calls.sites(ctor) {
      let Some((len, _)) = image
         .read(site, 6)
         .and_then(|call| call_target(image, call, site))
      else {
         continue;
      };
      let (Some(before), Some(after)) =
         (image.read(site - 0x30, 0x30), image.read(site + len, 0x60))
      else {
         continue;
      };
      let mut seen = HashSet::new();
      for (at, _) in
         phoenix_hook::x86::sret_byte_stores(abi, before, site - 0x30, after, site + len)
      {
         if at < size && seen.insert(at) {
            *counts.entry(at).or_default() += 1;
         }
      }
   }
   let mut ranked: Vec<(usize, usize)> = counts.into_iter().map(|(at, n)| (n, at)).collect();
   ranked.sort_unstable_by(|a, b| b.cmp(a));
   ranked
}

/// `Modal::size`, the byte Discord most often sets right after `Modal::new`
/// (28 call sites to 3 on 2026-11 builds).
fn modal_scale(image: &Image<'_>, modal_new: usize, size: usize) -> Found<usize> {
   clear_winner(
      "Modal size store",
      &post_ctor_byte_stores(image, modal_new, size),
      4,
   )
}

/// Follows the `"backdrop"` element in `Workspace::render_overlays` down to its
/// `on_mouse_down` call, a few small helpers deep.
fn backdrop_dismiss(
   image: &Image<'_>,
   overlay: usize,
   overlay_end: usize,
   div: &DivLayout,
) -> Found<Dismiss> {
   let body = image
      .read(overlay, overlay_end - overlay)
      .ok_or("Workspace::render_overlays unreadable")?;
   let backdrop: Vec<usize> = body
      .windows(7)
      .enumerate()
      .filter(|(_, w)| w[1] == 0x8D && w[0] & 0xF0 == 0x40 && w[2] & 0xC7 == 0x05)
      .filter_map(|(offset, _)| {
         let lea = overlay + offset;
         let target = rel32_target(image, lea + 3)?;
         (image.read(target, 8)? == b"backdrop").then_some(lea)
      })
      .collect();
   let backdrop = one("backdrop load in render_overlays", &backdrop)?;

   // Breadth-first over small callees: `when(..)` -> `|div| ..` ->
   // `on_mouse_down`.
   let mut frontier: Vec<(usize, Option<usize>)> = calls_in(image, backdrop, 0x400)
      .into_iter()
      .map(|(_, callee)| (callee, None))
      .collect();
   let mut seen = HashSet::new();
   for _ in 0..3 {
      let mut next = Vec::new();
      for (func, parent) in frontier {
         let Some((start, end)) = image.function_bounds(func) else {
            continue;
         };
         if start != func || end - start > 0x400 || !seen.insert(func) {
            continue;
         }
         if let Some(found) = on_mouse_down_shape(image, start, end, div.interactivity_size) {
            let accessor_ok = parent.is_some_and(|parent| {
               image
                  .function_bounds(parent)
                  .is_some_and(|(p_start, p_end)| {
                     calls_in(image, p_start, p_end - p_start)
                        .iter()
                        .any(|&(_, callee)| interactivity_accessor(image, callee, div))
                  })
            });
            if !accessor_ok {
               return Err("on_mouse_down caller no longer reads Div's Interactivity".to_owned());
            }
            return Ok(found);
         }
         next.extend(
            calls_in(image, start, end - start)
               .into_iter()
               .map(|(_, callee)| (callee, Some(start))),
         );
      }
      frontier = next;
   }
   Err("backdrop on_mouse_down not found".to_owned())
}

/// `mov rax, [rcx + interactivity]` early in `Div`'s `interactivity()`.
fn interactivity_accessor(image: &Image<'_>, func: usize, div: &DivLayout) -> bool {
   let Ok(disp) = u8::try_from(div.interactivity) else {
      return false;
   };
   let [rex, op, modrm] = rm_disp8(0x8B, Register::RAX, Abi::of(image).arg(0));
   let want = [rex, op, modrm, disp];
   image
      .read(func, 0x20)
      .is_some_and(|head| head.windows(4).any(|w| w == want))
}

/// `Interactivity::on_mouse_down`: `add reg, <vec offset>`, then
/// `lea arg2, [vtable]; ...; jmp <push>`, where the vtable's `call` starts
/// with the `DispatchPhase::Bubble` test and calls `Hitbox::is_hovered`.
///
/// The listener is `call(self, event, phase, hitbox, ..)`, so the event,
/// phase and hitbox sit in the second to fourth argument registers.
fn on_mouse_down_shape(
   image: &Image<'_>,
   start: usize,
   end: usize,
   interactivity_size: usize,
) -> Option<Dismiss> {
   let abi = Abi::of(image);
   let body = image.read(start, end - start)?;
   let lea = body.windows(3).position(|w| w == lea_rip(abi.arg(2)))?;
   let vtable = rel32_target(image, start + lea + 3)?;
   let listener_push = (lea + 7..body.len().min(lea + 23))
      .find_map(|at| jump_target(image, &body[at..], start + at))?;
   let add = body[..lea]
      .windows(3)
      .rposition(|w| w[0] & 0xFE == 0x48 && w[1] == 0x81 && w[2] & 0xF8 == 0xC0)?;
   let mouse_down_listeners = imm32(image, start + add + 3)?;
   if mouse_down_listeners + 0x18 > interactivity_size || !image.is_code(listener_push) {
      return None;
   }

   let call = image.read_usize(vtable + 0x28)?;
   let wrapper = image.read(call, 0x100)?;
   let phase = test_self(abi.arg(2));
   if !phase
      .iter()
      .any(|test| wrapper[..0x10].windows(test.len()).any(|w| w == test))
   {
      return None;
   }
   // `mov arg0, hitbox; (mov arg1, window;) call is_hovered; test al, al; je
   // ..; mov byte [cx + disp32], 0`
   let hitbox = mov_rr(abi.arg(0), abi.arg(3));
   let (at, hitbox_is_hovered, propagate_event) = (0..wrapper.len()).find_map(|at| {
      let w = wrapper.get(at..)?;
      if !hitbox.iter().any(|mov| w.starts_with(mov)) {
         return None;
      }
      let skip = if w.get(3)? & 0xF8 == 0x48 && matches!(w.get(4)?, 0x89 | 0x8B) {
         6
      } else {
         3
      };
      let (len, callee) = call_target(image, &w[skip..], call + at + skip)?;
      let w = w.get(skip + len..skip + len + 11)?;
      (w[..3] == [0x84, 0xC0, 0x74]
         && w[4] == 0xC6
         && w[5] & 0xC0 == 0x80
         && w[5] & 0x07 != 0x04
         && w[10] == 0)
         .then(|| {
            (
               at,
               callee,
               u32::from_le_bytes([w[6], w[7], w[8], w[9]]) as usize,
            )
         })
   })?;
   // A button listener compares `event.button` first (`mov al, [event +
   // disp8]`), which rules out the scroll and move listener `Vec`s of the same
   // shape.
   let event = 0x40 | reg(abi.arg(1)).0;
   if !wrapper[..at]
      .windows(2)
      .any(|w| w == [0x8A, event] || w == [0xB6, event])
   {
      return None;
   }
   (image.is_code(hitbox_is_hovered) && propagate_event < 0x10000).then_some(Dismiss {
      mouse_down_listeners,
      listener_push,
      hitbox_is_hovered,
      propagate_event,
   })
}

/// Native Mana/GPUI `FieldState`, `TextInput`, and `TextArea` bindings for
/// in-app URL entry and plugin code editing.
#[derive(Clone, Copy)]
pub struct TextFields {
   pub cx_new_single: usize,
   pub cx_new_multiline: usize,
   pub entity_map_get: usize,
   pub entity_downgrade: usize,
   pub weak_drop: usize,
   pub text_get: usize,
   pub set_value: usize,
   pub update_entity_dyn: usize,
   pub arc_drop_slow: usize,
   pub text_input_new: usize,
   pub text_input_into_any: usize,
   pub text_area_new: usize,
   pub text_area_into_any: usize,
   pub layout: FieldLayout,
}

/// Mana `FieldState`, the hosted `TextInput` and `TextArea` built on it, and
/// the GPUI handles they go through.
#[derive(Debug, Clone, Copy)]
pub struct FieldLayout {
   pub text_input_size: usize,
   pub text_input_entity: usize,
   pub text_area_size: usize,
   pub text_area_entity: usize,
   /// `TextArea`'s `min_rows: Option<u8>`, with `max_rows` 2 bytes on, or
   /// `None` when `TextArea::new` no longer shows them.
   pub text_area_rows: Option<usize>,
   /// `FieldState`'s `Option<SharedString>` slots: the two placeholders and
   /// the value `set_value` clears.
   pub placeholders: [usize; 2],
   pub pending_value: usize,
   /// `App`'s `EntityMap`.
   pub app_entities: usize,
   /// The `Weak` inside a `WeakEntity`, what `weak_drop` takes a pointer to.
   pub weak_ptr: usize,
}

/// `FieldState::new(out, a, b)` and `new_multiline`, thunks that pass their
/// arguments on to `inner(out, multiline, a, b)`, and that inner function:
/// the pair whose inner function ends by clearing three
/// `Option<SharedString>`s. Win64 calls it; System V calls or tail-jumps to
/// it.
fn field_state_new(image: &Image<'_>, abi: Abi) -> Found<(usize, usize, usize)> {
   /// Thunk patterns and where the call or jump to the inner function sits.
   type Thunks<'a> = &'a [(Pattern, usize)];
   let (singles, multis): (Thunks<'_>, Thunks<'_>) = match abi {
      Abi::Win64 => (
         &[(
            Pattern::new("56 48 83 EC 20 4D 89 C1 49 89 D0 48 89 CE 31 D2 E8"),
            16,
         )],
         &[(
            Pattern::new("56 48 83 EC 20 4D 89 C1 49 89 D0 48 89 CE B2 01 E8"),
            16,
         )],
      ),
      Abi::SysV => (
         &[
            (Pattern::new("48 89 D1 48 89 F2 31 F6"), 8),
            (Pattern::new("53 48 89 D1 48 89 F2 48 89 FB 31 F6"), 12),
         ],
         &[
            (Pattern::new("48 89 D1 48 89 F2 6A 01 5E"), 9),
            (
               Pattern::new("53 48 89 D1 48 89 F2 48 89 FB BE 01 00 00 00"),
               15,
            ),
         ],
      ),
   };
   let inner = |at: usize| {
      let code = image.read(at, 6)?;
      call_target(image, code, at)
         .map(|(_, target)| target)
         .or_else(|| jump_target(image, code, at))
   };
   let thunks = |shapes: &[(Pattern, usize)]| -> Vec<(usize, usize)> {
      shapes
         .iter()
         .flat_map(|&(pattern, at)| {
            image
               .scan(pattern)
               .into_iter()
               .filter_map(move |thunk| Some((thunk, inner(thunk + at)?)))
         })
         .collect()
   };
   let multis: HashMap<usize, usize> = thunks(multis)
      .into_iter()
      .map(|(thunk, target)| (target, thunk))
      .collect();
   let pairs: Vec<(usize, usize, usize)> = thunks(singles)
      .into_iter()
      .filter(|&(_, target)| field_slots(image, target).is_some())
      .filter_map(|(thunk, target)| Some((thunk, *multis.get(&target)?, target)))
      .collect();
   one("FieldState::new thunks", &pairs)
}

/// The last three `None` stores `FieldState::new` ends with, in its own body
/// or, where System V outlines its tail, in the one callee that holds them.
fn field_slots(image: &Image<'_>, inner: usize) -> Option<Vec<usize>> {
   let last3 = |func: usize| {
      let slots = none_stores(function_code(image, func, "").ok()?);
      slots
         .get(slots.len().checked_sub(3)?..)
         .map(<[usize]>::to_vec)
   };
   last3(inner).or_else(|| {
      let (start, end) = image.function_bounds(inner)?;
      calls_in(image, start, end - start)
         .into_iter()
         .find_map(|(_, callee)| last3(callee))
   })
}

/// `(site, callee)` of the direct and `[rip + slot]` calls among the first
/// `max` instructions from `start` to `end`.
fn decoded_calls(image: &Image<'_>, start: usize, end: usize, max: usize) -> Vec<(usize, usize)> {
   let Some(body) = image.read(start, end.saturating_sub(start)) else {
      return Vec::new();
   };
   let mut out = Vec::new();
   let mut decoder = Decoder::with_ip(64, body, start as u64, DecoderOptions::NONE);
   for _ in 0..max {
      if !decoder.can_decode() {
         break;
      }
      let ins = decoder.decode();
      if ins.is_invalid() {
         break;
      }
      if ins.mnemonic() == Mnemonic::Call
         && let Ok(ip) = usize::try_from(ins.ip())
         && let Some(bytes) = body.get(ip - start..ip - start + ins.len())
         && let Some((_, callee)) = call_target(image, bytes, ip)
      {
         out.push((ip, callee));
      }
   }
   out
}

/// The end of the first `ret` between `start` and `end`. ELF builds place
/// their landing pads after it.
fn first_ret(image: &Image<'_>, start: usize, end: usize) -> usize {
   let Some(body) = image.read(start, end.saturating_sub(start)) else {
      return end;
   };
   let mut decoder = Decoder::with_ip(64, body, start as u64, DecoderOptions::NONE);
   while decoder.can_decode() {
      let ins = decoder.decode();
      if ins.is_invalid() {
         break;
      }
      if ins.mnemonic() == Mnemonic::Ret && ins.op_count() == 0 {
         return usize::try_from(ins.next_ip()).unwrap_or(end);
      }
   }
   end
}

/// `inc qword ptr [base + disp32]`, the `App` pending-update bump.
fn inc_disp32(base: Register) -> [u8; 3] {
   let (number, ext) = reg(base);
   [0x48 | ext, 0xFF, 0x80 | number]
}

/// Locates Mana `FieldState` creation, text read/write, and hosted
/// `TextInput`/`TextArea` element constructors.
#[expect(
   clippy::too_many_lines,
   reason = "resolves and cross-checks FieldState, TextInput, and TextArea together"
)]
pub fn text_fields(image: &Image<'_>) -> Found<TextFields> {
   const READ_PANIC: &[u8] = b"readmana_gpui::components::rich_text::state::RichTextState";
   const TEXT_INPUT_TYPE: &[u8] = b"mana_html::hosted::text_input::TextInput";
   const TEXT_AREA_TYPE: &[u8] = b"mana_html::hosted::text_area::TextArea";
   const LOCK_DEC: [u8; 4] = [0xF0, 0x48, 0xFF, 0x08];
   if let Some(hit) = preresolved(image, |s| s.text_fields) {
      return Ok(hit);
   }

   let abi = Abi::of(image);
   let (ctor_single, ctor_multi, inner_a) = field_state_new(image, abi)?;
   let indexes = ref_indexes(image);

   let mut single_callers = HashSet::new();
   for site in indexes.calls.sites(ctor_single) {
      if let Some((func, _)) = image.function_bounds(site) {
         single_callers.insert(func);
      }
   }
   let mut multi_callers = HashSet::new();
   for site in indexes.calls.sites(ctor_multi) {
      if let Some((func, _)) = image.function_bounds(site) {
         multi_callers.insert(func);
      }
   }

   let pick_cx_new = |candidates: &HashSet<usize>,
                      ctor: usize,
                      name: &str|
    -> Found<(usize, usize, usize, usize)> {
      let mut matches: Vec<(usize, usize, usize, usize)> = candidates
         .iter()
         .filter_map(|&func| {
            let (start, end) = image.function_bounds(func)?;
            let end = first_ret(image, start, end);
            let head = image.read(start, 0x30)?;
            // `cx.new(app, window)` bumps `app`'s pending updates and keeps
            // `window` for the constructor.
            let (window, window_ext) = reg(abi.arg(2));
            let keeps_window = head.windows(3).any(|w| {
               w[0] & 0xFC == 0x48 | window_ext << 2
                  && w[1] == 0x89
                  && w[2] & 0xF8 == 0xC0 | window << 3
            });
            if !head.windows(3).any(|w| w == inc_disp32(abi.arg(1))) || !keeps_window {
               return None;
            }
            let calls: Vec<usize> = decoded_calls(image, start, end, 300)
               .into_iter()
               .map(|(_, callee)| callee)
               .collect();
            if end - start > 0x260 || calls.len() != 10 || calls[4] != ctor {
               return None;
            }
            Some((start, calls[1], calls[3], calls[5]))
         })
         .collect();
      matches.sort_by_key(|(addr, ..)| *addr);
      matches
         .into_iter()
         .next()
         .ok_or_else(|| format!("{name} not found"))
   };

   let (cx_new_single, entity_clone, entity_downgrade, weak_drop) =
      pick_cx_new(&single_callers, ctor_single, "cx.new(FieldState::new)")?;
   let (cx_new_multiline, m_clone, m_down, m_weak) = pick_cx_new(
      &multi_callers,
      ctor_multi,
      "cx.new(FieldState::new_multiline)",
   )?;
   if entity_clone != m_clone || entity_downgrade != m_down || weak_drop != m_weak {
      return Err("cx.new single/multiline helpers disagree".to_owned());
   }

   // Set C: every function referencing any copy of the `RichTextState` type
   // name across CGUs.
   let read_panic = &READ_PANIC[b"read".len()..];
   let read_panics = image.find_bytes(read_panic);
   if read_panics.is_empty() {
      return Err("read RichTextState panic not found".to_owned());
   }
   let mut set_c: Vec<(usize, usize)> = read_panics
      .into_iter()
      .flat_map(|addr| indexes.leas.sites(addr))
      .filter_map(|lea| image.function_bounds(lea))
      .collect();
   set_c.sort_unstable();
   set_c.dedup();

   let c_calls: Vec<(usize, Vec<(usize, usize)>)> = set_c
      .iter()
      .map(|&(start, end)| (start, decoded_calls(image, start, end, 600)))
      .collect();
   let c_set: HashSet<usize> = set_c.iter().map(|&(start, _)| start).collect();

   // `text_get(out, field, app)` opens with `lea arg0, [app + entities]` for
   // `EntityMap::get`, which tells it from `Entity::read(entity, app)` that
   // ELF builds keep out of line.
   let entities_lea = rm_disp8(0x8D, abi.arg(0), abi.arg(2));
   let app_entities_of = |func: usize| {
      image.read(func, 0x40).and_then(|head| {
         head
            .windows(4)
            .find(|w| w[..3] == entities_lea)
            .map(|w| usize::from(w[3]))
      })
   };
   // `text_get` is the member of C called by the most other members of C (>= 3).
   let mut caller_counts: HashMap<usize, usize> = HashMap::new();
   for (func, calls) in &c_calls {
      let mut seen = HashSet::new();
      for &(_, callee) in calls {
         if callee != *func
            && c_set.contains(&callee)
            && seen.insert(callee)
            && app_entities_of(callee).is_some()
         {
            *caller_counts.entry(callee).or_default() += 1;
         }
      }
   }
   let mut ranked: Vec<(usize, usize)> = caller_counts
      .into_iter()
      .filter(|&(_, count)| count >= 3)
      .map(|(func, count)| (count, func))
      .collect();
   ranked.sort_unstable_by(|a, b| b.cmp(a));
   let text_get = clear_winner("FieldState text_get", &ranked, 2)?;

   let text_get_calls = &c_calls
      .iter()
      .find(|(f, _)| *f == text_get)
      .ok_or("text_get missing from set C")?
      .1;
   let entity_map_get = text_get_calls
      .first()
      .ok_or("text_get has no EntityMap::get call")?
      .1;

   // `set_value` is the member of C whose calls start `[SharedString::from,
   // text_get, ...]`, clears `pending_value` (`mov byte [reg + d8], 0xff`) and
   // updates the `RichTextState` entity by type name (its length in arg 3).
   let rts_len =
      u8::try_from(READ_PANIC.len() - b"read".len()).map_err(|_| "RichTextState name too long")?;
   let len_loads = imm_loads(abi.arg(3), rts_len);
   let loads_len = |code: &[u8]| {
      len_loads
         .iter()
         .any(|load| code.windows(load.len()).any(|w| w == load.as_slice()))
   };
   // ELF repeats the store on the unwind path.
   let cleared_slots = |body: &[u8]| {
      let mut stores = none_stores(body);
      if stores.is_empty() {
         stores = none_stores_through(body);
      }
      stores.dedup();
      stores
   };
   let set_value_hits: Vec<(usize, &Vec<(usize, usize)>)> = c_calls
      .iter()
      .filter(|(func, calls)| {
         // `SharedString::from(&str)`, which `text_get` ends with too. ELF
         // keeps `set_value::<String>` beside it, which converts first.
         if calls.len() < 4
            || calls[0].1 == entity_map_get
            || calls[1].1 != text_get
            || !text_get_calls
               .iter()
               .any(|&(_, callee)| callee == calls[0].1)
         {
            return false;
         }
         let Some((start, end)) = image.function_bounds(*func) else {
            return false;
         };
         let Some(body) = image.read(start, end - start) else {
            return false;
         };
         let stores = cleared_slots(body);
         stores.len() == 1 && loads_len(body)
      })
      .map(|(f, calls)| (*f, calls))
      .collect();

   // `arc_drop_slow` is called right after `lock dec qword ptr [rax]` (`F0 48
   // FF 08`), or, where the drop is outlined, tail-jumped to after it at the
   // end of the `SharedString` drop's own tail jump.
   let outlined_drop_slow = |drop: usize| {
      let tail = |func: usize| {
         let (start, end) = image
            .function_bounds(func)
            .filter(|&(start, end)| end - start <= 0x20)?;
         let body = image.read(start, end - start)?;
         let mut decoder = Decoder::with_ip(64, body, start as u64, DecoderOptions::NONE);
         while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
               break;
            }
            if let Ok(ip) = usize::try_from(ins.ip())
               && let Some(bytes) = body.get(ip - start..ip - start + ins.len())
               && let Some(target) = jump_target(image, bytes, ip)
               && !(start..end).contains(&target)
            {
               return Some((body, target));
            }
         }
         None
      };
      let (_, inner) = tail(drop)?;
      let (body, target) = tail(inner)?;
      body.windows(4).any(|w| w == LOCK_DEC).then_some(target)
   };
   let set_value_callees = |sv_calls: &[(usize, usize)]| -> Found<(usize, bool, usize)> {
      let inline = sv_calls.iter().find_map(|&(site, callee)| {
         let before = image.read(site.saturating_sub(24), 24)?;
         before.windows(4).any(|w| w == LOCK_DEC).then_some(callee)
      });
      let arc_drop_slow = inline
         .or_else(|| {
            sv_calls
               .iter()
               .find_map(|&(_, callee)| outlined_drop_slow(callee))
         })
         .ok_or("Arc<str>::drop_slow not found in FieldState::set_value")?;

      // `update_entity_dyn` is called in `set_value` right after the name's
      // length and begins with `inc qword ptr [arg0 + disp32]`.
      let update_entity_dyn = sv_calls
         .iter()
         .find_map(|&(site, callee)| {
            if !loads_len(image.read(site.saturating_sub(32), 32)?) {
               return None;
            }
            let head = image.read(callee, 0x40)?;
            head
               .windows(3)
               .any(|w| w == inc_disp32(abi.arg(0)))
               .then_some(callee)
         })
         .ok_or("App::update_entity_dyn not found in FieldState::set_value")?;
      Ok((arc_drop_slow, inline.is_some(), update_entity_dyn))
   };
   // ELF can keep two copies of `set_value` from different codegen units,
   // one with its drops outlined, each calling its own `Arc<str>::drop_slow`.
   let (resolved, failed): (Vec<_>, Vec<_>) = set_value_hits
      .iter()
      .map(|&(func, calls)| set_value_callees(calls).map(|found| (func, found)))
      .partition(Result::is_ok);
   let resolved = resolved
      .into_iter()
      .filter_map(Result::ok)
      .collect::<Vec<(usize, (usize, bool, usize))>>();
   if resolved.is_empty()
      && let Some(Err(err)) = failed.into_iter().next()
   {
      return Err(err);
   }
   let Some(&(set_value, (arc_drop_slow, _, update_entity_dyn))) = resolved
      .iter()
      .find(|(_, (_, inline, _))| *inline)
      .or_else(|| resolved.first())
   else {
      return Err("FieldState::set_value matched 0 functions".to_owned());
   };
   if resolved
      .iter()
      .any(|&(_, (_, _, found))| found != update_entity_dyn)
   {
      return Err(format!(
         "FieldState::set_value matched {} functions that disagree",
         resolved.len()
      ));
   }

   // Several hosted elements share `HOSTED_NEW`, so each is the one that fills
   // its own size.
   // Hosted `TextInput::new` and `TextArea::new` clone the entity into the
   // struct first: `add arg0, entity; call entity_clone`, or into a temporary
   // that the lower of two `movups [out + entity], xmm` then moves in.
   let add_arg0 = {
      let (number, ext) = reg(abi.arg(0));
      [0x48 | ext, 0x81, 0xC0 | number]
   };
   let hosted: Vec<(usize, usize, usize)> = indexes
      .calls
      .sites(entity_clone)
      .filter_map(|site| {
         let (at, end) = image
            .function_bounds(site)
            .filter(|&(at, _)| site - at <= 0x10)?;
         let added = image
            .read(site.checked_sub(7)?, 7)
            .filter(|add| add[..3] == add_arg0)
            .and_then(|_| imm32(image, site - 4));
         let entity = added.or_else(|| {
            image
               .read(site, 0x30)?
               .windows(7)
               .take(0x20)
               .filter(|w| w[..2] == [0x0F, 0x11] && w[2] & 0xC0 == 0x80 && w[2] & 7 != 4)
               .map(|w| u32::from_le_bytes([w[3], w[4], w[5], w[6]]) as usize)
               .min()
         })?;
         let extent = phoenix_hook::x86::sret_stores(abi, image.read(at, end - at)?, at)
            .into_iter()
            .map(|(field, len)| field + len)
            .max()?;
         Some((at, entity, extent))
      })
      .collect();
   let hosted_new = |size: usize, name: &str| -> Found<(usize, usize)> {
      let hits: Vec<(usize, usize)> = hosted
         .iter()
         .filter(|&&(_, entity, extent)| {
            extent <= size && size - extent < 8 && entity + 0x20 <= size
         })
         .map(|&(at, entity, _)| (at, entity))
         .collect();
      one(name, &hits)
   };
   let (text_input_into_any, text_input_size) =
      find_into_any(image, &indexes.leas, TEXT_INPUT_TYPE)?;
   let (text_area_into_any, text_area_size) = find_into_any(image, &indexes.leas, TEXT_AREA_TYPE)?;
   let (text_input_new, text_input_entity) = hosted_new(text_input_size, "hosted TextInput::new")?;
   let (text_area_new, text_area_entity) = hosted_new(text_area_size, "hosted TextArea::new")?;
   let text_area_rows = function_code(image, text_area_new, "hosted TextArea::new")
      .ok()
      .and_then(|code| text_area_rows(code, text_area_size));

   // `FieldState::new` ends by writing `None` into its three
   // `Option<SharedString>`s; the one `set_value` clears is the pending value.
   let pending_value = cleared_slots(function_code(image, set_value, "FieldState::set_value")?)[0];
   let slots = field_slots(image, inner_a)
      .filter(|slots| slots.contains(&pending_value))
      .ok_or("FieldState::new no longer clears three SharedString slots")?;
   let placeholders: Vec<usize> = slots
      .iter()
      .copied()
      .filter(|&slot| slot != pending_value)
      .collect();
   let [first, second] = placeholders[..] else {
      return Err("FieldState placeholder slots did not decode".to_owned());
   };

   let app_entities =
      app_entities_of(text_get).ok_or("App entity map offset not found in text_get")?;
   // `entity_downgrade` bumps the weak count: `mov rax, [arg1 + weak]; cmp
   // rax, -1`.
   let weak_load = rm_disp8(0x8B, Register::RAX, abi.arg(1));
   let weak_ptr = image
      .read(entity_downgrade, 0x20)
      .and_then(|head| {
         head
            .windows(8)
            .find(|w| w[..3] == weak_load && w[4..] == [0x48, 0x83, 0xF8, 0xFF])
      })
      .map(|w| usize::from(w[3]))
      .filter(|&weak| weak + 8 <= layout::ENTITY)
      .ok_or("WeakEntity Weak offset not found in entity_downgrade")?;

   Ok(TextFields {
      cx_new_single,
      cx_new_multiline,
      entity_map_get,
      entity_downgrade,
      weak_drop,
      text_get,
      set_value,
      update_entity_dyn,
      arc_drop_slow,
      text_input_new,
      text_input_into_any,
      text_area_new,
      text_area_into_any,
      layout: FieldLayout {
         text_input_size,
         text_input_entity,
         text_area_size,
         text_area_entity,
         text_area_rows,
         placeholders: [first, second],
         pending_value,
         app_entities,
         weak_ptr,
      },
   })
}

/// `TextArea::new` sets `min_rows` and `max_rows`, two `Option<u8>`s side by
/// side, to `None`: the one pair of `mov byte [reg + disp32], 0` stores 2 bytes
/// apart. Discord's callers then store `Some(3)` to `Some(20)` words there.
fn text_area_rows(code: &[u8], size: usize) -> Option<usize> {
   let zeroed: HashSet<usize> = code
      .windows(7)
      .filter(|w| w[0] == 0xC6 && w[1] & 0xF8 == 0x80 && w[1] != 0x84 && w[6] == 0)
      .map(|w| u32::from_le_bytes([w[2], w[3], w[4], w[5]]) as usize)
      .collect();
   let pairs: Vec<usize> = zeroed
      .iter()
      .copied()
      .filter(|&rows| zeroed.contains(&(rows + 2)) && rows + 4 <= size)
      .collect();
   match pairs[..] {
      [rows] => Some(rows),
      _ => None,
   }
}

/// The Settings layer's render, `fn(sret: *mut AnyElement, layer, window, cx)`.
///
/// The one function that loads both its `layer-trap-` focus-trap id and
/// `settings-layer`. It draws above `Workspace::render_overlays`, so plugin
/// modals opened over Settings go inside it.
pub fn settings_layer(image: &Image<'_>) -> Found<usize> {
   /// How far before a match a merged string literal can start.
   const LITERAL_REACH: usize = 512;
   if let Some(hit) = preresolved(image, |s| s.settings_layer) {
      return Ok(hit);
   }
   let trap = one("layer-trap- literal", &image.find_bytes(b"layer-trap-"))?;
   // Rust merges literals, so code loads the closest literal start before it.
   let loads = ref_indexes(image)
      .leas
      .range(trap.saturating_sub(LITERAL_REACH)..=trap);
   let start = loads.iter().map(|&(_, target)| target).max();
   let mut funcs: Vec<usize> = loads
      .into_iter()
      .filter(|&(_, target)| Some(target) == start)
      .filter_map(|(site, _)| Some(image.function_bounds(site)?.0))
      .filter(|&func| {
         image
            .function_bounds(func)
            .and_then(|(start, end)| image.read(start, end - start))
            .is_some_and(|code| {
               rip_leas(code, func)
                  .any(|(_, target)| image.read(target, 14) == Some(b"settings-layer".as_slice()))
            })
      })
      .collect();
   funcs.sort_unstable();
   funcs.dedup();
   let func = one("settings layer render", &funcs)?;
   if !prologues(image).frame.at(image, func) {
      return Err("settings layer render prologue changed".to_owned());
   }
   Ok(func)
}

/// Locates `libdiscord_media::fetch` via its `tracing::Metadata` callsite.
///
/// The callsite static names `"media_fetch"` / `"libdiscord_media::fetch"`,
/// and the desktop runtime hooks the function to unwrap custom badge icon
/// URLs (`/badge-icons/phx_u_<hex>`).
pub fn media_fetch(image: &Image<'_>) -> Found<usize> {
   if let Some(hit) = preresolved(image, |s| s.media_fetch) {
      return Ok(hit);
   }
   let name = one(
      "media_fetch tracing name",
      &image.find_bytes(b"media_fetchlibdiscord_media::fetch"),
   )?;
   let target = name + 11;
   let name_bytes = name.to_le_bytes();

   let mut callsites = Vec::new();
   for seg in image.segments.iter().filter(|s| !s.executable) {
      let mut pos = 0;
      while pos + 8 <= seg.bytes.len() {
         let Some(rel) = seg.bytes[pos..]
            .as_chunks::<8>()
            .0
            .iter()
            .position(|chunk| *chunk == name_bytes)
         else {
            break;
         };
         let off = pos + rel * 8;
         let slot = seg.addr + off;
         if image.read_usize(slot + 8) == Some(11)
            && image.read_usize(slot + 0x10) == Some(target)
            && image.read_usize(slot + 0x18) == Some(23)
            && let Some(callsite) = image.read_usize(slot + 0x30)
         {
            callsites.push(callsite);
         }
         pos = off + 8;
      }
   }
   let callsite = one("media_fetch callsite", &callsites)?;

   let mut funcs: Vec<usize> = lea_refs(image, callsite)
      .into_iter()
      .filter_map(|site| Some(image.function_bounds(site)?.0))
      .collect();
   funcs.sort_unstable();
   funcs.dedup();
   let func = one("libdiscord_media::fetch", &funcs)?;
   if !prologues(image).media_fetch.at(image, func) {
      return Err("libdiscord_media::fetch prologue changed".to_owned());
   }
   Ok(func)
}

/// `serde_json::to_value::<Message>`, which Phoenix runs to store a message,
/// and `drop_in_place::<serde_json::Value>`, which frees what it returns.
#[derive(Clone, Copy, Debug)]
pub struct MessageJson {
   /// `fn(out: *mut Result<Value, Error>, message: *const Message)`.
   pub to_value: usize,
   /// `fn(value: *mut Value)`.
   pub drop_value: usize,
}

/// Locates [`MessageJson`].
///
/// `to_value` is the one function that loads `"mention_everyone"` whose first
/// string is the struct name `Message` and whose next are the fields `id`,
/// `channel_id` and `guild_id`, with a `type` key and no `kind` (another
/// `Message` model's). The drop glue reads `Value`'s tag from the niche in its
/// first word (`5` for an object), and drops an object's index table of
/// 8-byte slots aligned to 16; every copy of it is the same function.
pub fn message_json(image: &Image<'_>) -> Found<MessageJson> {
   const DECODE: Pattern = Pattern::new(
      "48 8B ?? 48 B9 00 00 00 00 00 00 00 80 48 31 C1 48 85 C0 B8 05 00 00 00 48 0F 48 C1 48 83 \
       F8 03",
   );
   if let Some(hit) = preresolved(image, |s| s.message_json) {
      return Ok(hit);
   }
   let indexes = ref_indexes(image);
   let mut funcs: Vec<(usize, usize)> = image
      .find_bytes(b"mention_everyone")
      .into_iter()
      .flat_map(|name| indexes.leas.sites(name))
      .filter_map(|site| image.function_bounds(site))
      .collect();
   funcs.sort_unstable();
   funcs.dedup();
   let starts = |s: &[u8], prefix: &[u8]| s.starts_with(prefix);
   let found: Vec<usize> = funcs
      .into_iter()
      .filter(|&(start, end)| {
         let Some(code) = image.read(start, end - start) else {
            return false;
         };
         let strings: Vec<&[u8]> = rip_leas(code, start)
            .filter_map(|(_, target)| image.read(target, 16))
            .collect();
         let [first, id, channel, guild, ..] = strings.as_slice() else {
            return false;
         };
         starts(first, b"Message")
            && starts(id, b"id")
            && starts(channel, b"channel_id")
            && starts(guild, b"guild_id")
            && strings.iter().any(|s| starts(s, b"type"))
            && !strings.iter().any(|s| starts(s, b"kind"))
      })
      .map(|(start, _)| start)
      .collect();
   let to_value = one("Message to_value", &found)?;

   let table_drop: &[u8] = match Abi::of(image) {
      Abi::Win64 => &[0x41, 0xB8, 8, 0, 0, 0, 0x41, 0xB9, 0x10, 0, 0, 0],
      Abi::SysV => &[0xBA, 8, 0, 0, 0, 0xB9, 0x10, 0, 0, 0],
   };
   let drop_value = image
      .scan(DECODE)
      .into_iter()
      .find_map(|hit| {
         let start = image.function_containing(hit)?;
         let tail = image.read(hit, 0xA0)?;
         (hit - start < 0x30 && tail.windows(table_drop.len()).any(|w| w == table_drop))
            .then_some(start)
      })
      .ok_or("serde_json::Value drop glue not found")?;
   Ok(MessageJson {
      to_value,
      drop_value,
   })
}

/// Locates `libdiscord`'s typing-start operation (`ops/typing.rs`).
///
/// The function acquires the typing state mutex, emits the local typing-start
/// event that renders local typing dots, and spawns a boxed future whose `poll`
/// method references a `Location` for `ops/typing.rs` (forward slash on Linux,
/// backslash on Windows). Walking from that `Location` to the future's `poll`
/// function, its vtable in data/relro, and the unique `lea` of that vtable
/// finds the typing-start entry point on both System V and Win64.
pub fn typing_start(image: &Image<'_>) -> Found<usize> {
   if let Some(hit) = preresolved(image, |s| s.typing_start) {
      return Ok(hit);
   }
   let (primary, fallback): (&[u8], &[u8]) = match Abi::of(image) {
      Abi::Win64 => (b"ops\\typing.rs", b"ops/typing.rs"),
      Abi::SysV => (b"ops/typing.rs", b"ops\\typing.rs"),
   };
   let mut hits = image.find_bytes(primary);
   if hits.is_empty() {
      hits = image.find_bytes(fallback);
   }
   let mut path_ends: Vec<usize> = hits.into_iter().map(|hit| hit + 13).collect();
   path_ends.sort_unstable();
   path_ends.dedup();
   if path_ends.is_empty() {
      return Err("ops/typing.rs path string not found".to_owned());
   }
   let min_end = path_ends[0];
   let max_end = *path_ends.last().unwrap_or(&min_end);

   // Find every static `(ptr, len)` pair in non-executable segments ending at
   // one of those `ops/typing.rs` paths in one aligned slice pass.
   let mut locs: Vec<usize> = Vec::new();
   for seg in image.segments.iter().filter(|s| !s.executable) {
      let align = (8 - (seg.addr % 8)) % 8;
      let Some(bytes) = seg.bytes.get(align..) else {
         continue;
      };
      let base = seg.addr + align;
      let words = bytes.as_chunks::<8>().0;
      for idx in 0..words.len().saturating_sub(1) {
         let Ok(len) = usize::try_from(u64::from_le_bytes(words[idx + 1])) else {
            continue;
         };
         if !(13..=256).contains(&len) {
            continue;
         }
         if let Ok(ptr) = usize::try_from(u64::from_le_bytes(words[idx]))
            && let Some(end) = ptr.checked_add(len)
            && end >= min_end
            && end <= max_end
            && path_ends.binary_search(&end).is_ok()
         {
            locs.push(base + idx * 8);
         }
      }
   }

   let indexes = ref_indexes(image);
   let poll_set: HashSet<usize> = locs
      .into_iter()
      .flat_map(|loc| indexes.leas.sites(loc))
      .filter_map(|site| Some(image.function_bounds(site)?.0))
      .collect();

   let mut funcs: Vec<usize> = Vec::new();
   for (slot, _) in image.pointers_to_any(&poll_set) {
      let Some(vtable) = slot.checked_sub(0x18) else {
         continue;
      };
      let valid_vtable = image
         .read_usize(vtable)
         .is_some_and(|drop_fn| image.is_code(drop_fn))
         && image
            .read_usize(vtable + 0x8)
            .is_some_and(|size| (0x100..=0x1000).contains(&size))
         && image.read_usize(vtable + 0x10) == Some(8);
      if !valid_vtable {
         continue;
      }
      for site in indexes.leas.sites(vtable) {
         if let Some((start, _)) = image.function_bounds(site) {
            funcs.push(start);
         }
      }
   }
   funcs.sort_unstable();
   funcs.dedup();
   let func = one("typing start", &funcs)?;
   if !prologues(image).frame.at(image, func) {
      return Err("typing start prologue changed".to_owned());
   }
   Ok(func)
}

/// Native GPUI `Svg` and Mana `Icon` builders resolved from the composer's own
/// attach button.
#[derive(Debug, Clone, Copy)]
pub struct ComposerSvg {
   pub caller_loc: usize,
   /// `gpui::svg(sret, loc) -> sret`.
   pub svg_new: usize,
   /// `Svg::path(sret, svg, ptr, len) -> sret`.
   pub svg_path: usize,
   /// `Svg::size(sret, svg, px) -> sret`.
   pub svg_size: usize,
   /// `Svg::text_color(sret, svg, rgba_u32) -> sret`.
   pub svg_text_color: usize,
   /// `Svg::into_any_element(sret, svg) -> sret`.
   pub svg_into_any: usize,
   /// `Icon::from_name(ptr, len) -> u16` (`0xFFFF` when unknown).
   pub icon_from_name: usize,
   /// Static Mana icon table indexed by `id * 0x50`; `*[entry + 0x10]` holds
   /// `(ptr, len)` at `+0x18` / `+0x20`.
   pub icon_table: usize,
   /// Size of `gpui::Svg` in bytes.
   pub svg_size_bytes: usize,
}

/// Native Mana hover tooltip attachment and `Stateful<Div>::into_any_element`
/// for composer toolbar buttons.
#[derive(Debug, Clone, Copy)]
pub struct ComposerTooltip {
   /// `TooltipExt::tooltip_with_position(sret, div, text, pos) -> sret`.
   pub tooltip_with_position: usize,
   /// `Stateful<Div>::into_any_element(sret, div) -> sret`.
   pub stateful_into_any: usize,
}

/// Chat composer renderer and GPUI element-tree layouts for injecting toolbar
/// buttons to the left of the emoji picker button.
#[derive(Debug, Clone, Copy)]
pub struct Composer {
   /// `ChatComposer::render(sret, self, channel_id, arg3, window, cx) -> sret`.
   pub render: usize,
   /// `Div::id(sret, div, ptr, len) -> sret`.
   pub div_id: usize,
   /// Byte offset of `ElementId` inside `Interactivity`.
   pub element_id_offset: usize,
   /// Fast-path `Drawable<Div>` vtable and byte offset of `Div` inside it.
   pub div_vtbl: usize,
   pub drawable_div_off: usize,
   /// Fast-path `Drawable<Stateful<Div>>` vtable and `Div` offset inside it.
   pub stateful_div_vtbl: usize,
   pub stateful_div_off: usize,
   /// Fast-path `Drawable<ShakerInner>` vtable and inner `AnyElement` offset.
   pub shaker_vtbl: usize,
   pub shaker_any_off: usize,
   /// Fast-path `Drawable<Transform>` vtable (while shaking) and inner
   /// `AnyElement` offset.
   pub transform_vtbl: usize,
   pub transform_any_off: usize,
   /// Mouse-down listener plumbing for clickable composer button `Div`s.
   pub dismiss: Dismiss,
   /// Optional SVG + Mana Icon builders for vector toolbar icons.
   pub svg: Option<ComposerSvg>,
   /// Optional Mana hover tooltip builder for composer toolbar buttons.
   pub tooltip: Option<ComposerTooltip>,
}

/// Locates the `jne rel32` in `ChatComposer::render` that skips building the
/// Nitro Gift button (`"gift-button.wrap"`).
///
/// Rewriting its two opcode bytes between `0F 85` (`jne`) and `90 E9`
/// (`nop; jmp`) hides or restores the gift button dynamically without touching
/// the rest of the composer toolbar.
pub fn composer_gift(image: &Image<'_>) -> Found<usize> {
   /// `mov qword ptr [rax - 8], 1; jmp rel32` (`Option::Some` arm joining the
   /// `None` store).
   const SOME_THEN_JMP: [u8; 9] = [0x48, 0xC7, 0x40, 0xF8, 0x01, 0x00, 0x00, 0x00, 0xE9];
   /// `and qword ptr [rsp + disp32], 0` on System V and
   /// `and qword ptr [rbp + disp32], 0` on Win64.
   const NONE_STORES: [(Pattern, usize); 2] = [
      (Pattern::new("48 83 A4 24 ?? ?? ?? ?? 00"), 9),
      (Pattern::new("48 83 A5 ?? ?? ?? ?? 00"), 8),
   ];
   if let Some(hit) = preresolved(image, |s| s.composer_gift) {
      return Ok(hit);
   }

   let loads = needle_leas(image, b"gift-button.wrap");
   let lea = one("gift-button.wrap load", &loads)?;
   let (start, end) = image
      .function_bounds(lea)
      .ok_or("composer gift has no unwind entry")?;
   let after = image
      .read(lea, end - lea)
      .ok_or("composer gift body unreadable")?;
   let jmp_off = after
      .windows(SOME_THEN_JMP.len())
      .position(|w| w == SOME_THEN_JMP)
      .ok_or("composer gift Some arm join jump not found")?;
   let jmp = lea + jmp_off + SOME_THEN_JMP.len() - 1;
   let join = rel32_target(image, jmp + 1).ok_or("composer gift join jump does not decode")?;
   if !(start..=end).contains(&join) {
      return Err("composer gift join target leaves function".to_owned());
   }
   let none = NONE_STORES
      .iter()
      .find_map(|&(pat, len)| {
         let at = join.checked_sub(len)?;
         let bytes = image.read(at, len)?;
         pat.matches_at(bytes, 0).then_some(at)
      })
      .ok_or("composer gift None store not found before join")?;
   let before = image
      .read(start, none.saturating_sub(start))
      .ok_or("composer gift guard block unreadable")?;
   let site =
      find_gift_guard_branch(before, start, none).ok_or("composer gift guard branch not found")?;
   if site % 8 == 7 {
      return Err(format!(
         "composer gift guard at {site:#x} straddles an 8-byte word"
      ));
   }
   Ok(site)
}

/// Finds the first decoded `jne rel32` (`0F 85`) in `code` (mapped at `start`)
/// jumping into the `None` store prologue `none - 0x20..=none`.
fn find_gift_guard_branch(code: &[u8], start: usize, none: usize) -> Option<usize> {
   let target_window = none.saturating_sub(0x20)..=none;
   let mut decoder = Decoder::with_ip(64, code, start as u64, DecoderOptions::NONE);
   while decoder.can_decode() {
      let ins = decoder.decode();
      if ins.is_invalid() {
         continue;
      }
      if ins.mnemonic() == Mnemonic::Jne
         && ins.len() == 6
         && let Ok(ip) = usize::try_from(ins.ip())
         && code.get(ip - start..ip - start + 2) == Some(&[0x0F, 0x85])
         && let Ok(target) = usize::try_from(ins.near_branch_target())
         && target_window.contains(&target)
      {
         return Some(ip);
      }
   }
   None
}

/// Checks whether `body` is Mana's compact `tooltip_with_position` wrapper that
/// builds default `TooltipOptions` on the stack with caller-provided `pos`.
fn is_tooltip_with_position(abi: Abi, body: &[u8]) -> bool {
   const REQUIRED: [&[u8]; 7] = [
      &[0x83, 0x60, 0x08, 0x00],
      &[0x83, 0x20, 0x00],
      &[0x48, 0x83, 0x60, 0x10, 0x00],
      &[0x83, 0x60, 0x18, 0x00],
      &[0xC6, 0x40, 0x38, 0x02],
      &[0x48, 0x83, 0x60, 0x70, 0x00],
      &[0x66, 0xC7, 0x80, 0x80, 0x00, 0x00, 0x00, 0x00, 0x01],
   ];
   let expected_reg = match abi {
      Abi::Win64 => Register::R9L,
      Abi::SysV => Register::CL,
   };
   let has_pos_store = Decoder::new(64, body, DecoderOptions::NONE)
      .into_iter()
      .any(|ins| {
         ins.mnemonic() == Mnemonic::Mov
            && ins.op0_kind() == OpKind::Memory
            && ins.memory_base() == Register::RAX
            && ins.memory_displacement64() == 0x82
            && ins.op1_kind() == OpKind::Register
            && ins.op1_register() == expected_reg
      });
   body.len() <= 0x80
      && REQUIRED
         .iter()
         .all(|pat| body.windows(pat.len()).any(|w| w == *pat))
      && has_pos_store
}

/// Checks whether `tooltip_with_options` takes `arg2` directly as a
/// `SharedString` (saving `arg2` and copying `[saved]` with `movups`) rather
/// than converting a `String` through a `From` call.
fn tooltip_options_takes_shared_string(abi: Abi, body: &[u8]) -> bool {
   let arg1 = abi.arg(1);
   let arg2 = abi.arg(2);
   let mut holders = vec![arg2];
   for ins in Decoder::new(64, body, DecoderOptions::NONE) {
      if ins.is_invalid() {
         break;
      }
      if ins.mnemonic() == Mnemonic::Call {
         holders.retain(|register| !abi.volatile().contains(register));
         continue;
      }
      if ins.mnemonic() == Mnemonic::Movups
         && ins.op1_kind() == OpKind::Memory
         && holders.contains(&ins.memory_base())
         && ins.memory_index() == Register::None
         && ins.memory_displacement64() == 0
      {
         return true;
      }
      if ins.mnemonic() == Mnemonic::Xchg
         && ins.op0_kind() == OpKind::Register
         && ins.op1_kind() == OpKind::Register
      {
         let a = ins.op0_register().full_register();
         let b = ins.op1_register().full_register();
         let a_was = holders.contains(&ins.op0_register());
         let b_was = holders.contains(&ins.op1_register());
         holders.retain(|&reg| reg != a && reg != b);
         if a_was && b != arg1 {
            holders.push(b);
         }
         if b_was && a != arg1 {
            holders.push(a);
         }
         continue;
      }
      if matches!(
         ins.mnemonic(),
         Mnemonic::Cmp | Mnemonic::Test | Mnemonic::Push | Mnemonic::Bt
      ) {
         continue;
      }
      if ins.op_count() > 0 && ins.op0_kind() == OpKind::Register {
         let dst = ins.op0_register().full_register();
         let copied = ins.mnemonic() == Mnemonic::Mov
            && ins.op1_kind() == OpKind::Register
            && holders.contains(&ins.op1_register())
            && dst != arg1;
         holders.retain(|&reg| reg != dst);
         if copied {
            holders.push(dst);
         }
      }
   }
   false
}

/// Locates `TooltipExt::tooltip_with_position(sret, div, text, pos)` for
/// `Stateful<Div>` and `SharedString` two call hops above `"mana-tooltip-hover"`.
///
/// Multiple element types instantiate `"mana-tooltip-hover"`; only
/// `Stateful<Div>` fetches its `StyleRefinement` through `div_style_mut` (or an
/// identical non-folded copy on ELF) at the top of the attach helper, and only
/// the `SharedString` overload reads `arg2` directly instead of converting a
/// `String`.
fn locate_tooltip_with_position(
   image: &Image<'_>,
   abi: Abi,
   div_style_mut: usize,
) -> Option<usize> {
   let style_target = follow_jump(image, div_style_mut);
   let strings = image.find_bytes(b"mana-tooltip-hover");
   let attach_fns: HashSet<usize> = lea_refs_many(image, &strings)
      .into_values()
      .flatten()
      .filter_map(|site| Some(image.function_bounds(site)?.0))
      .filter(|&attach| {
         calls_in(image, attach, 0xC0)
            .into_iter()
            .any(|(_, callee)| {
               let target = follow_jump(image, callee);
               target == style_target || same_code(image, target, style_target)
            })
      })
      .collect();
   let mut level1 = HashSet::new();
   for attach in attach_fns {
      for mid in callers(image, attach) {
         if let Ok(body) = function_code(image, mid, "tooltip_with_options")
            && tooltip_options_takes_shared_string(abi, body)
         {
            level1.insert(mid);
         }
      }
   }
   let mut level2 = HashSet::new();
   for mid in level1 {
      level2.extend(callers(image, mid));
   }
   let mut candidates: Vec<usize> = level2
      .into_iter()
      .filter(|&func| {
         let Some((start, end)) = image.function_bounds(func) else {
            return false;
         };
         start == func
            && image
               .read(start, end - start)
               .is_some_and(|body| is_tooltip_with_position(abi, body))
      })
      .collect();
   candidates.sort_unstable();
   candidates.dedup();
   one("composer tooltip_with_position", &candidates).ok()
}

/// Follows a single unconditional jump thunk (`jmp rel32` or `jmp [rip+disp]`).
fn follow_jump(image: &Image<'_>, addr: usize) -> usize {
   image
      .read(addr, 8)
      .and_then(|bytes| jump_target(image, bytes, addr))
      .filter(|&target| image.is_code(target))
      .unwrap_or(addr)
}

/// Decodes a `Drawable<T>` fast-path vtable and the offset of `T` inside
/// `Drawable<T>` from `T::into_any_element`.
fn decode_drawable_any(
   image: &Image<'_>,
   into_any: usize,
   inner_size: usize,
   has_tag_zero: bool,
) -> Found<(usize, usize)> {
   let func = follow_jump(image, into_any);
   let body = image
      .read(func, 0x200)
      .ok_or("into_any_element body unreadable")?;
   // Fast path writes `AnyElement.vtable` at `[sret + 0x10]`:
   // `lea rax, [rip + vtbl]; mov qword ptr [sret + 0x10], rax`.
   let mut vtbl_hit = None;
   for pos in 0..body.len().saturating_sub(11) {
      if body[pos..pos + 3] == [0x48, 0x8D, 0x05]
         && (body[pos + 7] == 0x48 || body[pos + 7] == 0x49)
         && body[pos + 8] == 0x89
         && (body[pos + 9] & 0xF8) == 0x40
         && body[pos + 10] == 0x10
         && let Some(target) = rel32_target(image, func + pos + 3)
         && !image.is_code(target)
      {
         vtbl_hit = Some((pos, target));
         break;
      }
   }
   let (pos, vtbl) = vtbl_hit.ok_or("into_any_element vtable store not found")?;
   if !has_tag_zero {
      return Ok((vtbl, 0));
   }
   // The fallback call right after the fast-path `jmp` (before `ret`, after
   // any `memcpy` on Win64) constructs `Drawable<T>` directly: writes tag `0`
   // at `[dst]` and copies `total - 1` bytes to `[dst + 1]`, placing `T` at
   // the tail (`total - inner_size`).
   let after = &body[pos + 11..];
   let ret_rel = after.iter().position(|&b| b == 0xC3).unwrap_or(after.len());
   let fallback = calls_in(image, func + pos + 11, ret_rel)
      .last()
      .ok_or("into_any_element fallback call not found")?
      .1;
   let fb_body = image
      .read(fallback, 0x260)
      .ok_or("into_any_element fallback body unreadable")?;
   let mut offset = None;
   for at in 0..fb_body.len().saturating_sub(8) {
      let tag_zero = fb_body[at..at + 3] == [0xC6, 0x00, 0x00]
         || fb_body[at..at + 3] == [0xC6, 0x07, 0x00]
         || fb_body[at..at + 5] == [0x41, 0xC6, 0x04, 0x24, 0x00];
      if !tag_zero {
         continue;
      }
      let window = &fb_body[at..fb_body.len().min(at + 0x24)];
      for w in 0..window.len().saturating_sub(6) {
         let imm = if window[w] == 0xBA {
            Some(u32::from_le_bytes(
               window[w + 1..w + 5].try_into().unwrap_or([0; 4]),
            ))
         } else if window[w] == 0x41 && window[w + 1] == 0xB8 {
            Some(u32::from_le_bytes(
               window[w + 2..w + 6].try_into().unwrap_or([0; 4]),
            ))
         } else {
            None
         };
         if let Some(copy_len) = imm {
            let total = (copy_len as usize) + 1;
            if total > inner_size && total <= 0x400 {
               offset = Some(total - inner_size);
               break;
            }
         }
      }
      if offset.is_some() {
         break;
      }
   }
   let off = offset.ok_or("Drawable<T> inner offset did not decode")?;
   Ok((vtbl, off))
}

/// Decodes `ElementId`'s offset inside `Interactivity` from `Div::id`'s
/// `cmp byte ptr [reg + disp32], 0xff` (`ElementId::None`) check.
fn decode_element_id_offset(image: &Image<'_>, div_id: usize, max_size: usize) -> Found<usize> {
   let code = image.read(div_id, 0x200).ok_or("Div::id unreadable")?;
   for w in code.windows(7) {
      if w[0] == 0x80 && w[1] & 0xF8 == 0xB8 && !matches!(w[1] & 7, 4 | 5) && w[6] == 0xFF {
         let off = u32::from_le_bytes([w[2], w[3], w[4], w[5]]) as usize;
         if (0x100..max_size).contains(&off) {
            return Ok(off);
         }
      }
   }
   Err("Div::id element_id offset did not decode".to_owned())
}

/// Decodes `Icon::svg_path` to find its icon table `lea`, the `ret` after that
/// `lea`, and the start of the following function past `int3` or `nop` padding.
fn decode_icon_svg_path(
   code: &[u8],
   addr: usize,
   is_data: impl Fn(usize) -> bool,
) -> Option<(usize, usize)> {
   let mut icon_table = None;
   let mut next_addr = None;
   let mut decoder = Decoder::with_ip(64, code, addr as u64, DecoderOptions::NONE);
   for _ in 0..0x40 {
      if !decoder.can_decode() {
         break;
      }
      let ins = decoder.decode();
      if ins.is_invalid() {
         break;
      }
      let next_ip = usize::try_from(ins.next_ip()).ok()?;
      if let Some(cur) = next_addr {
         if matches!(ins.mnemonic(), Mnemonic::Int3 | Mnemonic::Nop) {
            next_addr = Some(next_ip);
            continue;
         }
         next_addr = Some(cur);
         break;
      }
      if icon_table.is_none()
         && ins.mnemonic() == Mnemonic::Lea
         && ins.is_ip_rel_memory_operand()
         && let Ok(target) = usize::try_from(ins.ip_rel_memory_address())
         && is_data(target)
      {
         icon_table = Some(target);
      } else if ins.mnemonic() == Mnemonic::Ret && ins.op_count() == 0 {
         icon_table?;
         next_addr = Some(next_ip);
      }
   }
   let icon_table = icon_table?;
   let icon_from_name = next_addr?;
   (icon_from_name < addr + code.len()).then_some((icon_table, icon_from_name))
}

/// Resolves `gpui::svg` and Mana's `Icon` lookup table from the composer's
/// `"ta-attach"` icon button.
fn locate_composer_svg(image: &Image<'_>, abi: Abi, attach_leas: &[usize]) -> Option<ComposerSvg> {
   // `gpui::svg()` initializes three `Option<SharedString>` tags at +0x500,
   // +0x518 and +0x530 to `0xff` (`c6 ?? 00 05 00 00 ff`).
   let is_svg_new = |addr: usize| -> bool {
      image.read(addr, 0x50).is_some_and(|body| {
         body.windows(7).any(|w| {
            w[0] == 0xC6 && (w[1] & 0xF8) == 0x80 && w[2..7] == [0x00, 0x05, 0x00, 0x00, 0xFF]
         })
      })
   };
   let is_icon_svg_path = |addr: usize| -> bool {
      image.read(addr, 0x20).is_some_and(|body| {
         body.starts_with(&[0x0F, 0xB7]) && body.windows(4).any(|w| w == [0x48, 0x6B, 0xC0, 0x50])
      })
   };
   for &lea in attach_leas {
      let before = calls_in(image, lea.checked_sub(0x100)?, 0x100);
      let after = calls_in(image, lea, 0x80);
      if before.len() < 5 || after.len() < 2 {
         continue;
      }
      let Some(svg_idx) = before.iter().rposition(|&(_, callee)| is_svg_new(callee)) else {
         continue;
      };
      let (svg_new_call, svg_new) = before[svg_idx];
      let caller_loc = arg1_lea_before(image, abi, svg_new_call)?;

      // On Win64 `Icon::svg_path` is a leaf function without a `.pdata` entry
      // starting with `0f b7 c1`, so `calls_in` may omit it. Scan raw calls
      // right after `svg_new` to find it on both ABIs.
      let tail = &before[svg_idx + 1..];
      let non_icon: Vec<(usize, usize)> = tail
         .iter()
         .copied()
         .filter(|&(_, callee)| !is_icon_svg_path(callee))
         .collect();
      if non_icon.len() < 4 {
         continue;
      }
      let (svg_path_call, svg_path) = non_icon[0];
      let svg_size = non_icon[non_icon.len() - 2].1;
      let svg_text_color = non_icon[non_icon.len() - 1].1;
      let svg_into_any = calls_in(image, after[1].1, 0x40).first()?.1;

      let scan_start = svg_new_call + 5;
      let scan_len = svg_path_call.checked_sub(scan_start)?;
      let raw = image.read(scan_start, scan_len)?;
      let icon_svg_path = (0..raw.len()).find_map(|off| {
         let (_, target) = call_target(image, &raw[off..], scan_start + off)?;
         is_icon_svg_path(target).then_some(target)
      })?;

      // `Icon::svg_path` loads the icon table with a RIP-relative `lea` and
      // ends at `ret`; `Icon::from_name` follows after alignment padding and
      // references the same icon table.
      let Some(path_code) = image.read(icon_svg_path, 0x40) else {
         continue;
      };
      let Some((icon_table, icon_from_name)) =
         decode_icon_svg_path(path_code, icon_svg_path, |target| !image.is_code(target))
      else {
         continue;
      };
      if image
         .function_bounds(icon_from_name)
         .is_none_or(|(start, _)| start != icon_from_name)
      {
         continue;
      }
      let Some(from_code) = image.read(icon_from_name, 0xC0) else {
         continue;
      };
      if !rip_leas(from_code, icon_from_name).any(|(_, target)| target == icon_table) {
         continue;
      }

      // `Svg::size` copies `Svg` (`mov r8d/edx, svg_size_bytes`) into `sret`.
      let size_code = image.read(svg_size, 0x50)?;
      let svg_size_bytes = (0..size_code.len().saturating_sub(6)).find_map(|i| {
         let val = if size_code[i] == 0x41 && size_code[i + 1] == 0xB8 {
            u32::from_le_bytes(size_code[i + 2..i + 6].try_into().ok()?) as usize
         } else if size_code[i] == 0xBA {
            u32::from_le_bytes(size_code[i + 1..i + 5].try_into().ok()?) as usize
         } else {
            return None;
         };
         (0x400..=layout::SCRATCH_CAP).contains(&val).then_some(val)
      })?;

      return Some(ComposerSvg {
         caller_loc,
         svg_new,
         svg_path,
         svg_size,
         svg_text_color,
         svg_into_any,
         icon_from_name,
         icon_table,
         svg_size_bytes,
      });
   }
   None
}

/// Locates Desktop Phoenix's chat composer render function, its GPUI
/// `AnyElement` wrapper vtables/offsets, click listener plumbing, and optional
/// SVG/Icon builders for `phoenix.ui.addComposerButton`.
#[expect(
   clippy::too_many_lines,
   reason = "one locator block per composer symbol and vtable"
)]
pub fn composer(image: &Image<'_>, gpui: &Gpui, div: &DivLayout) -> Found<Composer> {
   if let Some(hit) = preresolved(image, |s| s.composer) {
      return Ok(hit);
   }
   let abi = Abi::of(image);

   // Mouse-down listener plumbing from `Workspace::render_overlays`'s backdrop.
   let overlay_lea = one(
      "nav-overlay-popout-layer load",
      &needle_leas(image, b"nav-overlay-popout-layer"),
   )?;
   let (overlay_render, overlay_end) = image
      .function_bounds(overlay_lea)
      .ok_or("Workspace::render_overlays has no unwind entry")?;
   let dismiss = backdrop_dismiss(image, overlay_render, overlay_end, div)?;

   // Composer renderer contains `emoji-tooltip`, `composer-area`,
   // `composer-shaker`, and `ta-attach`.
   let shaker_leas = needle_leas(image, b"composer-shaker");
   let area_leas = needle_leas(image, b"composer-area");
   let attach_leas = needle_leas(image, b"ta-attach");
   let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
   for emoji_lea in needle_leas(image, b"emoji-tooltip") {
      let Some((start, end)) = image.function_bounds(emoji_lea) else {
         continue;
      };
      let in_fn = |site: usize| (start..end).contains(&site);
      if shaker_leas.iter().copied().any(in_fn)
         && area_leas.iter().copied().any(in_fn)
         && attach_leas.iter().copied().any(in_fn)
         && !candidates.iter().any(|&(s, ..)| s == start)
      {
         candidates.push((start, end, emoji_lea));
      }
   }
   let (render, render_end, emoji_lea) = one("chat composer render", &candidates)?;
   if !prologues(image).row.at(image, render) {
      return Err("chat composer render prologue changed".to_owned());
   }

   let div_id = calls_in(image, emoji_lea, 0x30)
      .first()
      .ok_or("Div::id call at emoji-tooltip not found")?
      .1;
   let element_id_offset = decode_element_id_offset(image, div_id, div.interactivity_size)?;

   let (div_vtbl, drawable_div_off) = decode_drawable_any(image, gpui.div_into_any, div.size, true)
      .map_err(|_| "Div::into_any_element vtable did not decode".to_owned())?;

   let area_lea = one(
      "composer-area load",
      &area_leas
         .into_iter()
         .filter(|&site| (render..render_end).contains(&site))
         .collect::<Vec<_>>(),
   )?;
   let before_area = calls_in(image, area_lea.saturating_sub(0x140), 0x140);
   let div_new_idx = before_area
      .iter()
      .rposition(|&(_, callee)| callee == gpui.div_new)
      .filter(|&idx| idx >= 2)
      .ok_or("Div::into_any_element before composer-area not found")?;
   let before_area_into_any = before_area[div_new_idx - 2].1;

   // `composer-shaker` wraps the inner composer box in a 0x50-byte element
   // (and in a 0x80-byte `Transform` whose inner `AnyElement` sits at +0x08
   // during error shakes), and the outer `Stateful<Div>` converts to `sret`
   // via `Stateful<Div>::into_any_element` immediately after pushing the shaker.
   let shaker_lea = one(
      "composer-shaker load",
      &shaker_leas
         .into_iter()
         .filter(|&site| (render..render_end).contains(&site))
         .collect::<Vec<_>>(),
   )?;
   let after_shaker = calls_in(image, shaker_lea, 0x110);
   if after_shaker.len() < 3 {
      return Err("composer-shaker call sequence changed".to_owned());
   }
   let (stateful_into_any, stateful_div_vtbl, stateful_div_off) = after_shaker[2..]
      .iter()
      .map(|&(_, callee)| callee)
      .chain(std::iter::once(before_area_into_any))
      .find_map(|callee| {
         let (vtbl, off) = decode_drawable_any(image, callee, div.size, true).ok()?;
         (vtbl != div_vtbl).then_some((callee, vtbl, off))
      })
      .ok_or("Stateful<Div>::into_any_element not found in chat composer")?;
   let shaker_fn = after_shaker[1].1;
   let (sh_start, sh_end) = image
      .function_bounds(shaker_fn)
      .ok_or("composer-shaker helper has no unwind entry")?;
   let sh_body = image
      .read(sh_start, sh_end - sh_start)
      .ok_or("composer-shaker helper unreadable")?;
   let sh_ret = sh_body
      .iter()
      .position(|&b| b == 0xC3)
      .unwrap_or(sh_body.len());
   let sh_calls = calls_in(image, sh_start, sh_ret);
   let (Some(&(_, shaker_wrap)), Some(&(_, transform_wrap))) = (sh_calls.first(), sh_calls.last())
   else {
      return Err("composer-shaker inner calls missing".to_owned());
   };
   let shaker_into_any = calls_in(image, shaker_wrap, 0x40)
      .first()
      .ok_or("ShakerInner::into_any_element not found")?
      .1;
   let (shaker_vtbl, shaker_any_off) = decode_drawable_any(image, shaker_into_any, 0x50, true)?;
   let transform_into_any = calls_in(image, transform_wrap, 0x80)
      .first()
      .ok_or("Transform::into_any_element not found")?
      .1;
   let (transform_vtbl, _) = decode_drawable_any(image, transform_into_any, 0x80, false)?;
   let transform_any_off = 0x8;

   let in_render_attach: Vec<usize> = attach_leas
      .into_iter()
      .filter(|&site| (render..render_end).contains(&site))
      .collect();
   let svg = locate_composer_svg(image, abi, &in_render_attach);
   let tooltip =
      locate_tooltip_with_position(image, abi, gpui.div_style_mut).map(|tooltip_with_position| {
         ComposerTooltip {
            tooltip_with_position,
            stateful_into_any,
         }
      });

   Ok(Composer {
      render,
      div_id,
      element_id_offset,
      div_vtbl,
      drawable_div_off,
      stateful_div_vtbl,
      stateful_div_off,
      shaker_vtbl,
      shaker_any_off,
      transform_vtbl,
      transform_any_off,
      dismiss,
      svg,
      tooltip,
   })
}

/// Complete results of a cold parallel scan of every Desktop Phoenix locator.
pub struct DesktopScan {
   pub gateway: Result<GatewayRegistry, crate::registry::Error>,
   pub http: Found<DesktopHttpTransport>,
   pub access_gate: Found<usize>,
   pub access_evaluator: Found<usize>,
   pub windows_restart_script: Option<Found<usize>>,
   pub pipewire_buffer: Option<Found<PipeWireBuffer>>,
   pub member_list_resync: Found<MemberListResync>,
   pub staff: Found<StaffField>,
   pub settings_label: Found<SettingsLabel>,
   pub settings_visibility: Found<usize>,
   pub settings_section: Found<Section>,
   pub gpui: Found<Gpui>,
   pub gpui_layouts: Found<GpuiLayout>,
   pub modal: Found<Modal>,
   pub text_fields: Found<TextFields>,
   pub settings_layer: Found<usize>,
   pub composer_gift: Found<usize>,
   pub composer: Found<Composer>,
   pub message_row: Found<MessageRow>,
   pub message_body: Found<MessageBody>,
   pub optimistic_delete: Found<usize>,
   pub message_context_menu: Found<MessageContextMenu>,
   pub message_json: Found<MessageJson>,
   pub media_fetch: Found<usize>,
   pub emoji_check: Found<EmojiCheck>,
   pub typing_start: Found<usize>,
   pub va_scaler_lookup: Option<Found<VaScalerSkip>>,
   pub linux_primary_display: Option<Found<LinuxPrimaryDisplay>>,
   pub wayland_frame: Option<Found<WaylandFrame>>,
   pub window_title: Found<WindowTitle>,
   pub tray_app_name: Found<TrayAppName>,
   pub sni_title: Option<Found<SniTitle>>,
   pub tray_tooltip: Option<Found<TrayTooltip>>,
   pub tray_header: Option<Found<TrayHeader>>,
}

impl DesktopScan {
   /// Runs every platform desktop locator in parallel after building the shared
   /// call and `lea` indexes in a single `.text` pass. Always performs a live
   /// uncached scan.
   #[must_use]
   #[expect(
      clippy::too_many_lines,
      reason = "parallel fan-out across all desktop locator groups"
   )]
   pub fn scan(image: &Image<'_>) -> Self {
      let abi = Abi::of(image);
      let _ = ref_indexes(image);

      std::thread::scope(|scope| {
         let h_gpui = scope.spawn(|| {
            let gpui_res = gpui(image);
            let layouts_res = gpui_res
               .as_ref()
               .map_err(|_| "needs the builders".to_owned())
               .and_then(|g| gpui_layouts(image, g));
            let (modal_res, composer_res) = match (&gpui_res, &layouts_res) {
               (Ok(g), Ok(l)) => std::thread::scope(|inner| {
                  let hm = inner.spawn(|| modal(image, g.div_into_any, &l.div));
                  let comp = composer(image, g, &l.div);
                  let m = hm
                     .join()
                     .unwrap_or_else(|_| Err("modal scan panicked".to_owned()));
                  (m, comp)
               }),
               (Err(_), _) => (
                  Err("needs the builders".to_owned()),
                  Err("needs the builders".to_owned()),
               ),
               (Ok(_), Err(_)) => (
                  Err("needs the layouts".to_owned()),
                  Err("needs the layouts".to_owned()),
               ),
            };
            (gpui_res, layouts_res, modal_res, composer_res)
         });

         let h_fields = scope.spawn(|| (text_fields(image), composer_gift(image)));

         let h_gateway = scope.spawn(|| {
            let reg = GatewayRegistry::locate_uncached(image);
            let opt_del = reg
               .as_ref()
               .map_err(|_| "needs the registry".to_owned())
               .and_then(|r| {
                  let id = r.id("MESSAGE_DELETE").ok_or("no MESSAGE_DELETE")?;
                  optimistic_delete(image, r.entry(id).handler)
               });
            (reg, opt_del)
         });

         let h_http = scope.spawn(|| {
            (
               DesktopHttpTransport::locate_uncached(image),
               media_fetch(image),
            )
         });

         let h_typing = scope.spawn(|| {
            (
               typing_start(image),
               access_evaluator(image),
               access_gate(image),
               member_list_resync(image),
            )
         });

         let h_msg = scope.spawn(|| {
            (
               message_context_menu(image),
               message_json(image),
               staff(image),
               emoji_check(image),
            )
         });

         let h_row = scope.spawn(|| {
            let row = message_row(image);
            let body = row
               .as_ref()
               .map_err(|_| "needs the message row".to_owned())
               .and_then(|r| message_body(image, r.func));
            (
               row,
               body,
               window_title(image),
               settings_layer(image),
               settings_label_parts(image),
               settings_visibility(image),
               settings_section(image),
            )
         });

         let tray_app = tray_app_name(image);
         let (windows_restart, pipewire, sni, tooltip, header, wayland, va_scaler, primary_display) =
            if abi == Abi::SysV {
               let sni = tray_app
                  .as_ref()
                  .map_err(|_| "needs tray app name".to_owned())
                  .and_then(|app| sni_title(image, *app));
               (
                  None,
                  Some(pipewire_buffer(image)),
                  Some(sni),
                  None,
                  None,
                  Some(wayland_frame(image)),
                  Some(va_scaler_lookup(image)),
                  Some(linux_primary_display(image)),
               )
            } else {
               let header = tray_app
                  .as_ref()
                  .map_err(|_| "needs tray app name".to_owned())
                  .and_then(|app| tray_header(image, app.menu_fn));
               (
                  Some(windows_restart_script(image)),
                  None,
                  None,
                  Some(tray_tooltip(image)),
                  Some(header),
                  None,
                  None,
                  None,
               )
            };

         let (gpui_res, gpui_layouts_res, modal_res, composer_res) =
            h_gpui.join().unwrap_or_else(|_| {
               (
                  Err("gpui scan panicked".to_owned()),
                  Err("gpui layouts scan panicked".to_owned()),
                  Err("modal scan panicked".to_owned()),
                  Err("composer scan panicked".to_owned()),
               )
            });
         let (text_fields_res, composer_gift_res) = h_fields.join().unwrap_or_else(|_| {
            (
               Err("text fields scan panicked".to_owned()),
               Err("composer gift scan panicked".to_owned()),
            )
         });
         let (gateway_res, optimistic_delete_res) = h_gateway.join().unwrap_or_else(|_| {
            (
               Err(crate::registry::Error::NotFound {
                  seed: "MESSAGE_CREATE",
               }),
               Err("optimistic delete scan panicked".to_owned()),
            )
         });
         let (http_res, media_fetch_res) = h_http.join().unwrap_or_else(|_| {
            (
               Err("http scan panicked".to_owned()),
               Err("media fetch scan panicked".to_owned()),
            )
         });
         let (typing_start_res, access_evaluator_res, access_gate_res, member_list_resync_res) =
            h_typing.join().unwrap_or_else(|_| {
               (
                  Err("typing start scan panicked".to_owned()),
                  Err("access evaluator scan panicked".to_owned()),
                  Err("access gate scan panicked".to_owned()),
                  Err("member list resync scan panicked".to_owned()),
               )
            });
         let (context_menu_res, message_json_res, staff_res, emoji_check_res) =
            h_msg.join().unwrap_or_else(|_| {
               (
                  Err("message context menu scan panicked".to_owned()),
                  Err("message json scan panicked".to_owned()),
                  Err("staff scan panicked".to_owned()),
                  Err("emoji check scan panicked".to_owned()),
               )
            });
         let (
            message_row_res,
            message_body_res,
            window_title_res,
            settings_layer_res,
            settings_label_res,
            settings_visibility_res,
            settings_section_res,
         ) = h_row.join().unwrap_or_else(|_| {
            (
               Err("message row scan panicked".to_owned()),
               Err("message body scan panicked".to_owned()),
               Err("window title scan panicked".to_owned()),
               Err("settings layer scan panicked".to_owned()),
               Err("settings label scan panicked".to_owned()),
               Err("settings visibility scan panicked".to_owned()),
               Err("settings section scan panicked".to_owned()),
            )
         });

         Self {
            gateway: gateway_res,
            http: http_res,
            access_gate: access_gate_res,
            access_evaluator: access_evaluator_res,
            windows_restart_script: windows_restart,
            pipewire_buffer: pipewire,
            member_list_resync: member_list_resync_res,
            staff: staff_res,
            settings_label: settings_label_res,
            settings_visibility: settings_visibility_res,
            settings_section: settings_section_res,
            gpui: gpui_res,
            gpui_layouts: gpui_layouts_res,
            modal: modal_res,
            text_fields: text_fields_res,
            settings_layer: settings_layer_res,
            composer_gift: composer_gift_res,
            composer: composer_res,
            message_row: message_row_res,
            message_body: message_body_res,
            optimistic_delete: optimistic_delete_res,
            message_context_menu: context_menu_res,
            message_json: message_json_res,
            media_fetch: media_fetch_res,
            emoji_check: emoji_check_res,
            typing_start: typing_start_res,
            va_scaler_lookup: va_scaler,
            linux_primary_display: primary_display,
            wayland_frame: wayland,
            window_title: window_title_res,
            tray_app_name: tray_app,
            sni_title: sni,
            tray_tooltip: tooltip,
            tray_header: header,
         }
      })
   }

   /// Extracts all succeeded locator results into [`DesktopSigs`] for caching.
   #[must_use]
   pub fn into_sigs(self) -> DesktopSigs {
      DesktopSigs {
         gateway: self.gateway.ok(),
         http: self.http.ok(),
         access_gate: self.access_gate.ok(),
         access_evaluator: self.access_evaluator.ok(),
         windows_restart_script: self.windows_restart_script.and_then(Result::ok),
         pipewire_buffer: self.pipewire_buffer.and_then(Result::ok),
         member_list_resync: self.member_list_resync.ok(),
         staff: self.staff.ok(),
         settings_label: self.settings_label.ok(),
         settings_visibility: self.settings_visibility.ok(),
         settings_section: self.settings_section.ok(),
         gpui: self.gpui.ok(),
         gpui_layouts: self.gpui_layouts.ok(),
         modal: self.modal.ok(),
         text_fields: self.text_fields.ok(),
         settings_layer: self.settings_layer.ok(),
         composer_gift: self.composer_gift.ok(),
         composer: self.composer.ok(),
         message_row: self.message_row.ok(),
         message_body: self.message_body.ok(),
         optimistic_delete: self.optimistic_delete.ok(),
         message_context_menu: self.message_context_menu.ok(),
         message_json: self.message_json.ok(),
         media_fetch: self.media_fetch.ok(),
         emoji_check: self.emoji_check.ok(),
         typing_start: self.typing_start.ok(),
         va_scaler_lookup: self.va_scaler_lookup.and_then(Result::ok),
         linux_primary_display: self.linux_primary_display.and_then(Result::ok),
         wayland_frame: self.wayland_frame.and_then(Result::ok),
         window_title: self.window_title.ok(),
         tray_app_name: self.tray_app_name.ok(),
         sni_title: self.sni_title.and_then(Result::ok),
         tray_tooltip: self.tray_tooltip.and_then(Result::ok),
         tray_header: self.tray_header.and_then(Result::ok),
      }
   }
}

/// Each `lea r64, [rip + disp32]` in `code` mapped at `addr`, as (instruction,
/// target).
fn rip_leas(code: &[u8], addr: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
   memchr::memchr_iter(0x8D, code).filter_map(move |pos| {
      let rex = *code.get(pos.checked_sub(1)?)?;
      let modrm = *code.get(pos + 1)?;
      if rex & 0xFB != 0x48 || modrm & 0xC7 != 0x05 {
         return None;
      }
      let disp = i32::from_le_bytes(code.get(pos + 2..pos + 6)?.try_into().ok()?);
      Some((
         addr + pos - 1,
         (addr + pos + 6).checked_add_signed(disp as isize)?,
      ))
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn decode_icon_svg_path_ignores_c3_in_disp_and_skips_padding() {
      let base: usize = 0x1000_0000;
      // movzx eax, cx; imul rax, rax, 0x50; lea rcx, [rip + 0x0012c300];
      // mov rax, [rcx + rax]; ret; int3; int3; nop; nop dword [rax+rax+0]; push rbp
      let mut code = vec![
         0x0F, 0xB7, 0xC1, // movzx eax, cx (3)
         0x48, 0x6B, 0xC0, 0x50, // imul rax, rax, 0x50 (4)
         0x48, 0x8D, 0x0D, 0x00, 0xC3, 0x12,
         0x00, // lea rcx, [rip + 0x12c300] (7, contains 0xC3)
         0x48, 0x8B, 0x04, 0x01, // mov rax, [rcx + rax] (4)
         0xC3, // ret (1)
         0xCC, 0xCC, 0x90, // int3, int3, nop padding (3)
         0x0F, 0x1F, 0x44, 0x00, 0x00, // 5-byte nop (5)
         0x55, // push rbp at offset 27
      ];
      let expected_table = base + 14 + 0x0012_C300;
      let expected_next = base + 27;
      assert_eq!(
         decode_icon_svg_path(&code, base, |t| t >= base + 0x10_0000),
         Some((expected_table, expected_next))
      );

      // Direct adjacent function with zero padding after ret.
      let tight = [
         0x48, 0x8D, 0x0D, 0x00, 0x10, 0x00, 0x00, // lea rcx, [rip + 0x1000]
         0xC3, // ret
         0x55, // push rbp
      ];
      assert_eq!(
         decode_icon_svg_path(&tight, base, |t| t > base + 0x100),
         Some((base + 7 + 0x1000, base + 8))
      );

      // Trailing padding only with no following function bytes must fail.
      code.pop();
      assert_eq!(
         decode_icon_svg_path(&code, base, |t| t >= base + 0x10_0000),
         None
      );

      // Ret before any table lea must fail.
      let early_ret = [0xC3, 0x48, 0x8D, 0x0D, 0x00, 0x10, 0x00, 0x00, 0xC3, 0x55];
      assert_eq!(decode_icon_svg_path(&early_ret, base, |_| true), None);
   }

   #[test]
   fn finds_first_gift_guard_branch_into_none_prologue() {
      let start: usize = 0x1000;
      let none: usize = 0x1040;
      let mut code = vec![0x90; none - start];
      // Unrelated jne at +0x04 jumping past none (out of window).
      code[0x04..0x06].copy_from_slice(&[0x0F, 0x85]);
      code[0x06..0x0A].copy_from_slice(&0x50_i32.to_le_bytes());
      // Guard jne at +0x10 jumping to none - 0x0C (0x1034, inside none-0x20..=none).
      let rel: i32 = 0x1034 - 0x1016;
      code[0x10..0x12].copy_from_slice(&[0x0F, 0x85]);
      code[0x12..0x16].copy_from_slice(&rel.to_le_bytes());
      // Second jne at +0x20 jumping directly to none (0x1040).
      let rel2: i32 = 0x1040 - 0x1026;
      code[0x20..0x22].copy_from_slice(&[0x0F, 0x85]);
      code[0x22..0x26].copy_from_slice(&rel2.to_le_bytes());

      assert_eq!(find_gift_guard_branch(&code, start, none), Some(0x1010));

      // Embedded 0F 85 bytes inside a mov imm64 immediate must not match.
      let mut embedded = vec![0x90; none - start];
      let fake_rel: i32 = 0x1040 - (0x1002 + 6);
      embedded[0x00..0x02].copy_from_slice(&[0x48, 0xB8]); // mov rax, imm64
      embedded[0x02..0x04].copy_from_slice(&[0x0F, 0x85]);
      embedded[0x04..0x08].copy_from_slice(&fake_rel.to_le_bytes());
      embedded[0x08..0x0A].copy_from_slice(&[0x00, 0x00]);
      assert_eq!(find_gift_guard_branch(&embedded, start, none), None);

      // Exact 6-byte slice at the very end of the window still decodes.
      let exact_rel: i32 = 0;
      let mut exact = [0x0F, 0x85, 0, 0, 0, 0];
      exact[2..6].copy_from_slice(&exact_rel.to_le_bytes());
      assert_eq!(find_gift_guard_branch(&exact, 0x1000, 0x1006), Some(0x1000));
   }

   #[test]
   fn ref_index_range_handles_empty_and_out_of_bounds_ranges() {
      let idx = RefIndex {
         base: 0x1000,
         refs: vec![(0x20u64 << 32) | 0x10, (0x40u64 << 32) | 0x30],
      };
      // Inverted (empty) range must not panic.
      #[allow(clippy::reversed_empty_ranges, reason = "explicitly tests empty range")]
      let empty = 0x1050..=0x1010;
      assert_eq!(idx.range(empty), Vec::<(usize, usize)>::new());
      assert_eq!(idx.range(0x0..=0x0FFF), Vec::<(usize, usize)>::new());
      assert_eq!(idx.range(0x1020..=0x1020), vec![(0x1010, 0x1020)]);
   }

   #[test]
   fn same_code_matches_relocated_functions_with_local_and_external_refs() {
      use std::borrow::Cow;

      use phoenix_hook::image::Segment;

      let base = 0x1000_0000usize;
      let helper_rva = 0x5000usize;
      // Two identical functions at RVA 0x1000 and RVA 0x2000 calling helper_rva
      // and branching locally over a nop before `ret`.
      let build_fn = |fn_rva: usize| -> Vec<u8> {
         let mut out = Vec::new();
         out.extend_from_slice(&[0x85, 0xFF]); // test edi, edi (2)
         out.extend_from_slice(&[0x74, 0x06]); // je +6 -> past call+nop (2)
         let call_next = fn_rva + 4 + 5;
         let rel = i32::try_from(helper_rva.cast_signed() - call_next.cast_signed()).unwrap();
         out.push(0xE8);
         out.extend_from_slice(&rel.to_le_bytes()); // call helper (5)
         out.push(0x90); // nop (1)
         out.push(0xC3); // ret (1)
         out
      };
      let fn_a = build_fn(0x1000);
      let fn_b = build_fn(0x2000);
      let mut fn_c = build_fn(0x3000);
      fn_c[9] = 0xCC; // differs from nop

      let mut text = vec![0u8; 0x6000];
      text[0x1000..0x1000 + fn_a.len()].copy_from_slice(&fn_a);
      text[0x2000..0x2000 + fn_b.len()].copy_from_slice(&fn_b);
      text[0x3000..0x3000 + fn_c.len()].copy_from_slice(&fn_c);

      let mut pdata = Vec::new();
      for &(rva, len) in &[
         (0x1000u32, fn_a.len()),
         (0x2000u32, fn_b.len()),
         (0x3000u32, fn_c.len()),
      ] {
         pdata.extend_from_slice(&rva.to_le_bytes());
         pdata.extend_from_slice(&(rva + u32::try_from(len).unwrap()).to_le_bytes());
         pdata.extend_from_slice(&0u32.to_le_bytes());
      }
      let pdata_len = pdata.len();

      let image = Image {
         path: String::new(),
         build_id: None,
         segments: vec![
            Segment {
               addr: base,
               bytes: Cow::Owned(text),
               executable: true,
               writable: false,
            },
            Segment {
               addr: base + 0x8000,
               bytes: Cow::Owned(pdata),
               executable: false,
               writable: false,
            },
         ],
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata: Some((base, base + 0x8000, pdata_len)),
         pointer_width: 8,
      };
      assert!(same_code(&image, base + 0x1000, base + 0x2000));
      assert!(!same_code(&image, base + 0x1000, base + 0x3000));
   }

   #[test]
   fn matches_tooltip_with_position_on_both_abis() {
      let win64: &[u8] = &[
         0x56, 0x48, 0x81, 0xEC, 0xB0, 0x00, 0x00, 0x00, 0x41, 0xB2, 0xFF, 0x48, 0x8D, 0x44, 0x24,
         0x28, 0x44, 0x88, 0x50, 0x40, 0x44, 0x88, 0x88, 0x82, 0x00, 0x00, 0x00, 0x83, 0x60, 0x08,
         0x00, 0x83, 0x20, 0x00, 0x48, 0x83, 0x60, 0x10, 0x00, 0x83, 0x60, 0x18, 0x00, 0xC6, 0x40,
         0x38, 0x02, 0x48, 0x83, 0x60, 0x70, 0x00, 0x48, 0x89, 0xCE, 0x44, 0x88, 0x50, 0x58, 0x66,
         0xC7, 0x80, 0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0x49, 0x89, 0xC1,
      ];
      let sysv: &[u8] = &[
         0x53, 0x48, 0x81, 0xEC, 0x90, 0x00, 0x00, 0x00, 0x41, 0xB0, 0xFF, 0x48, 0x8D, 0x44, 0x24,
         0x08, 0x44, 0x88, 0x40, 0x40, 0x88, 0x88, 0x82, 0x00, 0x00, 0x00, 0x83, 0x60, 0x08, 0x00,
         0x83, 0x20, 0x00, 0x48, 0x83, 0x60, 0x10, 0x00, 0x83, 0x60, 0x18, 0x00, 0xC6, 0x40, 0x38,
         0x02, 0x48, 0x83, 0x60, 0x70, 0x00, 0x48, 0x89, 0xFB, 0x44, 0x88, 0x40, 0x58, 0x66, 0xC7,
         0x80, 0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0x48, 0x89, 0xC1,
      ];
      assert!(is_tooltip_with_position(Abi::Win64, win64));
      assert!(!is_tooltip_with_position(Abi::SysV, win64));
      assert!(is_tooltip_with_position(Abi::SysV, sysv));
      assert!(!is_tooltip_with_position(Abi::Win64, sysv));
   }

   #[test]
   fn tooltip_options_tracks_shared_string_holders() {
      // Win64: arg2 is R8. Save R8 to R14, test R14, call helper, then movups xmm0, [r14].
      let saved_and_tested: &[u8] = &[
         0x4D, 0x89, 0xC6, // mov r14, r8
         0x4D, 0x85, 0xF6, // test r14, r14
         0xE8, 0x00, 0x00, 0x00, 0x00, // call +0
         0x41, 0x0F, 0x10, 0x06, // movups xmm0, [r14]
         0xC3,
      ];
      assert!(tooltip_options_takes_shared_string(
         Abi::Win64,
         saved_and_tested
      ));

      // Clobbering R14 before movups must reject it.
      let clobbered: &[u8] = &[
         0x4D, 0x89, 0xC6, // mov r14, r8
         0x45, 0x31, 0xF6, // xor r14d, r14d
         0x41, 0x0F, 0x10, 0x06, // movups xmm0, [r14]
         0xC3,
      ];
      assert!(!tooltip_options_takes_shared_string(Abi::Win64, clobbered));

      // Volatile arg2 is invalidated across call.
      let volatile_after_call: &[u8] = &[
         0xE8, 0x00, 0x00, 0x00, 0x00, // call +0
         0x41, 0x0F, 0x10, 0x00, // movups xmm0, [r8]
         0xC3,
      ];
      assert!(!tooltip_options_takes_shared_string(
         Abi::Win64,
         volatile_after_call
      ));
   }

   mod member_fixture {
      include!("desktop/member_list_fixture.rs");
   }

   #[test]
   fn retry_caps_preserve_the_cooldown_and_reject_ambiguous_sites() {
      use member_fixture::{DELAY, THROTTLE};
      let mut near = THROTTLE.to_vec();
      near.splice(
         ..7,
         [
            0x41, 0x83, 0xF8, 2, 0x0F, 0x87, 0x1A, 0, 0, 0, 0x45, 0x85, 0xC0,
         ],
      );
      let mut alt_acc = THROTTLE.to_vec();
      alt_acc[4] += 1;
      alt_acc[8] += 1;
      alt_acc[10] = 0xDB; // xor ebx, ebx
      alt_acc[18] = 0xDE; // cmovae rbx, rsi
      alt_acc.splice(19..25, [0x48, 0x81, 0xFB, 0x30, 0x75, 0, 0]);
      let mut push_pop = DELAY.to_vec();
      push_pop.splice(5..10, [0x6A, 1, 0x58]);
      push_pop[4] -= 2;
      let mut late_tag = DELAY.to_vec();
      late_tag.splice(5..14, [0x85, 0xC9, 0x74, 0x15, 0xB8, 1, 0, 0, 0]);

      for (cap, code, len, invalid) in [
         (
            RetryCap::Throttle,
            THROTTLE,
            2,
            &[(4, 0x1B), (6, 0xC9), (21, 0), (26, 0x92)][..],
         ),
         (RetryCap::Throttle, &near, 6, &[]),
         (RetryCap::Throttle, &alt_acc, 2, &[]),
         (
            RetryCap::Delay,
            DELAY,
            2,
            &[(6, 2), (17, 0), (23, 0xC9), (27, 0xC1)][..],
         ),
         (RetryCap::Delay, &push_pop, 2, &[]),
         (RetryCap::Delay, &late_tag, 2, &[]),
      ] {
         let decode = |bytes: &[u8]| decode_retry_cap(bytes, 0x1000, cap);
         let addr = if len == 6 { 0x1004 } else { 0x1003 };
         assert_eq!(decode(code), Some(CodePatch { addr, len }));
         for &(at, byte) in invalid {
            let mut bad = code.to_vec();
            bad[at] = byte;
            assert_eq!(decode(&bad), None, "byte {at}");
         }
         assert_eq!(decode(&[code, code].concat()), None);
         assert_eq!(decode(&code[..4]), None);
      }
      let mut self_sub = THROTTLE.to_vec();
      self_sub[13] = 0x41; // sub rax, [rcx+8]
      self_sub[18] = 0xC0; // cmovae rax, rax
      assert_eq!(
         decode_retry_cap(&self_sub, 0x1000, RetryCap::Throttle),
         None
      );
   }

   #[test]
   fn anchor_clear_requires_the_same_live_byte() {
      use member_fixture::{ANCHORED_CHECK, CLEAR};
      let wide: &[u8] = &[
         0x0F, 0xB6, 0xA8, 0xC0, 0, 0, 0, 0xC6, 0x80, 0xC0, 0, 0, 0, 0, 0xC3,
      ];
      let byte_mov: &[u8] = &[0x8A, 0x5F, 0x48, 0xC6, 0x47, 0x48, 0, 0xC3];
      for (bytes, offset, width, field) in [
         (CLEAR, 4usize, 4u8, 0x48usize),
         (wide, 7, 7, 0xC0),
         (byte_mov, 3, 4, 0x48),
      ] {
         assert_eq!(
            decode_clear_anchored(bytes, 0x1234),
            Some((
               CodePatch {
                  addr: 0x1234 + offset,
                  len: width
               },
               field
            ))
         );
      }
      for edits in [
         &[(6, 0x49)][..],
         &[(5, 0x41)],
         &[(7, 1)],
         &[(2, 0x5D), (5, 0x45)],
         &[(2, 0x7F)],
      ] {
         let mut bad = CLEAR.to_vec();
         for &(at, byte) in edits {
            bad[at] = byte;
         }
         assert_eq!(decode_clear_anchored(&bad, 0), None, "{edits:?}");
      }
      assert_eq!(decode_clear_anchored(&CLEAR.repeat(2), 0), None);

      // Anchored re-check requires the exact decoded offset and matching abort targets.
      assert_eq!(
         decode_anchored_check(ANCHORED_CHECK, 0x2000, 0x48),
         Some(CodePatch {
            addr: 0x200F,
            len: 6
         })
      );
      assert_eq!(decode_anchored_check(ANCHORED_CHECK, 0x2000, 0x49), None);
      assert_eq!(decode_anchored_check(ANCHORED_CHECK, 0x2000, 0), None);
      // Win64 style reload between `test rax, rax` and `je abort`.
      let win_recheck: &[u8] = &[
         0x48, 0x85, 0xC0, 0x48, 0x8B, 0x4D, 0x10, 0x74, 0x12, // test; mov rcx,[rbp+10]; je
         0x48, 0x39, 0x50, 0x10, 0x75, 0x0C, // cmp [rax+10], rdx; jne
         0x80, 0x78, 0x48, 0, 0x0F, 0x85, 2, 0, 0, 0, // cmp byte [rax+48], 0; jne
         0xB0, 1, 0xC3,
      ];
      assert_eq!(
         decode_anchored_check(win_recheck, 0x3000, 0x48),
         Some(CodePatch {
            addr: 0x3013,
            len: 6
         })
      );
      for &(at, byte) in &[
         (4, 0x10),  // je to different target
         (10, 0x0A), // rev jne to different target
         (14, 1),    // cmp != 0
         (8, 0x48),  // rev offset collides with anchored offset
      ] {
         let mut bad = ANCHORED_CHECK.to_vec();
         bad[at] = byte;
         assert_eq!(decode_anchored_check(&bad, 0x2000, 0x48), None, "byte {at}");
      }
      assert_eq!(
         decode_anchored_check(&ANCHORED_CHECK.repeat(2), 0x2000, 0x48),
         None
      );

      for (code, valid) in [
         (&[0x90, 0x89, 0xC5, 0x3C, 2][..], true),
         (&[0x40, 0x88, 0xC5, 0x40, 0x80, 0xFD, 2], true),
         (&[0x0F, 0xB6, 0xE8, 0x40, 0x80, 0xFD, 2], true),
         (&[0x88, 0xC4, 0x80, 0xFC, 2], false),
         (&[0x31, 0xC0, 0x3C, 2], false),
         (&[0x80, 0xFC, 2], false),
      ] {
         assert_eq!(tests_clear_result(&decoded(code, 0)), valid);
      }
   }

   #[test]
   fn range_check_requires_the_complete_host_abi() {
      use member_fixture::WIN_CHECK;
      let sysv: &[u8] = &[
         0x53, 0x48, 0x89, 0xD0, 0x48, 0x8B, 0x57, 0x50, // end and total length
         0x48, 0x83, 0xFA, 1, 0x48, 0x83, 0xD2, 0xFF, 0x48, 0x39, 0xC2, 0x48, 0x0F, 0x43, 0xD0,
         0x48, 0x89, 0xD3, 0x48, 0x29, 0xF3, 0x73, 4, 0x31, 0xC0, 0xEB, 0x13, 0x48, 0x83, 0xC7,
         0x28, 0xFF, 0x15, 0, 0x10, 0, 0, // runs and GOT call
         0x48, 0x01, 0xC0, 0x48, 0x39, 0xD8, 0x0F, 0x96, 0xC0, 0x5B, 0xC3,
      ];
      let mut swapped = sysv.to_vec();
      swapped[18] = 0xD0; // cmp rax, rdx
      swapped[21] = 0x42; // cmovb rdx, rax
      swapped[50] = 0xC3; // cmp rbx, rax
      swapped[52] = 0x93; // setae al
      for (abi, wrong, body, total, runs) in [
         (Abi::SysV, Abi::Win64, sysv, 0x50, 0x28),
         (Abi::SysV, Abi::Win64, swapped.as_slice(), 0x50, 0x28),
         (Abi::Win64, Abi::SysV, WIN_CHECK, 0x48, 0x30),
      ] {
         let decode =
            |abi, code: &[u8]| decode_incomplete_check(abi, code, 0x1000, |_, _, _| Some(0x2000));
         assert_eq!(
            decode(abi, body),
            Some(IncompleteRangeCheck {
               func: 0x1000,
               total_len_offset: total,
               runs_offset: runs,
               count_populated: 0x2000
            })
         );
         assert_eq!(decode(wrong, body), None);
         for end in 0..body.len() {
            assert_eq!(decode(abi, &body[..end]), None, "cut at {end}");
         }
         assert_eq!(decode_incomplete_check(abi, body, 0, |_, _, _| None), None);
         assert_eq!(
            decode_incomplete_check(abi, body, usize::MAX - 2, |_, _, _| Some(0x2000)),
            None
         );
      }
      let mut inner_got = sysv.to_vec();
      inner_got[41..45].copy_from_slice(&(-35i32).to_le_bytes());
      assert_eq!(
         decode_incomplete_check(Abi::SysV, &inner_got, 0x1000, |_, _, _| Some(0x2000)),
         None
      );
      for (at, val) in [
         (38, 0x50),
         (38, 0x4F),
         (52, 0x92),
         (46, 0x29),
         (30, 0xE2),
         (6, 0x56),
      ] {
         let mut bad = sysv.to_vec();
         bad[at] = val;
         assert!(
            decode_incomplete_check(Abi::SysV, &bad, 0, |_, _, _| Some(1)).is_none(),
            "byte {at}"
         );
      }
   }

   fn build_member_list_image(
      base: usize,
      code_addr: usize,
      funcs: &[(usize, &[u8])],
   ) -> Image<'static> {
      use phoenix_hook::image::Segment;
      let mut code = vec![0xCCu8; 0x200];
      let mut data = vec![0u8; 0x100];
      for (i, &(offset, body)) in funcs.iter().enumerate() {
         code[offset..offset + body.len()].copy_from_slice(body);
         let row = i * 12;
         let rva = u32::try_from((code_addr - base) + offset).unwrap();
         data[row..row + 4].copy_from_slice(&rva.to_le_bytes());
         data[row + 4..row + 8]
            .copy_from_slice(&(rva + u32::try_from(body.len()).unwrap()).to_le_bytes());
      }
      Image {
         path: String::new(),
         build_id: None,
         segments: vec![
            Segment {
               addr: code_addr,
               bytes: code.into(),
               executable: true,
               writable: false,
            },
            Segment {
               addr: base + 0x2000,
               bytes: data.into(),
               executable: false,
               writable: false,
            },
         ],
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata: Some((base, base + 0x2000, funcs.len() * 12)),
         pointer_width: 8,
      }
   }

   #[test]
   fn member_list_matches_rejects_unaligned_and_overlapping_bounds() {
      use member_fixture::{ANCHORED_CHECK, CLEAR, DELAY, THROTTLE, WIN_CHECK};
      let base = 0x1000_0000usize;
      let funcs = [
         (0x20usize, THROTTLE),
         (0x50, DELAY),
         (0x80, CLEAR),
         (0xA0, WIN_CHECK),
         (0xE0, &[0xC3][..]),
         (0x100, ANCHORED_CHECK),
      ];
      let valid = build_member_list_image(base, base + 0x1000, &funcs);
      let sites = MemberListResync {
         throttle_cap: CodePatch {
            addr: base + 0x1023,
            len: 2,
         },
         delay_cap: CodePatch {
            addr: base + 0x1053,
            len: 2,
         },
         clear_anchored: CodePatch {
            addr: base + 0x1084,
            len: 4,
         },
         anchored_check: CodePatch {
            addr: base + 0x110F,
            len: 6,
         },
         incomplete_check: IncompleteRangeCheck {
            func: base + 0x10A0,
            total_len_offset: 0x48,
            runs_offset: 0x30,
            count_populated: base + 0x10E0,
         },
      };
      assert!(sites.matches(&valid));

      // Segment starting mid-word leaves the containing 8-byte word unmapped.
      let unaligned = build_member_list_image(
         base,
         base + 0x1004,
         &[
            (0x00, THROTTLE),
            (0x50, DELAY),
            (0x80, CLEAR),
            (0xA0, WIN_CHECK),
            (0xE0, &[0xC3][..]),
            (0x100, ANCHORED_CHECK),
         ],
      );
      let mut edge_sites = sites;
      edge_sites.throttle_cap.addr = base + 0x1007;
      edge_sites.delay_cap.addr = base + 0x1057;
      edge_sites.clear_anchored.addr = base + 0x1088;
      edge_sites.anchored_check.addr = base + 0x1113;
      edge_sites.incomplete_check.func = base + 0x10A4;
      edge_sites.incomplete_check.count_populated = base + 0x10E4;
      assert!(!edge_sites.matches(&unaligned));

      let mut overflow_sites = sites;
      overflow_sites.throttle_cap.addr = usize::MAX;
      assert!(!overflow_sites.matches(&valid));

      let mut dup_sites = sites;
      dup_sites.delay_cap = sites.throttle_cap;
      assert!(!dup_sites.matches(&valid));

      assert!(!patch_words_mapped(&valid, base + 0x1020, 0));
      assert!(!patch_words_mapped(&valid, usize::MAX - 1, 4));
      assert!(!patch_words_mapped(&valid, base + 0x11FC, 8));
      assert!(patch_words_mapped(&valid, base + 0x11F8, 8));

      let high_call = decoded(&[0xE8, 0, 0, 0, 0], usize::MAX - 4);
      assert_eq!(
         member_call(&valid, &[0xE8, 0, 0, 0, 0], usize::MAX - 4, &high_call[0]),
         None
      );
   }
}
