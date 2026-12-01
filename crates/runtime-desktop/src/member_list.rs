//! Keep incomplete lazy member lists eligible for resync after the third attempt.

pub mod metadata;

use std::{
   collections::BTreeMap,
   sync::{Mutex, OnceLock, PoisonError},
};

use phoenix_hook::image::Image;
use phoenix_sigs::desktop::{IncompleteRangeCheck, MEMBER_LIST_JUMP_LEN, MemberListResync};

type CountPopulated = unsafe extern "C" fn(*const u8, usize, usize) -> usize;

static CHECK: OnceLock<IncompleteRangeCheck> = OnceLock::new();
static INSTALLED: Mutex<bool> = Mutex::new(false);

fn entry_jump(target: usize) -> [u8; MEMBER_LIST_JUMP_LEN] {
   let mut jump = [0; MEMBER_LIST_JUMP_LEN];
   jump[..2].copy_from_slice(&[0xFF, 0x25]);
   jump[6..].copy_from_slice(&target.to_le_bytes());
   jump
}

fn patch_words(
   image: &Image<'_>,
   sites: MemberListResync,
   target: usize,
) -> Option<Vec<(usize, usize)>> {
   const WORD: usize = size_of::<usize>();
   const { assert!(WORD <= 8) };
   let mut words: BTreeMap<usize, ([u8; WORD], u8)> = BTreeMap::new();
   let jump = entry_jump(target);
   let mut edit = |addr: usize, bytes: &[u8]| {
      if bytes.is_empty() {
         return None;
      }
      for (i, &byte) in bytes.iter().enumerate() {
         let at = addr.checked_add(i)?;
         let slot = at & !(WORD - 1);
         let (word, mask) = match words.entry(slot) {
            std::collections::btree_map::Entry::Vacant(entry) => {
               entry.insert((image.read(slot, WORD)?.try_into().ok()?, 0))
            },
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
         };
         let offset = at - slot;
         let bit = 1u8 << offset;
         if *mask & bit != 0 {
            return None;
         }
         *mask |= bit;
         word[offset] = byte;
      }
      Some(())
   };
   for patch in sites.patches() {
      edit(patch.addr, [0x90; 15].get(..usize::from(patch.len))?)?;
   }
   edit(sites.incomplete_check.func, &jump)?;
   Some(
      words
         .into_iter()
         .map(|(slot, (bytes, _))| (slot, usize::from_le_bytes(bytes)))
         .collect(),
   )
}

fn install_with<E: std::fmt::Display>(
   image: &Image<'_>,
   sites: Option<MemberListResync>,
   installed_state: &Mutex<bool>,
   check_slot: &OnceLock<IncompleteRangeCheck>,
   target: usize,
   apply: impl FnOnce(&[(usize, usize)]) -> Result<(), E>,
) {
   let Some(sites) = sites else {
      log::warn!("member list resync: could not locate all five sites");
      return;
   };
   let mut installed = installed_state
      .lock()
      .unwrap_or_else(PoisonError::into_inner);
   if *installed {
      return;
   }
   if !sites.matches(image) {
      log::warn!("member list resync: live instructions changed");
      return;
   }
   let Some(words) = patch_words(image, sites, target) else {
      log::warn!("member list resync: invalid or unmapped instruction word");
      return;
   };
   if *check_slot.get_or_init(|| sites.incomplete_check) != sites.incomplete_check {
      log::warn!("member list resync: helper changed between install attempts");
      return;
   }
   match apply(&words) {
      Ok(()) => {
         *installed = true;
         drop(installed);
         log::info!("member list resync: applied all five patches");
      },
      Err(err) => log::warn!("member list resync: {err}"),
   }
}

/// Installs the five edits together.
///
/// # Safety
///
/// The image must describe the live host. No thread may read or execute the affected words
/// until this returns.
pub unsafe fn install(image: &Image<'static>, sites: Option<MemberListResync>) {
   install_with(
      image,
      sites,
      &INSTALLED,
      &CHECK,
      incomplete_range_detour as *const () as usize,
      |words| {
         // SAFETY: all words were read from this live module before host threads start.
         // swap_words makes every page writable before changing the first instruction.
         unsafe { image.swap_words(words) }?;
         #[cfg(windows)]
         flush_code();
         Ok::<_, phoenix_hook::Error>(())
      },
   );
}

#[cfg(windows)]
fn flush_code() {
   use std::ffi::c_void;
   #[link(name = "kernel32")]
   unsafe extern "system" {
      fn GetCurrentProcess() -> *mut c_void;
      fn FlushInstructionCache(process: *mut c_void, base: *const c_void, len: usize) -> i32;
   }
   // SAFETY: a null range flushes the current process after all five writes.
   if unsafe { FlushInstructionCache(GetCurrentProcess(), std::ptr::null(), 0) } == 0 {
      log::warn!(
         "member list resync: instruction cache flush failed: {}",
         std::io::Error::last_os_error()
      );
   }
}

/// The host supplies its live `MemberList` and inclusive start and end indices.
unsafe extern "C" fn incomplete_range_detour(list: *const u8, start: usize, end: usize) -> u8 {
   let Some(check) = CHECK.get() else { return 0 };
   if list.is_null() {
      return 0;
   }
   // SAFETY: the host provides the same live object used by the verified load and call.
   let total = unsafe {
      list
         .add(check.total_len_offset)
         .cast::<usize>()
         .read_unaligned()
   };
   let Some(last_index) = total.checked_sub(1) else {
      return 0;
   };
   let end = end.min(last_index);
   let Some(span) = end.checked_sub(start) else {
      return 0;
   };
   // SAFETY: the verified helper takes the runs field and two indices in the platform C ABI.
   let populated = unsafe {
      let count: CountPopulated = std::mem::transmute(check.count_populated);
      count(list.add(check.runs_offset), start, end)
   };
   // end is at most total - 1, so the inclusive length fits even at usize::MAX.
   u8::from(populated <= span / 2 || (span + 1).saturating_sub(populated) >= 5)
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::{cell::Cell, mem::offset_of};

   #[repr(C)]
   struct List {
      prefix: u8,
      len: [u8; size_of::<usize>()],
      runs: Runs,
   }

   struct Runs {
      populated: usize,
      calls: Cell<usize>,
      range: Cell<Option<(usize, usize)>>,
   }

   unsafe extern "C" fn count(runs: *const u8, start: usize, end: usize) -> usize {
      // SAFETY: the test installs the offset of the naturally aligned Runs field.
      #[expect(clippy::cast_ptr_alignment, reason = "points to the typed Runs field")]
      let runs = unsafe { &*runs.cast::<Runs>() };
      runs.calls.set(runs.calls.get() + 1);
      runs.range.set(Some((start, end)));
      runs.populated
   }

   #[test]
   fn detour_clamps_and_counts_each_valid_range_once() {
      let mut list = List {
         prefix: 0,
         len: 0usize.to_ne_bytes(),
         runs: Runs {
            populated: 0,
            calls: Cell::new(0),
            range: Cell::new(None),
         },
      };
      let call = |list: &List, start, end| {
         // SAFETY: List owns both fields and the callback is valid for this test process.
         unsafe { incomplete_range_detour(std::ptr::from_ref(list).cast(), start, end) }
      };
      assert_eq!(call(&list, 0, 0), 0);
      CHECK
         .set(IncompleteRangeCheck {
            func: 0,
            total_len_offset: offset_of!(List, len),
            runs_offset: offset_of!(List, runs),
            count_populated: count as *const () as usize,
         })
         .expect("first install");
      // SAFETY: the detour handles null before reading fields.
      assert_eq!(
         unsafe { incomplete_range_detour(std::ptr::null(), 0, 99) },
         0
      );

      for (total, start, end, populated, clamped, result) in [
         (0usize, 0, 99, 0, None, 0),
         (100, 50, 40, 0, None, 0),
         (100, 100, 199, 0, None, 0),
         (1, 0, 99, 0, Some(0), 1),
         (1, 0, 99, 1, Some(0), 0),
         (500, 0, 99, 95, Some(99), 1),
         (500, 0, 99, 96, Some(99), 0),
         (104, 100, usize::MAX, 1, Some(103), 1),
         (104, 100, 199, 2, Some(103), 0),
         (103, 100, 199, 1, Some(102), 1),
         (103, 100, 199, 2, Some(102), 0),
         (100, 0, 99, usize::MAX, Some(99), 0),
         (
            usize::MAX,
            0,
            usize::MAX,
            usize::MAX - 5,
            Some(usize::MAX - 1),
            1,
         ),
         (
            usize::MAX,
            0,
            usize::MAX,
            usize::MAX - 4,
            Some(usize::MAX - 1),
            0,
         ),
      ] {
         list.len = total.to_ne_bytes();
         list.runs.populated = populated;
         assert_eq!(
            call(&list, start, end),
            result,
            "total={total} range={start}..={end} populated={populated}"
         );
         assert_eq!(list.runs.calls.take(), usize::from(clamped.is_some()));
         assert_eq!(list.runs.range.take(), clamped.map(|last| (start, last)));
      }
   }
   #[test]
   fn word_batch_preserves_neighbors_and_rejects_an_unmapped_tail() {
      use phoenix_hook::image::Segment;
      use phoenix_sigs::desktop::CodePatch;
      let mut img = Image {
         path: String::new(),
         build_id: None,
         segments: vec![Segment {
            addr: 0x1000,
            bytes: vec![0xCC; 56].into(),
            executable: true,
            writable: false,
         }],
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata: None,
         pointer_width: 8,
      };
      let sites = MemberListResync {
         throttle_cap: CodePatch {
            addr: 0x1002,
            len: 2,
         },
         delay_cap: CodePatch {
            addr: 0x1005,
            len: 2,
         },
         clear_anchored: CodePatch {
            addr: 0x100F,
            len: 4,
         },
         anchored_check: CodePatch {
            addr: 0x1028,
            len: 6,
         },
         incomplete_check: IncompleteRangeCheck {
            func: 0x1017,
            count_populated: 0x1000,
            total_len_offset: 8,
            runs_offset: 0,
         },
      };
      let target = 0x1122_3344_5566_7788;
      let words = patch_words(&img, sites, target).unwrap();

      let mut bad = sites;
      bad.incomplete_check.func = 0x1030;
      assert!(patch_words(&img, bad, target).is_none());

      let mut bad = sites;
      bad.delay_cap.addr = 0x1003;
      assert!(patch_words(&img, bad, target).is_none());

      let mut bad = sites;
      bad.incomplete_check.func = 0x1012;
      assert!(patch_words(&img, bad, target).is_none());

      let mut bad = sites;
      bad.throttle_cap.len = 0;
      assert!(patch_words(&img, bad, target).is_none());

      let mut bad = sites;
      bad.throttle_cap.len = 16;
      assert!(patch_words(&img, bad, target).is_none());

      let mut bad = sites;
      bad.throttle_cap.addr = usize::MAX;
      assert!(patch_words(&img, bad, target).is_none());

      let mut expected = [0xCC; 56];
      for range in [2..4, 5..7, 15..19, 40..46] {
         expected[range].fill(0x90);
      }
      expected[23..37].copy_from_slice(&[
         0xFF, 0x25, 0, 0, 0, 0, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
      ]);
      for (addr, word) in words {
         let i = addr - 0x1000;
         img.segments[0].bytes.to_mut()[i..i + 8].copy_from_slice(&word.to_le_bytes());
      }
      assert_eq!(img.segments[0].bytes.as_ref(), expected);
   }

   mod fixture {
      include!("../../sigs/src/desktop/member_list_fixture.rs");
   }

   fn fixture_image(base: usize) -> (Image<'static>, MemberListResync) {
      use phoenix_hook::image::Segment;
      let mut code = vec![0xCCu8; 0x200];
      let mut data = vec![0u8; 0x100];
      let functions = [
         (0x20usize, fixture::THROTTLE),
         (0x50, fixture::DELAY),
         (0x80, fixture::CLEAR),
         (0xA0, fixture::WIN_CHECK),
         (0xE0, &[0xC3][..]),
         (0x100, fixture::ANCHORED_CHECK),
      ];
      for (i, (offset, body)) in functions.iter().copied().enumerate() {
         code[offset..offset + body.len()].copy_from_slice(body);
         let row = i * 12;
         let rva = u32::try_from(0x1000 + offset).unwrap();
         data[row..row + 4].copy_from_slice(&rva.to_le_bytes());
         data[row + 4..row + 8]
            .copy_from_slice(&(rva + u32::try_from(body.len()).unwrap()).to_le_bytes());
      }
      let img = Image {
         path: String::new(),
         build_id: None,
         segments: vec![
            Segment {
               addr: base + 0x1000,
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
         pdata: Some((base, base + 0x2000, functions.len() * 12)),
         pointer_width: 8,
      };
      let sites = MemberListResync {
         throttle_cap: phoenix_sigs::desktop::CodePatch {
            addr: base + 0x1023,
            len: 2,
         },
         delay_cap: phoenix_sigs::desktop::CodePatch {
            addr: base + 0x1053,
            len: 2,
         },
         clear_anchored: phoenix_sigs::desktop::CodePatch {
            addr: base + 0x1084,
            len: 4,
         },
         anchored_check: phoenix_sigs::desktop::CodePatch {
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
      (img, sites)
   }

   #[test]
   fn install_state_guards_retry_helper_change_and_double_install() {
      let base = 0x1000_0000;
      let (mut img, sites) = fixture_image(base);
      let installed = Mutex::new(false);
      let check = OnceLock::new();
      let target = 0x1122_3344_5566_7788;

      // Missing sites leaves state untouched.
      let mut calls = 0usize;
      install_with(&img, None, &installed, &check, target, |_| {
         calls += 1;
         Ok::<(), &str>(())
      });
      assert_eq!(calls, 0);
      assert!(check.get().is_none());
      assert!(!*installed.lock().unwrap());

      // Failed first swap publishes CHECK before swapping and allows identical retry.
      install_with(&img, Some(sites), &installed, &check, target, |words| {
         calls += 1;
         assert_eq!(check.get(), Some(&sites.incomplete_check));
         assert!(!words.is_empty());
         Err("protect failed")
      });
      assert_eq!(calls, 1);
      assert_eq!(check.get(), Some(&sites.incomplete_check));
      assert!(!*installed.lock().unwrap());

      // A different helper image is refused once CHECK is locked.
      let (other_img, other_sites) = fixture_image(0x2000_0000);
      install_with(
         &other_img,
         Some(other_sites),
         &installed,
         &check,
         target,
         |_| {
            calls += 1;
            Ok::<(), &str>(())
         },
      );
      assert_eq!(calls, 1);
      assert!(!*installed.lock().unwrap());

      // Retrying the same image applies the batch once and ignores later calls.
      let mut applied = Vec::new();
      install_with(&img, Some(sites), &installed, &check, target, |words| {
         calls += 1;
         applied.extend_from_slice(words);
         Ok::<(), &str>(())
      });
      assert_eq!(calls, 2);
      assert!(*installed.lock().unwrap());
      for (addr, word) in applied {
         let i = addr - (base + 0x1000);
         img.segments[0].bytes.to_mut()[i..i + 8].copy_from_slice(&word.to_le_bytes());
      }
      assert!(!sites.matches(&img));

      let (pristine, pristine_sites) = fixture_image(base);
      assert_eq!(pristine_sites, sites);
      assert!(sites.matches(&pristine));
      install_with(&pristine, Some(sites), &installed, &check, target, |_| {
         calls += 1;
         Ok::<(), &str>(())
      });
      assert_eq!(calls, 2);
   }
}
