#![cfg(unix)]

use std::{
   collections::HashMap,
   fs::{self, Permissions},
   io::{BufRead, BufReader, Write},
   net::TcpListener,
   os::unix::fs::{MetadataExt, PermissionsExt},
   path::{Path, PathBuf},
   process::Command,
   sync::{
      Arc,
      atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
   },
   thread,
   time::Duration,
};

use phoenix_updater::{
   CheckResult, Config, Error, ReleaseInfo, apply_update, check_latest, http, previous_path,
   rollback, sha256, verify_appimage,
};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
   path: PathBuf,
}

impl TempDir {
   fn new(label: &str) -> Self {
      let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir().join(format!(
         "phoenix-updater-test-{label}-{}-{seq}",
         std::process::id()
      ));
      let _ = fs::remove_dir_all(&path);
      fs::create_dir_all(&path).expect("create temp test dir");
      Self { path }
   }

   fn path(&self) -> &Path {
      &self.path
   }
}

impl Drop for TempDir {
   fn drop(&mut self) {
      let _ = fs::set_permissions(&self.path, Permissions::from_mode(0o755));
      let _ = fs::remove_dir_all(&self.path);
   }
}

/// Builds a minimal static Linux x86 64 ELF executable with `AppImage` type 2
/// magic and a `SquashFS` `hsqs` superblock at offset 256.
fn build_fake_appimage(payload: &[u8], exit_code: u8) -> Vec<u8> {
   const OFFSET: usize = 256;
   let mut buf = vec![0_u8; OFFSET];

   // ELF64 header with AppImage type 2 signature at e_ident[8..11].
   buf[0..4].copy_from_slice(b"\x7fELF");
   buf[4] = 2; // 64 bit
   buf[5] = 1; // little endian
   buf[6] = 1; // ELF version
   buf[7] = 0; // System V ABI
   buf[8..11].copy_from_slice(b"AI\x02");
   buf[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
   buf[18..20].copy_from_slice(&62_u16.to_le_bytes()); // EM_X86_64
   buf[20..24].copy_from_slice(&1_u32.to_le_bytes()); // EV_CURRENT
   buf[24..32].copy_from_slice(&0x0040_0078_u64.to_le_bytes()); // e_entry
   buf[32..40].copy_from_slice(&64_u64.to_le_bytes()); // e_phoff
   buf[52..54].copy_from_slice(&64_u16.to_le_bytes()); // e_ehsize
   buf[54..56].copy_from_slice(&56_u16.to_le_bytes()); // e_phentsize
   buf[56..58].copy_from_slice(&1_u16.to_le_bytes()); // e_phnum

   // Single PT_LOAD segment mapping bytes 0..256 at 0x400000.
   let ph = 64;
   buf[ph..ph + 4].copy_from_slice(&1_u32.to_le_bytes()); // PT_LOAD
   buf[ph + 4..ph + 8].copy_from_slice(&5_u32.to_le_bytes()); // PF_R | PF_X
   buf[ph + 8..ph + 16].copy_from_slice(&0_u64.to_le_bytes()); // p_offset
   buf[ph + 16..ph + 24].copy_from_slice(&0x0040_0000_u64.to_le_bytes()); // p_vaddr
   buf[ph + 24..ph + 32].copy_from_slice(&0x0040_0000_u64.to_le_bytes()); // p_paddr
   buf[ph + 32..ph + 40].copy_from_slice(&(OFFSET as u64).to_le_bytes()); // p_filesz
   buf[ph + 40..ph + 48].copy_from_slice(&(OFFSET as u64).to_le_bytes()); // p_memsz
   buf[ph + 48..ph + 56].copy_from_slice(&0x1000_u64.to_le_bytes()); // p_align

   // Machine code at 0x400078: write(1, "256\n", 4); exit(exit_code);
   let code: [u8; 40] = [
      0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
      0xBF, 0x01, 0x00, 0x00, 0x00, // mov edi, 1
      0x48, 0x8D, 0x35, 0x17, 0x00, 0x00, 0x00, // lea rsi, [rip + 23] -> 0x4000a0
      0xBA, 0x04, 0x00, 0x00, 0x00, // mov edx, 4
      0x0F, 0x05, // syscall
      0xB8, 0x3C, 0x00, 0x00, 0x00, // mov eax, 60
      0xBF, exit_code, 0x00, 0x00, 0x00, // mov edi, exit_code
      0x0F, 0x05, // syscall
      0x90, 0x90, 0x90, 0x90, // pad to 0x4000a0
   ];
   buf[0x78..0x78 + code.len()].copy_from_slice(&code);
   buf[0xA0..0xA4].copy_from_slice(b"256\n");

   // SquashFS superblock magic followed by caller payload.
   buf.extend_from_slice(b"hsqs");
   buf.extend_from_slice(payload);
   buf
}

fn sha256_bytes(data: &[u8]) -> String {
   let mut hasher = sha256::Hasher::new();
   hasher.update(data);
   hasher.finalize_hex()
}

#[derive(Clone)]
struct MockResponse {
   status: u16,
   reason: &'static str,
   content_type: &'static str,
   location: Option<String>,
   body: Vec<u8>,
}

impl MockResponse {
   const fn ok(content_type: &'static str, body: Vec<u8>) -> Self {
      Self {
         status: 200,
         reason: "OK",
         content_type,
         location: None,
         body,
      }
   }

   const fn redirect(location: String, body: Vec<u8>) -> Self {
      Self {
         status: 302,
         reason: "Found",
         content_type: "text/html",
         location: Some(location),
         body,
      }
   }
}

struct MockServer {
   base_url: String,
   hits: Arc<HashMap<String, AtomicUsize>>,
   stop: Arc<AtomicBool>,
   handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
   fn start(routes: HashMap<String, MockResponse>) -> Self {
      let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
      let addr = listener.local_addr().expect("local addr");
      listener
         .set_nonblocking(true)
         .expect("set nonblocking listener");

      let hits: Arc<HashMap<String, AtomicUsize>> = Arc::new(
         routes
            .keys()
            .map(|k| (k.clone(), AtomicUsize::new(0)))
            .collect(),
      );
      let hits_clone = Arc::clone(&hits);
      let stop = Arc::new(AtomicBool::new(false));
      let stop_clone = Arc::clone(&stop);

      let handle = thread::spawn(move || {
         while !stop_clone.load(Ordering::Acquire) {
            match listener.accept() {
               Ok((mut stream, _)) => {
                  let _ = stream.set_nonblocking(false);
                  let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                  let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                  let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                  let mut request_line = String::new();
                  if reader.read_line(&mut request_line).is_err() {
                     continue;
                  }
                  loop {
                     let mut header = String::new();
                     match reader.read_line(&mut header) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if header == "\r\n" || header == "\n" => break,
                        Ok(_) => {},
                     }
                  }

                  let path = request_line
                     .split_whitespace()
                     .nth(1)
                     .unwrap_or("/")
                     .to_owned();
                  if let Some(counter) = hits_clone.get(&path) {
                     counter.fetch_add(1, Ordering::AcqRel);
                  }

                  let resp = routes.get(&path).cloned().unwrap_or_else(|| MockResponse {
                     status: 404,
                     reason: "Not Found",
                     content_type: "text/plain",
                     location: None,
                     body: b"not found".to_vec(),
                  });

                  let mut head = format!(
                     "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: \
                      close\r\n",
                     resp.status,
                     resp.reason,
                     resp.content_type,
                     resp.body.len()
                  );
                  if let Some(loc) = &resp.location {
                     head.push_str("Location: ");
                     head.push_str(loc);
                     head.push_str("\r\n");
                  }
                  head.push_str("\r\n");
                  let _ = stream.write_all(head.as_bytes());
                  let _ = stream.write_all(&resp.body);
                  let _ = stream.flush();
               },
               Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                  thread::sleep(Duration::from_millis(5));
               },
               Err(_) => break,
            }
         }
      });

      Self {
         base_url: format!("http://{addr}"),
         hits,
         stop,
         handle: Some(handle),
      }
   }

   fn url(&self, path: &str) -> String {
      format!("{}{path}", self.base_url)
   }

   fn hits(&self, path: &str) -> usize {
      self.hits.get(path).map_or(0, |c| c.load(Ordering::Acquire))
   }
}

impl Drop for MockServer {
   fn drop(&mut self) {
      self.stop.store(true, Ordering::Release);
      if let Some(handle) = self.handle.take() {
         let _ = handle.join();
      }
   }
}

fn test_config(api_url: String) -> Config {
   Config {
      repo: "CateDesu/NyaaCord".to_owned(),
      api_url: Some(api_url),
      connect_timeout_ms: 5_000,
      stall_timeout_secs: 10,
   }
}

#[test]
fn check_up_to_date_and_available_via_asset_digest() {
   let v2_bytes = build_fake_appimage(b"version-2-payload", 0);
   let v2_sha = sha256_bytes(&v2_bytes);

   let mut routes = HashMap::new();
   let listener_server = MockServer::start(HashMap::new());
   let dummy_url = listener_server.url("/dl/NyaaCord-x86_64.AppImage");
   let release_json = serde_json::json!({
      "tag_name": "v0.2.0",
      "draft": false,
      "html_url": "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0",
      "assets": [
         {
            "name": "NyaaCord-x86_64.AppImage",
            "browser_download_url": dummy_url,
            "size": v2_bytes.len(),
            "digest": format!("sha256:{v2_sha}")
         }
      ]
   });
   routes.insert(
      "/latest".to_owned(),
      MockResponse::ok("application/json", release_json.to_string().into_bytes()),
   );
   let server = MockServer::start(routes);
   let cfg = test_config(server.url("/latest"));

   let up_to_date = check_latest("0.2.0", &cfg).expect("check up to date");
   assert_eq!(
      up_to_date,
      CheckResult::UpToDate {
         current: "0.2.0".to_owned(),
         latest: "0.2.0".to_owned(),
      }
   );

   let available = check_latest("0.1.9", &cfg).expect("check available");
   match available {
      CheckResult::Available(info) => {
         assert_eq!(info.version, "0.2.0");
         assert_eq!(info.tag_name, "v0.2.0");
         assert_eq!(info.asset_name, "NyaaCord-x86_64.AppImage");
         assert_eq!(info.sha256, v2_sha);
         assert_eq!(info.size, v2_bytes.len() as u64);
      },
      CheckResult::UpToDate { .. } => panic!("expected available release"),
   }

   let legacy = check_latest("2026.11.26.0843-7f5c2ee", &cfg).expect("legacy replaced");
   assert!(matches!(legacy, CheckResult::Available(_)));
}

#[test]
fn check_available_via_sha256sums_fallback() {
   let v2_bytes = build_fake_appimage(b"sums-fallback", 0);
   let v2_sha = sha256_bytes(&v2_bytes);

   let sums_body = format!("{v2_sha}  NyaaCord-x86_64.AppImage\n");
   let mut sums_routes = HashMap::new();
   sums_routes.insert(
      "/SHA256SUMS.txt".to_owned(),
      MockResponse::ok("text/plain", sums_body.into_bytes()),
   );
   let sums_server = MockServer::start(sums_routes);

   let release_json = serde_json::json!({
      "tag_name": "v0.3.0",
      "draft": false,
      "html_url": "https://github.com/CateDesu/NyaaCord/releases/tag/v0.3.0",
      "assets": [
         {
            "name": "NyaaCord-x86_64.AppImage",
            "browser_download_url": sums_server.url("/asset.AppImage"),
            "size": v2_bytes.len()
         },
         {
            "name": "SHA256SUMS.txt",
            "browser_download_url": sums_server.url("/SHA256SUMS.txt"),
            "size": 100
         }
      ]
   });

   let mut api_routes = HashMap::new();
   api_routes.insert(
      "/latest".to_owned(),
      MockResponse::ok("application/json", release_json.to_string().into_bytes()),
   );
   let api_server = MockServer::start(api_routes);

   let res = check_latest("0.2.0", &test_config(api_server.url("/latest")))
      .expect("check via SHA256SUMS.txt");
   match res {
      CheckResult::Available(info) => {
         assert_eq!(info.sha256, v2_sha);
         assert_eq!(info.version, "0.3.0");
      },
      CheckResult::UpToDate { .. } => panic!("expected available release"),
   }
   assert_eq!(sums_server.hits("/SHA256SUMS.txt"), 1);
}

#[test]
fn check_rejects_draft_and_missing_checksum() {
   let draft_json = serde_json::json!({
      "tag_name": "v9.0.0",
      "draft": true,
      "html_url": "https://github.com/CateDesu/NyaaCord/releases/tag/v9.0.0",
      "assets": []
   });
   let no_sum_json = serde_json::json!({
      "tag_name": "v9.0.0",
      "draft": false,
      "html_url": "https://github.com/CateDesu/NyaaCord/releases/tag/v9.0.0",
      "assets": [
         {
            "name": "NyaaCord-x86_64.AppImage",
            "browser_download_url": "https://github.com/CateDesu/NyaaCord/releases/download/v9.0.0/NyaaCord-x86_64.AppImage",
            "size": 1024
         }
      ]
   });

   let mut routes = HashMap::new();
   routes.insert(
      "/draft".to_owned(),
      MockResponse::ok("application/json", draft_json.to_string().into_bytes()),
   );
   routes.insert(
      "/nosum".to_owned(),
      MockResponse::ok("application/json", no_sum_json.to_string().into_bytes()),
   );
   let server = MockServer::start(routes);

   let err =
      check_latest("0.1.0", &test_config(server.url("/draft"))).expect_err("draft must fail");
   assert!(matches!(err, Error::DraftRelease { .. }));

   let err = check_latest("0.1.0", &test_config(server.url("/nosum")))
      .expect_err("missing checksum must fail");
   assert!(matches!(err, Error::MissingChecksum { .. }));
}

#[test]
fn verifies_fake_appimage_and_rejects_bad_images() {
   let dir = TempDir::new("verify");
   let good = build_fake_appimage(b"valid-squashfs-data", 0);
   let good_sha = sha256_bytes(&good);
   let good_path = dir.path().join("good.AppImage");
   fs::write(&good_path, &good).expect("write good appimage");

   verify_appimage(&good_path, Some(good.len() as u64), Some(&good_sha))
      .expect("valid appimage should pass");

   assert!(matches!(
      verify_appimage(&good_path, Some(123), None),
      Err(Error::SizeMismatch { .. })
   ));
   assert!(matches!(
      verify_appimage(&good_path, None, Some(&"0".repeat(64))),
      Err(Error::ChecksumMismatch { .. })
   ));

   let mut bad_magic = good.clone();
   bad_magic[8..11].copy_from_slice(b"XXX");
   let bad_magic_path = dir.path().join("bad_magic.AppImage");
   fs::write(&bad_magic_path, &bad_magic).expect("write bad magic");
   assert!(matches!(
      verify_appimage(&bad_magic_path, None, None),
      Err(Error::InvalidAppImage { .. })
   ));

   let mut bad_hsqs = good;
   bad_hsqs[256..260].copy_from_slice(b"NOPE");
   let bad_hsqs_path = dir.path().join("bad_hsqs.AppImage");
   fs::write(&bad_hsqs_path, &bad_hsqs).expect("write bad hsqs");
   assert!(matches!(
      verify_appimage(&bad_hsqs_path, None, None),
      Err(Error::InvalidAppImage { .. })
   ));

   let failing_exec = build_fake_appimage(b"fail-exit", 1);
   let fail_path = dir.path().join("fail_exec.AppImage");
   fs::write(&fail_path, &failing_exec).expect("write failing exec");
   assert!(matches!(
      verify_appimage(&fail_path, None, None),
      Err(Error::InvalidAppImage { .. })
   ));
}

#[test]
fn atomic_upgrade_through_redirect_creates_previous_and_rolls_back() {
   let dir = TempDir::new("upgrade");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let v1 = build_fake_appimage(b"version-1-image", 0);
   let v2 = build_fake_appimage(b"version-2-image-longer-payload", 0);
   let v2_sha = sha256_bytes(&v2);

   fs::write(&target, &v1).expect("write v1 target");

   let mut final_routes = HashMap::new();
   final_routes.insert(
      "/final/v2.AppImage".to_owned(),
      MockResponse::ok("application/octet-stream", v2.clone()),
   );
   let final_server = MockServer::start(final_routes);

   let mut redirect_routes = HashMap::new();
   redirect_routes.insert(
      "/download/v2.AppImage".to_owned(),
      MockResponse::redirect(
         final_server.url("/final/v2.AppImage"),
         b"<html><body>You are being redirected</body></html>".to_vec(),
      ),
   );
   let redirect_server = MockServer::start(redirect_routes);

   let release = ReleaseInfo {
      version: "0.2.0".to_owned(),
      tag_name: "v0.2.0".to_owned(),
      asset_name: "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: redirect_server.url("/download/v2.AppImage"),
      size: v2.len() as u64,
      sha256: v2_sha,
      release_url: "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0".to_owned(),
   };
   let cfg = test_config(redirect_server.url("/unused"));

   let mut progress_seen = Vec::new();
   let outcome = apply_update(&release, &target, &cfg, &mut |done, total| {
      progress_seen.push((done, total));
   })
   .expect("apply update");

   assert_eq!(outcome.target, target);
   assert_eq!(outcome.previous, Some(previous_path(&target)));
   assert_eq!(outcome.version, "0.2.0");
   assert!(
      progress_seen
         .last()
         .is_some_and(|&(done, total)| done == v2.len() as u64 && total == Some(v2.len() as u64))
   );

   assert_eq!(fs::read(&target).expect("read upgraded target"), v2);
   let prev = previous_path(&target);
   assert_eq!(fs::read(&prev).expect("read previous backup"), v1);

   let entries: Vec<String> = fs::read_dir(dir.path())
      .expect("read dir")
      .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
      .collect();
   assert_eq!(entries.len(), 2, "unexpected temp files left: {entries:?}");

   let replacement = dir.path().join("replacement");
   fs::write(
      &replacement,
      build_fake_appimage(b"another installed release", 0),
   )
   .expect("stage replacement");
   let concurrent = apply_update(&release, &target, &cfg, &mut |_, _| {
      if replacement.exists() {
         fs::rename(&replacement, &target).expect("replace target during download");
      }
   });
   assert!(concurrent.is_err());
   assert_eq!(
      fs::read(&target).unwrap(),
      build_fake_appimage(b"another installed release", 0)
   );
   assert_eq!(fs::read(&prev).unwrap(), v1);

   fs::write(&target, &v2).expect("restore v2 fixture");
   fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
   let retry = apply_update(&release, &target, &cfg, &mut |_, _| {}).expect("repeat update");
   assert_ne!(
      fs::metadata(&target).unwrap().permissions().mode() & 0o100,
      0
   );
   assert_eq!(retry.previous.as_ref(), Some(&prev));
   assert_eq!(fs::read(&prev).expect("backup after retry"), v1);

   let restored_from = rollback(&target).expect("rollback to v1");
   assert_eq!(restored_from, prev);
   assert_eq!(fs::read(&target).expect("read rolled back target"), v1);
   assert!(prev.exists(), "backup file should remain intact");
   rollback(&target).expect("repeat rollback");
   apply_update(&release, &target, &cfg, &mut |_, _| {}).expect("update after rollback");
   assert_eq!(fs::read(&prev).expect("backup after reapplying"), v1);
   assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn corrupt_download_fails_without_touching_target() {
   let dir = TempDir::new("corrupt");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let v1 = build_fake_appimage(b"original-v1", 0);
   fs::write(&target, &v1).expect("write v1");

   let v2 = build_fake_appimage(b"downloaded-v2", 0);
   let junk = b"not an appimage at all".to_vec();
   let junk_sha = sha256_bytes(&junk);

   let mut routes = HashMap::new();
   routes.insert(
      "/v2".to_owned(),
      MockResponse::ok("application/octet-stream", v2.clone()),
   );
   routes.insert(
      "/junk".to_owned(),
      MockResponse::ok("application/octet-stream", junk.clone()),
   );
   let server = MockServer::start(routes);
   let cfg = test_config(server.url("/unused"));

   let bad_hash_release = ReleaseInfo {
      version: "0.2.0".to_owned(),
      tag_name: "v0.2.0".to_owned(),
      asset_name: "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: server.url("/v2"),
      size: v2.len() as u64,
      sha256: "f".repeat(64),
      release_url: "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0".to_owned(),
   };
   let err = apply_update(&bad_hash_release, &target, &cfg, &mut |_, _| {})
      .expect_err("hash mismatch must fail");
   assert!(matches!(err, Error::ChecksumMismatch { .. }));
   assert_eq!(fs::read(&target).expect("target intact"), v1);
   assert!(!previous_path(&target).exists());

   let bad_image_release = ReleaseInfo {
      version: "0.2.0".to_owned(),
      tag_name: "v0.2.0".to_owned(),
      asset_name: "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: server.url("/junk"),
      size: junk.len() as u64,
      sha256: junk_sha,
      release_url: "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0".to_owned(),
   };
   let err = apply_update(&bad_image_release, &target, &cfg, &mut |_, _| {})
      .expect_err("non appimage must fail");
   assert!(matches!(err, Error::InvalidAppImage { .. }));
   assert_eq!(fs::read(&target).expect("target still intact"), v1);
   assert!(!previous_path(&target).exists());

   let entries: Vec<String> = fs::read_dir(dir.path())
      .expect("read dir")
      .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
      .collect();
   assert_eq!(entries, vec!["NyaaCord-x86_64.AppImage".to_owned()]);
}

#[test]
fn non_writable_and_mount_targets_fail_before_download() {
   let dir = TempDir::new("readonly");
   let v2 = build_fake_appimage(b"never-downloaded", 0);
   let v2_sha = sha256_bytes(&v2);

   let mut routes = HashMap::new();
   routes.insert(
      "/asset".to_owned(),
      MockResponse::ok("application/octet-stream", v2.clone()),
   );
   let server = MockServer::start(routes);
   let cfg = test_config(server.url("/unused"));

   let release = ReleaseInfo {
      version: "0.2.0".to_owned(),
      tag_name: "v0.2.0".to_owned(),
      asset_name: "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: server.url("/asset"),
      size: v2.len() as u64,
      sha256: v2_sha,
      release_url: "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0".to_owned(),
   };

   let mount_target = Path::new("/tmp/.mount_NyaaCordTest/NyaaCord-x86_64.AppImage");
   let err = apply_update(&release, mount_target, &cfg, &mut |_, _| {})
      .expect_err("mount path must be refused");
   assert!(matches!(err, Error::MountPath { .. }));
   assert_eq!(server.hits("/asset"), 0);

   let custom_tmpdir_mount = Path::new("/home/cate/.t3/tmp/.mount_NyaaCordTest/NyaaCord.AppImage");
   let err = apply_update(&release, custom_tmpdir_mount, &cfg, &mut |_, _| {})
      .expect_err("custom TMPDIR mount path must be refused");
   assert!(matches!(err, Error::MountPath { .. }));
   assert_eq!(server.hits("/asset"), 0);

   fs::set_permissions(dir.path(), Permissions::from_mode(0o555)).expect("chmod 0555");
   let ro_target = dir.path().join("NyaaCord-x86_64.AppImage");
   let err = apply_update(&release, &ro_target, &cfg, &mut |_, _| {})
      .expect_err("read only dir must be refused");
   let _ = fs::set_permissions(dir.path(), Permissions::from_mode(0o755));

   assert!(matches!(err, Error::NotWritable { .. }));
   assert_eq!(
      server.hits("/asset"),
      0,
      "download must not start for non writable target"
   );
}

#[test]
fn rejects_redirect_from_loopback_to_non_loopback_http() {
   let bad_listener = TcpListener::bind("127.0.0.2:0").expect("bind 127.0.0.2");
   let bad_addr = bad_listener.local_addr().expect("bad addr");
   bad_listener
      .set_nonblocking(true)
      .expect("set nonblocking bad listener");
   let bad_hits = Arc::new(AtomicUsize::new(0));
   let bad_hits_clone = Arc::clone(&bad_hits);
   let stop = Arc::new(AtomicBool::new(false));
   let stop_clone = Arc::clone(&stop);
   let bad_thread = thread::spawn(move || {
      while !stop_clone.load(Ordering::Acquire) {
         match bad_listener.accept() {
            Ok((mut stream, _)) => {
               bad_hits_clone.fetch_add(1, Ordering::AcqRel);
               let _ = stream.write_all(
                  b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nevil",
               );
            },
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
               thread::sleep(Duration::from_millis(5));
            },
            Err(_) => break,
         }
      }
   });

   let mut routes = HashMap::new();
   routes.insert(
      "/bounce".to_owned(),
      MockResponse::redirect(format!("http://{bad_addr}/evil"), Vec::new()),
   );
   let server = MockServer::start(routes);

   let err = http::get_bytes(&server.url("/bounce"), &[], 2_000, 2, 1024)
      .expect_err("redirect to non allowed http host must fail");
   stop.store(true, Ordering::Release);
   let _ = bad_thread.join();
   assert!(matches!(err, Error::InvalidUrl { .. }), "got {err:?}");
   assert_eq!(
      bad_hits.load(Ordering::Acquire),
      0,
      "client must not connect to disallowed redirect target"
   );
}

#[test]
fn http_handles_relative_redirects_limits_errors_and_cleanup() {
   let mut routes = HashMap::new();
   routes.insert(
      "/rel".to_owned(),
      MockResponse::redirect("/final".to_owned(), b"redirect body".to_vec()),
   );
   routes.insert(
      "/final".to_owned(),
      MockResponse::ok("text/plain", b"hello".to_vec()),
   );
   routes.insert(
      "/loop".to_owned(),
      MockResponse::redirect("/loop".to_owned(), Vec::new()),
   );
   routes.insert(
      "/big".to_owned(),
      MockResponse::ok("application/octet-stream", vec![b'A'; 4096]),
   );
   routes.insert(
      "/err".to_owned(),
      MockResponse {
         status: 500,
         reason: "Internal Server Error",
         content_type: "text/plain",
         location: None,
         body: b"boom".to_vec(),
      },
   );
   let server = MockServer::start(routes);

   let body = http::get_bytes(&server.url("/rel"), &[], 2_000, 2, 1024).expect("relative redirect");
   assert_eq!(body, b"hello");

   let err = http::get_bytes(&server.url("/loop"), &[], 2_000, 2, 1024)
      .expect_err("redirect loop must fail");
   assert!(matches!(err, Error::Http { .. }), "got {err:?}");

   let err = http::get_bytes(&server.url("/big"), &[], 2_000, 2, 128)
      .expect_err("response over max_bytes must fail");
   assert!(matches!(err, Error::TooLarge { .. }), "got {err:?}");

   let err =
      http::get_bytes(&server.url("/err"), &[], 2_000, 2, 1024).expect_err("HTTP 500 must fail");
   assert!(
      matches!(err, Error::HttpStatus { status: 500, .. }),
      "got {err:?}"
   );

   let dir = TempDir::new("download-cleanup");
   let dest = dir.path().join("partial.bin");
   let err = http::download_to_file(
      &server.url("/big"),
      &[],
      &dest,
      128,
      2_000,
      2,
      &mut |_, _| {},
   )
   .expect_err("oversized download must fail");
   assert!(matches!(err, Error::TooLarge { .. }), "got {err:?}");
   assert!(
      !dest.exists(),
      "failed download must not leave partial file"
   );
}

#[test]
fn apply_update_handles_symlinks_and_stale_pid_temp_files() {
   let dir = TempDir::new("symlink-stale");
   let real_dir = dir.path().join("real");
   let link_dir = dir.path().join("bin");
   fs::create_dir_all(&real_dir).expect("create real dir");
   fs::create_dir_all(&link_dir).expect("create link dir");

   let real_target = real_dir.join("NyaaCord-x86_64.AppImage");
   let symlink_target = link_dir.join("nyaacord");
   let v1 = build_fake_appimage(b"symlink-v1", 0);
   let v2 = build_fake_appimage(b"symlink-v2", 0);
   let v2_sha = sha256_bytes(&v2);
   fs::write(&real_target, &v1).expect("write v1");
   std::os::unix::fs::symlink(&real_target, &symlink_target).expect("create symlink");

   // Pre-populate stale PID-named files to verify unique naming ignores them.
   let pid = std::process::id();
   let stale_new = real_dir.join(format!(".NyaaCord-x86_64.AppImage.new.{pid}"));
   let stale_prev = real_dir.join(format!(".NyaaCord-x86_64.AppImage.prev.{pid}"));
   fs::write(&stale_new, b"stale").expect("write stale new");
   fs::write(&stale_prev, b"stale").expect("write stale prev");

   let mut routes = HashMap::new();
   routes.insert(
      "/v2".to_owned(),
      MockResponse::ok("application/octet-stream", v2.clone()),
   );
   let server = MockServer::start(routes);
   let release = ReleaseInfo {
      version: "0.2.0".to_owned(),
      tag_name: "v0.2.0".to_owned(),
      asset_name: "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: server.url("/v2"),
      size: v2.len() as u64,
      sha256: v2_sha,
      release_url: "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0".to_owned(),
   };
   let cfg = test_config(server.url("/unused"));

   let outcome = apply_update(&release, &symlink_target, &cfg, &mut |_, _| {})
      .expect("symlink update succeeds");
   assert_eq!(
      outcome.target,
      fs::canonicalize(&real_target).expect("canon real target")
   );
   assert!(
      fs::symlink_metadata(&symlink_target)
         .expect("symlink metadata")
         .file_type()
         .is_symlink(),
      "symlink must be preserved"
   );
   assert_eq!(
      fs::read(&real_target).expect("read upgraded real target"),
      v2
   );
   assert_eq!(fs::read(&stale_new).expect("stale untouched"), b"stale");
   assert_eq!(fs::read(&stale_prev).expect("stale untouched"), b"stale");

   rollback(&symlink_target).expect("rollback via symlink");
   assert_eq!(
      fs::read(&real_target).expect("read restored real target"),
      v1
   );
}

#[test]
fn relaunch_watchdog_rolls_back_crashing_target() {
   let dir = TempDir::new("watchdog");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let prev = previous_path(&target);
   let v1_good = build_fake_appimage(b"watchdog-good-v1", 0);
   let v2_crash = build_fake_appimage(b"watchdog-crash-v2", 1);
   let unrelated_version = dir.path().join("version");
   fs::write(&unrelated_version, "keep").expect("write unrelated file");

   fs::write(&prev, &v1_good).expect("write good prev");
   fs::set_permissions(&prev, Permissions::from_mode(0o755)).expect("chmod prev");
   fs::write(&target, &v2_crash).expect("write crashing target");
   fs::set_permissions(&target, Permissions::from_mode(0o755)).expect("chmod target");

   let mut waiter = Command::new("/bin/sh")
      .args(["-c", "sleep 0.1"])
      .spawn()
      .expect("spawn dummy waiter");
   let wait_pid = waiter.id();

   phoenix_updater::spawn_relaunch_watchdog(&target, Some(&prev), wait_pid)
      .expect("spawn watchdog");
   let _ = waiter.wait();

   let mut rolled_back = false;
   for _ in 0..50 {
      if fs::read(&target).is_ok_and(|bytes| bytes == v1_good) {
         rolled_back = true;
         break;
      }
      thread::sleep(Duration::from_millis(100));
   }
   assert!(
      rolled_back,
      "watchdog did not restore previous AppImage after crash"
   );
   assert_eq!(
      fs::read_to_string(unrelated_version).expect("read version"),
      "keep"
   );
}

#[test]
fn watchdog_preserves_an_update_installed_while_the_client_is_starting() {
   let dir = TempDir::new("watchdog-concurrent");
   let target = dir.path().join("package");
   let prev = previous_path(&target);
   let scripts = dir.path().join("scripts");
   fs::create_dir(&scripts).expect("create watchdog temp dir");
   fs::write(&target, "#!/bin/sh\nmv \"$0.next\" \"$0\"\nexit 1\n").unwrap();
   fs::set_permissions(&target, Permissions::from_mode(0o755)).unwrap();
   let newer = build_fake_appimage(b"other update", 0);
   fs::write(dir.path().join("package.next"), &newer).unwrap();
   fs::write(&prev, build_fake_appimage(b"previous release", 0)).unwrap();

   let status = Command::new(env!("CARGO_BIN_EXE_nyaacord-updater"))
      .env("TMPDIR", &scripts)
      .args(["relaunch", "--wait-pid", "1", "--target"])
      .arg(&target)
      .arg("--previous")
      .arg(&prev)
      .status()
      .expect("start watchdog");
   assert!(status.success());
   for _ in 0..100 {
      if fs::read_dir(&scripts).unwrap().next().is_none() {
         break;
      }
      thread::sleep(Duration::from_millis(50));
   }
   assert!(fs::read_dir(scripts).unwrap().next().is_none());
   assert_eq!(fs::read(target).unwrap(), newer);
}

#[test]
fn cli_check_update_verify_and_rollback_end_to_end() {
   let bin = env!("CARGO_BIN_EXE_nyaacord-updater");
   let dir = TempDir::new("cli");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let v1 = build_versioned_appimage(b"cli-v1", "0.1.0");
   let v2 = build_versioned_appimage(b"cli-v2", "0.2.0");
   let v2_sha = sha256_bytes(&v2);
   fs::write(&target, &v1).expect("write v1");
   fs::set_permissions(&target, Permissions::from_mode(0o755)).expect("chmod v1");

   let mut asset_routes = HashMap::new();
   asset_routes.insert(
      "/v2.AppImage".to_owned(),
      MockResponse::ok("application/octet-stream", v2.clone()),
   );
   let asset_server = MockServer::start(asset_routes);

   let release_json = serde_json::json!({
      "tag_name": "v0.2.0",
      "draft": false,
      "html_url": "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0",
      "assets": [{
         "name": "NyaaCord-x86_64.AppImage",
         "browser_download_url": asset_server.url("/v2.AppImage"),
         "size": v2.len(),
         "digest": format!("sha256:{v2_sha}")
      }]
   });
   let api_server = MockServer::start(HashMap::from([(
      "/latest".to_owned(),
      MockResponse::ok("application/json", release_json.to_string().into_bytes()),
   )]));

   let check_out = Command::new(bin)
      .args(["check", "--current", "0.1.0", "--api", &api_server.url("/latest"), "--json"])
      .output()
      .expect("run check");
   assert!(check_out.status.success(), "{check_out:?}");
   let check_json: serde_json::Value =
      serde_json::from_slice(&check_out.stdout).expect("parse check json");
   assert_eq!(check_json["status"], "available");
   assert_eq!(check_json["version"], "0.2.0");

   let update_out = Command::new(bin)
      .args([
         "update",
         "--current",
         "0.1.0",
         "--target",
         target.to_str().expect("utf8 path"),
         "--api",
         &api_server.url("/latest"),
         "--quiet",
      ])
      .output()
      .expect("run update");
   assert!(update_out.status.success(), "{update_out:?}");
   assert_eq!(fs::read(&target).expect("read v2"), v2);

   let verify_out = Command::new(bin)
      .args([
         "verify",
         "--file",
         target.to_str().expect("utf8 path"),
         "--expected-size",
         &v2.len().to_string(),
         "--expected-sha256",
         &v2_sha,
      ])
      .output()
      .expect("run verify");
   assert!(verify_out.status.success(), "{verify_out:?}");

   let stale_rollback = Command::new(bin)
      .env("NYAACORD_ROLLBACK_IF_CURRENT", "0:0:0")
      .args(["rollback", "--target"])
      .arg(&target)
      .output()
      .expect("run stale rollback");
   assert!(!stale_rollback.status.success());
   assert_eq!(fs::read(&target).unwrap(), v2);

   let rollback_out = Command::new(bin)
      .args(["rollback", "--target", target.to_str().expect("utf8 path")])
      .output()
      .expect("run rollback");
   assert!(rollback_out.status.success(), "{rollback_out:?}");
   assert_eq!(fs::read(&target).expect("read restored v1"), v1);

   // Verify bare relative filename works without searching PATH.
   let rel_verify = Command::new(bin)
      .current_dir(dir.path())
      .args(["verify", "--file", "NyaaCord-x86_64.AppImage"])
      .output()
      .expect("run relative verify");
   assert!(rel_verify.status.success(), "{rel_verify:?}");
}

#[test]
fn cli_update_refuses_stale_downgrade_unless_forced() {
   let bin = env!("CARGO_BIN_EXE_nyaacord-updater");
   let dir = TempDir::new("cli-stale");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let backup = previous_path(&target);
   let version = dir.path().join("version");
   let v1 = build_versioned_appimage(b"stale-v1", "0.1.0");
   let v2 = managed_image(dir.path(), "", "0.2.0");
   let v3 = managed_image(dir.path(), "stable", "0.3.0");
   let v2_sha = sha256_bytes(&v2);
   fs::write(dir.path().join("sunbird"), "#!/bin/sh\n").expect("write sunbird");
   fs::write(&version, "0.3.0\n").expect("write version");
   fs::write(&target, &v3).expect("write v3");
   fs::set_permissions(&target, Permissions::from_mode(0o755)).expect("chmod v3");
   fs::write(&backup, &v1).expect("write backup v1");
   fs::set_permissions(&backup, Permissions::from_mode(0o755)).expect("chmod backup");

   let asset_server = MockServer::start(HashMap::from([(
      "/v2.AppImage".to_owned(),
      MockResponse::ok("application/octet-stream", v2.clone()),
   )]));
   let release_json = serde_json::json!({
      "tag_name": "v0.2.0",
      "draft": false,
      "html_url": "https://github.com/CateDesu/NyaaCord/releases/tag/v0.2.0",
      "assets": [{
         "name": "NyaaCord-x86_64.AppImage",
         "browser_download_url": asset_server.url("/v2.AppImage"),
         "size": v2.len(),
         "digest": format!("sha256:{v2_sha}")
      }]
   });
   let api_server = MockServer::start(HashMap::from([(
      "/latest".to_owned(),
      MockResponse::ok("application/json", release_json.to_string().into_bytes()),
   )]));

   // Running an older 0.1.0 launcher against a target already at 0.3.0 must not
   // downgrade to 0.2.0.
   let skip_out = Command::new(bin)
      .args([
         "update",
         "--current",
         "0.1.0",
         "--target",
         target.to_str().expect("utf8 path"),
         "--api",
         &api_server.url("/latest"),
      ])
      .output()
      .expect("run guarded update");
   assert!(skip_out.status.success(), "{skip_out:?}");
   assert_eq!(asset_server.hits("/v2.AppImage"), 0);
   assert_eq!(fs::read(&target).expect("v3 preserved"), v3);
   assert_eq!(fs::read(&backup).expect("backup preserved"), v1);
   assert_eq!(fs::read_to_string(&version).unwrap(), "0.3.0\n");
   assert!(
      String::from_utf8_lossy(&skip_out.stdout).contains("0.3.0"),
      "expected installed version in output: {skip_out:?}"
   );

   // A forced replacement can repair a Stable installation that lost execute permission.
   fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
   let force_out = Command::new(bin)
      .args([
         "update",
         "--current",
         "0.1.0",
         "--target",
         target.to_str().expect("utf8 path"),
         "--api",
         &api_server.url("/latest"),
         "--force",
         "--quiet",
      ])
      .output()
      .expect("run forced update");
   assert!(force_out.status.success(), "{force_out:?}");
   assert_eq!(asset_server.hits("/v2.AppImage"), 1);
   assert_eq!(fs::read(&target).expect("v2 installed"), v2);
   assert_eq!(fs::read(&backup).expect("v3 backed up"), v3);
   assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o644);
   assert_ne!(fs::metadata(&target).unwrap().mode() & 0o100, 0);
   assert_eq!(fs::read_to_string(&version).unwrap(), "0.2.0\n");

   let rb_out = Command::new(bin)
      .args(["rollback", "--target", target.to_str().expect("utf8 path")])
      .output()
      .expect("run rollback");
   assert!(rb_out.status.success(), "{rb_out:?}");
   assert_eq!(fs::read(&target).expect("v3 restored"), v3);
   assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o644);
   assert_ne!(fs::metadata(&target).unwrap().mode() & 0o100, 0);
   assert_eq!(fs::read_to_string(&version).unwrap(), "0.3.0\n");
}

/// Builds a fake `AppImage` that prints `256\n` on `--appimage-offset` and
/// the requested five-character release on `--version`.
fn build_versioned_appimage(payload: &[u8], version: &str) -> Vec<u8> {
   let mut buf = build_fake_appimage(payload, 0);
   // At 0x78 (0x400078): check argc >= 2 && argv[1][2] == 'v'.
   // Offset 0xB8 (0x4000B8) holds "256\n", 0xC0 (0x4000C0) holds "NyaaCord 0.1.0\n".
   #[rustfmt::skip]
   let code: [u8; 64] = [
      0x48, 0x8D, 0x35, 0x39, 0x00, 0x00, 0x00, // 0x78: lea rsi, [rip + 0x39] -> 0xB8 ("256\n")
      0xBA, 0x04, 0x00, 0x00, 0x00,             // 0x7F: mov edx, 4
      0x48, 0x83, 0x3C, 0x24, 0x02,             // 0x84: cmp qword ptr [rsp], 2
      0x72, 0x18,                               // 0x89: jb 0xA3
      0x48, 0x8B, 0x44, 0x24, 0x10,             // 0x8B: mov rax, [rsp + 16]
      0x80, 0x78, 0x02, b'v',                   // 0x90: cmp byte ptr [rax + 2], 'v'
      0x75, 0x0D,                               // 0x94: jne 0xA3
      0x48, 0x8D, 0x35, 0x23, 0x00, 0x00, 0x00, // 0x96: lea rsi, [rip + 0x23] -> 0xC0 ("NyaaCord 0.1.0\n")
      0xBA, 0x0F, 0x00, 0x00, 0x00,             // 0x9D: mov edx, 15
      0x90,                                     // 0xA2: nop
      0xB8, 0x01, 0x00, 0x00, 0x00,             // 0xA3: mov eax, 1 (write)
      0xBF, 0x01, 0x00, 0x00, 0x00,             // 0xA8: mov edi, 1
      0x0F, 0x05,                               // 0xAD: syscall
      0xB8, 0x3C, 0x00, 0x00, 0x00,             // 0xAF: mov eax, 60 (exit)
      0x31, 0xFF,                               // 0xB4: xor edi, edi
      0x0F, 0x05,                               // 0xB6: syscall
   ];
   buf[0x78..0x78 + code.len()].copy_from_slice(&code);
   buf[0xB8..0xBC].copy_from_slice(b"256\n");
   buf[0xC0..0xCF].copy_from_slice(b"NyaaCord 0.1.0\n");
   buf[0xC9..0xCE].copy_from_slice(version.as_bytes());
   buf
}

#[test]
fn guarded_update_uses_the_installed_image_version_and_preserves_concurrent_replacements() {
   use phoenix_updater::appimage::{
      CheckedAppImageUpdate,
      apply_update_if_newer,
   };

   let dir = TempDir::new("guarded-update");
   let target = dir.path().join("renamed.AppImage");
   let backup = previous_path(&target);
   let old = build_versioned_appimage(b"older", "0.1.0");
   let candidate = build_versioned_appimage(b"release", "0.2.0");
   let newer = build_versioned_appimage(b"newer", "0.3.0");
   let server = MockServer::start(HashMap::from([(
      "/release".to_owned(),
      MockResponse::ok("application/octet-stream", candidate.clone()),
   )]));
   let cfg = test_config(server.url("/unused"));
   let release = ReleaseInfo {
      version:      "0.2.0".to_owned(),
      tag_name:     "v0.2.0".to_owned(),
      asset_name:   "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: server.url("/release"),
      size:         candidate.len() as u64,
      sha256:       sha256_bytes(&candidate),
      release_url:  server.url("/tag"),
   };
   let install = |path: &Path, bytes: &[u8]| {
      fs::write(path, bytes).unwrap();
      fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
   };
   install(&backup, &old);
   for (image, expected) in [(&newer, "0.3.0"), (&candidate, "0.2.0")] {
      install(&target, image);
      let update = apply_update_if_newer(&release, &target, &cfg, &mut |_, _| panic!("download"));
      assert!(matches!(update, Ok(CheckedAppImageUpdate::AlreadyInstalled(v)) if v == expected));
      assert_eq!(fs::read(&target).unwrap(), *image);
      assert_eq!(fs::read(&backup).unwrap(), old);
   }
   install(&target, &build_fake_appimage(b"unreported-version", 0));
   assert!(apply_update_if_newer(&release, &target, &cfg, &mut |_, _| panic!("download")).is_err());
   let invalid = ReleaseInfo {
      version: "untagged".to_owned(),
      ..release.clone()
   };
   assert!(apply_update_if_newer(&invalid, &target, &cfg, &mut |_, _| panic!("download")).is_err());
   assert_eq!(server.hits("/release"), 0);

   install(&target, &old);
   let replacement = dir.path().join("concurrent.AppImage");
   install(&replacement, &newer);
   let result = apply_update_if_newer(&release, &target, &cfg, &mut |_, _| {
      if replacement.exists() {
         fs::rename(&replacement, &target).unwrap();
      }
   });
   assert!(result.is_err());
   assert_eq!(fs::read(&target).unwrap(), newer);
   assert_eq!(fs::read(&backup).unwrap(), old);

   install(&target, &old);
   let update = apply_update_if_newer(&release, &target, &cfg, &mut |_, _| {}).unwrap();
   let CheckedAppImageUpdate::Installed(installed) = update else {
      panic!("expected update")
   };
   assert_eq!(installed.outcome.previous.as_ref(), Some(&backup));
   assert_eq!(fs::read(&target).unwrap(), candidate);
   let parent = fs::File::open(dir.path()).unwrap();
   assert!(parent.try_lock().is_err());
   drop(installed);
   parent.try_lock().unwrap();
   parent.unlock().unwrap();

   fs::remove_file(&target).unwrap();
   let update = apply_update_if_newer(&release, &target, &cfg, &mut |_, _| {}).unwrap();
   assert!(
      matches!(update, CheckedAppImageUpdate::Installed(installed) if installed.outcome.previous.is_none())
   );
   assert_eq!(fs::read(&target).unwrap(), candidate);
}

#[test]
fn relaunch_watchdog_syncs_managed_version_for_direct_and_env_managed_installs() {
   let bin = env!("CARGO_BIN_EXE_nyaacord-updater");
   let v2_crash = build_fake_appimage(b"managed-v2-crash", 1);

   for (label, filename, create_sunbird, set_env) in [
      ("direct-managed", "NyaaCord-x86_64.AppImage", true, false),
      ("env-managed", "CustomManaged.AppImage", false, true),
   ] {
      let dir = TempDir::new(label);
      let v1_good = managed_image(dir.path(), if set_env { "stable" } else { "" }, "0.1.0");
      let target = dir.path().join(filename);
      let prev = previous_path(&target);
      let version = dir.path().join("version");
      let scripts = dir.path().join("scripts");
      fs::create_dir(&scripts).expect("create scripts dir");
      if create_sunbird {
         fs::write(dir.path().join("sunbird"), "#!/bin/sh\n").expect("write sunbird");
      }
      fs::write(&version, "0.2.0\n").expect("write version");
      fs::write(&prev, &v1_good).expect("write prev");
      fs::set_permissions(&prev, Permissions::from_mode(0o640)).expect("chmod prev");
      fs::write(&target, &v2_crash).expect("write target");
      fs::set_permissions(&target, Permissions::from_mode(0o755)).expect("chmod target");

      let mut cmd = Command::new(bin);
      cmd.env("TMPDIR", &scripts)
         .env_remove("NYAACORD_MANAGED_APPIMAGE")
         .args(["relaunch", "--wait-pid", "1", "--target"])
         .arg(&target)
         .arg("--previous")
         .arg(&prev);
      if set_env {
         cmd.env("NYAACORD_MANAGED_APPIMAGE", &target);
      }
      let status = cmd.status().expect("spawn relaunch");
      assert!(status.success(), "{label}: relaunch failed");

      let mut synced = false;
      for _ in 0..80 {
         if fs::read(&target).is_ok_and(|bytes| bytes == v1_good)
            && fs::read_to_string(&version).is_ok_and(|ver| ver == "0.1.0\n")
         {
            synced = true;
            break;
         }
         thread::sleep(Duration::from_millis(100));
      }
      assert_eq!(fs::metadata(&prev).unwrap().permissions().mode() & 0o777, 0o640);
      assert_ne!(fs::metadata(&target).unwrap().permissions().mode() & 0o100, 0);
      assert!(
         synced,
         "{label}: expected target rolled back and version restored to 0.1.0, got {:?}",
         fs::read_to_string(&version)
      );
   }
}

// Both channels report the same plain version.
fn managed_image(dir: &Path, channel: &str, version: &str) -> Vec<u8> {
   let image = dir.join("fixture.AppImage");
   let source = dir.join("fixture.c");
   fs::write(&source, r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
int main(int n, char **a) {
   if (n == 1 && getenv("FIXTURE_LOG")) {
      FILE *f = fopen(getenv("FIXTURE_LOG"), "a");
      if (!f) return 2;
      fputs(VERSION "\n", f);
      fclose(f);
      return 1;
   }
   if (n == 2 && !strcmp(a[1], "--appimage-offset")) {
      FILE *f = fopen(a[0], "rb");
      if (!f || fseek(f, -4, SEEK_END)) return 1;
      printf("%ld\n", ftell(f));
      return 0;
   }
   if (n == 2 && !strcmp(a[1], "--version")) { puts("NyaaCord " VERSION); return 0; }
   if (n != 3 || strcmp(a[1], "--appimage-extract")) return 1;
   mkdir("squashfs-root", 0700);
   mkdir("squashfs-root/usr", 0700);
   mkdir("squashfs-root/usr/lib", 0700);
   mkdir("squashfs-root/usr/lib/nyaacord", 0700);
   mkdir("squashfs-root/usr/bin", 0700);
   char path[256];
   snprintf(path, sizeof(path), "squashfs-root/%s", a[2]);
   const char *value;
   if (!strcmp(a[2], "usr/lib/nyaacord/channel")) {
      if (!strcmp(CHANNEL, "failed")) return 1;
      if (!CHANNEL[0] || !strncmp(CHANNEL, "missing-", 8)) return 0;
      value = CHANNEL;
   } else if (!strcmp(a[2], "usr/lib/nyaacord/version")) {
      if (!strcmp(CHANNEL, "missing-version")) return 0;
      value = VERSION;
   } else if (!strcmp(a[2], "usr/bin/nyaacord-updater")) {
      if (!strcmp(CHANNEL, "missing-updater")) return 0;
      value = "test helper";
   } else return 1;
   FILE *f = fopen(path, "w");
   if (!f) return 1;
   fputs(value, f);
   return fclose(f);
}
"#).unwrap();
   assert!(
      Command::new("cc")
         .arg(format!(r#"-DCHANNEL="{channel}""#))
         .arg(format!(r#"-DVERSION="{version}""#))
         .arg(source)
         .arg("-o")
         .arg(&image)
         .status()
         .unwrap()
         .success()
   );
   let mut bytes = fs::read(image).unwrap();
   bytes[8..11].copy_from_slice(b"AI\x02");
   bytes.extend_from_slice(b"hsqs");
   bytes
}

#[test]
fn managed_update_checks_the_download_before_touching_the_installation() {
   use phoenix_updater::appimage::apply_update_if_newer;

   let dir = TempDir::new("managed-channel");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let prev = previous_path(&target);
   let version = dir.path().join("version");
   fs::write(dir.path().join("sunbird"), "#!/bin/sh\n").unwrap();
   fs::write(&version, "0.0.9\n").unwrap();
   let old = managed_image(dir.path(), "", "0.0.9");
   let backup = build_versioned_appimage(b"backup", "0.0.8");
   fs::write(&target, &old).unwrap();
   fs::set_permissions(&target, Permissions::from_mode(0o755)).unwrap();
   fs::write(&prev, &backup).unwrap();
   let canary = managed_image(dir.path(), "canary", "0.1.0");
   let stable = managed_image(dir.path(), "stable", "0.1.0");
   let failed = managed_image(dir.path(), "failed", "0.1.0");
   let server = MockServer::start(HashMap::from([
      (
         "/failed".to_owned(),
         MockResponse::ok("application/octet-stream", failed.clone()),
      ),
      (
         "/canary".to_owned(),
         MockResponse::ok("application/octet-stream", canary.clone()),
      ),
      (
         "/stable".to_owned(),
         MockResponse::ok("application/octet-stream", stable.clone()),
      ),
   ]));
   let config = test_config(server.url("/unused"));
   let release = |path: &str, bytes: &[u8]| ReleaseInfo {
      version:      "0.1.0".to_owned(),
      tag_name:     "v0.1.0".to_owned(),
      asset_name:   "NyaaCord-x86_64.AppImage".to_owned(),
      download_url: server.url(path),
      size:         bytes.len() as u64,
      sha256:       sha256_bytes(bytes),
      release_url:  server.url("/tag"),
   };

   let wrong = release("/canary", &canary);
   let blocked = |error: Error| {
      matches!(error, Error::InvalidAppImage { reason, .. } if reason.contains("Stable"))
   };
   let unreadable = release("/failed", &failed);
   assert!(apply_update(&unreadable, &target, &config, &mut |_, _| {}).is_err_and(blocked));
   assert_eq!(fs::read(&target).unwrap(), old);
   assert_eq!(fs::read(&prev).unwrap(), backup);
   assert!(apply_update_if_newer(&wrong, &target, &config, &mut |_, _| {}).is_err_and(blocked));
   assert_eq!(fs::read(&target).unwrap(), old);
   assert_eq!(fs::read(&prev).unwrap(), backup);
   assert!(apply_update(&wrong, &target, &config, &mut |_, _| {}).is_err_and(blocked));
   assert_eq!(fs::read(&target).unwrap(), old);
   assert_eq!(fs::read(&prev).unwrap(), backup);
   fs::remove_file(&target).unwrap();
   assert!(apply_update(&wrong, &target, &config, &mut |_, _| {}).is_err_and(blocked));
   assert!(!target.exists());
   assert_eq!(fs::read(&prev).unwrap(), backup);
   assert_eq!(fs::read_to_string(&version).unwrap(), "0.0.9\n");
   assert_eq!(server.hits("/canary"), 3);

   let replacement = release("/stable", &stable);
   fs::write(&target, &canary).unwrap();
   fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
   assert!(apply_update(&replacement, &target, &config, &mut |_, _| {}).is_err_and(blocked));
   assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
   assert_eq!(fs::read(&target).unwrap(), canary);
   assert_eq!(fs::read(&prev).unwrap(), backup);

   fs::write(&target, &old).unwrap();
   fs::set_permissions(&target, Permissions::from_mode(0o755)).unwrap();
   apply_update(&replacement, &target, &config, &mut |_, _| {}).unwrap();
   assert_eq!(fs::read(&target).unwrap(), stable);
   assert_eq!(fs::read(&prev).unwrap(), old);
   fs::set_permissions(&prev, Permissions::from_mode(0o640)).unwrap();
   rollback(&target).unwrap();
   assert_eq!(fs::metadata(&prev).unwrap().permissions().mode() & 0o777, 0o640);
   assert_eq!(fs::read(&target).unwrap(), old);
   assert_ne!(
      fs::metadata(&target).unwrap().permissions().mode() & 0o100,
      0
   );
}

#[test]
fn managed_rollback_and_watchdog_reject_canary_with_a_plain_version() {
   reject_managed_backup("canary");
}

#[test]
fn managed_rollback_and_watchdog_require_successful_extraction_and_legacy_metadata() {
   for channel in ["failed", "missing-updater", "missing-version"] {
      reject_managed_backup(channel);
   }
}

fn reject_managed_backup(channel: &str) {
   let dir = TempDir::new("canary-rollback");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let prev = previous_path(&target);
   let version = dir.path().join("version");
   fs::write(dir.path().join("sunbird"), "#!/bin/sh\n").unwrap();
   fs::write(&version, "0.2.0\n").unwrap();
   let crash = build_fake_appimage(b"managed-crash", 1);
   fs::write(&target, &crash).unwrap();
   fs::set_permissions(&target, Permissions::from_mode(0o755)).unwrap();

   let candidate = managed_image(dir.path(), channel, "0.1.0");
   fs::write(&prev, &candidate).unwrap();
   fs::set_permissions(&prev, Permissions::from_mode(0o640)).unwrap();
   assert!(
      matches!(rollback(&target), Err(Error::InvalidAppImage { reason, .. }) if reason.contains("Stable"))
   );
   assert_eq!(fs::metadata(&prev).unwrap().permissions().mode() & 0o777, 0o640);
   assert_eq!(fs::read(&target).unwrap(), crash);
   run_crash_watchdog(dir.path(), &target, &prev);
   assert_eq!(fs::metadata(&prev).unwrap().permissions().mode() & 0o777, 0o640);
   assert_eq!(fs::read(&target).unwrap(), crash);
   assert_eq!(fs::read(&prev).unwrap(), candidate);
   assert_eq!(fs::read_to_string(version).unwrap(), "0.2.0\n");
}

fn run_crash_watchdog(dir: &Path, target: &Path, prev: &Path) {
   let scripts = dir.join("scripts");
   fs::create_dir_all(&scripts).unwrap();
   let notify = dir.join("notify-send");
   fs::write(&notify, "#!/bin/sh\necho notified >> \"$FIXTURE_LOG\"\n").unwrap();
   fs::set_permissions(&notify, Permissions::from_mode(0o755)).unwrap();
   let path = std::env::var_os("PATH").unwrap();
   let paths = std::iter::once(dir.to_owned()).chain(std::env::split_paths(&path));
   let bin = env!("CARGO_BIN_EXE_nyaacord-updater");
   assert!(
      Command::new(bin)
         .env("TMPDIR", &scripts)
         .env("FIXTURE_LOG", dir.join("launches"))
         .env("PATH", std::env::join_paths(paths).unwrap())
         .args(["relaunch", "--wait-pid", "1", "--target"])
         .arg(target)
         .arg("--previous")
         .arg(prev)
         .status()
         .unwrap()
         .success()
   );
   for _ in 0..100 {
      if fs::read_dir(&scripts).unwrap().next().is_none() {
         break;
      }
      thread::sleep(Duration::from_millis(50));
   }
   assert!(fs::read_dir(scripts).unwrap().next().is_none());
}

#[test]
fn executable_rollback_keeps_the_inode_guard_used_by_legacy_launchers() {
   for watchdog in [false, true] {
      let dir = TempDir::new("legacy-rollback");
      let target = dir.path().join("NyaaCord-x86_64.AppImage");
      let prev = previous_path(&target);
      fs::write(dir.path().join("sunbird"), "#!/bin/sh\n").unwrap();
      fs::write(dir.path().join("version"), "0.2.0\n").unwrap();
      fs::write(&target, build_fake_appimage(b"failed", 1)).unwrap();
      fs::set_permissions(&target, Permissions::from_mode(0o755)).unwrap();
      fs::write(&prev, managed_image(dir.path(), "", "0.1.0")).unwrap();
      fs::set_permissions(&prev, Permissions::from_mode(0o750)).unwrap();
      let backup = fs::metadata(&prev).unwrap();
      if watchdog {
         run_crash_watchdog(dir.path(), &target, &prev);
      } else {
         rollback(&target).unwrap();
      }
      assert_eq!(fs::metadata(&prev).unwrap().mode() & 0o777, 0o750);
      assert_eq!(fs::metadata(&prev).unwrap().ino(), backup.ino());
      assert_eq!(fs::metadata(&target).unwrap().ino(), backup.ino());
   }
}

#[test]
fn watchdog_does_not_restore_or_relaunch_an_identical_independent_backup() {
   let dir = TempDir::new("watchdog-identical");
   let target = dir.path().join("NyaaCord-x86_64.AppImage");
   let prev = previous_path(&target);
   fs::write(dir.path().join("sunbird"), "#!/bin/sh\n").unwrap();
   fs::write(dir.path().join("version"), "0.2.0\n").unwrap();
   fs::write(&target, build_fake_appimage(b"broken", 1)).unwrap();
   fs::write(&prev, managed_image(dir.path(), "stable", "0.1.0")).unwrap();
   fs::set_permissions(&prev, Permissions::from_mode(0o640)).unwrap();
   rollback(&target).unwrap();
   let restored = fs::metadata(&target).unwrap().ino();
   assert_ne!(restored, fs::metadata(&prev).unwrap().ino());
   // A previously installed launcher can still ask for automatic rollback.
   let meta = fs::metadata(&target).unwrap();
   let identity = format!("{}:{}:{}", meta.dev(), meta.ino(), meta.mtime());
   let output = Command::new(env!("CARGO_BIN_EXE_nyaacord-updater"))
      .env("NYAACORD_ROLLBACK_IF_CURRENT", identity)
      .args(["rollback", "--target"])
      .arg(&target)
      .output()
      .unwrap();
   assert!(!output.status.success());
   assert_eq!(fs::metadata(&target).unwrap().ino(), restored);
   for attempt in 1..=2 {
      run_crash_watchdog(dir.path(), &target, &prev);
      assert_eq!(fs::metadata(&target).unwrap().ino(), restored);
      assert_eq!(fs::metadata(&prev).unwrap().permissions().mode() & 0o777, 0o640);
      assert_eq!(
         fs::read_to_string(dir.path().join("launches")).unwrap(),
         "0.1.0\n".repeat(attempt)
      );
   }
}
