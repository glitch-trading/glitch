use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

use super::Viewer;

const LIMIT: usize = 8192;
const TIMEOUT: Duration = Duration::from_secs(2);

pub use glitch_web::parse_bind;

pub(super) struct Proxy<'a> {
    pub host: &'a str,
    pub token: String,
}

pub(super) fn serve(
    viewer: &Viewer,
    bind: SocketAddr,
    proxy: Option<&Proxy<'_>>,
    mut keep_running: impl FnMut() -> bool,
) -> io::Result<()> {
    if !(glitch_web::allowed_ip(bind.ip())
        || proxy.is_some() && bind.ip() == std::net::Ipv4Addr::UNSPECIFIED)
    {
        return Err(io::Error::other(
            "bind must be loopback or a chosen Tailscale IP",
        ));
    }
    let listener = TcpListener::bind(bind)?;
    listener.set_nonblocking(true)?;
    let host = glitch_web::http_authority(listener.local_addr()?);
    eprintln!("glitch Lab listening at http://{host}/");
    while keep_running() {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = handle(viewer, stream, &host, proxy) {
            eprintln!("glitch Lab request ended: {error}");
        }
    }
    Ok(())
}

fn handle(
    viewer: &Viewer,
    mut stream: TcpStream,
    host: &str,
    proxy: Option<&Proxy<'_>>,
) -> io::Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut buffer = [0; LIMIT];
    let mut used = 0;
    while let Some(remaining) = buffer.get_mut(used..).filter(|slice| !slice.is_empty()) {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request header deadline elapsed",
            ));
        }
        stream.set_read_timeout(Some(timeout))?;
        let count = stream.read(remaining)?;
        if count == 0 {
            return Ok(());
        }
        used += count;
        let (bytes, _) = buffer.split_at(used);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            return viewer.respond(buffer.split_at(end + 4).0, host, proxy, stream);
        }
    }
    Response::new(stream, &buffer).error(
        "431 Request Header Fields Too Large",
        "",
        "Request headers too large",
    )
}

impl Viewer {
    pub(super) fn respond(
        &self,
        request: &[u8],
        listener_host: &str,
        proxy: Option<&Proxy<'_>>,
        output: impl Write,
    ) -> io::Result<()> {
        let response = Response::new(output, request);
        let Ok(text) = std::str::from_utf8(request) else {
            return response.error("400 Bad Request", "", "Invalid request");
        };
        let mut lines = text.split("\r\n");
        let mut parts = lines.next().unwrap_or_default().split(' ');
        let (Some(method), Some(path), Some("HTTP/1.1" | "HTTP/1.0"), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return response.error("400 Bad Request", "", "Invalid request line");
        };
        if !matches!(method, "GET" | "HEAD") {
            return response.error(
                "405 Method Not Allowed",
                "Allow: GET, HEAD\r\n",
                "Only GET and HEAD are supported",
            );
        }
        let headers = lines
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name, value.trim()))
            });
        let mut hosts = headers
            .clone()
            .filter_map(|(name, value)| name.eq_ignore_ascii_case("host").then_some(value));
        let expected_host = proxy.map_or(listener_host, |access| access.host);
        if hosts.next() != Some(expected_host) || hosts.next().is_some() {
            let status = if proxy.is_some() {
                "403 Forbidden"
            } else {
                "400 Bad Request"
            };
            return response.error(status, "", "Use the listener address shown by glitch-lab");
        }
        if let Some(access) = proxy {
            let mut tokens = headers.filter_map(|(name, value)| {
                name.eq_ignore_ascii_case("x-glitch-proxy-token")
                    .then_some(value)
            });
            if !tokens
                .next()
                .is_some_and(|value| glitch_web::proxy_token_matches(&access.token, value))
                || tokens.next().is_some()
            {
                return response.error("403 Forbidden", "", "Proxy authorization required");
            }
        }
        let (route, _) = path.split_once('?').unwrap_or((path, ""));
        if route == "/healthz" {
            return response.send("200 OK", "", "text/plain; charset=utf-8", "ok\n");
        }
        let report = route.strip_prefix("/api/lab").unwrap_or(route);
        if report == "/coverage" {
            return response.html(&self.coverage_html);
        }
        if let Some(id) = report.strip_prefix("/calibration/") {
            if run_id(id) && self.api.contains_key(&format!("runs/{id}")) {
                let tables = self
                    .calibration_tables
                    .get(id)
                    .map_or("<p>Calibration report unavailable.</p>", String::as_str);
                return response.html(&super::standalone_report(
                    "Calibration",
                    &format!(r#"<p><a href="/strategies/lab/{id}">Run {id}</a></p>{tables}"#),
                ));
            }
            return response.error("404 Not Found", "", "Run not found");
        }
        if let Some(endpoint) = route.strip_prefix("/api/lab/") {
            return match self.api.get(endpoint) {
                Some(body) => response.json("200 OK", "", body),
                None => response.error("404 Not Found", "", "Lab report unavailable"),
            };
        }
        if let Some(location) = study_redirect(route) {
            return response.error(
                "308 Permanent Redirect",
                &format!("Location: {location}\r\n"),
                "",
            );
        }
        if let Some(web) = &self.web {
            let file = if lab_page(route) || route.strip_prefix("/run/").is_some_and(run_id) {
                web.get("/")
            } else {
                web.get(route)
            };
            if let Some(file) = file {
                return if response.head {
                    file.write_headers(response.output)
                } else {
                    file.write_response(response.output)
                };
            }
        }
        response.error("404 Not Found", "", "Page not found")
    }
}

fn run_id(id: &str) -> bool {
    id.parse::<i64>()
        .is_ok_and(|value| value > 0 && value.to_string() == id)
}

fn lab_page(path: &str) -> bool {
    matches!(
        path,
        "/studies"
            | "/runs"
            | "/funnel"
            | "/ledger"
            | "/compare"
            | "/series-quality"
            | "/maker-competition"
    )
}

fn study_redirect(path: &str) -> Option<String> {
    if path == "/studies/" {
        return Some("/studies".into());
    }
    if let Some(route) = path
        .strip_prefix("/studies")
        .filter(|route| *route != "/studies" && lab_page(route))
    {
        return Some(route.into());
    }
    let id = path.strip_prefix("/studies/run/").filter(|id| run_id(id))?;
    Some(format!("/run/{id}"))
}

struct Response<W> {
    output: W,
    head: bool,
}

impl<W: Write> Response<W> {
    fn new(output: W, request: &[u8]) -> Self {
        Self {
            output,
            head: request.starts_with(b"HEAD "),
        }
    }

    fn error(self, status: &str, headers: &str, message: &str) -> io::Result<()> {
        let body = if message.is_empty() {
            String::new()
        } else {
            serde_json::json!({"error": message}).to_string()
        };
        self.json(status, headers, &body)
    }

    fn html(self, body: &str) -> io::Result<()> {
        self.send("200 OK", "", "text/html; charset=utf-8", body)
    }

    fn json(self, status: &str, headers: &str, body: &str) -> io::Result<()> {
        self.send(status, headers, "application/json", body)
    }

    fn send(
        mut self,
        status: &str,
        headers: &str,
        content_type: &str,
        body: &str,
    ) -> io::Result<()> {
        write!(
            self.output,
            "HTTP/1.1 {status}\r\n{headers}Content-Type: {content_type}\r\n\
             Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\
             Content-Security-Policy: default-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n\
             X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\r\n",
            body.len()
        )?;
        if !self.head {
            self.output.write_all(body.as_bytes())?;
        }
        Ok(())
    }
}
