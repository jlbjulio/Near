//! Updates: the latest GitHub release of Near against this build's version. On the user's click, the release's setup is
//! downloaded to %LOCALAPPDATA%\Near\updates, checked against its published SHA-256 and Near's release signature, and
//! run elevated (one UAC prompt). A release without a signed setup is shown with its release page instead.
use crate::app_core::http::{self, Url};
use serde_json::Value;
use std::{
    ffi::c_void,
    fmt,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, STATUS_SUCCESS},
        Networking::WinHttp::{
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER,
            WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
            WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
        },
        Security::Cryptography::{
            BCRYPT_ALG_HANDLE, BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALGORITHM, BCRYPT_ECDSA_PUBLIC_P256_MAGIC,
            BCRYPT_FLAGS, BCRYPT_HASH_HANDLE, BCRYPT_KEY_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
            BCRYPT_SHA256_ALGORITHM, BCryptCreateHash, BCryptFinishHash, BCryptHashData, BCryptImportKeyPair,
            BCryptOpenAlgorithmProvider, BCryptVerifySignature,
        },
        Storage::FileSystem::FILE_SHARE_READ,
        System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        UI::{
            Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{HSTRING, Owned, PCWSTR, w},
};

pub const RELEASES_URL: &str = "https://github.com/jlbjulio/Near/releases/";
const LATEST_PATH: &str = "/repos/jlbjulio/Near/releases/latest";
const TIMEOUT_MS: i32 = 15_000;
/// Setup downloads come only from Near's own release assets (GitHub then redirects to its https storage).
const DOWNLOAD_PREFIX: &str = "https://github.com/jlbjulio/Near/releases/download/";
const DOWNLOAD_TIMEOUT_MS: i32 = 30_000;
const MAX_SETUP: u64 = 512 << 20;
const MAX_SIGNATURE: u64 = 4 << 10;
/// Near's release signing key (ECDSA P-256), uncompressed point X || Y.
const PUBLIC_KEY: [u8; 64] = match from_hex(
    b"f89cd985fae36148e376c49e2b47a92a2e07dbc4b0d1629246155363bb38e70a\
      66b091066f539cd61d32291b7828378f1c575bb2422f8af06577989ef0ed62c2",
) {
    Some(key) => key,
    None => panic!("bad public key"),
};

/// Updater state as the UI shows it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    /// Downloading and verifying the setup; `UpdateInfo::progress` says how far.
    Downloading,
}

/// Empty strings when not set.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct UpdateInfo {
    pub status: UpdateStatus,
    /// A check finished since the app started.
    pub checked: bool,
    /// The newer version, if any.
    pub available: String,
    /// Its release page.
    pub notes_url: String,
    pub error: String,
    /// The newer release, for "Update now".
    pub release: Option<Release>,
    /// Download percent while Downloading.
    pub progress: u8,
}

/// A release newer than this build.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Release {
    pub version: String,
    pub url: String,
    /// The signed setup; None when the release lacks it, so only its page can be opened.
    pub setup: Option<Asset>,
}

/// `Near-<version>-setup.exe` and its `.sig`, both on Near's release download URLs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Asset {
    pub url: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub signature_url: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UpdateError {
    NotNewer,
    NoSetup,
    Network(String),
    Disk(String),
    Digest,
    Signature,
    Cancelled,
    /// The user said no to the administrator prompt.
    Declined,
    Launch(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::NotNewer => write!(f, "the release is not newer than this build"),
            Self::NoSetup => write!(f, "the release has no signed setup"),
            Self::Network(e) => write!(f, "download failed: {e}"),
            Self::Disk(e) => write!(f, "update folder: {e}"),
            Self::Digest => write!(f, "the setup does not match its published SHA-256"),
            Self::Signature => write!(f, "the setup's signature is not valid"),
            Self::Cancelled => write!(f, "download cancelled"),
            Self::Declined => write!(f, "the administrator prompt was declined"),
            Self::Launch(e) => write!(f, "could not start the setup: {e}"),
        }
    }
}

/// A downloaded setup whose digest and signature matched. Its file stays open, shared for reading only, so it cannot
/// change before `launch_setup` runs it.
#[derive(Debug)]
pub struct VerifiedSetup {
    pub path: PathBuf,
    _file: File,
}

/// Blocking; call off the UI thread. Ok(None) when this build is the latest (or nothing is released yet).
pub fn check() -> Result<Option<Release>, String> {
    let url = Url { https: true, host: "api.github.com", port: 443, path: LATEST_PATH };
    let headers = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28";
    let (status, body) = http::get(&url, headers, TIMEOUT_MS)?;
    match status {
        200 => newer(&parse_latest(&body)?, env!("CARGO_PKG_VERSION")),
        404 => Ok(None),
        _ => Err(format!("GitHub answered HTTP {status}")),
    }
}

fn parse_latest(body: &[u8]) -> Result<Release, String> {
    let release: Value = serde_json::from_slice(body).map_err(|e| format!("release: {e}"))?;
    let field = |name: &str| release.get(name).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let version = field("tag_name").trim_start_matches(['v', 'V']).to_string();
    let url = field("html_url");
    // Only Near's own release pages are ever opened.
    if !is_release_page(&url) {
        return Err(format!("unexpected release page {url:?}"));
    }
    let setup = release.get("assets").and_then(Value::as_array).and_then(|assets| find_setup(assets, &version));
    Ok(Release { version, url, setup })
}

fn find_setup(assets: &[Value], version: &str) -> Option<Asset> {
    let name = setup_name(version)?;
    let named = |wanted: &str| assets.iter().find(|asset| asset.get("name").and_then(Value::as_str) == Some(wanted));
    let download_url = |asset: &Value| {
        let url = asset.get("browser_download_url").and_then(Value::as_str)?;
        download_path(url).map(|_| url.to_string())
    };
    let setup = named(&name)?;
    let signature = named(&format!("{name}.sig"))?;
    let size = setup.get("size").and_then(Value::as_u64).filter(|size| (1..=MAX_SETUP).contains(size))?;
    let sha256 = from_hex(setup.get("digest").and_then(Value::as_str)?.strip_prefix("sha256:")?.as_bytes())?;
    Some(Asset { url: download_url(setup)?, size, sha256, signature_url: download_url(signature)? })
}

/// The setup's file name, None for a version that is unsafe in a path.
fn setup_name(version: &str) -> Option<String> {
    let safe = !version.is_empty() && version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    safe.then(|| format!("Near-{version}-setup.exe"))
}

/// The path on github.com of one of Near's release downloads, None for any other URL.
fn download_path(url: &str) -> Option<&str> {
    let plain = url.bytes().all(|b| b.is_ascii_graphic()) && !url.contains("..");
    (plain && url.starts_with(DOWNLOAD_PREFIX)).then(|| &url["https://github.com".len()..])
}

/// One of Near's release pages: the only links the update note opens.
pub fn is_release_page(url: &str) -> bool {
    url.to_ascii_lowercase().starts_with(&RELEASES_URL.to_ascii_lowercase())
}

fn newer(release: &Release, current: &str) -> Result<Option<Release>, String> {
    let latest = parse_version(&release.version).ok_or_else(|| format!("unreadable version {:?}", release.version))?;
    let current = parse_version(current).ok_or_else(|| format!("unreadable version {current:?}"))?;
    Ok((latest > current).then(|| release.clone()))
}

/// "1.2.3", "v1.2" or "1.2.3-beta" -> [1, 2, 3]; missing parts are 0, a suffix after '-' or '+' is ignored.
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let core = text.trim().trim_start_matches(['v', 'V']).split(['-', '+']).next()?;
    let mut parts = [0u64; 3];
    for (count, part) in core.split('.').enumerate() {
        if count == 3 {
            return None;
        }
        parts[count] = part.parse().ok()?;
    }
    Some(parts)
}

/// Blocking; call off the UI thread. Downloads the release's setup and its signature, reporting (bytes done, total),
/// and returns it only once verified. Any failure deletes the download.
pub fn download_and_verify(
    release: &Release,
    progress: &dyn Fn(u64, u64),
    cancel: &AtomicBool,
) -> Result<VerifiedSetup, UpdateError> {
    if !matches!(newer(release, env!("CARGO_PKG_VERSION")), Ok(Some(_))) {
        return Err(UpdateError::NotNewer);
    }
    let (Some(setup), Some(name)) = (&release.setup, setup_name(&release.version)) else {
        return Err(UpdateError::NoSetup);
    };
    let folder = updates_folder().ok_or_else(|| UpdateError::Disk("LOCALAPPDATA is not set".into()))?;
    fs::create_dir_all(&folder).map_err(disk)?;
    remove_old_setups(&folder);
    let path = folder.join(&name);
    let partial = folder.join(format!("{name}.partial"));
    let result = fetch_and_verify(setup, &partial, &path, progress, cancel);
    if result.is_err() {
        let _ = fs::remove_file(&partial);
        let _ = fs::remove_file(&path);
    }
    result.map(|file| VerifiedSetup { path, _file: file })
}

fn fetch_and_verify(
    setup: &Asset,
    partial: &Path,
    path: &Path,
    progress: &dyn Fn(u64, u64),
    cancel: &AtomicBool,
) -> Result<File, UpdateError> {
    let mut text = Vec::new();
    download(&setup.signature_url, &mut text, MAX_SIGNATURE, &|_| {}, cancel)?;
    let signature = std::str::from_utf8(&text).ok().and_then(base64_decode).ok_or(UpdateError::Signature)?;
    let mut file = File::create(partial).map_err(disk)?;
    let done = download(&setup.url, &mut file, setup.size, &|done| progress(done, setup.size), cancel)?;
    drop(file);
    if done != setup.size {
        return Err(UpdateError::Network(format!("got {done} of {} bytes", setup.size)));
    }
    fs::rename(partial, path).map_err(disk)?;
    open_verified(path, &setup.sha256, &PUBLIC_KEY, &signature)
}

fn disk(error: std::io::Error) -> UpdateError {
    UpdateError::Disk(error.to_string())
}

/// Earlier downloads; one still in use is left alone.
fn updates_folder() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("Near").join("updates"))
}

/// At start: the setup of a finished update has served its purpose. One still running (it relaunches Near at its end)
/// is in use and stays until the next start.
pub fn remove_finished_setups() {
    if let Some(folder) = updates_folder() {
        remove_old_setups(&folder);
    }
}

fn remove_old_setups(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("Near-") && name.contains("-setup.exe") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Opens `path` shared for reading only (std opens through CreateFileW with GENERIC_READ), then hashes and verifies
/// the bytes read through that same handle, so what was checked is what will run.
fn open_verified(path: &Path, sha256: &[u8; 32], public_key: &[u8; 64], signature: &[u8]) -> Result<File, UpdateError> {
    let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(path).map_err(disk)?;
    let digest = self::sha256(&file).map_err(UpdateError::Disk)?;
    if digest != *sha256 {
        return Err(UpdateError::Digest);
    }
    if !verify_signature(public_key, &digest, signature) {
        return Err(UpdateError::Signature);
    }
    Ok(file)
}

struct Internet(*mut c_void);

impl Drop for Internet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn internet(handle: *mut c_void, what: &str) -> Result<Internet, UpdateError> {
    if handle.is_null() {
        Err(UpdateError::Network(format!("{what}: {}", windows::core::Error::from_thread())))
    } else {
        Ok(Internet(handle))
    }
}

/// Streams one of Near's release downloads into `out`, refusing more than `limit` bytes. Returns the bytes written.
fn download(
    url: &str,
    out: &mut dyn Write,
    limit: u64,
    progress: &dyn Fn(u64),
    cancel: &AtomicBool,
) -> Result<u64, UpdateError> {
    let path = download_path(url).ok_or_else(|| UpdateError::Network(format!("unexpected download {url:?}")))?;
    let network = |what: &'static str| move |e: windows::core::Error| UpdateError::Network(format!("{what}: {e}"));
    unsafe {
        let agent = HSTRING::from(format!("Near/{}", env!("CARGO_PKG_VERSION")));
        let session = internet(
            WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0),
            "open",
        )?;
        let timeout = DOWNLOAD_TIMEOUT_MS;
        WinHttpSetTimeouts(session.0, timeout, timeout, timeout, timeout).map_err(network("timeouts"))?;
        let connection = internet(WinHttpConnect(session.0, w!("github.com"), 443, 0), "connect")?;
        // Redirects are followed under WinHTTP's default policy, which refuses https -> http.
        let request = internet(
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "request",
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(network("send"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(network("receive"))?;
        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(network("status"))?;
        if status != 200 {
            return Err(UpdateError::Network(format!("HTTP {status}")));
        }
        let mut buffer = vec![0u8; 64 << 10];
        let mut done = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(UpdateError::Cancelled);
            }
            let mut read = 0u32;
            WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut read)
                .map_err(network("read"))?;
            if read == 0 {
                return Ok(done);
            }
            done += u64::from(read);
            if done > limit {
                return Err(UpdateError::Network("download larger than expected".into()));
            }
            out.write_all(&buffer[..read as usize]).map_err(disk)?;
            progress(done);
        }
    }
}

/// Runs the verified setup (`/SILENT /NORESTART`); Ok once its process started.
pub fn launch_setup(setup: VerifiedSetup) -> Result<(), UpdateError> {
    let file = HSTRING::from(setup.path.as_path());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        // "open", not "runas": the setup elevates itself, so its runasoriginaluser relaunch of Near stays unelevated.
        // A declined UAC prompt then ends the setup on its own instead of returning ERROR_CANCELLED here.
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: w!("/SILENT /NORESTART"),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        // ShellExecuteEx may hand the launch to COM; this worker thread has no apartment yet.
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let launched = ShellExecuteExW(&mut info);
        if com.is_ok() {
            CoUninitialize();
        }
        match launched {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(UpdateError::Declined),
            Err(e) => Err(UpdateError::Launch(e.to_string())),
            Ok(()) if info.hProcess.is_invalid() => Err(UpdateError::Launch("no process".into())),
            Ok(()) => {
                let _ = CloseHandle(info.hProcess);
                // Only now, with the setup's process running from it, the verified file is let go.
                drop(setup);
                Ok(())
            }
        }
    }
}

fn algorithm(id: PCWSTR) -> Result<Owned<BCRYPT_ALG_HANDLE>, String> {
    unsafe {
        let mut handle = Owned::new(BCRYPT_ALG_HANDLE::default());
        BCryptOpenAlgorithmProvider(&mut *handle, id, PCWSTR::null(), BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0))
            .ok()
            .map_err(|e| format!("CNG: {e}"))?;
        Ok(handle)
    }
}

fn sha256(mut input: impl Read) -> Result<[u8; 32], String> {
    let algorithm = algorithm(BCRYPT_SHA256_ALGORITHM)?;
    let failed = |e: windows::core::Error| format!("SHA-256: {e}");
    unsafe {
        let mut hash = Owned::new(BCRYPT_HASH_HANDLE::default());
        BCryptCreateHash(*algorithm, &mut *hash, None, None, 0).ok().map_err(failed)?;
        let mut buffer = vec![0u8; 64 << 10];
        loop {
            let read = input.read(&mut buffer).map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            BCryptHashData(*hash, &buffer[..read], 0).ok().map_err(failed)?;
        }
        let mut digest = [0u8; 32];
        BCryptFinishHash(*hash, &mut digest, 0).ok().map_err(failed)?;
        Ok(digest)
    }
}

fn import_public_key(algorithm: BCRYPT_ALG_HANDLE, point: &[u8; 64]) -> Option<Owned<BCRYPT_KEY_HANDLE>> {
    let mut blob = Vec::with_capacity(8 + point.len());
    blob.extend_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
    blob.extend_from_slice(&32u32.to_le_bytes());
    blob.extend_from_slice(point);
    unsafe {
        let mut key = Owned::new(BCRYPT_KEY_HANDLE::default());
        BCryptImportKeyPair(algorithm, None, BCRYPT_ECCPUBLIC_BLOB, &mut *key, &blob, 0).is_ok().then_some(key)
    }
}

/// ECDSA P-256 over a SHA-256 digest; `signature` is r || s (IEEE P1363).
fn verify_signature(public_key: &[u8; 64], digest: &[u8; 32], signature: &[u8]) -> bool {
    if signature.len() != 64 {
        return false;
    }
    let Ok(algorithm) = algorithm(BCRYPT_ECDSA_P256_ALGORITHM) else { return false };
    let Some(key) = import_public_key(*algorithm, public_key) else { return false };
    unsafe { BCryptVerifySignature(*key, None, digest, signature, BCRYPT_FLAGS(0)) == STATUS_SUCCESS }
}

/// Standard base64, padding optional, whitespace ignored.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let digits = digits.strip_suffix(b"==").or_else(|| digits.strip_suffix(b"=")).unwrap_or(&digits);
    let mut out = Vec::with_capacity(digits.len() * 3 / 4);
    let (mut bits, mut count) = (0u32, 0);
    for &c in digits {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6 | u32::from(value)) & 0xFFF;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    // Six bits left over means a lone final digit, which encodes no byte.
    (count < 6).then_some(out)
}

const fn from_hex<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    const fn nibble(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    if text.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        let (Some(high), Some(low)) = (nibble(text[2 * i]), nibble(text[2 * i + 1])) else { return None };
        out[i] = high << 4 | low;
        i += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::Cryptography::{
        BCryptExportKey, BCryptFinalizeKeyPair, BCryptGenerateKeyPair, BCryptSignHash,
    };

    fn release(version: &str) -> Release {
        Release { version: version.into(), url: format!("{RELEASES_URL}tag/v{version}"), setup: None }
    }

    #[test]
    fn versions_compare_by_number_not_text() {
        assert_eq!(parse_version("1.0.13"), Some([1, 0, 13]));
        assert_eq!(parse_version("v2.1"), Some([2, 1, 0]));
        assert_eq!(parse_version("1.0.14-beta.1"), Some([1, 0, 14]));
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("one"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(newer(&release("1.0.14"), "1.0.13"), Ok(Some(release("1.0.14"))));
        assert_eq!(newer(&release("1.0.10"), "1.0.9"), Ok(Some(release("1.0.10"))));
        assert_eq!(newer(&release("1.0.13"), "1.0.13"), Ok(None));
        assert_eq!(newer(&release("1.0.9"), "1.0.13"), Ok(None));
        assert_eq!(newer(&release("2.0"), "1.9.9"), Ok(Some(release("2.0"))));
        assert!(newer(&release("latest"), "1.0.13").is_err());
    }

    #[test]
    fn the_latest_release_is_read_from_githubs_answer() {
        let body = br#"{"tag_name": "v1.1.0", "name": "Near 1.1.0", "html_url": "https://github.com/jlbjulio/Near/releases/tag/v1.1.0", "draft": false}"#;
        let latest = parse_latest(body).unwrap();
        let page = "https://github.com/jlbjulio/Near/releases/tag/v1.1.0";
        assert_eq!(latest, Release { version: "1.1.0".into(), url: page.into(), setup: None });
        assert!(parse_latest(br#"{"tag_name": "v1.1.0", "html_url": "https://example.com/near"}"#).is_err());
        assert!(parse_latest(br#"{"message": "Not Found"}"#).is_err());
        assert!(parse_latest(b"<html>").is_err());
    }

    const DIGEST: &str = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn answer(setup_name: &str, setup_url: &str, digest: &str, signature_name: &str) -> Vec<u8> {
        serde_json::json!({
            "tag_name": "v2.1.0",
            "html_url": "https://github.com/jlbjulio/Near/releases/tag/v2.1.0",
            "assets": [
                {"name": "Near-2.1.0.zip", "size": 10, "browser_download_url": format!("{DOWNLOAD_PREFIX}v2.1.0/Near-2.1.0.zip")},
                {"name": setup_name, "size": 1234, "digest": digest, "browser_download_url": setup_url},
                {"name": signature_name, "size": 89, "browser_download_url": format!("{DOWNLOAD_PREFIX}v2.1.0/{signature_name}")},
            ],
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn the_signed_setup_is_found_among_the_assets() {
        let setup_url = format!("{DOWNLOAD_PREFIX}v2.1.0/Near-2.1.0-setup.exe");
        let body = answer("Near-2.1.0-setup.exe", &setup_url, DIGEST, "Near-2.1.0-setup.exe.sig");
        let setup = parse_latest(&body).unwrap().setup.unwrap();
        assert_eq!(setup.url, setup_url);
        assert_eq!(setup.size, 1234);
        assert_eq!(setup.sha256, from_hex(&DIGEST.as_bytes()[7..]).unwrap());
        assert_eq!(setup.signature_url, format!("{DOWNLOAD_PREFIX}v2.1.0/Near-2.1.0-setup.exe.sig"));
        assert_eq!(download_path(&setup.url), Some("/jlbjulio/Near/releases/download/v2.1.0/Near-2.1.0-setup.exe"));

        // Each of these leaves the version readable but without a setup to download.
        let (name, signature) = ("Near-2.1.0-setup.exe", "Near-2.1.0-setup.exe.sig");
        let sha1 = "sha1:a9993e364706816aba3e25717850c26c9cd0d89d";
        for body in [
            answer("Near-2.0.0-setup.exe", &setup_url, DIGEST, signature),
            answer(name, &setup_url, DIGEST, "Near-2.1.0-setup.sig"),
            answer(name, "https://example.com/Near-2.1.0-setup.exe", DIGEST, signature),
            answer(name, "http://github.com/jlbjulio/Near/releases/download/v2.1.0/x.exe", DIGEST, signature),
            answer(name, &format!("{DOWNLOAD_PREFIX}../../../other/x.exe"), DIGEST, signature),
            answer(name, &setup_url, sha1, signature),
            answer(name, &setup_url, "sha256:ba78", signature),
        ] {
            let release = parse_latest(&body).unwrap();
            assert_eq!((release.version.as_str(), release.setup), ("2.1.0", None));
        }
        assert_eq!(setup_name("2.1.0/../x"), None);
    }

    #[test]
    fn base64_decodes_with_or_without_padding() {
        assert_eq!(base64_decode("aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(base64_decode(" aGVs\r\nbG8\n"), Some(b"hello".to_vec()));
        assert_eq!(base64_decode("+/8="), Some(vec![0xfb, 0xff]));
        assert_eq!(base64_decode(""), Some(vec![]));
        assert_eq!(base64_decode("aGVsb"), None);
        assert_eq!(base64_decode("aGV$bG8="), None);
    }

    #[test]
    fn sha256_matches_the_standard_vector() {
        assert_eq!(sha256(&b"abc"[..]).unwrap(), from_hex(&DIGEST.as_bytes()[7..]).unwrap());
    }

    /// A fresh P-256 key: the key (dropped before its provider) and its public point.
    fn test_key() -> (Owned<BCRYPT_KEY_HANDLE>, Owned<BCRYPT_ALG_HANDLE>, [u8; 64]) {
        let algorithm = algorithm(BCRYPT_ECDSA_P256_ALGORITHM).unwrap();
        unsafe {
            let mut key = Owned::new(BCRYPT_KEY_HANDLE::default());
            BCryptGenerateKeyPair(*algorithm, &mut *key, 256, 0).unwrap();
            BCryptFinalizeKeyPair(*key, 0).unwrap();
            let mut blob = [0u8; 72];
            let mut length = 0;
            BCryptExportKey(*key, None, BCRYPT_ECCPUBLIC_BLOB, Some(&mut blob), &mut length, 0).unwrap();
            assert_eq!(length, 72);
            (key, algorithm, blob[8..].try_into().unwrap())
        }
    }

    fn sign(key: &Owned<BCRYPT_KEY_HANDLE>, digest: &[u8; 32]) -> Vec<u8> {
        let mut signature = vec![0u8; 64];
        let mut length = 0;
        unsafe { BCryptSignHash(**key, None, digest, Some(&mut signature), &mut length, BCRYPT_FLAGS(0)) }.unwrap();
        assert_eq!(length, 64);
        signature
    }

    #[test]
    fn only_the_matching_signature_is_accepted() {
        let (key, _algorithm, public) = test_key();
        let digest = sha256(&b"Near setup"[..]).unwrap();
        let signature = sign(&key, &digest);
        assert!(verify_signature(&public, &digest, &signature));
        let mut flipped = signature.clone();
        flipped[10] ^= 1;
        assert!(!verify_signature(&public, &digest, &flipped));
        assert!(!verify_signature(&public, &sha256(&b"other"[..]).unwrap(), &signature));
        assert!(!verify_signature(&public, &digest, &signature[..63]));
        assert!(!verify_signature(&PUBLIC_KEY, &digest, &signature));
    }

    #[test]
    fn nears_public_key_is_a_valid_point() {
        let algorithm = algorithm(BCRYPT_ECDSA_P256_ALGORITHM).unwrap();
        assert!(import_public_key(*algorithm, &PUBLIC_KEY).is_some());
        let mut off_curve = PUBLIC_KEY;
        off_curve[63] ^= 1;
        assert!(import_public_key(*algorithm, &off_curve).is_none());
    }

    #[test]
    fn a_verified_setup_stays_locked_against_changes() {
        let path = std::env::temp_dir().join(format!("Near-test-{}-setup.exe", std::process::id()));
        fs::write(&path, b"setup bytes").unwrap();
        let (key, _algorithm, public) = test_key();
        let digest = sha256(&b"setup bytes"[..]).unwrap();
        let signature = sign(&key, &digest);

        assert_eq!(open_verified(&path, &[0; 32], &public, &signature).unwrap_err(), UpdateError::Digest);
        assert_eq!(open_verified(&path, &digest, &PUBLIC_KEY, &signature).unwrap_err(), UpdateError::Signature);
        let file = open_verified(&path, &digest, &public, &signature).unwrap();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::remove_file(&path).is_err());
        drop(file);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn finished_setups_are_removed_and_nothing_else() {
        let folder = std::env::temp_dir().join(format!("near-updates-test-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("Near-2.1.1-setup.exe"), b"x").unwrap();
        fs::write(folder.join("notes.txt"), b"x").unwrap();
        remove_old_setups(&folder);
        assert!(!folder.join("Near-2.1.1-setup.exe").exists());
        assert!(folder.join("notes.txt").exists());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_a_newer_release_with_a_setup_is_downloaded() {
        let cancel = AtomicBool::new(false);
        let current = env!("CARGO_PKG_VERSION");
        for version in ["0.0.1", current] {
            assert_eq!(download_and_verify(&release(version), &|_, _| {}, &cancel).unwrap_err(), UpdateError::NotNewer);
        }
        assert_eq!(download_and_verify(&release("999.0.0"), &|_, _| {}, &cancel).unwrap_err(), UpdateError::NoSetup);
    }
}
