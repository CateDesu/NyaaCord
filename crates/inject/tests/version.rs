#![cfg(windows)]

use std::path::Path;

#[test]
fn updater_can_read_the_launchers_redirected_version() {
   let launcher = Path::new(env!("CARGO_BIN_EXE_phoenix-inject"));
   let expected = phoenix_updater::version::normalize(env!("NYAACORD_VERSION"));
   assert_eq!(
      phoenix_updater::pe::query_exe_version(launcher),
      Some(expected.clone())
   );
   assert_eq!(
      phoenix_updater::pe::query_stable_version(launcher),
      (option_env!("NYAACORD_CHANNEL") != Some("canary")).then_some(expected)
   );
}

#[test]
fn rollback_checks_the_compiled_channel_of_the_staged_launcher() {
   use std::{env, fs, process};

   let dir = env::temp_dir().join(format!("nyaacord-channel-{}", process::id()));
   fs::create_dir(&dir).unwrap();
   let target = dir.join("NyaaCord.exe");
   let backup = phoenix_updater::previous_path(&target);
   let launcher = Path::new(env!("CARGO_BIN_EXE_phoenix-inject"));
   fs::write(&target, b"original").unwrap();
   fs::copy(launcher, &backup).unwrap();
   let result = phoenix_updater::rollback(&target);
   if option_env!("NYAACORD_CHANNEL") == Some("canary") {
      assert!(matches!(result, Err(phoenix_updater::Error::InvalidExecutable { .. })));
      assert_eq!(fs::read(&target).unwrap(), b"original");
   } else {
      assert_eq!(result.unwrap(), backup);
      assert_eq!(fs::read(&target).unwrap(), fs::read(launcher).unwrap());
   }
   assert_eq!(fs::read(&backup).unwrap(), fs::read(launcher).unwrap());
   fs::remove_dir_all(dir).unwrap();
}
