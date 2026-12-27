//! Finds a newer release on GitHub and replaces the `.exe` with it. Nothing is
//! downloaded until the user asks for it.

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

const HOST: PCWSTR = w!("github.com");
/// The network is often not ready right after signing in.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How soon to look again after a check failed or while checks are off.
const RETRY: Duration = Duration::from_secs(60 * 60);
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

#[derive(Debug, Clone, PartialEq)]
struct Release {
    version: Version,
    /// The SHA-256 of the `.exe` in lowercase hex.
    sha256: String,
}

pub enum News {
    Available(Version),
    /// The user asked, and there is nothing newer.
    Current,
    Failed(String),
    /// The new `.exe` is in place, and the app has to restart.
    Installed,
}

/// What the menu shows.
#[derive(Clone, Copy)]
pub enum Status {
    Idle,
    Busy,
    Available(Version),
}

/// Copies share one state.
#[derive(Clone)]
pub struct Updater(Arc<Shared>);

struct Shared {
    release: Mutex<Option<Release>>,
    busy: AtomicBool,
    tell: Box<dyn Fn(News) + Send + Sync>,
}

impl Updater {
    /// `tell` runs on a thread of the updater.
    pub fn new(tell: impl Fn(News) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            release: Mutex::new(None),
            busy: AtomicBool::new(false),
            tell: Box::new(tell),
        }))
    }

    pub fn status(&self) -> Status {
        if self.0.busy.load(Ordering::Relaxed) {
            return Status::Busy;
        }
        match &*self.0.release.lock().unwrap() {
            Some(release) => Status::Available(release.version),
            None => Status::Idle,
        }
    }

    /// Looks for a release once a day while `enabled` is true.
    pub fn watch(&self, enabled: Arc<AtomicBool>) {
        let updater = self.clone();
        thread::spawn(move || {
            thread::sleep(FIRST_CHECK);
            updater.alone(clean_up);
            loop {
                let mut wait = RETRY;
                if enabled.load(Ordering::Relaxed) {
                    // Offline is normal for a laptop, so failures stay quiet.
                    match updater.alone(|| updater.check()) {
                        Some(Ok(new)) => {
                            wait = DAY;
                            if let Some(version) = new {
                                (updater.0.tell)(News::Available(version));
                            }
                        }
                        Some(Err(e)) => eprintln!("Could not check for updates: {e}"),
                        None => {}
                    }
                }
                thread::sleep(wait);
            }
        });
    }

    /// The user asked for a check.
    pub fn check_now(&self) {
        let updater = self.clone();
        thread::spawn(move || {
            let news = match updater.alone(|| updater.check()) {
                // Another check or an update is running and tells the user itself.
                None => return,
                Some(Err(e)) => News::Failed(format!("Could not check for updates. {e}")),
                Some(Ok(_)) => match updater.status() {
                    Status::Available(version) => News::Available(version),
                    _ => News::Current,
                },
            };
            (updater.0.tell)(news);
        });
    }

    /// The user asked for the release that was found.
    pub fn install(&self) {
        let updater = self.clone();
        thread::spawn(move || {
            let release = updater.0.release.lock().unwrap().clone();
            let Some(release) = release else { return };
            let news = match updater.alone(|| install(&release)) {
                None => return,
                Some(Err(e)) => News::Failed(format!("The update failed. {e}")),
                Some(Ok(())) => News::Installed,
            };
            (updater.0.tell)(news);
        });
    }

    /// Returns the version if this check is the first to find it.
    fn check(&self) -> Result<Option<Version>, String> {
        let found = latest()?;
        if found.version <= Version::current() {
            return Ok(None);
        }
        let version = found.version;
        let before = self.0.release.lock().unwrap().replace(found);
        Ok(before
            .is_none_or(|release| release.version != version)
            .then_some(version))
    }

    /// Returns `None` if other work is in progress.
    fn alone<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        if self.0.busy.swap(true, Ordering::Relaxed) {
            return None;
        }
        let result = work();
        self.0.busy.store(false, Ordering::Relaxed);
        Some(result)
    }
}

/// Starts the `.exe` that `install` put in place. The old one comes back if
/// Windows cannot start it.
pub fn restart() -> io::Result<()> {
    let program = env::current_exe()?;
    if let Err(e) = Command::new(&program).spawn() {
        fs::rename(old_file(&program), &program)?;
        Command::new(&program).spawn()?;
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

fn install(release: &Release) -> Result<(), String> {
    let program = download(release)?;
    env::current_exe()
        .and_then(|current| replace(&current, &program))
        .map_err(|e| format!("The file could not be replaced: {e}"))
}

/// Windows lets a running `.exe` be renamed but not overwritten or deleted.
fn replace(current: &Path, program: &[u8]) -> io::Result<()> {
    let (new, old) = (new_file(current), old_file(current));
    let mut file = File::create(&new)?;
    file.write_all(program)?;
    file.sync_all()?;
    drop(file);
    fs::rename(current, &old)?;
    fs::rename(&new, current).inspect_err(|_| {
        let _ = fs::rename(&old, current);
    })
}

fn new_file(current: &Path) -> PathBuf {
    current.with_extension("new.exe")
}

fn old_file(current: &Path) -> PathBuf {
    current.with_extension("old.exe")
}

/// Deletes what an update left. The old `.exe` was still running when the new
/// one started, so this has to wait a little.
fn clean_up() {
    if let Ok(current) = env::current_exe() {
        let _ = fs::remove_file(old_file(&current));
        let _ = fs::remove_file(new_file(&current));
    }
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
            replace(&current, new.as_bytes()).unwrap();
            assert_eq!(fs::read_to_string(&current).unwrap(), new);
            assert_eq!(fs::read_to_string(old_file(&current)).unwrap(), old);
            assert!(!new_file(&current).exists());
        }
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_one_job_runs_at_a_time() {
        let updater = Updater::new(|_| {});
        assert_eq!(updater.alone(|| updater.alone(|| ())), Some(None));
        assert_eq!(updater.alone(|| 1), Some(1));
    }

    /// Downloads the newest release and checks it, without installing it.
    #[test]
    #[ignore = "uses the network"]
    fn the_newest_release_can_be_downloaded() {
        download(&latest().unwrap()).unwrap();
        assert!(get("/konik-yt/touchpad/no-such-page").is_err());
    }
}
