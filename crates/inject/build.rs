//! Embeds the `NyaaCord` version, optional Windows DLL and plugin bundle payloads,
//! and Win32 version and icon resources into `phoenix-inject`.

use std::{
   env,
   fmt::Write as _,
   fs,
   io::Read as _,
   path::{Path, PathBuf},
   process::Command,
};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

const SHA256_INIT: [u32; 8] = [
   0x6A09_E667,
   0xBB67_AE85,
   0x3C6E_F372,
   0xA54F_F53A,
   0x510E_527F,
   0x9B05_688C,
   0x1F83_D9AB,
   0x5BE0_CD19,
];

const SHA256_K: [u32; 64] = [
   0x428A_2F98, 0x7137_4491, 0xB5C0_FBCF, 0xE9B5_DBA5, 0x3956_C25B, 0x59F1_11F1, 0x923F_82A4,
   0xAB1C_5ED5, 0xD807_AA98, 0x1283_5B01, 0x2431_85BE, 0x550C_7DC3, 0x72BE_5D74, 0x80DE_B1FE,
   0x9BDC_06A7, 0xC19B_F174, 0xE49B_69C1, 0xEFBE_4786, 0x0FC1_9DC6, 0x240C_A1CC, 0x2DE9_2C6F,
   0x4A74_84AA, 0x5CB0_A9DC, 0x76F9_88DA, 0x983E_5152, 0xA831_C66D, 0xB003_27C8, 0xBF59_7FC7,
   0xC6E0_0BF3, 0xD5A7_9147, 0x06CA_6351, 0x1429_2967, 0x27B7_0A85, 0x2E1B_2138, 0x4D2C_6DFC,
   0x5338_0D13, 0x650A_7354, 0x766A_0ABB, 0x81C2_C92E, 0x9272_2C85, 0xA2BF_E8A1, 0xA81A_664B,
   0xC24B_8B70, 0xC76C_51A3, 0xD192_E819, 0xD699_0624, 0xF40E_3585, 0x106A_A070, 0x19A4_C116,
   0x1E37_6C08, 0x2748_774C, 0x34B0_BCB5, 0x391C_0CB3, 0x4ED8_AA4A, 0x5B9C_CA4F, 0x682E_6FF3,
   0x748F_82EE, 0x78A5_636F, 0x84C8_7814, 0x8CC7_0208, 0x90BE_FFFA, 0xA450_6CEB, 0xBEF9_A3F7,
   0xC671_78F2,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
   let mut schedule = [0_u32; 64];
   for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
      schedule[i] = u32::from_be_bytes(*chunk);
   }
   for i in 16..64 {
      let s0 = schedule[i - 15].rotate_right(7)
         ^ schedule[i - 15].rotate_right(18)
         ^ (schedule[i - 15] >> 3);
      let s1 = schedule[i - 2].rotate_right(17)
         ^ schedule[i - 2].rotate_right(19)
         ^ (schedule[i - 2] >> 10);
      schedule[i] = schedule[i - 16]
         .wrapping_add(s0)
         .wrapping_add(schedule[i - 7])
         .wrapping_add(s1);
   }

   let [
      mut h0,
      mut h1,
      mut h2,
      mut h3,
      mut h4,
      mut h5,
      mut h6,
      mut h7,
   ] = *state;
   for i in 0..64 {
      let s1 = h4.rotate_right(6) ^ h4.rotate_right(11) ^ h4.rotate_right(25);
      let ch = (h4 & h5) ^ ((!h4) & h6);
      let temp1 = h7
         .wrapping_add(s1)
         .wrapping_add(ch)
         .wrapping_add(SHA256_K[i])
         .wrapping_add(schedule[i]);
      let s0 = h0.rotate_right(2) ^ h0.rotate_right(13) ^ h0.rotate_right(22);
      let maj = (h0 & h1) ^ (h0 & h2) ^ (h1 & h2);
      let temp2 = s0.wrapping_add(maj);

      h7 = h6;
      h6 = h5;
      h5 = h4;
      h4 = h3.wrapping_add(temp1);
      h3 = h2;
      h2 = h1;
      h1 = h0;
      h0 = temp1.wrapping_add(temp2);
   }

   state[0] = state[0].wrapping_add(h0);
   state[1] = state[1].wrapping_add(h1);
   state[2] = state[2].wrapping_add(h2);
   state[3] = state[3].wrapping_add(h3);
   state[4] = state[4].wrapping_add(h4);
   state[5] = state[5].wrapping_add(h5);
   state[6] = state[6].wrapping_add(h6);
   state[7] = state[7].wrapping_add(h7);
}

fn sha256_file_hex(path: &Path) -> String {
   let mut file = fs::File::open(path)
      .unwrap_or_else(|err| panic!("opening {} for SHA-256: {err}", path.display()));
   let mut state = SHA256_INIT;
   let mut block = [0_u8; 64];
   let mut block_len: usize = 0;
   let mut total_bytes: u64 = 0;
   let mut buf = vec![0_u8; 64 * 1024];

   loop {
      let read = match file.read(&mut buf) {
         Ok(0) => break,
         Ok(n) => n,
         Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
         Err(err) => panic!("reading {} for SHA-256: {err}", path.display()),
      };
      let mut data = &buf[..read];
      total_bytes = total_bytes.wrapping_add(read as u64);

      if block_len > 0 {
         let take = (64 - block_len).min(data.len());
         block[block_len..block_len + take].copy_from_slice(&data[..take]);
         block_len += take;
         data = &data[take..];
         if block_len == 64 {
            sha256_compress(&mut state, &block);
            block_len = 0;
         }
      }

      let (chunks, rem) = data.as_chunks::<64>();
      for chunk in chunks {
         sha256_compress(&mut state, chunk);
      }
      if !rem.is_empty() {
         block[..rem.len()].copy_from_slice(rem);
         block_len = rem.len();
      }
   }

   let bit_len = total_bytes.wrapping_mul(8);
   block[block_len] = 0x80;
   block_len += 1;
   if block_len > 56 {
      block[block_len..64].fill(0);
      sha256_compress(&mut state, &block);
      block_len = 0;
   }
   block[block_len..56].fill(0);
   block[56..64].copy_from_slice(&bit_len.to_be_bytes());
   sha256_compress(&mut state, &block);

   let mut hex = String::with_capacity(64);
   for word in state {
      for byte in word.to_be_bytes() {
         let _ = write!(hex, "{byte:02x}");
      }
   }
   hex
}

fn emit_version() -> (String, bool) {
   println!("cargo:rerun-if-env-changed=NYAACORD_VERSION");
   let pkg_version = env!("CARGO_PKG_VERSION");
   let explicit = env::var("NYAACORD_VERSION").is_ok_and(|val| !val.trim().is_empty());
   let raw = env::var("NYAACORD_VERSION")
      .ok()
      .filter(|val| !val.trim().is_empty())
      .unwrap_or_else(|| pkg_version.to_owned());
   let trimmed = raw.trim();
   let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed).trim();
   let version = if stripped.is_empty() || stripped.contains(['\r', '\n']) {
      pkg_version
   } else {
      stripped
   };
   println!("cargo:rustc-env=NYAACORD_VERSION={version}");
   (version.to_owned(), explicit)
}

fn embedded_const(env_name: &str, const_name: &str, sha_const_name: &str) -> String {
   println!("cargo:rerun-if-env-changed={env_name}");
   let Ok(raw) = env::var(env_name) else {
      return format!(
         "pub const {const_name}: &[u8] = &[];\npub const {sha_const_name}: &str = {EMPTY_SHA256:?};\n"
      );
   };
   let trimmed = raw.trim();
   if trimmed.is_empty() {
      return format!(
         "pub const {const_name}: &[u8] = &[];\npub const {sha_const_name}: &str = {EMPTY_SHA256:?};\n"
      );
   }
   let path = PathBuf::from(trimmed);
   let canon = fs::canonicalize(&path)
      .unwrap_or_else(|err| panic!("{env_name} points to unreadable file {trimmed:?}: {err}"));
   assert!(
      canon.is_file(),
      "{env_name} must point to a regular file: {}",
      canon.display()
   );
   println!("cargo:rerun-if-changed={}", canon.display());
   let digest = sha256_file_hex(&canon);
   format!(
      "pub const {const_name}: &[u8] = include_bytes!({:?});\npub const {sha_const_name}: &str = {digest:?};\n",
      canon.to_string_lossy()
   )
}

fn emit_embedded_assets(out_dir: &Path) {
   let mut src = String::new();
   src.push_str(&embedded_const(
      "NYAACORD_EMBED_DLL",
      "EMBEDDED_DLL",
      "EMBEDDED_DLL_SHA256",
   ));
   src.push_str(&embedded_const(
      "NYAACORD_EMBED_PLUGINS",
      "EMBEDDED_PLUGINS",
      "EMBEDDED_PLUGINS_SHA256",
   ));
   let out_file = out_dir.join("embedded_assets.rs");
   fs::write(&out_file, src).expect("write embedded_assets.rs");
}

fn parse_win32_version(version: &str) -> [u16; 4] {
   let core = version.split(['-', '+']).next().unwrap_or("");
   let mut parts = [0_u16; 4];
   for (slot, seg) in parts.iter_mut().zip(core.split('.')) {
      if let Ok(num) = seg.parse::<u16>() {
         *slot = num;
      }
   }
   parts
}

fn escape_rc_string(value: &str) -> String {
   value.replace('\\', "\\\\").replace('"', "\"\"")
}

fn append_version_rc(rc: &mut String, version: &str) {
   let [major, minor, patch, build] = parse_win32_version(version);
   let ver = escape_rc_string(version);
   let _ = writeln!(
      rc,
      "1 VERSIONINFO\n\
       FILEVERSION {major},{minor},{patch},{build}\n\
       PRODUCTVERSION {major},{minor},{patch},{build}\n\
       FILEFLAGSMASK 0x3f\n\
       FILEFLAGS 0x0\n\
       FILEOS 0x40004\n\
       FILETYPE 0x1\n\
       FILESUBTYPE 0x0\n\
       BEGIN\n\
          BLOCK \"StringFileInfo\"\n\
          BEGIN\n\
             BLOCK \"040904B0\"\n\
             BEGIN\n\
                VALUE \"FileDescription\", \"NyaaCord\\0\"\n\
                VALUE \"ProductName\", \"NyaaCord\\0\"\n\
                VALUE \"InternalName\", \"NyaaCord\\0\"\n\
                VALUE \"OriginalFilename\", \"NyaaCord.exe\\0\"\n\
                VALUE \"FileVersion\", \"{ver}\\0\"\n\
                VALUE \"ProductVersion\", \"{ver}\\0\"\n\
             END\n\
          END\n\
          BLOCK \"VarFileInfo\"\n\
          BEGIN\n\
             VALUE \"Translation\", 0x0409, 1200\n\
          END\n\
       END"
   );
}

enum RcStatus {
   Compiled,
   MissingCompiler,
   Failed(&'static str),
}

fn run_rc_compiler(rc_path: &Path, res_path: &Path) -> RcStatus {
   match Command::new("llvm-rc")
      .args(["/no-preprocess", "/FO"])
      .arg(res_path)
      .arg(rc_path)
      .status()
   {
      Ok(status) if status.success() => return RcStatus::Compiled,
      Ok(_) => return RcStatus::Failed("llvm-rc exited with an error"),
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {},
      Err(_) => return RcStatus::Failed("failed to invoke llvm-rc"),
   }

   match Command::new("rc.exe")
      .args(["/nologo", "/fo"])
      .arg(res_path)
      .arg(rc_path)
      .status()
   {
      Ok(status) if status.success() => RcStatus::Compiled,
      Ok(_) => RcStatus::Failed("rc.exe exited with an error"),
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => RcStatus::MissingCompiler,
      Err(_) => RcStatus::Failed("failed to invoke rc.exe"),
   }
}

fn cvtres_to_obj(obj_path: &Path, res_files: &[&Path]) -> bool {
   let mut cmd = Command::new("llvm-cvtres");
   cmd.arg("/machine:x64")
      .arg(format!("/out:{}", obj_path.display()));
   for res in res_files {
      cmd.arg(res);
   }
   cmd.status().is_ok_and(|s| s.success()) && obj_path.is_file()
}

fn link_artifact(path: &Path) {
   println!("cargo:rustc-link-arg-bin=phoenix-inject={}", path.display());
}

fn link_res_files(obj_path: &Path, res_files: &[&Path]) {
   if cvtres_to_obj(obj_path, res_files) {
      link_artifact(obj_path);
   } else {
      for res in res_files {
         link_artifact(res);
      }
   }
}

fn compile_version_res(out_dir: &Path, version: &str, required: bool) -> Option<PathBuf> {
   let mut version_rc = String::new();
   append_version_rc(&mut version_rc, version);
   let version_rc_path = out_dir.join("nyaacord_version.rc");
   let version_res_path = out_dir.join("nyaacord_version.res");
   fs::write(&version_rc_path, version_rc).expect("write nyaacord_version.rc");

   match run_rc_compiler(&version_rc_path, &version_res_path) {
      RcStatus::Compiled => Some(version_res_path),
      RcStatus::MissingCompiler if !required => {
         println!(
            "cargo:warning=skipping Windows VS_VERSION_INFO resource because neither llvm-rc nor \
             rc.exe is on PATH"
         );
         None
      },
      RcStatus::MissingCompiler => {
         panic!("failed to compile Windows version resource: neither llvm-rc nor rc.exe found")
      },
      RcStatus::Failed(reason) => panic!("failed to compile Windows version resource: {reason}"),
   }
}

fn compile_windows_resources(out_dir: &Path, version: &str, explicit_version: bool) {
   println!("cargo:rerun-if-env-changed=NYAACORD_ICON_RES");
   println!("cargo:rerun-if-env-changed=NYAACORD_ICON_ICO");

   let icon_res_env = env::var("NYAACORD_ICON_RES")
      .ok()
      .map(|raw| raw.trim().to_owned())
      .filter(|raw| !raw.is_empty());
   let icon_ico_env = env::var("NYAACORD_ICON_ICO")
      .ok()
      .map(|raw| raw.trim().to_owned())
      .filter(|raw| !raw.is_empty());

   if let Some(raw_res) = icon_res_env {
      let icon_res = fs::canonicalize(&raw_res)
         .unwrap_or_else(|err| panic!("NYAACORD_ICON_RES unreadable ({raw_res:?}): {err}"));
      println!("cargo:rerun-if-changed={}", icon_res.display());

      let Some(version_res) = compile_version_res(out_dir, version, explicit_version) else {
         link_artifact(&icon_res);
         return;
      };
      let is_res = icon_res
         .extension()
         .is_some_and(|ext| ext.eq_ignore_ascii_case("res"));
      if is_res {
         link_res_files(
            &out_dir.join("nyaacord_res.obj"),
            &[&icon_res, &version_res],
         );
      } else {
         link_artifact(&icon_res);
         link_res_files(&out_dir.join("nyaacord_version.obj"), &[&version_res]);
      }
      return;
   }

   if let Some(raw_ico) = icon_ico_env {
      let ico = fs::canonicalize(&raw_ico)
         .unwrap_or_else(|err| panic!("NYAACORD_ICON_ICO unreadable ({raw_ico:?}): {err}"));
      assert!(
         ico.is_file(),
         "NYAACORD_ICON_ICO is not a regular file: {}",
         ico.display()
      );
      println!("cargo:rerun-if-changed={}", ico.display());

      let ico_rc_path = ico
         .to_string_lossy()
         .replace('\\', "/")
         .replace('"', "\"\"");
      let icon_rc_path = out_dir.join("nyaacord_icon.rc");
      let icon_res_path = out_dir.join("nyaacord_icon.res");
      fs::write(&icon_rc_path, format!("1 ICON \"{ico_rc_path}\"\n"))
         .expect("write nyaacord_icon.rc");

      match run_rc_compiler(&icon_rc_path, &icon_res_path) {
         RcStatus::Compiled => {},
         RcStatus::MissingCompiler => {
            panic!("failed to compile Windows icon resource: neither llvm-rc nor rc.exe found")
         },
         RcStatus::Failed(reason) => panic!("failed to compile Windows icon resource: {reason}"),
      }
      let version_res = compile_version_res(out_dir, version, true).expect("version resource");
      link_res_files(
         &out_dir.join("nyaacord_res.obj"),
         &[&icon_res_path, &version_res],
      );
      return;
   }

   if let Some(version_res) = compile_version_res(out_dir, version, explicit_version) {
      link_res_files(&out_dir.join("nyaacord_version.obj"), &[&version_res]);
   }
}

fn emit_expect_client() {
   println!("cargo:rerun-if-env-changed=NYAACORD_EXPECT_CLIENT");
   if let Ok(raw) = env::var("NYAACORD_EXPECT_CLIENT") {
      let trimmed = raw.trim();
      if !trimmed.is_empty() {
         println!("cargo:rustc-env=NYAACORD_EXPECT_CLIENT={trimmed}");
      }
   }
}

fn main() {
   let (version, explicit_version) = emit_version();
   emit_expect_client();
   let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set"));
   emit_embedded_assets(&out_dir);

   if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
      compile_windows_resources(&out_dir, &version, explicit_version);
   }
}
