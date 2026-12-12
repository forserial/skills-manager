//! A local smart-HTTP git host for the credential tests: Basic auth in front
//! of `git http-backend`, refusing the way real hosts do.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Anyone may read and push here without signing in.
pub(super) const PUBLIC_REPO: &str = "public.git";
/// No account can see this one, so the host answers 404 to every login, as
/// GitHub answers an account without access.
pub(super) const HIDDEN_REPO: &str = "hidden.git";
/// Answers every signed-in request with a git protocol error that repeats
/// the password it was sent, as a careless host might.
pub(super) const ECHO_REPO: &str = "echo.git";

pub(super) struct HttpAuthServer {
    address: SocketAddr,
    logins: Arc<Mutex<Vec<String>>>,
    refusals: Arc<Mutex<Vec<Refusal>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpAuthServer {
    /// Serve the bare repositories under `root` to `accounts`, given as
    /// (login, password); every other repository needs one of them.
    pub fn start(root: &Path, accounts: &[(&str, &str)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let logins = Arc::new(Mutex::new(Vec::new()));
        let refusals = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(Host {
            root: root.to_path_buf(),
            accounts: accounts
                .iter()
                .map(|(login, password)| (login.to_string(), password.to_string()))
                .collect(),
            logins: logins.clone(),
            refusals: refusals.clone(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let host = host.clone();
                std::thread::spawn(move || {
                    let _ = host.serve(stream);
                });
            }
        });
        Self {
            address,
            logins,
            refusals,
            stop,
            thread: Some(thread),
        }
    }

    /// `host:port`, the key stored credentials are filed under.
    pub fn host(&self) -> String {
        self.address.to_string()
    }

    pub fn url(&self, repo: &str) -> String {
        format!("http://{}/{repo}", self.address)
    }

    /// Every login a request carried, in order, accepted or not.
    pub fn logins(&self) -> Vec<String> {
        self.logins.lock().unwrap().clone()
    }

    pub fn forget_logins(&self) {
        self.logins.lock().unwrap().clear();
    }

    /// From now on answer `login`'s requests for `repo` with `status`, 403 or
    /// 404, as a host answers an account that may not see the repository.
    pub fn refuse(&self, login: &str, repo: &str, status: u16) {
        self.refusals.lock().unwrap().push(Refusal {
            login: login.to_string(),
            repo: repo.to_string(),
            status,
        });
    }
}

struct Refusal {
    login: String,
    repo: String,
    status: u16,
}

impl Drop for HttpAuthServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees the flag.
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Host {
    root: PathBuf,
    accounts: Vec<(String, String)>,
    logins: Arc<Mutex<Vec<String>>>,
    refusals: Arc<Mutex<Vec<Refusal>>>,
}

struct Request {
    method: String,
    path: String,
    query: String,
    /// Names in lower case.
    headers: HashMap<String, String>,
}

enum Decision {
    Serve { remote_user: String },
    Refuse(Vec<u8>),
}

impl Host {
    fn serve(&self, stream: TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;
        let Some(request) = read_head(&mut reader)? else {
            return Ok(());
        };
        let expects_continue = request
            .headers
            .get("expect")
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));

        let response = match self.decide(&request) {
            Decision::Refuse(response) => {
                // A client waiting to send its body never sends it; any other
                // body is read so closing does not reset the connection.
                if !expects_continue {
                    read_body(&mut reader, &request.headers)?;
                }
                response
            }
            Decision::Serve { remote_user } => {
                if expects_continue {
                    writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
                }
                let body = read_body(&mut reader, &request.headers)?;
                cgi_response(&self.backend(&request, body, &remote_user)?)
            }
        };
        writer.write_all(&response)?;
        writer.flush()?;
        writer.shutdown(Shutdown::Write)
    }

    fn decide(&self, request: &Request) -> Decision {
        let repo = request
            .path
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or("");
        if repo == PUBLIC_REPO {
            return Decision::Serve {
                remote_user: "anonymous".into(),
            };
        }
        let login = request
            .headers
            .get("authorization")
            .and_then(|value| basic_login(value));
        if let Some((user, _)) = &login {
            self.logins.lock().unwrap().push(user.clone());
        }
        let Some((user, password)) = login.filter(|login| self.accounts.contains(login)) else {
            return Decision::Refuse(plain_response(
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"skills-manager-test\"\r\n",
                "Authentication required\n",
            ));
        };
        let refused = self
            .refusals
            .lock()
            .unwrap()
            .iter()
            .find(|refusal| refusal.login == user && refusal.repo == repo)
            .map(|refusal| refusal.status);
        match refused {
            _ if repo == HIDDEN_REPO => Decision::Refuse(not_found()),
            Some(404) => Decision::Refuse(not_found()),
            Some(_) => Decision::Refuse(plain_response("403 Forbidden", "", "Forbidden\n")),
            None if repo == ECHO_REPO => Decision::Refuse(echoed_password(request, &password)),
            None => Decision::Serve { remote_user: user },
        }
    }

    fn backend(&self, request: &Request, body: Vec<u8>, remote_user: &str) -> io::Result<Vec<u8>> {
        let mut command = Command::new("git");
        command
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", &self.root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", &request.method)
            .env("PATH_INFO", &request.path)
            .env("QUERY_STRING", &request.query)
            .env("CONTENT_LENGTH", body.len().to_string())
            // Receive-pack is only served to a signed-in user.
            .env("REMOTE_USER", remote_user)
            .env("REMOTE_ADDR", "127.0.0.1");
        for (header, variable) in [
            ("content-type", "CONTENT_TYPE"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
            ("git-protocol", "HTTP_GIT_PROTOCOL"),
        ] {
            if let Some(value) = request.headers.get(header) {
                command.env(variable, value);
            }
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        // Written from another thread: the backend may answer before it has
        // read everything, and both pipes would fill.
        let mut stdin = child.stdin.take().expect("piped stdin");
        let writer = std::thread::spawn(move || stdin.write_all(&body));
        let output = child.wait_with_output()?;
        let _ = writer.join();
        Ok(output.stdout)
    }
}

fn read_head(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(None);
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok(Some(Request {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers,
    }))
}

fn read_body(reader: &mut impl BufRead, headers: &HashMap<String, String>) -> io::Result<Vec<u8>> {
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
    if !chunked {
        let length = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        return Ok(body);
    }
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line)?;
        let size = size_line.trim().split(';').next().unwrap_or_default();
        let size = usize::from_str_radix(size, 16)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if size == 0 {
            // Trailers, up to the empty line.
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer)? == 0 || trailer.trim().is_empty() {
                    return Ok(body);
                }
            }
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let mut line_end = [0; 2];
        reader.read_exact(&mut line_end)?;
    }
}

fn not_found() -> Vec<u8> {
    plain_response("404 Not Found", "", "Repository not found\n")
}

/// A ref advertisement that is only a protocol error naming `password`.
fn echoed_password(request: &Request, password: &str) -> Vec<u8> {
    let service = request
        .query
        .split('&')
        .find_map(|pair| pair.strip_prefix("service="))
        .unwrap_or("git-upload-pack");
    let packet = |line: &str| format!("{:04x}{line}", line.len() + 4);
    let body = format!(
        "{}0000{}",
        packet(&format!("# service={service}\n")),
        packet(&format!("ERR access denied for token {password}\n"))
    );
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-{service}-advertisement\r\n\
         Cache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body.as_bytes());
    response
}

fn plain_response(status: &str, extra_headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\n{extra_headers}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A CGI answer (headers, a blank line, the body) as an HTTP/1.1 response.
fn cgi_response(output: &[u8]) -> Vec<u8> {
    let blank_line = [&b"\r\n\r\n"[..], b"\n\n"]
        .into_iter()
        .find_map(|separator| {
            output
                .windows(separator.len())
                .position(|window| window == separator)
                .map(|at| (at, separator.len()))
        });
    let (head, body) = match blank_line {
        Some((at, length)) => (&output[..at], &output[at + length..]),
        None => (&b""[..], output),
    };
    let mut status = "200 OK".to_string();
    let mut headers = String::new();
    for line in String::from_utf8_lossy(head).lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("status") {
            status = value.trim().to_string();
        } else if !name.eq_ignore_ascii_case("content-length") {
            headers.push_str(&format!("{}: {}\r\n", name.trim(), value.trim()));
        }
    }
    let mut response = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn basic_login(header: &str) -> Option<(String, String)> {
    let encoded = header.trim().strip_prefix("Basic ")?.trim();
    let decoded = String::from_utf8(base64_decode(encoded)?).ok()?;
    let (user, password) = decoded.split_once(':')?;
    Some((user.to_string(), password.to_string()))
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut pending = 0;
    let mut decoded = Vec::new();
    for byte in text.bytes().filter(|byte| *byte != b'=') {
        bits = (bits << 6) | ALPHABET.iter().position(|c| *c == byte)? as u32;
        pending += 6;
        if pending >= 8 {
            pending -= 8;
            decoded.push((bits >> pending) as u8);
            bits &= (1 << pending) - 1;
        }
    }
    Some(decoded)
}

#[test]
fn basic_logins_are_decoded() {
    // "user:pa:ss" — a password may hold a colon.
    assert_eq!(
        basic_login("Basic dXNlcjpwYTpzcw=="),
        Some(("user".to_string(), "pa:ss".to_string()))
    );
    assert_eq!(basic_login("Bearer abc"), None);
}
