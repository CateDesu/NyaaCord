#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

#[cfg(any(windows, test))]
use super::Mode;

#[cfg(windows)]
pub const CANARY_USAGE: &str = r"Usage: NyaaCord-x86_64.exe [options] [-- Discord arguments]

Windows Canary installs to %LOCALAPPDATA%\NyaaCord Canary with separate shortcuts and data.
Use a new Canary package to update. Stable updates and rollback are unavailable.

Options:
  --install-only        Install without launching
  --uninstall           Remove only the Canary install and shortcuts
  --no-runtime          Launch without plugins
  --quiet, -q           Suppress status messages and modal dialogs
  --version             Print NyaaCord version
  --help, -h            Show this help message";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Channel {
   Stable,
   Canary,
}

pub fn current() -> Channel {
   match option_env!("NYAACORD_CHANNEL") {
      Some("canary") => Channel::Canary,
      _ => Channel::Stable,
   }
}

impl Channel {
   pub const fn name(self) -> &'static str {
      match self {
         Self::Stable => "NyaaCord",
         Self::Canary => "NyaaCord Canary",
      }
   }

   #[cfg(any(windows, test))]
   pub fn profile(self, local: &Path) -> Option<[(&'static str, PathBuf); 3]> {
      if self == Self::Stable {
         return None;
      }
      let data = local.join("NyaaCord Canary Data");
      Some([
         ("PHOENIX_HOME", data.join("sunbird")),
         ("LIBDISCORD_ROAMING_DIR", data.join("roaming")),
         ("LIBDISCORD_DATA_DIR", data),
      ])
   }

   #[cfg(any(windows, test))]
   pub fn validate(self, mode: &Mode) -> misstep::Result<()> {
      if self == Self::Stable {
         return Ok(());
      }
      match mode {
         Mode::CheckUpdate { .. }
         | Mode::Update { .. }
         | Mode::BackgroundUpdate
         | Mode::Rollback { .. } => {
            misstep::bail!("Windows Canary requires a new local package to update or roll back")
         },
         Mode::Launch {
            explicit_dll: Some(_),
            ..
         }
         | Mode::Launch {
            target_exe: Some(_),
            ..
         } => {
            misstep::bail!("Windows Canary requires its bundled client and runtime")
         },
         _ => Ok(()),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn canary_keeps_its_profile_outside_both_installs() {
      let local = Path::new("local");
      let stable = local.join(Channel::Stable.name());
      let canary = local.join(Channel::Canary.name());
      assert_eq!(stable, local.join("NyaaCord"));
      assert_eq!(canary, local.join("NyaaCord Canary"));
      assert!(Channel::Stable.profile(local).is_none());
      let profile = Channel::Canary.profile(local).unwrap();
      let data = local.join("NyaaCord Canary Data");
      assert_eq!(
         profile,
         [
            ("PHOENIX_HOME", data.join("sunbird")),
            ("LIBDISCORD_ROAMING_DIR", data.join("roaming")),
            ("LIBDISCORD_DATA_DIR", data),
         ]
      );
      for (_, path) in profile {
         assert!(!path.starts_with(&stable));
         assert!(!path.starts_with(&canary));
         assert!(!path.starts_with(local.join("DiscordPhoenix")));
      }
   }

   #[test]
   fn canary_refuses_stable_update_and_client_paths_before_dispatch() {
      for args in [
         &["--check-update"][..],
         &["--update", "--force", "--target", "NyaaCord.exe"],
         &["--rollback"],
         &["--rollback", "--target", "NyaaCord.exe"],
         &["--background-update"],
         &["--target-exe", "Discord.exe"],
         &["custom.dll"],
      ] {
         let mode = crate::parse_args(args.iter().map(std::ffi::OsString::from))
            .unwrap()
            .mode;
         assert!(Channel::Canary.validate(&mode).is_err(), "{args:?}");
         assert!(Channel::Stable.validate(&mode).is_ok());
      }
      for mode in [
         Mode::InstallOnly,
         Mode::Uninstall,
         Mode::Version,
         Mode::Help,
      ] {
         assert!(Channel::Canary.validate(&mode).is_ok());
      }
   }
}
