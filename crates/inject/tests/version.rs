#![cfg(windows)]

use std::path::Path;

#[test]
fn updater_can_read_the_launchers_redirected_version() {
   let launcher = Path::new(env!("CARGO_BIN_EXE_phoenix-inject"));
   let expected = phoenix_updater::version::normalize(env!("NYAACORD_VERSION"));
   assert_eq!(
      phoenix_updater::pe::query_exe_version(launcher),
      Some(expected)
   );
}
