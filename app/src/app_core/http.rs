//! Blocking HTTP GET over WinHTTP for the update check and SteelSeries Sonar's local API. Call off the UI thread.
use std::ffi::c_void;
use windows::{
    Win32::Networking::WinHttp::{
        SECURITY_FLAG_IGNORE_CERT_CN_INVALID, SECURITY_FLAG_IGNORE_CERT_DATE_INVALID, SECURITY_FLAG_IGNORE_UNKNOWN_CA,
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
        WINHTTP_OPTION_SECURITY_FLAGS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle,
        WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    },
    core::{HSTRING, PCWSTR, w},
};

/// Larger bodies are refused: neither the release list nor Sonar's answers come near it.
const MAX_BODY: usize = 1 << 20;

pub struct Url<'a> {
    pub https: bool,
    pub host: &'a str,
    pub port: u16,
    /// Path and query, starting with '/'.
    pub path: &'a str,
}

struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn open(handle: *mut c_void, what: &str) -> Result<Handle, String> {
    if handle.is_null() { Err(format!("{what}: {}", windows::core::Error::from_thread())) } else { Ok(Handle(handle)) }
}

/// GET `url` with `headers` ("Name: value" lines joined by "\r\n"). Returns the status code and the body.
/// A self-signed certificate is accepted only from the loopback address (Sonar's local server uses one).
pub fn get(url: &Url, headers: &str, timeout_ms: i32) -> Result<(u32, Vec<u8>), String> {
    let loopback = url.host == "127.0.0.1" || url.host.eq_ignore_ascii_case("localhost");
    unsafe {
        let agent = HSTRING::from(format!("Near/{}", env!("CARGO_PKG_VERSION")));
        let session = open(
            WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0),
            "open",
        )?;
        WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms).map_err(|e| e.to_string())?;
        let connection = open(WinHttpConnect(session.0, &HSTRING::from(url.host), url.port, 0), "connect")?;
        let flags = if url.https { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let request = open(
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(url.path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            ),
            "request",
        )?;
        if url.https && loopback {
            let ignore = SECURITY_FLAG_IGNORE_UNKNOWN_CA
                | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID;
            WinHttpSetOption(Some(request.0), WINHTTP_OPTION_SECURITY_FLAGS, Some(&ignore.to_le_bytes()))
                .map_err(|e| e.to_string())?;
        }
        let headers: Vec<u16> = headers.encode_utf16().collect();
        WinHttpSendRequest(request.0, (!headers.is_empty()).then_some(&headers[..]), None, 0, 0, 0)
            .map_err(|e| format!("send: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| format!("receive: {e}"))?;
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
        .map_err(|e| format!("status: {e}"))?;
        let mut body = Vec::new();
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request.0, &mut available).map_err(|e| format!("read: {e}"))?;
            if available == 0 {
                break;
            }
            if body.len() + available as usize > MAX_BODY {
                return Err("response too large".into());
            }
            let start = body.len();
            body.resize(start + available as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(request.0, body[start..].as_mut_ptr().cast(), available, &mut read)
                .map_err(|e| format!("read: {e}"))?;
            body.truncate(start + read as usize);
        }
        Ok((status, body))
    }
}
