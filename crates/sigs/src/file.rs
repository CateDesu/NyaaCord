//! ELF files viewed the way the dynamic linker maps them, for offline tools.

use std::{borrow::Cow, num::TryFromIntError};

use object::{
   Endianness, LittleEndian, Object,
   elf::{self, FileHeader64},
   pe::{
      self, IMAGE_DIRECTORY_ENTRY_EXCEPTION, IMAGE_FILE_MACHINE_AMD64, IMAGE_SCN_MEM_EXECUTE,
      IMAGE_SCN_MEM_READ, IMAGE_SCN_MEM_WRITE,
   },
   read::{
      elf::{FileHeader, ProgramHeader, SectionHeader, SectionTable},
      pe::{ImageNtHeaders, ImageOptionalHeader, PeFile64},
   },
};
use phoenix_hook::image::{BuildId, Image, Segment};

#[derive(Debug, flub::Error)]
pub enum FileError {
   #[error("{path}: not an ELF file")]
   NotElf { path: String },
   #[error("{path}: {source}")]
   Parse {
      path: String,
      #[source]
      source: object::Error,
   },
   #[error("{path}: unsupported e_machine {machine}")]
   Machine { path: String, machine: u16 },
   #[error("{path}: segment or section outside the file")]
   Truncated { path: String },
   #[error("{path}: relocation at {offset:#x} outside every segment")]
   Relocation { path: String, offset: usize },
   #[error("{path}: address does not fit in usize")]
   Address {
      path: String,
      #[source]
      source: TryFromIntError,
   },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
   X86_64,
}

/// A `PT_LOAD` segment's place in the file.
#[derive(Clone, Copy, Debug)]
struct FileLoad {
   vaddr: usize,
   offset: usize,
   size: usize,
}

pub struct ElfFile<'a> {
   /// Segments at their link addresses with `R_*_RELATIVE` relocations applied.
   pub image: Image<'a>,
   pub machine: Machine,
   loads: Vec<FileLoad>,
}

impl<'a> ElfFile<'a> {
   pub fn parse(path: &str, data: &'a [u8]) -> Result<Self, FileError> {
      match data.get(4) {
         Some(2) => Self::build::<FileHeader64<Endianness>>(path, data),
         _ => Err(FileError::NotElf {
            path: path.to_owned(),
         }),
      }
   }

   fn build<Elf>(path: &str, data: &'a [u8]) -> Result<Self, FileError>
   where
      Elf: FileHeader<Endian = Endianness>,
      Elf::Word: Into<u64>,
   {
      let parse = |source| FileError::Parse {
         path: path.to_owned(),
         source,
      };
      let truncated = || FileError::Truncated {
         path: path.to_owned(),
      };
      let address = |source| FileError::Address {
         path: path.to_owned(),
         source,
      };

      let header = Elf::parse(data).map_err(parse)?;
      let endian = header.endian().map_err(parse)?;
      // ARM32 keeps its `R_ARM_RELATIVE` addends in place, so only the RELA
      // targets need writing back. `relative` is the matching reloc type.
      let (machine, pointer_width, relative) = match header.e_machine(endian) {
         elf::EM_X86_64 => (Machine::X86_64, 8, Some(elf::R_X86_64_RELATIVE.0)),
         other => {
            return Err(FileError::Machine {
               path: path.to_owned(),
               machine: other.0,
            });
         },
      };

      let mut image = Image {
         path: path.to_owned(),
         build_id: None,
         segments: Vec::new(),
         eh_frame_hdr: None,
         arm_exidx: None,
         pdata: None,
         pointer_width,
      };
      let mut loads = Vec::new();
      for segment in header.program_headers(endian, data).map_err(parse)? {
         let bytes = segment.data(endian, data).map_err(|()| truncated())?;
         let vaddr = usize::try_from(segment.p_vaddr(endian).into()).map_err(address)?;
         let flags = segment.p_flags(endian);

         match segment.p_type(endian) {
            elf::PT_LOAD => {
               image.segments.push(Segment {
                  addr: vaddr,
                  bytes: mapped(bytes, segment.p_memsz(endian).into()).map_err(address)?,
                  executable: flags.0 & elf::PF_X.0 != 0,
                  writable: flags.0 & elf::PF_W.0 != 0,
               });
               loads.push(FileLoad {
                  vaddr,
                  offset: usize::try_from(segment.p_offset(endian).into()).map_err(address)?,
                  size: bytes.len(),
               });
            },
            elf::PT_NOTE if image.build_id.is_none() => image.build_id = BuildId::from_notes(bytes),
            elf::PT_GNU_EH_FRAME => image.eh_frame_hdr = Some(vaddr),
            _ => {},
         }
      }

      if let Some(relative) = relative {
         let sections = header.sections(endian, data).map_err(parse)?;
         apply_relocations(path, endian, data, &sections, relative, &mut image.segments)?;
      }

      Ok(Self {
         image,
         machine,
         loads,
      })
   }

   /// Where the byte at link address `vaddr` sits in the file, when it has file
   /// backing.
   #[must_use]
   pub fn file_offset(&self, vaddr: usize) -> Option<usize> {
      self
         .loads
         .iter()
         .find(|load| (load.vaddr..load.vaddr + load.size).contains(&vaddr))
         .map(|load| vaddr - load.vaddr + load.offset)
   }
}

/// A PE64 image mapped at its preferred image base, for offline desktop tools.
pub struct PeFile<'a> {
   pub image: Image<'a>,
   pub machine: Machine,
}

impl<'a> PeFile<'a> {
   pub fn parse(path: &str, data: &'a [u8]) -> Result<Self, FileError> {
      let parse = |source| FileError::Parse {
         path: path.to_owned(),
         source,
      };
      let address = |source| FileError::Address {
         path: path.to_owned(),
         source,
      };

      let pe = PeFile64::parse(data).map_err(parse)?;
      let machine = match pe.nt_headers().file_header().machine.get(LittleEndian) {
         IMAGE_FILE_MACHINE_AMD64 => Machine::X86_64,
         other => {
            return Err(FileError::Machine {
               path: path.to_owned(),
               machine: other.0,
            });
         },
      };
      let image_base =
         usize::try_from(pe.nt_headers().optional_header().image_base()).map_err(address)?;
      let pdata = pe
         .data_directory(IMAGE_DIRECTORY_ENTRY_EXCEPTION)
         .and_then(|dir| {
            let rva = usize::try_from(dir.virtual_address.get(LittleEndian)).ok()?;
            let len = usize::try_from(dir.size.get(LittleEndian)).ok()?;
            (rva != 0 && len >= 12).then_some((image_base, image_base + rva, len))
         });

      let mut segments = Vec::new();
      for section in pe.section_table().iter() {
         let chars = section.characteristics.get(LittleEndian).0;
         if chars & IMAGE_SCN_MEM_READ.0 == 0 {
            continue;
         }
         let bytes = section.pe_data(data).map_err(parse)?;
         let rva = usize::try_from(section.virtual_address.get(LittleEndian)).map_err(address)?;
         let vsize = u64::from(section.virtual_size.get(LittleEndian));
         let memsz = vsize.max(bytes.len() as u64);
         segments.push(Segment {
            addr: image_base + rva,
            bytes: mapped(bytes, memsz).map_err(address)?,
            executable: chars & IMAGE_SCN_MEM_EXECUTE.0 != 0,
            writable: chars & IMAGE_SCN_MEM_WRITE.0 != 0,
         });
      }

      let build_id = pe
         .pdb_info()
         .ok()
         .flatten()
         .and_then(|info| BuildId::from_bytes(&info.guid()))
         .or_else(|| {
            let mut raw = [0u8; 16];
            raw[0..4].copy_from_slice(b"PE\0\0");
            raw[4..8].copy_from_slice(
               &pe.nt_headers()
                  .file_header()
                  .time_date_stamp
                  .get(LittleEndian)
                  .to_le_bytes(),
            );
            raw[8..12].copy_from_slice(
               &pe.nt_headers()
                  .optional_header()
                  .size_of_image()
                  .to_le_bytes(),
            );
            raw[12..16].copy_from_slice(
               &pe.nt_headers().optional_header().check_sum().to_le_bytes(),
            );
            BuildId::from_bytes(&raw)
         });

      Ok(Self {
         image: Image {
            path: path.to_owned(),
            build_id,
            segments,
            eh_frame_hdr: None,
            arm_exidx: None,
            pdata,
            pointer_width: 8,
         },
         machine,
      })
   }
}

pub enum BinaryFile<'a> {
   Elf(ElfFile<'a>),
   Pe(PeFile<'a>),
}

impl<'a> BinaryFile<'a> {
   pub fn parse(path: &str, data: &'a [u8]) -> Result<Self, FileError> {
      if data.starts_with(&pe::IMAGE_DOS_SIGNATURE.to_le_bytes()) {
         Ok(Self::Pe(PeFile::parse(path, data)?))
      } else {
         Ok(Self::Elf(ElfFile::parse(path, data)?))
      }
   }

   #[must_use]
   pub const fn machine(&self) -> Machine {
      match self {
         Self::Elf(file) => file.machine,
         Self::Pe(file) => file.machine,
      }
   }

   #[must_use]
   pub const fn image(&self) -> &Image<'a> {
      match self {
         Self::Elf(file) => &file.image,
         Self::Pe(file) => &file.image,
      }
   }
}

/// A segment as loaded. Only segments with `.bss` or relocations get copied,
/// which keeps the 100 MB host library from doubling in the site's wasm.
fn mapped(bytes: &[u8], size: u64) -> Result<Cow<'_, [u8]>, TryFromIntError> {
   let length = usize::try_from(size)?;
   if length == bytes.len() {
      return Ok(Cow::Borrowed(bytes));
   }
   let mut owned = bytes.to_vec();
   owned.resize(length, 0);
   Ok(Cow::Owned(owned))
}

fn plain_rela(bytes: &[u8], relative: u32) -> Vec<(usize, u64)> {
   bytes
      .as_chunks::<24>()
      .0
      .iter()
      .filter_map(|entry| {
         let word = |at: usize| u64::from_le_bytes(entry[at..at + 8].try_into().unwrap());
         let offset = usize::try_from(word(0)).ok()?;
         (word(8) & 0xFFFF_FFFF == u64::from(relative)).then_some((offset, word(16)))
      })
      .collect()
}

/// Writes the addends of `relative` relocations into the segments, as the
/// linker would at load.
fn apply_relocations<Elf>(
   path: &str,
   endian: Endianness,
   data: &[u8],
   sections: &SectionTable<'_, Elf>,
   relative: u32,
   segments: &mut [Segment<'_>],
) -> Result<(), FileError>
where
   Elf: FileHeader<Endian = Endianness>,
{
   for section in sections.iter() {
      let contents = || {
         section
            .data(endian, data)
            .map_err(|source| FileError::Parse {
               path: path.to_owned(),
               source,
            })
      };

      let relocs = match section.sh_type(endian) {
         elf::SHT_RELA => plain_rela(contents()?, relative),
         _ => continue,
      };

      for (offset, addend) in relocs {
         let segment = segments
            .iter_mut()
            .find(|segment| segment.contains(offset))
            .ok_or_else(|| FileError::Relocation {
               path: path.to_owned(),
               offset,
            })?;
         let at = offset - segment.addr;
         segment.bytes.to_mut()[at..at + 8].copy_from_slice(&addend.to_le_bytes());
      }
   }
   Ok(())
}
