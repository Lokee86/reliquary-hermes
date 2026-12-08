use super::{
    CALLBACK_PATH, CompanionOAuthCallback, CompanionOAuthError, CompanionOAuthStart, Result, TTL,
    Url, graphic, same,
};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_HEADERS: usize = 8192;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);

/// A temporary desktop callback listener on a dynamically allocated loopback port.
pub struct CompanionOAuthLoopback {
    listener: TcpListener,
    address: SocketAddr,
}

impl CompanionOAuthLoopback {
    /// Bind a local port before requesting a sign-in from the profile service.
    pub fn bind() -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| CompanionOAuthError::Loopback)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| CompanionOAuthError::Loopback)?;
        let address = listener
            .local_addr()
            .map_err(|_| CompanionOAuthError::Loopback)?;
        Ok(Self { listener, address })
    }

    /// The redirect to supply to the profile service.
    pub fn redirect_uri(&self) -> String {
        format!("http://{}{CALLBACK_PATH}", self.address)
    }

    /// Wait for the browser and accept only a callback matching the issued sign-in.
    pub fn receive(self, start: &CompanionOAuthStart) -> Result<CompanionOAuthCallback> {
        let authorize =
            Url::parse(&start.authorization_url).map_err(|_| CompanionOAuthError::Callback)?;
        let state = query_field(&authorize, "state")
            .filter(|state| state.len() == 43 && graphic(state, 43))
            .ok_or(CompanionOAuthError::Callback)?;
        let redirect = self.redirect_uri();
        if query_field(&authorize, "redirect_uri").as_deref() != Some(&redirect) {
            return Err(CompanionOAuthError::Callback);
        }

        let deadline = Instant::now() + TTL;
        while Instant::now() < deadline {
            match self.listener.accept() {
                Ok((mut stream, peer)) if peer.ip().is_loopback() => {
                    // Accepted sockets inherit non-blocking mode from the listener on Windows and macOS.
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let callback = read_target(
                        &mut stream,
                        self.address,
                        deadline.min(Instant::now() + CONNECTION_TIMEOUT),
                    )
                    .and_then(|target| parse_callback(&redirect, &target, &state));
                    match callback {
                        Some(Ok(callback)) => {
                            respond(&mut stream, true);
                            return Ok(callback);
                        }
                        Some(Err(error)) => {
                            respond(&mut stream, false);
                            return Err(error);
                        }
                        None => respond(&mut stream, false),
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(CompanionOAuthError::Loopback),
            }
        }
        Err(CompanionOAuthError::Challenge)
    }
}

fn read_target(stream: &mut TcpStream, address: SocketAddr, deadline: Instant) -> Option<String> {
    let mut headers = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new([0u8; 1024]);
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(remaining)).ok()?;
        let count = match stream.read(&mut *chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if count == 0 || headers.len() + count > MAX_HEADERS {
            return None;
        }
        headers.extend_from_slice(&chunk[..count]);
        if let Some(end) = headers.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&headers[..end]).ok()?;
            let mut lines = headers.split("\r\n");
            let request = lines.next()?.strip_prefix("GET ")?;
            let (target, version) = request.split_once(' ')?;
            if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
                return None;
            }
            let mut hosts = lines.filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("host").then(|| value.trim())
            });
            if hosts.next() != Some(address.to_string().as_str()) || hosts.next().is_some() {
                return None;
            }
            return Some(target.to_owned());
        }
    }
}

fn parse_callback(
    redirect: &str,
    target: &str,
    expected: &str,
) -> Option<Result<CompanionOAuthCallback>> {
    let query = target.strip_prefix(CALLBACK_PATH)?.strip_prefix('?')?;
    if query.contains('#') || !graphic(query, MAX_HEADERS) {
        return None;
    }
    let url = Url::parse(&format!("{redirect}?{query}")).ok()?;
    let state = query_field(&url, "state")?;
    if !same(&state, expected) {
        return None;
    }
    if url.query_pairs().any(|(key, _)| key == "error") {
        return Some(Err(CompanionOAuthError::Verification));
    }
    let code = query_field(&url, "code").filter(|code| graphic(code, 2048))?;
    Some(Ok(CompanionOAuthCallback { code, state }))
}

pub(super) fn query_field(url: &Url, name: &str) -> Option<String> {
    let mut matches = url.query_pairs().filter(|(key, _)| key == name);
    let (_, value) = matches.next()?;
    matches.next().is_none().then(|| value.into_owned())
}

fn respond(stream: &mut TcpStream, accepted: bool) {
    let (status, body) = if accepted {
        (
            "200 OK",
            "Sign-in response received. Return to Reliquary to finish.",
        )
    } else {
        (
            "400 Bad Request",
            "The Reliquary sign-in callback could not be accepted.",
        )
    };
    let _ = stream.set_write_timeout(Some(CONNECTION_TIMEOUT));
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
}
