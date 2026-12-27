//! The few web requests Echo makes, sent with the client that is part of Windows. That brings
//! encryption and proxies along without adding any of it to Echo.

use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, ERROR_WINHTTP_CANNOT_CONNECT, ERROR_WINHTTP_CONNECTION_ERROR,
    ERROR_WINHTTP_NAME_NOT_RESOLVED,
    ERROR_WINHTTP_SECURE_FAILURE, ERROR_WINHTTP_TIMEOUT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebError {
    /// Nothing answers at that address.
    Offline,
    TimedOut,
    /// The Windows error code of anything else.
    Broken(u32),
}

impl WebError {
    fn last() -> Self {
        Self::from_code(unsafe { GetLastError() }.0)
    }

    fn from_code(code: u32) -> Self {
        match code {
            ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_NAME_NOT_RESOLVED => Self::Offline,
            ERROR_WINHTTP_TIMEOUT => Self::TimedOut,
            other => Self::Broken(other),
        }
    }
}

impl From<windows::core::Error> for WebError {
    fn from(error: windows::core::Error) -> Self {
        // The code sits in the lower half of the HRESULT.
        Self::from_code(error.code().0 as u32 & 0xFFFF)
    }
}

impl fmt::Display for WebError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Offline => write!(f, "nothing answers there"),
            Self::TimedOut => write!(f, "no answer in time"),
            Self::Broken(ERROR_WINHTTP_SECURE_FAILURE) => write!(f, "its certificate is not trusted"),
            Self::Broken(code) => write!(f, "the connection broke (Windows error {code})"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Address {
    secure: bool,
    host: String,
    port: u16,
    path: String,
}

impl Address {
    fn parse(url: &str) -> Option<Self> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let secure = scheme.eq_ignore_ascii_case("https");
        if !secure && !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let (authority, path) = match rest.find(['/', '?']) {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let (host, port) = match authority.rsplit_once(':') {
            // The colons inside [::1] are part of the address.
            Some((host, port)) if !port.contains(']') => (host, port.parse().ok()?),
            _ => (authority, if secure { 443 } else { 80 }),
        };
        if host.is_empty() || host.contains('@') {
            return None;
        }
        Some(Self {
            secure,
            host: host.to_string(),
            port,
            path: if path.starts_with('/') { path.to_string() } else { format!("/{path}") },
        })
    }

    /// Runs on this computer, so no proxy may get in between.
    fn is_local(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost") || self.host == "[::1]" || self.host.starts_with("127.")
    }
}

struct Handle(*mut c_void);

// WinHTTP handles may be used from any thread, and each request here stays on one.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, WebError> {
        if raw.is_null() {
            return Err(WebError::last());
        }
        Ok(Self(raw))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The way to a server, which is kept open between requests.
struct Line {
    // Dropped in this order: the connection belongs to the session.
    connection: Handle,
    _session: Handle,
}

/// One address.
pub struct Endpoint {
    address: Address,
    line: Arc<Line>,
}

impl Endpoint {
    /// `None` if `url` is not an http(s) address.
    pub fn new(url: &str) -> Option<Self> {
        let address = Address::parse(url)?;
        let access = if address.is_local() {
            WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        };
        unsafe {
            let session = Handle::new(WinHttpOpen(w!("Echo"), access, PCWSTR::null(), PCWSTR::null(), 0)).ok()?;
            let host = wide(&address.host);
            let connection =
                Handle::new(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), address.port, 0)).ok()?;
            Some(Self {
                address,
                line: Arc::new(Line {
                    connection,
                    _session: session,
                }),
            })
        }
    }

    /// Another address on the same server, reached the same way.
    pub fn at(&self, path: &str) -> Self {
        Self {
            address: Address {
                path: path.to_string(),
                ..self.address.clone()
            },
            line: Arc::clone(&self.line),
        }
    }

    /// GET without a `body`, POST with one. `headers` are whole lines ending in `\r\n`.
    pub fn send(
        &self,
        headers: &str,
        body: Option<&[u8]>,
        connect: Duration,
        answer: Duration,
    ) -> Result<Answer, WebError> {
        match self.send_once(headers, body, connect, answer) {
            // Servers hang up on connections that have been quiet for a few seconds, which can
            // happen just as this one is used again. The next attempt opens a new one.
            Err(WebError::Broken(ERROR_WINHTTP_CONNECTION_ERROR)) => self.send_once(headers, body, connect, answer),
            result => result,
        }
    }

    fn send_once(
        &self,
        headers: &str,
        body: Option<&[u8]>,
        connect: Duration,
        answer: Duration,
    ) -> Result<Answer, WebError> {
        const LONGEST_SEND: i32 = 30_000;

        let verb = if body.is_some() { w!("POST") } else { w!("GET") };
        let flags = if self.address.secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let path = wide(&self.address.path);
        let headers: Vec<u16> = headers.encode_utf16().collect();
        let body = body.unwrap_or_default();
        let (connect, answer) = (connect.as_millis() as i32, answer.as_millis() as i32);
        unsafe {
            let request = Handle::new(WinHttpOpenRequest(
                self.line.connection.0,
                verb,
                PCWSTR(path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            ))?;
            WinHttpSetTimeouts(request.0, connect, connect, LONGEST_SEND, answer)?;
            let sent = WinHttpSendRequest(
                request.0,
                (!headers.is_empty()).then_some(&headers[..]),
                (!body.is_empty()).then_some(body.as_ptr().cast()),
                body.len() as u32,
                body.len() as u32,
                0,
            );
            sent.map_err(|problem| match problem.into() {
                // A server on this computer can be reached at once or not at all. If it takes
                // longer, Windows has picked a port that is still taken by an earlier connection,
                // and will pick another one next time.
                WebError::TimedOut if self.address.is_local() => WebError::Broken(ERROR_WINHTTP_CONNECTION_ERROR),
                other => other,
            })?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;

            let (mut status, mut size) = (0u32, size_of::<u32>() as u32);
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut status).cast()),
                &mut size,
                std::ptr::null_mut(),
            )?;
            Ok(Answer { request, status })
        }
    }
}

/// An answer on its way in. Dropping it hangs up, which also tells the server to stop working.
pub struct Answer {
    request: Handle,
    pub status: u32,
}

impl Answer {
    /// Add whatever arrives next to `to`. `false` once everything has.
    pub fn read_more(&mut self, to: &mut Vec<u8>) -> Result<bool, WebError> {
        unsafe {
            let mut available = 0;
            WinHttpQueryDataAvailable(self.request.0, &mut available)?;
            if available == 0 {
                return Ok(false);
            }
            let start = to.len();
            to.resize(start + available as usize, 0);
            let mut read = 0;
            WinHttpReadData(self.request.0, to[start..].as_mut_ptr().cast(), available, &mut read)?;
            to.truncate(start + read as usize);
            Ok(read > 0)
        }
    }

    pub fn read_all(mut self) -> Result<String, WebError> {
        let mut bytes = Vec::new();
        while self.read_more(&mut bytes)? {}
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_server::read_request;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn a_connection_that_was_closed_in_between_is_opened_again() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                // It offers to keep the connection for the next request, but hangs up after a
                // while, as the engine does when nothing is dictated for five seconds.
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&mut stream);
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
                thread::sleep(Duration::from_millis(30));
            }
        });
        let endpoint = Endpoint::new(&format!("http://127.0.0.1:{port}/")).unwrap();
        let patience = Duration::from_secs(5);
        for pause in [100, 0, 0] {
            let answer = endpoint.send("", Some(b"sound"), patience, patience).unwrap();
            assert_eq!(answer.read_all().unwrap(), "ok");
            thread::sleep(Duration::from_millis(pause));
        }
        server.join().unwrap();
    }

    #[test]
    fn everything_on_a_server_is_asked_over_one_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            [(); 3].map(|()| {
                let request = read_request(&mut stream);
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
                String::from_utf8(request).unwrap().split(' ').nth(1).unwrap().to_string()
            })
        });
        let endpoint = Endpoint::new(&format!("http://127.0.0.1:{port}/first")).unwrap();
        let patience = Duration::from_secs(5);
        for endpoint in [&endpoint.at("/second"), &endpoint, &endpoint.at("/third")] {
            endpoint.send("", None, patience, patience).unwrap().read_all().unwrap();
        }
        assert_eq!(server.join().unwrap(), ["/second", "/first", "/third"]);
    }

    #[test]
    fn reads_every_kind_of_address_people_write_down() {
        let parse = |url| Address::parse(url).map(|a| (a.secure, a.host, a.port, a.path));
        let is = |secure, host: &str, port, path: &str| Some((secure, host.to_string(), port, path.to_string()));

        assert_eq!(parse("http://127.0.0.1:8765/v1/audio"), is(false, "127.0.0.1", 8765, "/v1/audio"));
        assert_eq!(parse(" HTTPS://api.example.com/v1?key=a:b "), is(true, "api.example.com", 443, "/v1?key=a:b"));
        assert_eq!(parse("http://[::1]:80"), is(false, "[::1]", 80, "/"));
        assert_eq!(parse("http://[::1]"), is(false, "[::1]", 80, "/"));
        assert_eq!(parse("http://box?x=1"), is(false, "box", 80, "/?x=1"));
        for wrong in ["", "127.0.0.1:8000", "ftp://box", "http://", "http://me@box", "http://box:port"] {
            assert_eq!(parse(wrong), None, "{wrong}");
        }
        assert!(Address::parse("http://localhost:1").unwrap().is_local());
        assert!(!Address::parse("https://api.example.com").unwrap().is_local());
    }
}
