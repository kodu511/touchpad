//! Finds a newer release on GitHub and downloads it next to the `.exe`. It takes
//! the place of the `.exe` when the user restarts or quits the app.

use std::ffi::c_void;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::{env, ptr};

use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::core::{HSTRING, PCWSTR, w};

use crate::startup;

const HOST: PCWSTR = w!("github.com");
/// The network is often not ready right after signing in.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(4 * 60 * 60);
/// No answer is larger than this. The `.exe` has about 2 MB.
const LIMIT: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl Version {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml has three numbers")
    }

    /// Reads "1.2.3". Anything else, such as "1.2.3-beta", is not a version.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| part.parse().ok());
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, PartialEq)]
struct Release {
    version: Version,
    /// The SHA-256 of the `.exe` in lowercase hex.
    sha256: String,
}

pub enum News {
    /// This version is downloaded and can be installed.
    Ready(Version),
    /// The user asked, and there is nothing newer.
    Current,
    Failed(String),
}

/// What the menu shows.
#[derive(Clone, Copy)]
pub enum Status {
    Idle,
    Busy,
    Ready(Version),
}

/// Copies share one state.
#[derive(Clone)]
pub struct Updater(Arc<Shared>);

struct Shared {
    /// The version that waits in `new_file`. Whoever changes the files next to
    /// the `.exe` holds this lock, so a slow network never holds it.
    ready: Mutex<Option<Version>>,
    /// Held during a check.
    checking: Mutex<()>,
    tell: Box<dyn Fn(News) + Send + Sync>,
}

impl Updater {
    /// `tell` runs on a thread of the updater.
    pub fn new(tell: impl Fn(News) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            ready: Mutex::new(None),
            checking: Mutex::new(()),
            tell: Box::new(tell),
        }))
    }

    pub fn status(&self) -> Status {
        match self.ready() {
            Some(version) => Status::Ready(version),
            None if self.0.checking.try_lock().is_err() => Status::Busy,
            None => Status::Idle,
        }
    }

    fn ready(&self) -> Option<Version> {
        *self.0.ready.lock().unwrap()
    }

    /// Looks for a release every few hours while `enabled` is true.
    pub fn watch(&self, enabled: Arc<AtomicBool>) {
        let updater = self.clone();
        thread::spawn(move || {
            thread::sleep(FIRST_CHECK);
            updater.clean_up();
            loop {
                if enabled.load(Ordering::Relaxed) {
                    let before = updater.ready();
                    // Offline is normal for a laptop, so failures stay quiet.
                    match updater.check() {
                        Ok(Some(version)) if before != Some(version) => {
                            (updater.0.tell)(News::Ready(version));
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("Could not check for updates: {e}"),
                    }
                }
                thread::sleep(EVERY);
            }
        });
    }

    /// The user asked for a check.
    pub fn check_now(&self) {
        let updater = self.clone();
        thread::spawn(move || {
            (updater.0.tell)(match updater.check() {
                Ok(Some(version)) => News::Ready(version),
                Ok(None) => News::Current,
                Err(e) => News::Failed(format!("The update failed. {e}")),
            });
        });
    }

    /// Puts the downloaded release in place. Returns false if there is none.
    /// After a failure the next check downloads it again.
    pub fn install(&self) -> io::Result<bool> {
        let mut ready = self.0.ready.lock().unwrap();
        if ready.take().is_none() {
            return Ok(false);
        }
        swap(&env::current_exe()?)?;
        Ok(true)
    }

    /// Downloads a newer release if there is one. Returns the version that is
    /// ready to install.
    fn check(&self) -> Result<Option<Version>, String> {
        let _checking = self.0.checking.lock().unwrap();
        let release = latest()?;
        let ready = self.ready();
        if release.version <= ready.unwrap_or(Version::current()) {
            return Ok(ready);
        }
        let program = download(&release)?;
        let mut ready = self.0.ready.lock().unwrap();
        // If saving fails, the file is not whole.
        *ready = None;
        env::current_exe()
            .and_then(|current| save(&new_file(&current), &program))
            .map_err(|e| format!("The new version could not be saved: {e}"))?;
        *ready = Some(release.version);
        Ok(*ready)
    }

    /// Deletes what earlier updates left. The old `.exe` was still running when
    /// the new one started, so this has to wait a little.
    fn clean_up(&self) {
        let Ok(current) = env::current_exe() else {
            return;
        };
        let ready = self.0.ready.lock().unwrap();
        let _ = fs::remove_file(old_file(&current));
        if ready.is_none() {
            let _ = fs::remove_file(new_file(&current));
        }
    }
}

/// Starts the `.exe` that `install` put in place. The old one comes back if
/// Windows cannot start it.
pub fn restart() -> io::Result<()> {
    let program = env::current_exe()?;
    // The user did not open the app, so it goes back to the tray without a window.
    let start = || Command::new(&program).arg(startup::ARGUMENT).spawn();
    if let Err(e) = start() {
        fs::rename(old_file(&program), &program)?;
        start()?;
        return Err(e);
    }
    Ok(())
}

/// Reads the small file that the build adds to each release. The API of GitHub
/// has the same facts, but allows only 60 requests an hour for a whole network.
fn latest() -> Result<Release, String> {
    let answer = get("/konik-yt/touchpad/releases/latest/download/update.txt")?;
    let text = String::from_utf8_lossy(&answer);
    read_release(&text).ok_or_else(|| "The newest release cannot be checked.".into())
}

/// Reads a version and the SHA-256 of its `.exe`, such as "1.2.3 ba7816bf...".
fn read_release(text: &str) -> Option<Release> {
    let mut words = text.split_whitespace();
    let version = Version::parse(words.next()?)?;
    let sha256 = words.next()?.to_ascii_lowercase();
    let whole = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit());
    (whole && words.next().is_none()).then_some(Release { version, sha256 })
}

fn download(release: &Release) -> Result<Vec<u8>, String> {
    let program = get(&format!(
        "/konik-yt/touchpad/releases/download/v{}/touchpad.exe",
        release.version
    ))?;
    if sha256(&program)? != release.sha256 {
        return Err("The download is damaged, so nothing was changed.".into());
    }
    Ok(program)
}

fn save(path: &Path, program: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(program)?;
    file.sync_all()
}

/// Windows lets a running `.exe` be renamed but not overwritten or deleted.
fn swap(current: &Path) -> io::Result<()> {
    let old = old_file(current);
    fs::rename(current, &old)?;
    fs::rename(new_file(current), current).inspect_err(|_| {
        let _ = fs::rename(&old, current);
    })
}

fn new_file(current: &Path) -> PathBuf {
    current.with_extension("new.exe")
}

fn old_file(current: &Path) -> PathBuf {
    current.with_extension("old.exe")
}

fn sha256(data: &[u8]) -> Result<String, String> {
    let mut hash = [0; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut hash) }
        .ok()
        .map_err(|e| format!("The download could not be checked: {e}"))?;
    Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

struct Handle(*mut c_void);

impl Handle {
    fn new(handle: *mut c_void) -> windows::core::Result<Self> {
        if handle.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Downloads over HTTPS. WinHTTP follows redirects, but never to plain HTTP.
fn get(path: &str) -> Result<Vec<u8>, String> {
    let (status, body) = request(path).map_err(|e| {
        eprintln!("{path}: {e}");
        "GitHub could not be reached.".to_string()
    })?;
    if status != 200 {
        return Err(format!("GitHub answered with error {status}."));
    }
    body.ok_or_else(|| "The answer from GitHub is too large.".into())
}

/// Returns the status, and the body unless it is over the limit.
fn request(path: &str) -> windows::core::Result<(u32, Option<Vec<u8>>)> {
    unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("touchpad"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 30_000, 30_000)?;
        let connection = Handle::new(WinHttpConnect(
            session.0,
            HOST,
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, ptr::null_mut())?;

        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut size,
            ptr::null_mut(),
        )?;

        let mut body = Vec::new();
        let mut part = vec![0u8; 64 * 1024];
        loop {
            let mut read = 0;
            WinHttpReadData(
                request.0,
                part.as_mut_ptr().cast(),
                part.len() as u32,
                &mut read,
            )?;
            if read == 0 {
                return Ok((status, Some(body)));
            }
            body.extend_from_slice(&part[..read as usize]);
            if body.len() > LIMIT {
                return Ok((status, None));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        let version = |text| Version::parse(text).unwrap();
        assert!(version("0.10.0") > version("0.9.9"));
        assert!(version("1.0.0") > version("0.99.99"));
        assert_eq!(version("1.2.3").to_string(), "1.2.3");
        for wrong in ["", "1", "1.2", "1.2.3.4", "1.2.3-beta", "v1.2.3", "1..3"] {
            assert_eq!(Version::parse(wrong), None, "{wrong}");
        }
        Version::current();
    }

    #[test]
    fn a_release_needs_a_version_and_a_whole_hash() {
        let hash = "AB".repeat(32);
        assert_eq!(
            read_release(&format!("1.2.3 {hash}\n")),
            Some(Release {
                version: Version(1, 2, 3),
                sha256: hash.to_lowercase()
            })
        );
        for wrong in [
            String::new(),
            "1.2.3".into(),
            format!("nightly {hash}"),
            format!("1.2.3 {}", &hash[1..]),
            format!("1.2.3 {}", "x".repeat(64)),
            format!("1.2.3 {hash} more"),
            "<!DOCTYPE html>".into(),
        ] {
            assert_eq!(read_release(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn hashes_match_the_standard() {
        assert_eq!(
            sha256(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn replacing_keeps_the_old_file_until_the_next_start() {
        let folder = env::temp_dir().join(format!("touchpad-update-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let current = folder.join("touchpad.exe");
        fs::write(&current, "one").unwrap();
        // A second update replaces what the first one left.
        for (new, old) in [("two", "one"), ("three", "two")] {
            save(&new_file(&current), new.as_bytes()).unwrap();
            swap(&current).unwrap();
            assert_eq!(fs::read_to_string(&current).unwrap(), new);
            assert_eq!(fs::read_to_string(old_file(&current)).unwrap(), old);
            assert!(!new_file(&current).exists());
        }
        // Without a new file the current one stays.
        assert!(swap(&current).is_err());
        assert_eq!(fs::read_to_string(&current).unwrap(), "three");
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_running_check_does_not_hide_or_block_a_ready_update() {
        let updater = Updater::new(|_| {});
        assert!(matches!(updater.status(), Status::Idle));
        let checking = updater.0.checking.lock().unwrap();
        assert!(matches!(updater.status(), Status::Busy));
        assert!(!updater.install().unwrap(), "nothing was downloaded");
        *updater.0.ready.lock().unwrap() = Some(Version(9, 0, 0));
        assert!(matches!(updater.status(), Status::Ready(_)));
        // There is no new file here, so it fails, and can be downloaded again.
        assert!(updater.install().is_err());
        assert!(matches!(updater.status(), Status::Busy));
        drop(checking);
        assert!(matches!(updater.status(), Status::Idle));
    }

    /// Downloads the newest release and checks it, without installing it.
    #[test]
    #[ignore = "uses the network"]
    fn the_newest_release_can_be_downloaded() {
        download(&latest().unwrap()).unwrap();
        assert!(get("/konik-yt/touchpad/no-such-page").is_err());
    }
}
