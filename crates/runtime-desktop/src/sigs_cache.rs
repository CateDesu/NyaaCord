//! Disk RVA cache for Desktop Phoenix locators, keyed by binary `BuildId`,
//! target ABI, architecture, and schema version, and verified against live
//! memory byte fingerprints before acceptance.

use std::{
   collections::HashMap,
   env, fs,
   io::{self, Write as _},
   path::{Path, PathBuf},
   sync::atomic::{AtomicU64, Ordering},
};

use phoenix_hook::{image::Image, x86::Abi};
use phoenix_sigs::{
   StaffField,
   desktop::{
      ButtonLayout, CodePatch, Composer, ComposerSvg, ComposerTooltip, DesktopSigs, Dismiss,
      DivLayout, EmojiCheck, FieldLayout, Gpui, GpuiLayout, IncompleteRangeCheck,
      LinuxPrimaryDisplay, MemberListResync, MenuLayout, MessageBody, MessageContextMenu,
      MessageJson, MessageRow, Modal, ModalLayout, PipeWireBuffer, Prologues, Section,
      SettingsLabel, SniTitle, StyleOffsets, TRAY_HEADER_PROLOGUES, TRAY_TOOLTIP_PROLOGUES,
      TextFields, TrayAppName, TrayHeader, TrayTooltip, VaScalerSkip, WaylandFrame, WindowTitle,
      window_title_prologues,
   },
   http::{BodyTags, DesktopHttpTransport, RequestLayout, ResponseLayout},
   registry::{GatewayEntry, GatewayRegistry},
};

const CACHE_MAGIC: [u8; 8] = *b"NYCASIG\0";
/// Bump whenever any cached locator layout or wire field changes.
pub const SIGS_CACHE_SCHEMA_VERSION: u32 = 2;
const TARGET_ARCH_X86_64: u8 = 1;
const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_VEC_ITEMS: usize = 16_384;
const MAX_STRING_BYTES: usize = 1024;
const FINGERPRINT_MAX: usize = 16;
const HEADER_LEN: usize = 8 + 4 + 1 + 1 + 1 + 1 + 32 + 4 + 8;

/// Default `<home>/sigs-cache.bin` path matching the loader's home directory.
#[must_use]
pub fn default_cache_path() -> PathBuf {
   cache_path(&default_home())
}

/// Cache file path inside `home`.
#[must_use]
pub fn cache_path(home: &Path) -> PathBuf {
   home.join("sigs-cache.bin")
}

fn default_home() -> PathBuf {
   if let Some(home) = env::var_os("PHOENIX_HOME").filter(|value| !value.is_empty()) {
      return PathBuf::from(home);
   }
   #[cfg(target_os = "linux")]
   {
      let data = env::var_os("LIBDISCORD_DATA_DIR")
         .filter(|value| !value.is_empty())
         .map_or_else(
            || {
               env::var_os("XDG_DATA_HOME")
                  .filter(|dir| !dir.is_empty())
                  .map(PathBuf::from)
                  .or_else(|| {
                     env::var_os("HOME")
                        .filter(|home| !home.is_empty())
                        .map(|home| PathBuf::from(home).join(".local/share"))
                  })
                  .unwrap_or_else(env::temp_dir)
                  .join("discord-phoenix")
            },
            PathBuf::from,
         );
      data.join("sunbird")
   }
   #[cfg(windows)]
   {
      let base = env::var_os("LOCALAPPDATA")
         .filter(|value| !value.is_empty())
         .map_or_else(env::temp_dir, PathBuf::from);
      base.join("DiscordPhoenix").join("sunbird")
   }
}

const fn abi_tag(abi: Abi) -> u8 {
   match abi {
      Abi::SysV => 1,
      Abi::Win64 => 2,
   }
}

fn fnv1a64(parts: &[&[u8]]) -> u64 {
   const OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
   const PRIME: u64 = 0x0000_0100_0000_01B3;
   let mut hash = OFFSET;
   for part in parts {
      for &byte in *part {
         hash ^= u64::from(byte);
         hash = hash.wrapping_mul(PRIME);
      }
   }
   hash
}

#[derive(Clone, Copy)]
struct Fingerprint {
   rva: u64,
   len: u8,
   bytes: [u8; FINGERPRINT_MAX],
}

struct Writer {
   buf: Vec<u8>,
}

impl Writer {
   fn new() -> Self {
      Self {
         buf: Vec::with_capacity(8192),
      }
   }

   fn put_u8(&mut self, value: u8) {
      self.buf.push(value);
   }

   fn put_bool(&mut self, value: bool) {
      self.put_u8(u8::from(value));
   }

   fn put_u32(&mut self, value: u32) {
      self.buf.extend_from_slice(&value.to_le_bytes());
   }

   fn put_u64(&mut self, value: u64) {
      self.buf.extend_from_slice(&value.to_le_bytes());
   }

   fn put_usize(&mut self, value: usize) -> Option<()> {
      self.put_u64(u64::try_from(value).ok()?);
      Some(())
   }

   fn put_rva(&mut self, addr: usize, base: usize) -> Option<()> {
      let rva = addr.checked_sub(base)?;
      self.put_usize(rva)
   }

   fn put_str(&mut self, text: &str) -> Option<()> {
      let bytes = text.as_bytes();
      if bytes.len() > MAX_STRING_BYTES {
         return None;
      }
      self.put_u32(u32::try_from(bytes.len()).ok()?);
      self.buf.extend_from_slice(bytes);
      Some(())
   }

   fn put_opt<T>(
      &mut self,
      value: Option<T>,
      encode: impl FnOnce(&mut Self, T) -> Option<()>,
   ) -> Option<()> {
      if let Some(item) = value {
         self.put_u8(1);
         encode(self, item)
      } else {
         self.put_u8(0);
         Some(())
      }
   }

   fn put_rva_vec(&mut self, addrs: &[usize], base: usize) -> Option<()> {
      if addrs.len() > MAX_VEC_ITEMS {
         return None;
      }
      self.put_u32(u32::try_from(addrs.len()).ok()?);
      for &addr in addrs {
         self.put_rva(addr, base)?;
      }
      Some(())
   }
}

struct Reader<'a> {
   bytes: &'a [u8],
}

impl<'a> Reader<'a> {
   const fn new(bytes: &'a [u8]) -> Self {
      Self { bytes }
   }

   const fn is_empty(&self) -> bool {
      self.bytes.is_empty()
   }

   fn take(&mut self, count: usize) -> Option<&'a [u8]> {
      let (head, tail) = self.bytes.split_at_checked(count)?;
      self.bytes = tail;
      Some(head)
   }

   fn get_u8(&mut self) -> Option<u8> {
      Some(self.take(1)?[0])
   }

   fn get_bool(&mut self) -> Option<bool> {
      match self.get_u8()? {
         0 => Some(false),
         1 => Some(true),
         _ => None,
      }
   }

   fn get_u32(&mut self) -> Option<u32> {
      Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
   }

   fn get_u64(&mut self) -> Option<u64> {
      Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
   }

   fn get_usize(&mut self) -> Option<usize> {
      usize::try_from(self.get_u64()?).ok()
   }

   fn get_rva(&mut self, base: usize) -> Option<usize> {
      base.checked_add(self.get_usize()?)
   }

   fn get_str(&mut self) -> Option<String> {
      let len = usize::try_from(self.get_u32()?).ok()?;
      if len > MAX_STRING_BYTES {
         return None;
      }
      String::from_utf8(self.take(len)?.to_vec()).ok()
   }

   #[expect(
      clippy::option_option,
      reason = "outer Option signals decode error, inner represents an optional wire field"
   )]
   fn get_opt<T>(&mut self, decode: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
      match self.get_u8()? {
         0 => Some(None),
         1 => Some(Some(decode(self)?)),
         _ => None,
      }
   }

   fn get_rva_vec(&mut self, base: usize) -> Option<Vec<usize>> {
      let len = usize::try_from(self.get_u32()?).ok()?;
      if len > MAX_VEC_ITEMS {
         return None;
      }
      let mut out = Vec::with_capacity(len);
      for _ in 0..len {
         out.push(self.get_rva(base)?);
      }
      Some(out)
   }
}

fn push_fingerprint(
   image: &Image<'_>,
   base: usize,
   seen: &mut HashMap<usize, usize>,
   out: &mut Vec<Fingerprint>,
   addr: usize,
   want_len: usize,
) -> bool {
   let Some(rva) = addr.checked_sub(base) else {
      return false;
   };
   let Some(avail) = image
      .segments
      .iter()
      .find(|segment| segment.contains(addr))
      .map(|segment| segment.addr + segment.bytes.len() - addr)
   else {
      return false;
   };
   if avail == 0 {
      return false;
   }
   let len = want_len.min(avail).clamp(1, FINGERPRINT_MAX);
   let Some(slice) = image.read(addr, len) else {
      return false;
   };
   let Ok(rva_u64) = u64::try_from(rva) else {
      return false;
   };
   let Ok(len_u8) = u8::try_from(slice.len()) else {
      return false;
   };
   let mut bytes = [0u8; FINGERPRINT_MAX];
   bytes[..slice.len()].copy_from_slice(slice);
   let fp = Fingerprint {
      rva: rva_u64,
      len: len_u8,
      bytes,
   };
   if let Some(&index) = seen.get(&rva) {
      if out[index].len < fp.len {
         out[index] = fp;
      }
   } else {
      seen.insert(rva, out.len());
      out.push(fp);
   }
   true
}

#[expect(
   clippy::too_many_lines,
   reason = "one fingerprint entry per cached group"
)]
fn collect_fingerprints(
   image: &Image<'_>,
   base: usize,
   sigs: &DesktopSigs,
) -> Option<Vec<Fingerprint>> {
   let mut seen = HashMap::new();
   let mut fps = Vec::with_capacity(96);
   let mut ok = true;
   let mut add = |addr: usize, len: usize| {
      if !push_fingerprint(image, base, &mut seen, &mut fps, addr, len) {
         ok = false;
      }
   };

   if let Some(ml) = sigs.member_list_resync {
      if !ml.matches(image) {
         return None;
      }
      for (addr, len) in member_fingerprints(image, ml)? {
         image.read(addr, len)?;
         add(addr, len);
      }
   }
   if let Some(a) = sigs.access_gate {
      add(a, 16);
   }
   if let Some(a) = sigs.access_evaluator {
      add(a, 16);
   }
   if let Some(a) = sigs.windows_restart_script {
      add(a, 16);
   }
   if let Some(pw) = sigs.pipewire_buffer {
      add(pw.shrink, 16);
      add(pw.target, 8);
   }
   if let Some(label) = sigs.settings_label {
      add(label.name, 7);
      add(label.id, 7);
   }
   if let Some(a) = sigs.settings_visibility {
      add(a, 4);
   }
   if let Some(sec) = sigs.settings_section {
      add(sec.func, 16);
   }
   if let Some(g) = sigs.gpui {
      add(g.div_new, 16);
      add(g.div_flex, 16);
      add(g.div_flex_col, 16);
      add(g.div_style_mut, 16);
      add(g.div_child_div, 16);
      add(g.div_child_button, 16);
      add(g.div_into_any, 16);
      if let Some(a) = g.div_push_any {
         add(a, 16);
      }
      if let Some(a) = g.str_into_any {
         add(a, 16);
      }
      add(g.text_block, 16);
      add(g.switch_new, 16);
      add(g.switch_into_div, 16);
      add(g.button_new, 16);
      add(g.action_row, 16);
      add(g.alloc_or_oom, 16);
      add(g.switch_label, 16);
      add(g.switch_desc, 16);
      add(g.switch_on_change, 16);
      add(g.button_on_click, 16);
   }
   if let Some(m) = sigs.modal {
      add(m.overlay_render, 16);
      add(m.vec_push_any, 16);
      add(m.modal_new, 16);
      add(m.modal_into_any, 16);
      add(m.modal_child_div, 16);
      add(m.modal_footer_button, 16);
      add(m.div_id, 16);
      add(m.dismiss.listener_push, 16);
      add(m.dismiss.hitbox_is_hovered, 16);
   }
   if let Some(tf) = sigs.text_fields {
      add(tf.cx_new_single, 16);
      add(tf.cx_new_multiline, 16);
      add(tf.entity_map_get, 16);
      add(tf.entity_downgrade, 16);
      add(tf.weak_drop, 16);
      add(tf.text_get, 16);
      add(tf.set_value, 16);
      add(tf.update_entity_dyn, 16);
      add(tf.arc_drop_slow, 16);
      add(tf.text_input_new, 16);
      add(tf.text_input_into_any, 16);
      add(tf.text_area_new, 16);
      add(tf.text_area_into_any, 16);
   }
   if let Some(a) = sigs.settings_layer {
      add(a, 16);
   }
   if let Some(a) = sigs.composer_gift {
      add(a, 8);
   }
   if let Some(c) = sigs.composer {
      add(c.render, 16);
      add(c.div_id, 16);
      add(c.dismiss.listener_push, 16);
      add(c.dismiss.hitbox_is_hovered, 16);
      if let Some(svg) = c.svg {
         add(svg.svg_new, 16);
         add(svg.svg_path, 16);
         add(svg.svg_size, 16);
         add(svg.svg_text_color, 16);
         add(svg.svg_into_any, 16);
         add(svg.icon_from_name, 16);
      }
      if let Some(tip) = c.tooltip {
         add(tip.tooltip_with_position, 16);
         add(tip.stateful_into_any, 16);
      }
   }
   if let Some(r) = sigs.message_row {
      add(r.func, 16);
   }
   if let Some(b) = sigs.message_body {
      add(b.func, 16);
   }
   if let Some(a) = sigs.optimistic_delete {
      add(a, 16);
   }
   if let Some(menu) = sigs.message_context_menu {
      add(menu.build_fn, 16);
      add(menu.props_new, 16);
      add(menu.with_id, 16);
      add(menu.with_icon, 16);
      add(menu.with_color, 16);
      add(menu.vec_push, 16);
   }
   if let Some(json) = sigs.message_json {
      add(json.to_value, 16);
      add(json.drop_value, 16);
   }
   if let Some(a) = sigs.media_fetch {
      add(a, 16);
   }
   if let Some(e) = sigs.emoji_check {
      add(e.func, 16);
   }
   if let Some(a) = sigs.typing_start {
      add(a, 16);
   }
   if let Some(va) = sigs.va_scaler_lookup {
      add(va.at, 8);
   }
   if let Some(lpd) = sigs.linux_primary_display {
      add(lpd.primary_display, 16);
      add(lpd.displays, 16);
   }
   if let Some(wf) = sigs.wayland_frame {
      add(wf.frame, 16);
      add(wf.ping, 16);
   }
   if let Some(wt) = sigs.window_title {
      add(wt.options, 16);
      add(wt.setter, 16);
   }
   if let Some(app) = sigs.tray_app_name {
      add(app.string, app.len.clamp(1, FINGERPRINT_MAX));
      add(app.menu_fn, 16);
   }
   if let Some(sni) = sigs.sni_title {
      add(sni.func, 16);
      add(sni.clone_fn, 16);
   }
   if let Some(tip) = sigs.tray_tooltip {
      add(tip.setter, 16);
      if let Some(a) = tip.string_from {
         add(a, 16);
      }
   }
   if let Some(hdr) = sigs.tray_header {
      add(hdr.menu_push, 16);
   }
   if let Some(http) = &sigs.http {
      add(http.send_fn, 16);
      add(http.poll_fn, 16);
      if let Some(a) = http.host_alloc {
         add(a, 16);
      }
      if let Some(d) = http.host_dealloc {
         add(d, 16);
      }
   }
   if let Some(reg) = &sigs.gateway {
      if let Some(id) = reg.id("MESSAGE_CREATE") {
         add(reg.entry(id).handler, 16);
      }
      if let Some((_, first)) = reg.iter().next() {
         add(first.handler, 16);
      }
   }
   (ok && !fps.is_empty()).then_some(fps)
}

fn member_fingerprints(image: &Image<'_>, ml: MemberListResync) -> Option<[(usize, usize); 6]> {
   let [throttle, delay, clear, guard] = ml.patches().map(|p| (p.addr, usize::from(p.len)));
   if [throttle, delay, clear, guard]
      .iter()
      .any(|&(_, len)| len == 0 || len > 15)
   {
      return None;
   }
   let count_addr = ml.incomplete_check.count_populated;
   let count_avail = image
      .segments
      .iter()
      .find(|segment| segment.executable && segment.contains(count_addr))
      .map(|segment| segment.bytes.len() - (count_addr - segment.addr))?;
   Some([
      throttle,
      delay,
      clear,
      guard,
      (
         ml.incomplete_check.func,
         phoenix_sigs::desktop::MEMBER_LIST_JUMP_LEN,
      ),
      (count_addr, count_avail.min(FINGERPRINT_MAX)),
   ])
}

fn encode_member_list_resync(w: &mut Writer, ml: MemberListResync, base: usize) -> Option<()> {
   for patch in ml.patches() {
      w.put_rva(patch.addr, base)?;
      w.put_u8(patch.len);
   }
   let check = ml.incomplete_check;
   w.put_rva(check.func, base)?;
   w.put_usize(check.total_len_offset)?;
   w.put_usize(check.runs_offset)?;
   w.put_rva(check.count_populated, base)
}

fn decode_member_list_resync(r: &mut Reader<'_>, base: usize) -> Option<MemberListResync> {
   let mut patch = || {
      Some(CodePatch {
         addr: r.get_rva(base)?,
         len: r.get_u8()?,
      })
   };
   Some(MemberListResync {
      throttle_cap: patch()?,
      delay_cap: patch()?,
      clear_anchored: patch()?,
      anchored_check: patch()?,
      incomplete_check: IncompleteRangeCheck {
         func: r.get_rva(base)?,
         total_len_offset: r.get_usize()?,
         runs_offset: r.get_usize()?,
         count_populated: r.get_rva(base)?,
      },
   })
}

fn encode_dismiss(w: &mut Writer, d: Dismiss, base: usize) -> Option<()> {
   w.put_usize(d.mouse_down_listeners)?;
   w.put_rva(d.listener_push, base)?;
   w.put_rva(d.hitbox_is_hovered, base)?;
   w.put_usize(d.propagate_event)
}

fn decode_dismiss(r: &mut Reader<'_>, base: usize) -> Option<Dismiss> {
   Some(Dismiss {
      mouse_down_listeners: r.get_usize()?,
      listener_push: r.get_rva(base)?,
      hitbox_is_hovered: r.get_rva(base)?,
      propagate_event: r.get_usize()?,
   })
}

fn encode_usize_arr<const N: usize>(w: &mut Writer, values: [usize; N]) -> Option<()> {
   for value in values {
      w.put_usize(value)?;
   }
   Some(())
}

fn decode_usize_arr<const N: usize>(r: &mut Reader<'_>) -> Option<[usize; N]> {
   let mut out = [0usize; N];
   for slot in &mut out {
      *slot = r.get_usize()?;
   }
   Some(out)
}

fn encode_gpui(w: &mut Writer, g: Gpui, base: usize) -> Option<()> {
   w.put_rva(g.caller_loc, base)?;
   w.put_rva(g.div_new, base)?;
   w.put_rva(g.div_flex, base)?;
   w.put_rva(g.div_flex_col, base)?;
   w.put_rva(g.div_style_mut, base)?;
   w.put_rva(g.div_child_div, base)?;
   w.put_rva(g.div_child_button, base)?;
   w.put_rva(g.div_into_any, base)?;
   w.put_opt(g.div_push_any, |w, a| w.put_rva(a, base))?;
   w.put_opt(g.str_into_any, |w, a| w.put_rva(a, base))?;
   w.put_rva(g.text_block, base)?;
   w.put_rva(g.switch_new, base)?;
   w.put_rva(g.switch_into_div, base)?;
   w.put_rva(g.button_new, base)?;
   w.put_rva(g.action_row, base)?;
   w.put_rva(g.alloc_or_oom, base)?;
   w.put_rva(g.switch_label, base)?;
   w.put_rva(g.switch_desc, base)?;
   w.put_rva(g.switch_on_change, base)?;
   w.put_rva(g.button_on_click, base)
}

fn decode_gpui(r: &mut Reader<'_>, base: usize) -> Option<Gpui> {
   Some(Gpui {
      caller_loc: r.get_rva(base)?,
      div_new: r.get_rva(base)?,
      div_flex: r.get_rva(base)?,
      div_flex_col: r.get_rva(base)?,
      div_style_mut: r.get_rva(base)?,
      div_child_div: r.get_rva(base)?,
      div_child_button: r.get_rva(base)?,
      div_into_any: r.get_rva(base)?,
      div_push_any: r.get_opt(|r| r.get_rva(base))?,
      str_into_any: r.get_opt(|r| r.get_rva(base))?,
      text_block: r.get_rva(base)?,
      switch_new: r.get_rva(base)?,
      switch_into_div: r.get_rva(base)?,
      button_new: r.get_rva(base)?,
      action_row: r.get_rva(base)?,
      alloc_or_oom: r.get_rva(base)?,
      switch_label: r.get_rva(base)?,
      switch_desc: r.get_rva(base)?,
      switch_on_change: r.get_rva(base)?,
      button_on_click: r.get_rva(base)?,
   })
}

fn encode_gpui_layout(w: &mut Writer, l: &GpuiLayout) -> Option<()> {
   let s = l.style;
   w.put_usize(s.bytes)?;
   w.put_usize(s.font_size)?;
   w.put_usize(s.line_height)?;
   w.put_usize(s.font_family)?;
   w.put_usize(s.text_color)?;
   w.put_usize(s.white_space)?;
   w.put_usize(s.flex_shrink)?;
   w.put_usize(s.background)?;
   w.put_usize(s.border_color)?;
   w.put_usize(s.overflow_x)?;
   w.put_usize(s.position)?;
   w.put_usize(s.flex_wrap)?;
   w.put_usize(s.display)?;
   w.put_usize(s.align_items)?;
   w.put_usize(s.justify_content)?;
   encode_usize_arr(w, s.border_widths)?;
   encode_usize_arr(w, s.corner_radii)?;
   encode_usize_arr(w, s.padding)?;
   encode_usize_arr(w, s.inset)?;
   encode_usize_arr(w, s.gap)?;
   encode_usize_arr(w, s.size)?;
   encode_usize_arr(w, s.min_size)?;

   w.put_usize(l.div.size)?;
   w.put_usize(l.div.children)?;
   w.put_usize(l.div.interactivity)?;
   w.put_usize(l.div.interactivity_size)?;

   w.put_usize(l.switch.size)?;
   w.put_usize(l.switch.label)?;
   w.put_usize(l.switch.description)?;
   w.put_usize(l.switch.on_change)?;

   w.put_usize(l.button.size)?;
   w.put_usize(l.button.on_click)?;
   w.put_usize(l.button.variant)?;
   w.put_usize(l.button.scale)
}

fn decode_gpui_layout(r: &mut Reader<'_>) -> Option<GpuiLayout> {
   let style = StyleOffsets {
      bytes: r.get_usize()?,
      font_size: r.get_usize()?,
      line_height: r.get_usize()?,
      font_family: r.get_usize()?,
      text_color: r.get_usize()?,
      white_space: r.get_usize()?,
      flex_shrink: r.get_usize()?,
      background: r.get_usize()?,
      border_color: r.get_usize()?,
      overflow_x: r.get_usize()?,
      position: r.get_usize()?,
      flex_wrap: r.get_usize()?,
      display: r.get_usize()?,
      align_items: r.get_usize()?,
      justify_content: r.get_usize()?,
      border_widths: decode_usize_arr(r)?,
      corner_radii: decode_usize_arr(r)?,
      padding: decode_usize_arr(r)?,
      inset: decode_usize_arr(r)?,
      gap: decode_usize_arr(r)?,
      size: decode_usize_arr(r)?,
      min_size: decode_usize_arr(r)?,
   };
   let div = DivLayout {
      size: r.get_usize()?,
      children: r.get_usize()?,
      interactivity: r.get_usize()?,
      interactivity_size: r.get_usize()?,
   };
   let switch = phoenix_sigs::desktop::SwitchLayout {
      size: r.get_usize()?,
      label: r.get_usize()?,
      description: r.get_usize()?,
      on_change: r.get_usize()?,
   };
   let button = ButtonLayout {
      size: r.get_usize()?,
      on_click: r.get_usize()?,
      variant: r.get_usize()?,
      scale: r.get_usize()?,
   };
   Some(GpuiLayout {
      style,
      div,
      switch,
      button,
   })
}

fn encode_modal(w: &mut Writer, m: Modal, base: usize) -> Option<()> {
   w.put_rva(m.overlay_render, base)?;
   w.put_rva(m.vec_push_any, base)?;
   w.put_rva(m.modal_new, base)?;
   w.put_rva(m.modal_into_any, base)?;
   w.put_rva(m.modal_child_div, base)?;
   w.put_rva(m.modal_footer_button, base)?;
   w.put_rva(m.div_id, base)?;
   w.put_usize(m.window_validation_offset)?;
   encode_dismiss(w, m.dismiss, base)?;
   w.put_usize(m.layout.size)?;
   w.put_usize(m.layout.children)?;
   w.put_usize(m.layout.footer)?;
   w.put_usize(m.layout.subtitle)?;
   w.put_usize(m.layout.on_close)?;
   w.put_usize(m.layout.scale)
}

fn decode_modal(r: &mut Reader<'_>, base: usize) -> Option<Modal> {
   Some(Modal {
      overlay_render: r.get_rva(base)?,
      vec_push_any: r.get_rva(base)?,
      modal_new: r.get_rva(base)?,
      modal_into_any: r.get_rva(base)?,
      modal_child_div: r.get_rva(base)?,
      modal_footer_button: r.get_rva(base)?,
      div_id: r.get_rva(base)?,
      window_validation_offset: r.get_usize()?,
      dismiss: decode_dismiss(r, base)?,
      layout: ModalLayout {
         size: r.get_usize()?,
         children: r.get_usize()?,
         footer: r.get_usize()?,
         subtitle: r.get_usize()?,
         on_close: r.get_usize()?,
         scale: r.get_usize()?,
      },
   })
}

fn encode_text_fields(w: &mut Writer, tf: TextFields, base: usize) -> Option<()> {
   w.put_rva(tf.cx_new_single, base)?;
   w.put_rva(tf.cx_new_multiline, base)?;
   w.put_rva(tf.entity_map_get, base)?;
   w.put_rva(tf.entity_downgrade, base)?;
   w.put_rva(tf.weak_drop, base)?;
   w.put_rva(tf.text_get, base)?;
   w.put_rva(tf.set_value, base)?;
   w.put_rva(tf.update_entity_dyn, base)?;
   w.put_rva(tf.arc_drop_slow, base)?;
   w.put_rva(tf.text_input_new, base)?;
   w.put_rva(tf.text_input_into_any, base)?;
   w.put_rva(tf.text_area_new, base)?;
   w.put_rva(tf.text_area_into_any, base)?;
   w.put_usize(tf.layout.text_input_size)?;
   w.put_usize(tf.layout.text_input_entity)?;
   w.put_usize(tf.layout.text_area_size)?;
   w.put_usize(tf.layout.text_area_entity)?;
   w.put_opt(tf.layout.text_area_rows, Writer::put_usize)?;
   encode_usize_arr(w, tf.layout.placeholders)?;
   w.put_usize(tf.layout.pending_value)?;
   w.put_usize(tf.layout.app_entities)?;
   w.put_usize(tf.layout.weak_ptr)
}

fn decode_text_fields(r: &mut Reader<'_>, base: usize) -> Option<TextFields> {
   Some(TextFields {
      cx_new_single: r.get_rva(base)?,
      cx_new_multiline: r.get_rva(base)?,
      entity_map_get: r.get_rva(base)?,
      entity_downgrade: r.get_rva(base)?,
      weak_drop: r.get_rva(base)?,
      text_get: r.get_rva(base)?,
      set_value: r.get_rva(base)?,
      update_entity_dyn: r.get_rva(base)?,
      arc_drop_slow: r.get_rva(base)?,
      text_input_new: r.get_rva(base)?,
      text_input_into_any: r.get_rva(base)?,
      text_area_new: r.get_rva(base)?,
      text_area_into_any: r.get_rva(base)?,
      layout: FieldLayout {
         text_input_size: r.get_usize()?,
         text_input_entity: r.get_usize()?,
         text_area_size: r.get_usize()?,
         text_area_entity: r.get_usize()?,
         text_area_rows: r.get_opt(Reader::get_usize)?,
         placeholders: decode_usize_arr(r)?,
         pending_value: r.get_usize()?,
         app_entities: r.get_usize()?,
         weak_ptr: r.get_usize()?,
      },
   })
}

fn encode_composer(w: &mut Writer, c: Composer, base: usize) -> Option<()> {
   w.put_rva(c.render, base)?;
   w.put_rva(c.div_id, base)?;
   w.put_usize(c.element_id_offset)?;
   w.put_rva(c.div_vtbl, base)?;
   w.put_usize(c.drawable_div_off)?;
   w.put_rva(c.stateful_div_vtbl, base)?;
   w.put_usize(c.stateful_div_off)?;
   w.put_rva(c.shaker_vtbl, base)?;
   w.put_usize(c.shaker_any_off)?;
   w.put_rva(c.transform_vtbl, base)?;
   w.put_usize(c.transform_any_off)?;
   encode_dismiss(w, c.dismiss, base)?;
   w.put_opt(c.svg, |w, s| {
      w.put_rva(s.caller_loc, base)?;
      w.put_rva(s.svg_new, base)?;
      w.put_rva(s.svg_path, base)?;
      w.put_rva(s.svg_size, base)?;
      w.put_rva(s.svg_text_color, base)?;
      w.put_rva(s.svg_into_any, base)?;
      w.put_rva(s.icon_from_name, base)?;
      w.put_rva(s.icon_table, base)?;
      w.put_usize(s.svg_size_bytes)
   })?;
   w.put_opt(c.tooltip, |w, tip| {
      w.put_rva(tip.tooltip_with_position, base)?;
      w.put_rva(tip.stateful_into_any, base)
   })
}

fn decode_composer(r: &mut Reader<'_>, base: usize) -> Option<Composer> {
   Some(Composer {
      render: r.get_rva(base)?,
      div_id: r.get_rva(base)?,
      element_id_offset: r.get_usize()?,
      div_vtbl: r.get_rva(base)?,
      drawable_div_off: r.get_usize()?,
      stateful_div_vtbl: r.get_rva(base)?,
      stateful_div_off: r.get_usize()?,
      shaker_vtbl: r.get_rva(base)?,
      shaker_any_off: r.get_usize()?,
      transform_vtbl: r.get_rva(base)?,
      transform_any_off: r.get_usize()?,
      dismiss: decode_dismiss(r, base)?,
      svg: r.get_opt(|r| {
         Some(ComposerSvg {
            caller_loc: r.get_rva(base)?,
            svg_new: r.get_rva(base)?,
            svg_path: r.get_rva(base)?,
            svg_size: r.get_rva(base)?,
            svg_text_color: r.get_rva(base)?,
            svg_into_any: r.get_rva(base)?,
            icon_from_name: r.get_rva(base)?,
            icon_table: r.get_rva(base)?,
            svg_size_bytes: r.get_usize()?,
         })
      })?,
      tooltip: r.get_opt(|r| {
         Some(ComposerTooltip {
            tooltip_with_position: r.get_rva(base)?,
            stateful_into_any: r.get_rva(base)?,
         })
      })?,
   })
}

fn encode_http(w: &mut Writer, http: &DesktopHttpTransport, base: usize) -> Option<()> {
   w.put_rva_vec(&http.send_slots, base)?;
   w.put_rva(http.send_fn, base)?;
   w.put_usize(http.send_input)?;
   w.put_opt(http.request.as_ref().ok().copied(), |w, req| {
      w.put_usize(req.headers)?;
      w.put_usize(req.body)?;
      w.put_usize(req.url)?;
      w.put_usize(req.method)?;
      w.put_u64(req.body_tags.empty);
      w.put_u64(req.body_tags.bytes);
      w.put_opt(req.body_tags.chunked, |w, tag| {
         w.put_u64(tag);
         Some(())
      })
   })?;
   w.put_rva_vec(&http.poll_slots, base)?;
   w.put_rva(http.poll_fn, base)?;
   w.put_opt(http.response.as_ref().ok().copied(), |w, resp| match resp {
      ResponseLayout::Buffered => {
         w.put_u8(0);
         Some(())
      },
      ResponseLayout::Streamed { status } => {
         w.put_u8(1);
         w.put_usize(status)
      },
   })?;
   w.put_opt(http.host_alloc, |w, a| w.put_rva(a, base))?;
   w.put_opt(http.host_dealloc, |w, a| w.put_rva(a, base))
}

fn decode_http(r: &mut Reader<'_>, base: usize) -> Option<DesktopHttpTransport> {
   let send_slots = r.get_rva_vec(base)?;
   let send_fn = r.get_rva(base)?;
   let send_input = r.get_usize()?;
   let request = r
      .get_opt(|r| {
         Some(RequestLayout {
            headers: r.get_usize()?,
            body: r.get_usize()?,
            url: r.get_usize()?,
            method: r.get_usize()?,
            body_tags: BodyTags {
               empty: r.get_u64()?,
               bytes: r.get_u64()?,
               chunked: r.get_opt(Reader::get_u64)?,
            },
         })
      })?
      .ok_or_else(|| "cached HTTP request layout unavailable".to_owned());
   let poll_slots = r.get_rva_vec(base)?;
   let poll_fn = r.get_rva(base)?;
   let response = r
      .get_opt(|r| match r.get_u8()? {
         0 => Some(ResponseLayout::Buffered),
         1 => Some(ResponseLayout::Streamed {
            status: r.get_usize()?,
         }),
         _ => None,
      })?
      .ok_or_else(|| "cached HTTP response layout unavailable".to_owned());
   let host_alloc = r.get_opt(|r| r.get_rva(base))?;
   let host_dealloc = r.get_opt(|r| r.get_rva(base))?;
   if send_slots.is_empty() || poll_slots.is_empty() {
      return None;
   }
   Some(DesktopHttpTransport {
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

fn encode_gateway(w: &mut Writer, reg: &GatewayRegistry, base: usize) -> Option<()> {
   let entries: Vec<&GatewayEntry> = reg.iter().map(|(_, entry)| entry).collect();
   if entries.is_empty() || entries.len() > MAX_VEC_ITEMS {
      return None;
   }
   w.put_u32(u32::try_from(entries.len()).ok()?);
   for entry in entries {
      if entry.slots.is_empty() {
         return None;
      }
      w.put_str(&entry.name)?;
      w.put_rva_vec(&entry.slots, base)?;
      w.put_rva(entry.handler, base)?;
   }
   Some(())
}

fn decode_gateway(r: &mut Reader<'_>, base: usize) -> Option<GatewayRegistry> {
   let count = usize::try_from(r.get_u32()?).ok()?;
   if count == 0 || count > MAX_VEC_ITEMS {
      return None;
   }
   let mut entries = Vec::with_capacity(count);
   for _ in 0..count {
      let name = r.get_str()?;
      let slots = r.get_rva_vec(base)?;
      if slots.is_empty() {
         return None;
      }
      let handler = r.get_rva(base)?;
      entries.push(GatewayEntry {
         name,
         slots,
         handler,
      });
   }
   Some(GatewayRegistry::from_entries(entries))
}

#[expect(
   clippy::too_many_lines,
   reason = "encodes every desktop locator record"
)]
fn encode_payload(image: &Image<'_>, sigs: &DesktopSigs) -> Option<Vec<u8>> {
   let base = image.base();
   let abi = Abi::of(image);
   let prologues = Prologues::of(abi);
   let fps = collect_fingerprints(image, base, sigs)?;

   let mut w = Writer::new();
   w.put_u32(u32::try_from(fps.len()).ok()?);
   for fp in fps {
      w.put_u64(fp.rva);
      w.put_u8(fp.len);
      w.buf.extend_from_slice(&fp.bytes[..usize::from(fp.len)]);
   }

   w.put_opt(sigs.gateway.as_ref(), |w, reg| encode_gateway(w, reg, base))?;
   w.put_opt(sigs.http.as_ref(), |w, http| encode_http(w, http, base))?;
   w.put_opt(sigs.access_gate, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.access_evaluator, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.windows_restart_script, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.pipewire_buffer, |w, pw| {
      w.put_rva(pw.shrink, base)?;
      w.put_rva(pw.target, base)
   })?;
   w.put_opt(sigs.member_list_resync, |w, ml| {
      encode_member_list_resync(w, ml, base)
   })?;
   w.put_opt(sigs.staff, |w, st| {
      w.put_usize(st.tag)?;
      w.put_usize(st.value)
   })?;
   w.put_opt(sigs.settings_label, |w, l| {
      w.put_rva(l.name, base)?;
      w.put_rva(l.id, base)
   })?;
   w.put_opt(sigs.settings_visibility, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.settings_section, |w, sec| {
      w.put_rva(sec.func, base)?;
      w.put_usize(sec.page_offset)
   })?;
   w.put_opt(sigs.gpui, |w, g| encode_gpui(w, g, base))?;
   w.put_opt(sigs.gpui_layouts.as_ref(), encode_gpui_layout)?;
   w.put_opt(sigs.modal, |w, m| encode_modal(w, m, base))?;
   w.put_opt(sigs.text_fields, |w, tf| encode_text_fields(w, tf, base))?;
   w.put_opt(sigs.settings_layer, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.composer_gift, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.composer, |w, c| encode_composer(w, c, base))?;
   w.put_opt(sigs.message_row, |w, r| {
      w.put_rva(r.func, base)?;
      w.put_usize(r.msg_id_offset)
   })?;
   w.put_opt(sigs.message_body, |w, b| {
      w.put_rva(b.func, base)?;
      w.put_bool(b.prologue == prologues.frame);
      w.put_usize(b.msg_id_offset)?;
      w.put_usize(b.row_colors_offset)
   })?;
   w.put_opt(sigs.optimistic_delete, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.message_context_menu, |w, m| {
      w.put_rva(m.build_fn, base)?;
      w.put_usize(m.msg_ptr_offset)?;
      w.put_usize(m.msg_id_offset)?;
      w.put_usize(m.channel_id_offset)?;
      w.put_rva(m.props_new, base)?;
      w.put_rva(m.with_id, base)?;
      w.put_rva(m.with_icon, base)?;
      w.put_rva(m.with_color, base)?;
      w.put_rva(m.vec_push, base)?;
      w.put_usize(m.layout.size)?;
      w.put_usize(m.layout.props)?;
      w.put_usize(m.layout.props_size)?;
      w.put_u64(m.layout.action_tag);
      w.put_usize(m.layout.on_click)?;
      w.put_usize(m.layout.on_click_tag)
   })?;
   w.put_opt(sigs.message_json, |w, j| {
      w.put_rva(j.to_value, base)?;
      w.put_rva(j.drop_value, base)
   })?;
   w.put_opt(sigs.media_fetch, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.emoji_check, |w, e| {
      w.put_rva(e.func, base)?;
      w.put_usize(e.intention)
   })?;
   w.put_opt(sigs.typing_start, |w, a| w.put_rva(a, base))?;
   w.put_opt(sigs.va_scaler_lookup, |w, va| {
      w.put_rva(va.at, base)?;
      let kind = match va.patch {
         [0xEB] => 0u8,
         [0x90, 0xE9] => 1u8,
         _ => return None,
      };
      w.put_u8(kind);
      Some(())
   })?;
   w.put_opt(sigs.linux_primary_display, |w, lpd| {
      w.put_rva(lpd.primary_display, base)?;
      w.put_rva(lpd.displays, base)
   })?;
   w.put_opt(sigs.wayland_frame, |w, wf| {
      w.put_rva(wf.frame, base)?;
      w.put_usize(wf.force_render)?;
      w.put_rva(wf.ping, base)
   })?;
   w.put_opt(sigs.window_title, |w, wt| {
      w.put_rva(wt.options, base)?;
      w.put_usize(wt.inline_title)?;
      w.put_rva(wt.setter, base)
   })?;
   w.put_opt(sigs.tray_app_name, |w, app| {
      w.put_rva(app.slot, base)?;
      w.put_rva(app.string, base)?;
      w.put_usize(app.len)?;
      w.put_rva(app.menu_fn, base)
   })?;
   w.put_opt(sigs.sni_title, |w, sni| {
      w.put_rva(sni.func, base)?;
      w.put_rva(sni.got_slot, base)?;
      w.put_rva(sni.clone_fn, base)
   })?;
   w.put_opt(sigs.tray_tooltip, |w, tip| {
      let pro_idx = TRAY_TOOLTIP_PROLOGUES
         .iter()
         .position(|&p| p == tip.prologue)?;
      w.put_rva(tip.setter, base)?;
      w.put_u8(u8::try_from(pro_idx).ok()?);
      w.put_opt(tip.string_from, |w, a| w.put_rva(a, base))
   })?;
   w.put_opt(sigs.tray_header, |w, hdr| {
      let pro_idx = TRAY_HEADER_PROLOGUES
         .iter()
         .position(|&p| p == hdr.prologue)?;
      w.put_rva(hdr.menu_push, base)?;
      w.put_u8(u8::try_from(pro_idx).ok()?);
      Some(())
   })?;
   Some(w.buf)
}

#[expect(
   clippy::too_many_lines,
   reason = "decodes and verifies every desktop locator record"
)]
fn decode_and_verify_payload(image: &Image<'_>, payload: &[u8]) -> Option<DesktopSigs> {
   let base = image.base();
   let abi = Abi::of(image);
   let prologues = Prologues::of(abi);
   let (options_head, setter_head) = window_title_prologues(abi);
   let mut r = Reader::new(payload);

   let fp_count = usize::try_from(r.get_u32()?).ok()?;
   if fp_count == 0 || fp_count > MAX_VEC_ITEMS {
      return None;
   }
   let mut coverage = HashMap::with_capacity(fp_count);
   for _ in 0..fp_count {
      let rva = usize::try_from(r.get_u64()?).ok()?;
      let len = usize::from(r.get_u8()?);
      if len == 0 || len > FINGERPRINT_MAX {
         return None;
      }
      let expected = r.take(len)?;
      let addr = base.checked_add(rva)?;
      if image.read(addr, len) != Some(expected) || coverage.insert(addr, len).is_some() {
         return None;
      }
   }

   let gateway = r.get_opt(|r| decode_gateway(r, base))?;
   let http = r.get_opt(|r| decode_http(r, base))?;
   let access_gate = r.get_opt(|r| r.get_rva(base))?;
   let access_evaluator = r.get_opt(|r| r.get_rva(base))?;
   let windows_restart_script = r.get_opt(|r| r.get_rva(base))?;
   let pipewire_buffer = r.get_opt(|r| {
      Some(PipeWireBuffer {
         shrink: r.get_rva(base)?,
         target: r.get_rva(base)?,
      })
   })?;
   let member_list_resync = r.get_opt(|r| decode_member_list_resync(r, base))?;
   if let Some(ml) = member_list_resync
      && member_fingerprints(image, ml).is_none_or(|fps| {
         fps.iter()
            .any(|(addr, len)| coverage.get(addr).is_none_or(|got| got < len))
      })
   {
      return None;
   }
   let staff = r.get_opt(|r| {
      Some(StaffField {
         tag: r.get_usize()?,
         value: r.get_usize()?,
      })
   })?;
   let settings_label = r.get_opt(|r| {
      Some(SettingsLabel {
         name: r.get_rva(base)?,
         id: r.get_rva(base)?,
      })
   })?;
   let settings_visibility = r.get_opt(|r| r.get_rva(base))?;
   let settings_section = r.get_opt(|r| {
      Some(Section {
         func: r.get_rva(base)?,
         page_offset: r.get_usize()?,
      })
   })?;
   let gpui = r.get_opt(|r| decode_gpui(r, base))?;
   let gpui_layouts = r.get_opt(decode_gpui_layout)?;
   let modal = r.get_opt(|r| decode_modal(r, base))?;
   let text_fields = r.get_opt(|r| decode_text_fields(r, base))?;
   let settings_layer = r.get_opt(|r| r.get_rva(base))?;
   let composer_gift = r.get_opt(|r| r.get_rva(base))?;
   let composer = r.get_opt(|r| decode_composer(r, base))?;
   let message_row = r.get_opt(|r| {
      Some(MessageRow {
         func: r.get_rva(base)?,
         msg_id_offset: r.get_usize()?,
      })
   })?;
   let message_body = r.get_opt(|r| {
      let func = r.get_rva(base)?;
      let is_frame = r.get_bool()?;
      Some(MessageBody {
         func,
         prologue: if is_frame {
            prologues.frame
         } else {
            prologues.row
         },
         msg_id_offset: r.get_usize()?,
         row_colors_offset: r.get_usize()?,
      })
   })?;
   let optimistic_delete = r.get_opt(|r| r.get_rva(base))?;
   let message_context_menu = r.get_opt(|r| {
      Some(MessageContextMenu {
         build_fn: r.get_rva(base)?,
         msg_ptr_offset: r.get_usize()?,
         msg_id_offset: r.get_usize()?,
         channel_id_offset: r.get_usize()?,
         props_new: r.get_rva(base)?,
         with_id: r.get_rva(base)?,
         with_icon: r.get_rva(base)?,
         with_color: r.get_rva(base)?,
         vec_push: r.get_rva(base)?,
         layout: MenuLayout {
            size: r.get_usize()?,
            props: r.get_usize()?,
            props_size: r.get_usize()?,
            action_tag: r.get_u64()?,
            on_click: r.get_usize()?,
            on_click_tag: r.get_usize()?,
         },
      })
   })?;
   let message_json = r.get_opt(|r| {
      Some(MessageJson {
         to_value: r.get_rva(base)?,
         drop_value: r.get_rva(base)?,
      })
   })?;
   let media_fetch = r.get_opt(|r| r.get_rva(base))?;
   let emoji_check = r.get_opt(|r| {
      Some(EmojiCheck {
         func: r.get_rva(base)?,
         intention: r.get_usize()?,
      })
   })?;
   let typing_start = r.get_opt(|r| r.get_rva(base))?;
   let va_scaler_lookup = r.get_opt(|r| {
      let at = r.get_rva(base)?;
      let patch: &'static [u8] = match r.get_u8()? {
         0 => &[0xEB],
         1 => &[0x90, 0xE9],
         _ => return None,
      };
      Some(VaScalerSkip { at, patch })
   })?;
   let linux_primary_display = r.get_opt(|r| {
      Some(LinuxPrimaryDisplay {
         primary_display: r.get_rva(base)?,
         displays: r.get_rva(base)?,
      })
   })?;
   let wayland_frame = r.get_opt(|r| {
      Some(WaylandFrame {
         frame: r.get_rva(base)?,
         force_render: r.get_usize()?,
         ping: r.get_rva(base)?,
      })
   })?;
   let window_title = r.get_opt(|r| {
      Some(WindowTitle {
         options: r.get_rva(base)?,
         options_head,
         inline_title: r.get_usize()?,
         setter: r.get_rva(base)?,
         setter_head,
      })
   })?;
   let tray_app_name = r.get_opt(|r| {
      Some(TrayAppName {
         slot: r.get_rva(base)?,
         string: r.get_rva(base)?,
         len: r.get_usize()?,
         menu_fn: r.get_rva(base)?,
      })
   })?;
   let sni_title = r.get_opt(|r| {
      Some(SniTitle {
         func: r.get_rva(base)?,
         got_slot: r.get_rva(base)?,
         clone_fn: r.get_rva(base)?,
      })
   })?;
   let tray_tooltip = r.get_opt(|r| {
      let setter = r.get_rva(base)?;
      let pro_idx = usize::from(r.get_u8()?);
      let prologue = *TRAY_TOOLTIP_PROLOGUES.get(pro_idx)?;
      let string_from = r.get_opt(|r| r.get_rva(base))?;
      Some(TrayTooltip {
         setter,
         prologue,
         string_from,
      })
   })?;
   let tray_header = r.get_opt(|r| {
      let menu_push = r.get_rva(base)?;
      let pro_idx = usize::from(r.get_u8()?);
      let prologue = *TRAY_HEADER_PROLOGUES.get(pro_idx)?;
      Some(TrayHeader {
         menu_push,
         prologue,
      })
   })?;

   if !r.is_empty() {
      return None;
   }

   let sigs = DesktopSigs {
      gateway,
      http,
      access_gate,
      access_evaluator,
      windows_restart_script,
      pipewire_buffer,
      member_list_resync,
      staff,
      settings_label,
      settings_visibility,
      settings_section,
      gpui,
      gpui_layouts,
      modal,
      text_fields,
      settings_layer,
      composer_gift,
      composer,
      message_row,
      message_body,
      optimistic_delete,
      message_context_menu,
      message_json,
      media_fetch,
      emoji_check,
      typing_start,
      va_scaler_lookup,
      linux_primary_display,
      wayland_frame,
      window_title,
      tray_app_name,
      sni_title,
      tray_tooltip,
      tray_header,
   };
   verify_live_slots(image, &sigs).then_some(sigs)
}

/// Checks cached pointer slots and patch sites against untouched live memory
/// so shifted vtables, registry slices, or branches always trigger a rescan.
fn verify_live_slots(image: &Image<'_>, sigs: &DesktopSigs) -> bool {
   let width = image.pointer_width;
   if let Some(reg) = &sigs.gateway {
      for (_, entry) in reg.iter() {
         for &slot in &entry.slots {
            let Some(handler_slot) = slot.checked_add(2 * width) else {
               return false;
            };
            if image.read_usize(handler_slot) != Some(entry.handler) {
               return false;
            }
         }
      }
   }
   if let Some(http) = &sigs.http {
      if http
         .send_slots
         .iter()
         .any(|&slot| image.read_usize(slot) != Some(http.send_fn))
      {
         return false;
      }
      if http
         .poll_slots
         .iter()
         .any(|&slot| image.read_usize(slot) != Some(http.poll_fn))
      {
         return false;
      }
   }
   if let Some(site) = sigs.composer_gift
      && (site % 8 == 7 || image.read(site, 2) != Some(&[0x0F, 0x85]))
   {
      return false;
   }
   if let Some(sni) = sigs.sni_title
      && image.read_usize(sni.got_slot) != Some(sni.func)
   {
      return false;
   }
   if let Some(app) = sigs.tray_app_name {
      let Some(len_slot) = app.slot.checked_add(width) else {
         return false;
      };
      if image.read_usize(app.slot) != Some(app.string)
         || image.read_usize(len_slot) != Some(app.len)
      {
         return false;
      }
   }
   sigs.member_list_resync.is_none_or(|ml| ml.matches(image))
}

/// Captures RVAs, layout offsets, and live byte fingerprints from untouched
/// `image` memory into a serialized cache blob.
#[must_use]
pub fn capture(image: &Image<'_>, sigs: &DesktopSigs) -> Option<Vec<u8>> {
   sigs.gateway.as_ref()?;
   let build_id = image.build_id?;
   let id_bytes = build_id.as_bytes();
   let id_len = u8::try_from(id_bytes.len()).ok()?;
   if id_len == 0 || usize::from(id_len) > 32 {
      return None;
   }
   let ptr_width = u8::try_from(image.pointer_width).ok()?;
   let payload = encode_payload(image, sigs)?;
   if HEADER_LEN + payload.len() > MAX_CACHE_BYTES {
      return None;
   }
   let payload_len = u32::try_from(payload.len()).ok()?;

   let mut id_buf = [0u8; 32];
   id_buf[..id_bytes.len()].copy_from_slice(id_bytes);
   let version_bytes = SIGS_CACHE_SCHEMA_VERSION.to_le_bytes();
   let meta = [
      abi_tag(Abi::of(image)),
      TARGET_ARCH_X86_64,
      ptr_width,
      id_len,
   ];
   let len_bytes = payload_len.to_le_bytes();
   let hash = fnv1a64(&[
      &CACHE_MAGIC,
      &version_bytes,
      &meta,
      &id_buf,
      &len_bytes,
      &payload,
   ]);

   let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
   out.extend_from_slice(&CACHE_MAGIC);
   out.extend_from_slice(&version_bytes);
   out.extend_from_slice(&meta);
   out.extend_from_slice(&id_buf);
   out.extend_from_slice(&len_bytes);
   out.extend_from_slice(&hash.to_le_bytes());
   out.extend_from_slice(&payload);
   Some(out)
}

/// Decodes and verifies a cache blob against live `image` memory.
#[must_use]
pub fn decode(image: &Image<'_>, blob: &[u8]) -> Option<DesktopSigs> {
   let build_id = image.build_id?;
   if blob.len() < HEADER_LEN || blob.len() > MAX_CACHE_BYTES {
      return None;
   }
   let (header, payload) = blob.split_at(HEADER_LEN);
   if header[0..8] != CACHE_MAGIC {
      return None;
   }
   let version = u32::from_le_bytes(header[8..12].try_into().ok()?);
   if version != SIGS_CACHE_SCHEMA_VERSION {
      return None;
   }
   let abi = header[12];
   let arch = header[13];
   let ptr_width = header[14];
   let id_len = usize::from(header[15]);
   if abi != abi_tag(Abi::of(image))
      || arch != TARGET_ARCH_X86_64
      || usize::from(ptr_width) != image.pointer_width
      || id_len == 0
      || id_len > 32
   {
      return None;
   }
   if &header[16..16 + id_len] != build_id.as_bytes() {
      return None;
   }
   let payload_len = usize::try_from(u32::from_le_bytes(header[48..52].try_into().ok()?)).ok()?;
   if payload_len != payload.len() {
      return None;
   }
   let stored_hash = u64::from_le_bytes(header[52..60].try_into().ok()?);
   let computed_hash = fnv1a64(&[&header[0..52], payload]);
   if stored_hash != computed_hash {
      return None;
   }
   decode_and_verify_payload(image, payload)
}

/// Loads and verifies `<home>/sigs-cache.bin`. Returns `None` on missing file,
/// parse error, `BuildId` mismatch, or live fingerprint mismatch.
#[must_use]
pub fn load(image: &Image<'_>, path: &Path) -> Option<DesktopSigs> {
   let meta = fs::metadata(path).ok()?;
   if meta.len() == 0 || usize::try_from(meta.len()).ok()? > MAX_CACHE_BYTES {
      return None;
   }
   let blob = fs::read(path).ok()?;
   decode(image, &blob)
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn create_temp_sibling(path: &Path) -> io::Result<(PathBuf, fs::File)> {
   let pid = std::process::id();
   for _ in 0..32 {
      let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
      let mut os = path.as_os_str().to_os_string();
      os.push(format!(".tmp.{pid}.{seq}"));
      let tmp = PathBuf::from(os);
      match fs::OpenOptions::new()
         .write(true)
         .create_new(true)
         .open(&tmp)
      {
         Ok(file) => return Ok((tmp, file)),
         Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {},
         Err(err) => return Err(err),
      }
   }
   Err(io::Error::new(
      io::ErrorKind::AlreadyExists,
      "could not create unique temp file",
   ))
}

/// Writes `blob` atomically via a unique temporary sibling file and rename.
pub fn save(path: &Path, blob: &[u8]) -> io::Result<()> {
   if let Some(parent) = path.parent() {
      fs::create_dir_all(parent)?;
   }
   let (tmp, mut file) = create_temp_sibling(path)?;
   let write_result = file.write_all(blob).and_then(|()| file.flush());
   drop(file);
   if let Err(err) = write_result {
      let _ = fs::remove_file(&tmp);
      return Err(err);
   }
   if let Err(err) = fs::rename(&tmp, path) {
      let _ = fs::remove_file(&tmp);
      return Err(err);
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   use std::borrow::Cow;

   use phoenix_hook::image::{BuildId, Segment};

   use super::*;

   mod member_fixture {
      include!("../../sigs/src/desktop/member_list_fixture.rs");
   }

   fn synthetic_image(base: usize, build_id: Option<BuildId>) -> Image<'static> {
      use member_fixture::{ANCHORED_CHECK, CLEAR, DELAY, THROTTLE, WIN_CHECK};
      let mut ro = vec![0xAAu8; 0x200];
      ro[0x10..0x17].copy_from_slice(b"Phoenix");
      ro[0x20..0x27].copy_from_slice(b"PHOENIX");
      ro[0x30..0x3F].copy_from_slice(b"Discord Phoenix");

      let mut code = vec![0x90u8; 0x1000];
      for (i, byte) in code.iter_mut().enumerate() {
         #[expect(clippy::cast_possible_truncation, reason = "test byte pattern")]
         let pattern = ((i * 31 + 7) & 0xFF) as u8;
         *byte = pattern;
      }
      code[0x400..0x402].copy_from_slice(&[0x0F, 0x85]);

      let mut data = vec![0u8; 0x200];
      let put_word = |buf: &mut [u8], off: usize, value: usize| {
         buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
      };
      // Gateway entry slot at data + 0x00: { name_ptr, name_len, handler }
      let gw_handler = base + 0x1100;
      put_word(&mut data, 0x10, gw_handler);
      // HTTP send slot at data + 0x40, poll slot at data + 0x48
      let send_fn = base + 0x1200;
      let poll_fn = base + 0x1280;
      put_word(&mut data, 0x40, send_fn);
      put_word(&mut data, 0x48, poll_fn);
      // Tray app name { ptr, len } at data + 0x60
      put_word(&mut data, 0x60, base + 0x30);
      put_word(&mut data, 0x68, 15);
      // SNI GOT slot at data + 0x80
      let sni_fn = base + 0x1300;
      put_word(&mut data, 0x80, sni_fn);

      // PE unwind records give each member-list fixture its own function bounds.
      let functions = [
         (0x720usize, THROTTLE),
         (0x750, DELAY),
         (0x780, CLEAR),
         (0x7A0, ANCHORED_CHECK),
         (0x800, WIN_CHECK),
         (0x840, &[0xC3][..]),
      ];
      for (i, (offset, body)) in functions.iter().copied().enumerate() {
         code[offset..offset + body.len()].copy_from_slice(body);
         let row = 0xC0 + i * 12;
         let rva = u32::try_from(0x1000 + offset).unwrap();
         data[row..row + 4].copy_from_slice(&rva.to_le_bytes());
         data[row + 4..row + 8]
            .copy_from_slice(&(rva + u32::try_from(body.len()).unwrap()).to_le_bytes());
      }

      Image {
         path: "discord-phoenix".to_owned(),
         build_id,
         segments: vec![
            Segment {
               addr: base,
               bytes: Cow::Owned(ro),
               executable: false,
               writable: false,
            },
            Segment {
               addr: base + 0x1000,
               bytes: Cow::Owned(code),
               executable: true,
               writable: false,
            },
            Segment {
               addr: base + 0x2000,
               bytes: Cow::Owned(data),
               executable: false,
               writable: true,
            },
         ],
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata: Some((base, base + 0x20C0, functions.len() * 12)),
         pointer_width: 8,
      }
   }

   const fn synthetic_member_list_resync(base: usize) -> MemberListResync {
      MemberListResync {
         throttle_cap: CodePatch {
            addr: base + 0x1723,
            len: 2,
         },
         delay_cap: CodePatch {
            addr: base + 0x1753,
            len: 2,
         },
         clear_anchored: CodePatch {
            addr: base + 0x1784,
            len: 4,
         },
         anchored_check: CodePatch {
            addr: base + 0x17AF,
            len: 6,
         },
         incomplete_check: IncompleteRangeCheck {
            func: base + 0x1800,
            total_len_offset: 0x48,
            runs_offset: 0x30,
            count_populated: base + 0x1840,
         },
      }
   }

   fn synthetic_sigs(base: usize) -> DesktopSigs {
      DesktopSigs {
         gateway: Some(GatewayRegistry::from_entries(vec![GatewayEntry {
            name: "MESSAGE_CREATE".to_owned(),
            slots: vec![base + 0x2000],
            handler: base + 0x1100,
         }])),
         http: Some(DesktopHttpTransport {
            send_slots: vec![base + 0x2040],
            send_fn: base + 0x1200,
            send_input: 0x165,
            request: Ok(RequestLayout {
               headers: 0,
               body: 0x78,
               url: 0xB0,
               method: 0xF8,
               body_tags: BodyTags {
                  empty: 0,
                  bytes: 1,
                  chunked: Some(2),
               },
            }),
            poll_slots: vec![base + 0x2048],
            poll_fn: base + 0x1280,
            response: Ok(ResponseLayout::Streamed { status: 0x1C0 }),
            host_alloc: Some(base + 0x1340),
            host_dealloc: Some(base + 0x1380),
         }),
         access_gate: Some(base + 0x1020),
         access_evaluator: Some(base + 0x1040),
         staff: Some(StaffField {
            tag: 0x8F68,
            value: 0x8F70,
         }),
         settings_label: Some(SettingsLabel {
            name: base + 0x10,
            id: base + 0x20,
         }),
         composer_gift: Some(base + 0x1400),
         composer: Some(Composer {
            render: base + 0x1420,
            div_id: base + 0x1460,
            element_id_offset: 0x390,
            div_vtbl: base + 0x80,
            drawable_div_off: 0x80,
            stateful_div_vtbl: base + 0xA0,
            stateful_div_off: 0x80,
            shaker_vtbl: base + 0xC0,
            shaker_any_off: 0x38,
            transform_vtbl: base + 0xE0,
            transform_any_off: 0x8,
            dismiss: Dismiss {
               mouse_down_listeners: 0x198,
               listener_push: base + 0x14A0,
               hitbox_is_hovered: base + 0x14E0,
               propagate_event: 0x5D8,
            },
            svg: Some(ComposerSvg {
               caller_loc: base + 0x100,
               svg_new: base + 0x1500,
               svg_path: base + 0x1520,
               svg_size: base + 0x1540,
               svg_text_color: base + 0x1560,
               svg_into_any: base + 0x1580,
               icon_from_name: base + 0x15A0,
               icon_table: base + 0x120,
               svg_size_bytes: 0x558,
            }),
            tooltip: Some(ComposerTooltip {
               tooltip_with_position: base + 0x1600,
               stateful_into_any: base + 0x1640,
            }),
         }),
         tray_app_name: Some(TrayAppName {
            slot: base + 0x2060,
            string: base + 0x30,
            len: 15,
            menu_fn: base + 0x1680,
         }),
         sni_title: Some(SniTitle {
            func: base + 0x1300,
            got_slot: base + 0x2080,
            clone_fn: base + 0x16C0,
         }),
         typing_start: Some(base + 0x1700),
         member_list_resync: Some(synthetic_member_list_resync(base)),
         ..DesktopSigs::default()
      }
   }

   fn temp_cache_file(tag: &str) -> PathBuf {
      env::temp_dir()
         .join(format!(
            "nyaacord-sigs-cache-test-{}-{tag}",
            std::process::id()
         ))
         .join("sigs-cache.bin")
   }

   #[test]
   fn roundtrip_save_load_rebases_across_aslr() {
      let id = BuildId::from_bytes(&[0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]);
      let base1 = 0x0010_0000_0000usize;
      let base2 = 0x7F00_0000_0000usize;
      let img1 = synthetic_image(base1, id);
      let sigs1 = synthetic_sigs(base1);

      let path = temp_cache_file("roundtrip");
      let blob = capture(&img1, &sigs1).expect("capture succeeds");
      save(&path, &blob).expect("save succeeds");
      let leftovers: Vec<_> = fs::read_dir(path.parent().expect("parent"))
         .expect("read_dir")
         .filter_map(Result::ok)
         .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
         .collect();
      assert_eq!(leftovers.len(), 0);

      // Load against the same binary mapped at a different ASLR base.
      let img2 = synthetic_image(base2, id);
      let loaded = load(&img2, &path).expect("rebased cache hit");
      assert_eq!(loaded.access_gate, Some(base2 + 0x1020));
      assert_eq!(loaded.composer_gift, Some(base2 + 0x1400));
      assert_eq!(loaded.typing_start, Some(base2 + 0x1700));
      assert_eq!(
         loaded.member_list_resync,
         Some(synthetic_member_list_resync(base2))
      );
      assert_eq!(
         loaded.staff,
         Some(StaffField {
            tag: 0x8F68,
            value: 0x8F70,
         })
      );
      let comp = loaded.composer.expect("composer cached");
      assert_eq!(comp.render, base2 + 0x1420);
      assert_eq!(
         comp
            .tooltip
            .map(|t| (t.tooltip_with_position, t.stateful_into_any)),
         Some((base2 + 0x1600, base2 + 0x1640))
      );
      assert_eq!(comp.svg.map(|s| s.svg_size_bytes), Some(0x558));
      let reg = loaded.gateway.expect("gateway cached");
      let id_mc = reg.id("MESSAGE_CREATE").expect("MESSAGE_CREATE cached");
      assert_eq!(reg.entry(id_mc).handler, base2 + 0x1100);
      assert_eq!(reg.entry(id_mc).slots, vec![base2 + 0x2000]);

      let _ = fs::remove_dir_all(path.parent().expect("parent"));
   }

   #[test]
   fn invalidates_on_build_id_mismatch() {
      let id1 = BuildId::from_bytes(&[1, 2, 3, 4, 5, 6, 7, 8]);
      let id2 = BuildId::from_bytes(&[1, 2, 3, 4, 5, 6, 7, 9]);
      let base = 0x1000_0000;
      let img1 = synthetic_image(base, id1);
      let blob = capture(&img1, &synthetic_sigs(base)).expect("capture");

      let img2 = synthetic_image(base, id2);
      assert!(decode(&img2, &blob).is_none());
      let img_none = synthetic_image(base, None);
      assert!(decode(&img_none, &blob).is_none());
   }

   #[test]
   fn falls_back_on_corrupted_or_truncated_files() {
      let id = BuildId::from_bytes(&[0xAA, 0xBB, 0xCC, 0xDD]);
      let base = 0x2000_0000;
      let img = synthetic_image(base, id);
      let blob = capture(&img, &synthetic_sigs(base)).expect("capture");

      // Truncated at various lengths.
      assert!(decode(&img, &[]).is_none());
      assert!(decode(&img, &blob[..HEADER_LEN - 1]).is_none());
      assert!(decode(&img, &blob[..blob.len() - 1]).is_none());

      // Flipped payload byte breaks integrity hash.
      let mut corrupted = blob.clone();
      let last = corrupted.len() - 1;
      corrupted[last] ^= 0x01;
      assert!(decode(&img, &corrupted).is_none());

      // Schema version mismatch.
      let mut wrong_ver = blob;
      wrong_ver[8..12].copy_from_slice(&(SIGS_CACHE_SCHEMA_VERSION + 1).to_le_bytes());
      assert!(decode(&img, &wrong_ver).is_none());

      // Missing file returns None.
      let missing = temp_cache_file("does-not-exist");
      assert!(load(&img, &missing).is_none());
   }

   #[test]
   fn invalidates_on_live_fingerprint_mismatch() {
      let id = BuildId::from_bytes(&[0x55, 0x66, 0x77, 0x88]);
      let base = 0x3000_0000;
      let img = synthetic_image(base, id);
      let blob = capture(&img, &synthetic_sigs(base)).expect("capture");

      for off in [
         0x400, 0x600, 0x640, 0x724, 0x754, 0x787, 0x7B4, 0x80D, 0x84F,
      ] {
         let mut changed = synthetic_image(base, id);
         changed.segments[1].bytes.to_mut()[off] ^= 1;
         assert!(decode(&changed, &blob).is_none(), "code +{off:#x}");
      }
      let mut bad_slot = synthetic_image(base, id);
      bad_slot.segments[2].bytes.to_mut()[0x10] ^= 1;
      assert!(decode(&bad_slot, &blob).is_none());
   }

   #[test]
   fn rejects_invalid_member_list_metadata_in_either_direction() {
      let base = 0x5000_0000;
      let img = synthetic_image(base, BuildId::from_bytes(&[1, 2, 3, 4]));
      let good = synthetic_member_list_resync(base);
      let sigs = synthetic_sigs(base);
      assert!(capture(&img, &sigs).is_some());
      let payload = encode_payload(&img, &sigs).unwrap();
      assert!(decode_and_verify_payload(&img, &payload).is_some());
      let wire = |sites| {
         let mut w = Writer::new();
         encode_member_list_resync(&mut w, sites, base).unwrap();
         w.buf
      };
      let original = wire(good);
      let offset = payload
         .windows(original.len())
         .position(|s| s == original)
         .unwrap();
      let fields: &[fn(&mut MemberListResync)] = &[
         |m| m.throttle_cap.len = 0,
         |m| m.delay_cap.len = 16,
         |m| m.clear_anchored.len -= 1,
         |m| m.anchored_check.len -= 1,
         |m| m.anchored_check.addr += 1,
         |m| m.incomplete_check.total_len_offset = 0x1000,
         |m| m.incomplete_check.runs_offset = 0x1000,
         |m| m.incomplete_check.total_len_offset = m.incomplete_check.runs_offset,
         |m| m.incomplete_check.runs_offset += 8,
         |m| m.throttle_cap.addr += 1,
         |m| m.delay_cap = m.throttle_cap,
         |m| m.incomplete_check.count_populated = m.incomplete_check.func,
         |m| m.incomplete_check.func = 0x5000_1FF8,
         |m| m.incomplete_check.count_populated = 0x5000_2000,
         |m| m.clear_anchored.addr = 0x5000_0010,
      ];
      for field in fields {
         let mut bad = good;
         field(&mut bad);
         assert!(
            capture(
               &img,
               &DesktopSigs {
                  member_list_resync: Some(bad),
                  ..synthetic_sigs(base)
               }
            )
            .is_none(),
            "{bad:?}"
         );
         let mut forged = payload.clone();
         forged[offset..offset + original.len()].copy_from_slice(&wire(bad));
         assert!(
            decode_and_verify_payload(&img, &forged).is_none(),
            "{bad:?}"
         );
      }

      // Dropping any of the six member list fingerprints or shortening one must fail decode.
      for (target_addr, target_len) in member_fingerprints(&img, good).unwrap() {
         let target_rva = (target_addr - base) as u64;
         let mut stripped = payload.clone();
         let mut shortened = payload.clone();
         let mut r = Reader::new(&payload);
         let count = r.get_u32().unwrap();
         let mut found = false;
         for _ in 0..count {
            let pos = payload.len() - r.bytes.len();
            let rva = r.get_u64().unwrap();
            let len = r.get_u8().unwrap();
            r.take(usize::from(len)).unwrap();
            if rva == target_rva {
               assert_eq!(usize::from(len), target_len);
               stripped.drain(pos..pos + 9 + usize::from(len));
               stripped[..4].copy_from_slice(&(count - 1).to_le_bytes());
               if len > 1 {
                  shortened[pos + 8] = len - 1;
                  shortened.remove(pos + 9 + usize::from(len - 1));
               }
               found = true;
               break;
            }
         }
         assert!(found, "missing fingerprint for {target_addr:#x}");
         assert!(decode_and_verify_payload(&img, &stripped).is_none());
         if target_len > 1 {
            assert!(decode_and_verify_payload(&img, &shortened).is_none());
         }
      }

      // Absent member_list_resync still roundtrips cleanly.
      let without_ml = DesktopSigs {
         member_list_resync: None,
         ..synthetic_sigs(base)
      };
      let blob = capture(&img, &without_ml).expect("capture without member_list_resync");
      let decoded = decode(&img, &blob).expect("decode without member_list_resync");
      assert_eq!(decoded.member_list_resync, None);

      // count_populated near the end of the code segment uses its remaining bytes.
      let mut short_tail = synthetic_image(base, BuildId::from_bytes(&[1, 2, 3, 4]));
      short_tail.segments[1].bytes.to_mut().truncate(0x844);
      let short_blob = capture(&short_tail, &sigs).expect("capture short count_populated tail");
      let short_decoded = decode(&short_tail, &short_blob).expect("decode short tail");
      assert_eq!(short_decoded.member_list_resync, Some(good));
      short_tail.segments[1].bytes.to_mut()[0x843] ^= 1;
      assert!(decode(&short_tail, &short_blob).is_none());
   }

   #[test]
   fn rejects_aslr_rebase_overflow_without_panicking() {
      let id = BuildId::from_bytes(&[0x77, 0x88, 0x99, 0xAA]);
      let base = 0x1000_0000usize;
      let img = synthetic_image(base, id);
      let blob = capture(&img, &synthetic_sigs(base)).expect("capture");

      // Map image near usize::MAX so base + rva overflows cleanly into None.
      let mut high = synthetic_image(0, id);
      high.pdata = Some((usize::MAX - 0x400, 0, 0));
      high.segments[0].addr = usize::MAX - 0x400;
      high.segments[1].addr = usize::MAX - 0x200;
      high.segments[2].addr = usize::MAX - 0x100;
      assert!(decode(&high, &blob).is_none());
   }

   #[test]
   fn save_cleans_up_temp_on_failure_and_handles_concurrent_writers() {
      let id = BuildId::from_bytes(&[0xDE, 0xAD, 0xBE, 0xEF]);
      let base = 0x4000_0000;
      let img = synthetic_image(base, id);
      let blob = capture(&img, &synthetic_sigs(base)).expect("capture");

      // Rename onto an existing directory fails and must remove its temp sibling.
      let fail_dir = temp_cache_file("rename-fail");
      fs::create_dir_all(&fail_dir).expect("create target dir");
      assert!(save(&fail_dir, &blob).is_err());
      let leftovers: Vec<_> = fs::read_dir(fail_dir.parent().expect("parent"))
         .expect("read_dir")
         .filter_map(Result::ok)
         .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
         .collect();
      assert_eq!(leftovers.len(), 0);
      let _ = fs::remove_dir_all(fail_dir.parent().expect("parent"));

      // Concurrent saves from multiple threads produce a valid cache with no temp leftovers.
      let conc_path = temp_cache_file("concurrent");
      std::thread::scope(|scope| {
         for _ in 0..4 {
            let p = &conc_path;
            let b = &blob;
            scope.spawn(move || {
               for _ in 0..8 {
                  let _ = save(p, b);
               }
            });
         }
      });
      assert!(load(&img, &conc_path).is_some());
      let conc_leftovers: Vec<_> = fs::read_dir(conc_path.parent().expect("parent"))
         .expect("read_dir")
         .filter_map(Result::ok)
         .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
         .collect();
      assert_eq!(conc_leftovers.len(), 0);
      let _ = fs::remove_dir_all(conc_path.parent().expect("parent"));
   }
}
