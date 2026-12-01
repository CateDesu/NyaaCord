//! `sigscan <library.so | Discord.exe> [command]`
//!
//! Loads an ELF or PE64 binary the way the OS loader maps it and dumps the
//! gateway registry the runtime would hook. On x86-64 files it also finds
//! code for you:
//!
//! - `strings <text>`: where `text` sits, the code that loads it, and the
//!   function around each load.
//! - `scan <pattern>`: where a byte pattern like `48 8D ?? 05` matches in code.
//! - `refs <addr>`: the code and pointers that reference `addr`.
//! - `check`: runs every locator the runtime uses on this file's platform and
//!   exits 1 if any misses, so a new Discord build can be vetted before
//!   shipping against it.
//! - `dis <addr> [count]`: the bounds of the function holding `addr`, and
//!   `count` instructions from `addr` to that function's end.
//!
//! Addresses are hex at the file's preferred base. One below the base is an
//! RVA. Every address printed carries its RVA too, for a live process's base.

use std::{collections::HashMap, env, fs};

use misstep::{OptionExt, ResultExt};
use phoenix_hook::{image::Image, pattern::Pattern, x86};
use phoenix_sigs::{
   Found, desktop,
   file::{BinaryFile, Machine},
   http::DesktopHttpTransport,
   ios, mobile,
   registry::GatewayRegistry,
};

const USAGE: &str = "usage: sigscan <library.so | Discord.exe | PhoenixFatClient | main.jsbundle> \
                     [check | strings <text> | refs <addr> | dis <addr> [count]]";

fn main() -> misstep::Result<()> {
   misstep::install_panic_hook();
   let args = env::args().skip(1).collect::<Vec<String>>();
   let path = args.first().context(USAGE)?;
   let data = fs::read(path).with_context(|| format!("reading {path}"))?;
   if data.starts_with(&ios::HERMES_MAGIC) {
      let switch = ios::switch_entrypoint(&data).map_err(misstep::Report::msg)?;
      println!(
         "ok    {:<20} {:#x}",
         "switch entrypoint", switch.default_config
      );
      return Ok(());
   }
   let parsed = BinaryFile::parse(path, &data)?;
   let image = parsed.image();
   let base = image.pdata.map_or(0, |(base, ..)| base);
   let addr = |at: usize| -> misstep::Result<usize> {
      let text = args.get(at).context(USAGE)?;
      let value = usize::from_str_radix(text.trim_start_matches("0x"), 16)
         .with_context(|| format!("{text} is not a hex address"))?;
      Ok(if value < base { base + value } else { value })
   };
   let tools = Tools { image, base };
   match args.get(1).map(String::as_str) {
      None => dump(image),
      Some("check") => check(
         image,
         parsed.machine(),
         matches!(parsed, BinaryFile::MachO(_)),
      ),
      Some("strings") => tools.strings(args.get(2).context(USAGE)?),
      Some("scan") => tools.scan(&args[2..].join(" ")),
      Some("refs") => {
         tools.refs(addr(2)?);
         Ok(())
      },
      Some("dis") => {
         let count = args
            .get(3)
            .map_or(Ok(40), |count| count.parse::<usize>())
            .context(USAGE)?;
         tools.dis(addr(2)?, count);
         Ok(())
      },
      Some(_) => Err(misstep::Report::msg(USAGE)),
   }
}

/// Runs every locator for `machine` and prints what each found.
#[expect(clippy::too_many_lines, reason = "one report per locator")]
fn check(image: &Image<'_>, machine: Machine, macho: bool) -> misstep::Result<()> {
   let mut missed = 0;
   let mut report = |name: &str, found: Found<String>| match found {
      Ok(detail) => println!("ok    {name:<20} {detail}"),
      Err(why) => {
         missed += 1;
         println!("MISS  {name:<20} {why}");
      },
   };
   let at = |addr: usize| format!("{addr:#x}");
   match machine {
      Machine::X86_64 => {
         let abi = x86::Abi::of(image);
         let scan = desktop::DesktopScan::scan(image);
         report(
            "gateway registry",
            scan
               .gateway
               .as_ref()
               .map(|registry| format!("{} events", registry.iter().count()))
               .map_err(ToString::to_string),
         );
         if let Some(restart) = scan.windows_restart_script {
            report("Windows restart", restart.map(at));
         }
         let prologues = desktop::Prologues::of(abi);
         report(
            "window title",
            scan.window_title.map(|title| {
               format!(
                  "initial {:#x}, field {:#x}, setter {:#x}",
                  title.options, title.inline_title, title.setter
               )
            }),
         );
         let http = scan.http;
         report(
            "http transport",
            http.as_ref().map_err(Clone::clone).and_then(|http| {
               let request = http.request.clone()?;
               prologues
                  .frame
                  .at(image, http.send_fn)
                  .then(|| {
                     format!(
                        "{} (reads {:#x}, {request:x?})",
                        at(http.send_fn),
                        http.send_input
                     )
                  })
                  .ok_or_else(|| "send prologue changed".to_owned())
            }),
         );
         report(
            "http responses",
            http.as_ref().map_err(Clone::clone).and_then(|http| {
               http
                  .response
                  .clone()
                  .map(|layout| format!("{} {layout:x?}", at(http.poll_fn)))
            }),
         );
         report(
            "host allocator",
            match http
               .as_ref()
               .ok()
               .map(|http| (http.host_alloc, http.host_dealloc))
            {
               Some((Some(alloc), Some(dealloc))) => {
                  Ok(format!("alloc {}, dealloc {}", at(alloc), at(dealloc)))
               },
               Some((alloc, dealloc)) => Err(format!(
                  "alloc {}, dealloc {}",
                  alloc.map_or_else(|| "missing".to_owned(), at),
                  dealloc.map_or_else(|| "missing".to_owned(), at)
               )),
               None => Err("no http transport".to_owned()),
            },
         );
         report("settings layer", scan.settings_layer.map(at));
         report("access gate", scan.access_gate.map(at));
         report("access evaluator", scan.access_evaluator.map(at));
         report(
            "member list metadata",
            desktop::member_list_metadata(image).map(|m| {
               format!(
                  "watch={}, lookup={}, channel={}, overwrites={}",
                  at(m.watch_return),
                  at(m.lookup),
                  at(m.channel_location),
                  at(m.overwrites)
               )
            }),
         );
         report(
            "member list resync",
            scan.member_list_resync.map(|m| {
               format!(
                  "throttle={} ({}B), delay={} ({}B), clear={} ({}B), guard={} ({}B), check={} \
                   (len=+{:#x}, runs=+{:#x}, count={})",
                  at(m.throttle_cap.addr),
                  m.throttle_cap.len,
                  at(m.delay_cap.addr),
                  m.delay_cap.len,
                  at(m.clear_anchored.addr),
                  m.clear_anchored.len,
                  at(m.anchored_check.addr),
                  m.anchored_check.len,
                  at(m.incomplete_check.func),
                  m.incomplete_check.total_len_offset,
                  m.incomplete_check.runs_offset,
                  at(m.incomplete_check.count_populated),
               )
            }),
         );
         report(
            "tray app name",
            scan
               .tray_app_name
               .as_ref()
               .map(|found| {
                  format!(
                     "{} (str {}, len {})",
                     at(found.slot),
                     at(found.string),
                     found.len
                  )
               })
               .map_err(Clone::clone),
         );
         if abi == x86::Abi::SysV {
            if let Some(pw) = scan.pipewire_buffer {
               report(
                  "PipeWire render buffer",
                  pw.map(|found| {
                     format!("shrink {}, target {}", at(found.shrink), at(found.target))
                  }),
               );
            }
            if let Some(sni) = scan.sni_title {
               report(
                  "sni title",
                  sni.map(|found| {
                     format!(
                        "{} (got {}, clone {})",
                        at(found.func),
                        at(found.got_slot),
                        at(found.clone_fn)
                     )
                  }),
               );
            }
         } else {
            if let Some(tooltip) = scan.tray_tooltip {
               report(
                  "tray tooltip",
                  tooltip.map(|found| {
                     format!(
                        "{} (prologue {}, string_from {})",
                        at(found.setter),
                        found.prologue.len,
                        found.string_from.map_or_else(|| "none".to_owned(), at),
                     )
                  }),
               );
            }
            if let Some(header) = scan.tray_header {
               report(
                  "tray header",
                  header.map(|found| {
                     format!("{} (prologue {})", at(found.menu_push), found.prologue.len)
                  }),
               );
            }
         }
         if abi == x86::Abi::SysV {
            if let Some(wf) = scan.wayland_frame {
               report(
                  "wayland frame",
                  wf.map(|found| {
                     format!(
                        "{} (force_render +{:#x}, ping {})",
                        at(found.frame),
                        found.force_render,
                        at(found.ping)
                     )
                  }),
               );
            }
            if let Some(va) = scan.va_scaler_lookup {
               report("va scaler lookup", va.map(|skip| at(skip.at)));
            }
            if let Some(lpd) = scan.linux_primary_display {
               report(
                  "linux primary display",
                  lpd.map(|found| {
                     format!(
                        "{} (displays {})",
                        at(found.primary_display),
                        at(found.displays)
                     )
                  }),
               );
            }
         }
         report("staff flag", scan.staff.map(|field| format!("{field:x?}")));
         report(
            "settings label",
            scan
               .settings_label
               .map(|label| format!("{} (id {})", at(label.name), at(label.id))),
         );
         report("settings visibility", scan.settings_visibility.map(at));
         report(
            "settings section",
            scan
               .settings_section
               .map(|section| format!("{} (page +{:#x})", at(section.func), section.page_offset)),
         );
         // The runtime skips message accessories without the text and push
         // primitives, so a miss here is a miss of the builders.
         report(
            "gpui builders",
            scan.gpui.as_ref().map_err(Clone::clone).and_then(|gpui| {
               match (gpui.div_push_any, gpui.str_into_any) {
                  (Some(push), Some(text)) => Ok(format!(
                     "{} (push_any {}, str_into_any {})",
                     at(gpui.div_new),
                     at(push),
                     at(text)
                  )),
                  (push, text) => Err(format!("push_any {push:x?}, str_into_any {text:x?}")),
               }
            }),
         );
         let layouts = scan.gpui_layouts;
         report(
            "gpui layouts",
            layouts
               .as_ref()
               .map(|l| format!("{:x?} {:x?} {:x?}", l.div, l.switch, l.button))
               .map_err(Clone::clone),
         );
         report(
            "style offsets",
            layouts
               .as_ref()
               .map(|l| format!("{:x?}", l.style))
               .map_err(|_| "needs the layouts".to_owned()),
         );
         report(
            "message row",
            scan
               .message_row
               .map(|row| format!("{} (id +{:#x})", at(row.func), row.msg_id_offset)),
         );
         report(
            "message body",
            scan.message_body.map(|body| {
               format!(
                  "{} (id +{:#x}, colors +{:#x})",
                  at(body.func),
                  body.msg_id_offset,
                  body.row_colors_offset
               )
            }),
         );
         report("optimistic delete", scan.optimistic_delete.map(at));
         report(
            "message context menu",
            scan.message_context_menu.map(|menu| {
               format!(
                  "{} (msg +{:#x}, id +{:#x}, ch +{:#x}) {:x?}",
                  at(menu.build_fn),
                  menu.msg_ptr_offset,
                  menu.msg_id_offset,
                  menu.channel_id_offset,
                  menu.layout,
               )
            }),
         );
         report(
            "native modal",
            scan.modal.map(|m| {
               format!(
                  "overlay={}, push={}, new={}, into_any={}, div_id={}, val=+{:#x}, \
                   mouse_down=+{:#x}, listener_push={}, is_hovered={}, propagate=+{:#x} {:x?}",
                  at(m.overlay_render),
                  at(m.vec_push_any),
                  at(m.modal_new),
                  at(m.modal_into_any),
                  at(m.div_id),
                  m.window_validation_offset,
                  m.dismiss.mouse_down_listeners,
                  at(m.dismiss.listener_push),
                  at(m.dismiss.hitbox_is_hovered),
                  m.dismiss.propagate_event,
                  m.layout,
               )
            }),
         );
         report(
            "native text fields",
            scan.text_fields.map(|tf| {
               format!(
                  "single={}, multi={}, ti={}, ta={}, get={}, set={} {:x?}",
                  at(tf.cx_new_single),
                  at(tf.cx_new_multiline),
                  at(tf.text_input_new),
                  at(tf.text_area_new),
                  at(tf.text_get),
                  at(tf.set_value),
                  tf.layout,
               )
            }),
         );
         report("media fetch", scan.media_fetch.map(at));
         report(
            "emoji check",
            scan.emoji_check.and_then(|check| {
               prologues
                  .emoji_check
                  .at(image, check.func)
                  .then(|| format!("{} (intention +{:#x})", at(check.func), check.intention))
                  .ok_or_else(|| "prologue changed".to_owned())
            }),
         );
         report(
            "message json",
            scan.message_json.map(|found| {
               format!(
                  "to_value {}, drop {}",
                  at(found.to_value),
                  at(found.drop_value)
               )
            }),
         );
         report("typing start", scan.typing_start.map(at));
         report("composer gift", scan.composer_gift.map(at));
         report(
            "chat composer",
            scan.composer.and_then(|c| {
               let tip = c
                  .tooltip
                  .ok_or_else(|| "composer tooltip builder not found".to_owned())?;
               Ok(format!(
                  "{} (div_id={}, elem_id=+{:#x}, div_off=+{:#x}, shaker_off=+{:#x}, svg={}, \
                   tooltip=ok({}))",
                  at(c.render),
                  at(c.div_id),
                  c.element_id_offset,
                  c.drawable_div_off,
                  c.shaker_any_off,
                  c.svg.map_or_else(
                     || "none".to_owned(),
                     |s| format!("ok(sz={:#x})", s.svg_size_bytes)
                  ),
                  at(tip.tooltip_with_position),
               ))
            }),
         );
      },
      Machine::Aarch64 if macho => {
         let registry = GatewayRegistry::locate(image).map_err(|err| err.to_string());
         report(
            "gateway registry",
            registry
               .as_ref()
               .map(|registry| format!("{} events", registry.iter().count()))
               .map_err(Clone::clone),
         );
         report(
            "guest bridge",
            ios::bridge(image).map(|bridge| {
               format!(
                  "{:#x}, vtable {:#x}, dispatch at +{:#x}, host vtable {:#x}",
                  bridge.call, bridge.vtable, bridge.dispatch, bridge.host_vtable
               )
            }),
         );
         let names = ["Networking.request", "@http", "headers"];
         report(
            "host names",
            match ios::host_names(image, &names)[..] {
               [Some(request), Some(http), Some(headers)] => Ok(format!(
                  "request {request}, @http {http}, headers {headers}"
               )),
               ref numbers => Err(format!("{names:?} read as {numbers:?}")),
            },
         );
         report(
            "access gate",
            ios::access_gate(image).map(|[a, b]| format!("{a:#x}, {b:#x}")),
         );
      },
      Machine::Aarch64 => {
         let registry = GatewayRegistry::locate(image).map_err(|err| err.to_string());
         report(
            "gateway registry",
            registry
               .as_ref()
               .map(|registry| format!("{} events", registry.iter().count()))
               .map_err(Clone::clone),
         );
         report(
            "staff flag",
            mobile::staff_aarch64(image).map(|field| format!("{field:x?}")),
         );
         report("emoji check", mobile::emoji_aarch64(image).map(at));
      },
      Machine::Arm => {
         let registry = GatewayRegistry::locate(image).map_err(|err| err.to_string());
         report(
            "gateway registry",
            registry
               .as_ref()
               .map(|registry| format!("{} events", registry.iter().count()))
               .map_err(Clone::clone),
         );
         report("staff check", mobile::staff_arm(image).map(at));
         report("emoji check", mobile::emoji_arm(image).map(at));
      },
   }
   if missed > 0 {
      return Err(misstep::Report::msg(format!(
         "{missed} locators missed this build"
      )));
   }
   Ok(())
}

fn dump(image: &Image<'_>) -> misstep::Result<()> {
   match image.build_id {
      Some(id) => println!("{} build {id}", image.file_name()),
      None => println!("{} without a build ID", image.file_name()),
   }

   let registry = GatewayRegistry::locate(image)?;
   let mut sharing: HashMap<usize, Vec<&str>> = HashMap::new();
   for (_, entry) in registry.iter() {
      sharing.entry(entry.handler).or_default().push(&entry.name);
   }
   println!(
      "registry: {} events, {} handlers",
      registry.iter().count(),
      sharing.len()
   );

   for (_, entry) in registry.iter() {
      let shared = sharing[&entry.handler]
         .iter()
         .filter(|name| **name != entry.name)
         .collect::<Vec<&&str>>();

      let note = if shared.is_empty() {
         String::new()
      } else {
         format!(" shared with {shared:?}")
      };

      println!("   {:<40} {:#010x}{note}", entry.name, entry.handler);
   }
   if let Ok(http) = DesktopHttpTransport::locate(image) {
      let fmt_opt = |addr: Option<usize>| {
         addr.map_or_else(|| "none".to_owned(), |addr| format!("{addr:#010x}"))
      };
      println!(
         "http:     send={:#010x} ({} slots), poll={:#010x} ({} slots), alloc={}, dealloc={}",
         http.send_fn,
         http.send_slots.len(),
         http.poll_fn,
         http.poll_slots.len(),
         fmt_opt(http.host_alloc),
         fmt_opt(http.host_dealloc),
      );
   }
   Ok(())
}

struct Tools<'a> {
   image: &'a Image<'a>,
   base: usize,
}

impl Tools<'_> {
   fn at(&self, addr: usize) -> String {
      format!("{addr:#x} (rva {:#x})", addr - self.base)
   }

   fn strings(&self, text: &str) -> misstep::Result<()> {
      let found = self.image.find_bytes(text.as_bytes());
      if found.is_empty() {
         return Err(misstep::Report::msg(format!("{text:?} is not in the file")));
      }
      for at in found.into_iter().take(16) {
         println!("{text:?} at {}", self.at(at));
         let loads = x86::literal_loads(self.image, at);
         match loads.first().and_then(|load| load.line.target) {
            None => println!("   no code loads it"),
            Some(start) if start != at => {
               println!("   literal starts {} bytes earlier", at - start);
            },
            Some(_) => {},
         }
         for load in loads.iter().take(32) {
            self.print_site(load);
         }
      }
      Ok(())
   }

   fn scan(&self, pattern: &str) -> misstep::Result<()> {
      let pattern = Pattern::leak(pattern.to_owned()).context(USAGE)?;
      let found = self.image.scan(pattern);
      println!("{} matches", found.len());
      for at in found.into_iter().take(64) {
         let function = self
            .image
            .function_bounds(at)
            .map(|(start, _)| format!("  in fn {} +{:#x}", self.at(start), at - start));
         println!("   {}{}", self.at(at), function.unwrap_or_default());
      }
      Ok(())
   }

   fn refs(&self, target: usize) {
      let code = x86::code_refs(self.image, target..target + 1);
      let pointers = self.image.pointers_to(target);
      println!(
         "{}: {} code refs, {} pointers",
         self.at(target),
         code.len(),
         pointers.len()
      );
      for site in code.iter().take(64) {
         self.print_site(site);
      }
      for pointer in pointers.into_iter().take(64) {
         println!("   pointer at {}", self.at(pointer));
      }
   }

   fn print_site(&self, site: &x86::CodeRef) {
      println!(
         "   {}  {}   in fn {} +{:#x}",
         self.at(site.line.addr),
         site.line.text,
         self.at(site.function),
         site.line.addr - site.function
      );
   }

   fn dis(&self, addr: usize, count: usize) {
      let mapped = self
         .image
         .segments
         .iter()
         .find(|segment| segment.contains(addr))
         .map_or(0, |segment| segment.addr + segment.bytes.len() - addr);
      let Some(code) = self
         .image
         .read(addr, mapped.min(16 * count))
         .filter(|code| !code.is_empty())
      else {
         println!("{} is not mapped", self.at(addr));
         return;
      };
      let end = match self.image.function_bounds(addr) {
         Some((start, end)) => {
            println!("fn {} .. {:#x}, {} bytes", self.at(start), end, end - start);
            end
         },
         None => usize::MAX,
      };
      for line in x86::disasm(code, addr, count) {
         if line.addr >= end {
            println!("   -- end of function --");
            break;
         }
         println!("   {}  {}", self.at(line.addr), line.text);
      }
   }
}
