//! Shared HTTP plumbing: every request is one `curl` process.
//!
//! The URL, headers and form values (tokens, codes) go to curl as a config on
//! stdin, never as arguments, so they never show up in the process list.
//! curl's stderr is discarded and only its exit code is read, so a failure
//! reason never carries a URL.

use std::ffi::OsStr;
use std::fmt;
use std::io::Write;
use std::process::{Command, Stdio};

/// The `HttpError` reason when there is no usable `curl` on `PATH`.
pub const CURL_MISSING: &str = "curl is not installed";

pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    /// The URL the body came from, after redirects.
    pub final_url: String,
}

#[derive(Debug)]
pub struct HttpError(pub String);

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
}

pub struct Request<'a> {
    pub method: Method,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    /// Query parameters for `Get`, the form-encoded body otherwise.
    pub form: &'a [(&'a str, &'a str)],
}

/// `-q` must come first so a user's `~/.curlrc` can't change the request.
/// Redirects are followed but never downgraded from https.
const CURL_ARGS: [&str; 14] = [
    "-q",
    "--silent",
    "--config",
    "-",
    "--location",
    "--max-redirs",
    "10",
    "--proto-redir",
    "=https",
    "--connect-timeout",
    "15",
    "--max-time",
    "60",
    "--write-out",
];

/// Appended after the body: a newline, the final URL, a newline, then the
/// status, so the last three bytes of stdout are the status.
const WRITE_OUT: &str = "\n%{url_effective}\n%{http_code}";

/// Sends `req` with the system `curl`. A non-2xx status is still `Ok`; only a
/// failure to get any HTTP response is an `Err`.
pub fn send(req: &Request) -> Result<HttpResponse, HttpError> {
    send_with(OsStr::new("curl"), req)
}

/// Whether a working `curl` is on `PATH`.
pub fn curl_available() -> bool {
    program_runs(OsStr::new("curl"))
}

fn program_runs(program: &OsStr) -> bool {
    Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn send_with(program: &OsStr, req: &Request) -> Result<HttpResponse, HttpError> {
    let mut child = Command::new(program)
        .args(CURL_ARGS)
        .arg(WRITE_OUT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| HttpError(spawn_reason(&e)))?;

    if let Some(mut stdin) = child.stdin.take() {
        // A curl that exited early closes the pipe; its exit code says why.
        let _ = stdin.write_all(render_config(req).as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|_| HttpError("connection interrupted".to_string()))?;

    if !output.status.success() {
        return Err(HttpError(exit_reason(output.status.code()).to_string()));
    }
    parse_output(&output.stdout).ok_or_else(|| HttpError("network error".to_string()))
}

fn spawn_reason(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
            CURL_MISSING.to_string()
        }
        _ => format!("could not run curl: {err}"),
    }
}

/// The curl config for `req`: one option per line, values double-quoted.
/// Form values are already percent-encoded, so curl sends them as they are.
fn render_config(req: &Request) -> String {
    let mut config = format!("url = {}\n", quote(req.url));
    match req.method {
        Method::Get if !req.form.is_empty() => config.push_str("get\n"),
        Method::Get => {}
        Method::Post => config.push_str("request = \"POST\"\n"),
        Method::Patch => config.push_str("request = \"PATCH\"\n"),
    }
    for (name, value) in req.headers {
        config.push_str(&format!(
            "header = {}\n",
            quote(&format!("{name}: {value}"))
        ));
    }
    for (name, value) in req.form {
        let pair = format!("{}={}", percent_encode(name), percent_encode(value));
        config.push_str(&format!("data = {}\n", quote(&pair)));
    }
    config
}

/// RFC 3986 percent-encoding: only unreserved characters stay as they are.
/// Done here, not by curl, so the bytes sent don't depend on curl's version.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A curl config string. A newline must stay escaped, or a value could
/// smuggle in a further option line.
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Splits stdout into the body, the final URL and the trailing three-digit
/// status (see `WRITE_OUT`).
fn parse_output(stdout: &[u8]) -> Option<HttpResponse> {
    let split = stdout.len().checked_sub(3)?;
    let (rest, code) = stdout.split_at(split);
    let status: u16 = std::str::from_utf8(code).ok()?.parse().ok()?;
    if status == 0 {
        return None;
    }
    let rest = rest.strip_suffix(b"\n")?;
    let url_start = rest.iter().rposition(|&b| b == b'\n')?;
    let (body, url) = rest.split_at(url_start);
    Some(HttpResponse {
        status,
        body: String::from_utf8_lossy(body).into_owned(),
        final_url: String::from_utf8_lossy(&url[1..]).into_owned(),
    })
}

/// Short, URL-free reason for a curl exit code (`None`: killed by a signal).
fn exit_reason(code: Option<i32>) -> &'static str {
    match code {
        // Couldn't resolve the proxy or the host.
        Some(5 | 6) => "no internet connection (DNS lookup failed)",
        // Couldn't connect, or TLS/certificate trouble.
        Some(7 | 35 | 51 | 53 | 54 | 58 | 59 | 60 | 64 | 66 | 77 | 80 | 82 | 83 | 90 | 91) => {
            "connection failed"
        }
        Some(28) => "timed out",
        // Partial file, send/recv failure, empty reply.
        Some(18 | 52 | 55 | 56) | None => "connection interrupted",
        // Unsupported protocol, bad URL, too many redirects, anything else.
        Some(_) => "network error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tempdir;
    use std::io::Read;
    use std::net::TcpListener;
    use std::path::Path;

    // --- Config rendering ---

    #[test]
    fn render_config_get_with_query_uses_get_and_url_encoded_data() {
        let req = Request {
            method: Method::Get,
            url: "https://api.example/v2/anime",
            headers: &[("Authorization", "Bearer tok")],
            form: &[("q", "one piece"), ("limit", "5")],
        };
        assert_eq!(
            render_config(&req),
            "url = \"https://api.example/v2/anime\"\n\
             get\n\
             header = \"Authorization: Bearer tok\"\n\
             data = \"q=one%20piece\"\n\
             data = \"limit=5\"\n"
        );
    }

    #[test]
    fn render_config_get_without_query_has_no_get_or_data_lines() {
        let req = Request {
            method: Method::Get,
            url: "https://api.example/latest",
            headers: &[("User-Agent", "tsuzuki/1")],
            form: &[],
        };
        assert_eq!(
            render_config(&req),
            "url = \"https://api.example/latest\"\nheader = \"User-Agent: tsuzuki/1\"\n"
        );
    }

    #[test]
    fn render_config_post_and_patch_set_their_method_and_send_the_form_as_body() {
        let form = [("code", "a/b")];
        let post = Request {
            method: Method::Post,
            url: "https://x/t",
            headers: &[],
            form: &form,
        };
        let patch = Request {
            method: Method::Patch,
            url: "https://x/t",
            headers: &[],
            form: &form,
        };
        assert_eq!(
            render_config(&post),
            "url = \"https://x/t\"\nrequest = \"POST\"\ndata = \"code=a%2Fb\"\n"
        );
        assert_eq!(
            render_config(&patch),
            "url = \"https://x/t\"\nrequest = \"PATCH\"\ndata = \"code=a%2Fb\"\n"
        );
    }

    #[test]
    fn render_config_escapes_quotes_backslashes_and_newlines_so_a_header_cannot_add_an_option() {
        let req = Request {
            method: Method::Get,
            url: "https://x/t",
            headers: &[(
                "Authorization",
                "Bearer a\"b\\c\nurl = \"https://evil/\"\r\td",
            )],
            form: &[],
        };
        let config = render_config(&req);
        assert_eq!(
            config,
            "url = \"https://x/t\"\n\
             header = \"Authorization: Bearer a\\\"b\\\\c\\nurl = \\\"https://evil/\\\"\\r\\td\"\n"
        );
        assert_eq!(config.lines().count(), 2);
    }

    #[test]
    fn render_config_percent_encodes_form_values_so_none_can_break_out_of_its_line() {
        let req = Request {
            method: Method::Post,
            url: "https://x/t",
            headers: &[],
            form: &[("code", "a\"b&c=d\nurl = \"https://evil/\" é")],
        };
        assert_eq!(
            render_config(&req),
            "url = \"https://x/t\"\nrequest = \"POST\"\n\
             data = \"code=a%22b%26c%3Dd%0Aurl%20%3D%20%22https%3A%2F%2Fevil%2F%22%20%C3%A9\"\n"
        );
    }

    #[test]
    fn percent_encode_keeps_only_unreserved_characters() {
        assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(percent_encode(" /+?#%"), "%20%2F%2B%3F%23%25");
        assert_eq!(percent_encode(""), "");
        assert_eq!(percent_encode("日"), "%E6%97%A5");
    }

    // --- Output and exit codes ---

    #[test]
    fn parse_output_splits_the_trailing_status_from_the_body() {
        let resp = parse_output(b"{\"a\":1}\nhttps://x.example/a\n200").unwrap();
        assert_eq!(
            (resp.status, resp.body.as_str(), resp.final_url.as_str()),
            (200, "{\"a\":1}", "https://x.example/a")
        );
    }

    #[test]
    fn parse_output_keeps_digits_that_end_the_body() {
        let resp = parse_output(b"id 12345\nhttps://x.example/\n404").unwrap();
        assert_eq!((resp.status, resp.body.as_str()), (404, "id 12345"));
    }

    #[test]
    fn parse_output_empty_body_is_ok() {
        let resp = parse_output(b"\nhttps://x.example/\n204").unwrap();
        assert_eq!((resp.status, resp.body.as_str()), (204, ""));
    }

    #[test]
    fn parse_output_without_a_valid_status_is_none() {
        for bad in [
            &b""[..],
            b"20",
            b"abc",
            b"body",
            b"\nhttps://x.example/\n000",
            b"\xff\xfe\xfd",
            // Status without the URL line.
            b"{}200",
        ] {
            assert!(parse_output(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn exit_reason_maps_each_curl_exit_code_to_its_short_message() {
        let dns = "no internet connection (DNS lookup failed)";
        let cases: Vec<(Option<i32>, &str)> = vec![
            (Some(5), dns),
            (Some(6), dns),
            (Some(7), "connection failed"),
            (Some(35), "connection failed"),
            (Some(51), "connection failed"),
            (Some(58), "connection failed"),
            (Some(60), "connection failed"),
            (Some(28), "timed out"),
            (Some(18), "connection interrupted"),
            (Some(52), "connection interrupted"),
            (Some(55), "connection interrupted"),
            (Some(56), "connection interrupted"),
            (None, "connection interrupted"),
            (Some(1), "network error"),
            (Some(3), "network error"),
            (Some(47), "network error"),
            (Some(2), "network error"),
        ];
        for (code, expected) in cases {
            assert_eq!(exit_reason(code), expected, "{code:?}");
        }
    }

    // --- Process handling, against a fake curl ---

    /// A fake `curl` that records its arguments and stdin, prints `stdout`
    /// and exits with `exit`. Returns its path.
    fn fake_curl(dir: &Path, stdout: &str, exit: i32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("curl");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{d}/args'\ncat > '{d}/stdin'\nprintf '%s' '{stdout}'\nexit {exit}\n",
                d = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// Another test's `fork` can briefly hold a just-written script open, so
    /// executing it fails with "Text file busy"; retry only that.
    fn send_fake(program: &OsStr, req: &Request) -> Result<HttpResponse, HttpError> {
        for _ in 0..200 {
            match send_with(program, req) {
                Err(e) if e.0.starts_with("could not run curl") => std::thread::yield_now(),
                other => return other,
            }
        }
        send_with(program, req)
    }

    fn post_req<'a>() -> Request<'a> {
        Request {
            method: Method::Post,
            url: "https://mal.example/token",
            headers: &[],
            form: &[("refresh_token", "super-secret")],
        }
    }

    #[test]
    fn send_passes_fixed_args_and_the_config_on_stdin_and_never_the_secret() {
        let dir = tempdir().unwrap();
        let curl = fake_curl(dir.path(), "{}\nhttps://mal.example/token\n200", 0);

        let resp = send_fake(curl.as_os_str(), &post_req()).unwrap();

        assert_eq!((resp.status, resp.body.as_str()), (200, "{}"));
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(
            args,
            "-q\n--silent\n--config\n-\n--location\n--max-redirs\n10\n--proto-redir\n=https\n\
             --connect-timeout\n15\n--max-time\n60\n--write-out\n\n%{url_effective}\n%{http_code}\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("stdin")).unwrap(),
            "url = \"https://mal.example/token\"\nrequest = \"POST\"\n\
             data = \"refresh_token=super-secret\"\n"
        );
    }

    #[test]
    fn send_maps_a_failing_curl_exit_code_to_its_reason() {
        for (exit, expected) in [
            (6, "no internet connection (DNS lookup failed)"),
            (7, "connection failed"),
            (28, "timed out"),
            (56, "connection interrupted"),
            (47, "network error"),
        ] {
            let dir = tempdir().unwrap();
            let curl = fake_curl(dir.path(), "", exit);
            let err = send_fake(curl.as_os_str(), &post_req()).err().unwrap();
            assert_eq!(err.0, expected, "exit {exit}");
        }
    }

    #[test]
    fn send_with_a_successful_exit_but_garbled_output_is_a_network_error() {
        let dir = tempdir().unwrap();
        let curl = fake_curl(dir.path(), "oops", 0);
        let err = send_fake(curl.as_os_str(), &post_req()).err().unwrap();
        assert_eq!(err.0, "network error");
    }

    #[test]
    fn send_with_a_missing_program_reports_curl_not_installed() {
        let dir = tempdir().unwrap();
        let err = send_with(dir.path().join("nope").as_os_str(), &post_req())
            .err()
            .unwrap();
        assert_eq!(err.0, CURL_MISSING);
    }

    #[test]
    fn send_with_a_non_executable_program_reports_curl_not_installed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("curl");
        std::fs::write(&path, "not a program").unwrap();
        let err = send_with(path.as_os_str(), &post_req()).err().unwrap();
        assert_eq!(err.0, CURL_MISSING);
    }

    #[test]
    fn program_runs_is_true_only_for_a_program_that_exits_zero() {
        let dir = tempdir().unwrap();
        let ok = tempdir().unwrap();
        let ok_curl = fake_curl(ok.path(), "", 0);
        let bad = tempdir().unwrap();
        let bad_curl = fake_curl(bad.path(), "", 2);
        // A "Text file busy" race reads as false, so retry the true case only.
        let ok_runs = (0..200).any(|_| program_runs(ok_curl.as_os_str()));
        assert_eq!(
            (
                ok_runs,
                program_runs(bad_curl.as_os_str()),
                program_runs(dir.path().join("nope").as_os_str()),
            ),
            (true, false, false)
        );
    }

    // --- The real curl, against 127.0.0.1 ---

    fn curl() -> &'static OsStr {
        OsStr::new("curl")
    }

    /// Serves each of `responses` to one connection in turn and returns the
    /// raw requests it received (head and body) once all are served.
    fn serve(
        listener: TcpListener,
        responses: Vec<String>,
    ) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                seen.push(read_request(&mut stream));
                std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
            }
            seen
        })
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = stream.read(&mut buf).unwrap();
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data).into_owned();
            if let Some(head_end) = text.find("\r\n\r\n") {
                let length = text[..head_end]
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if data.len() >= head_end + 4 + length || n == 0 {
                    return text;
                }
            } else if n == 0 {
                return text;
            }
        }
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn local() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    #[test]
    fn real_curl_get_sends_the_query_and_headers() {
        let (listener, port) = local();
        let server = serve(listener, vec![ok("{\"ok\":true}")]);
        let url = format!("http://127.0.0.1:{port}/v2/anime");

        let resp = send_with(
            curl(),
            &Request {
                method: Method::Get,
                url: &url,
                headers: &[("Authorization", "Bearer tok"), ("User-Agent", "tsuzuki/1")],
                form: &[("q", "one piece"), ("limit", "5")],
            },
        )
        .unwrap();

        let seen = server.join().unwrap();
        assert_eq!((resp.status, resp.body.as_str()), (200, "{\"ok\":true}"));
        assert_eq!(resp.final_url, format!("{url}?q=one%20piece&limit=5"));
        assert!(
            seen[0].starts_with("GET /v2/anime?q=one%20piece&limit=5 HTTP/1.1\r\n"),
            "{}",
            seen[0]
        );
        assert!(
            seen[0].contains("\r\nAuthorization: Bearer tok\r\n"),
            "{}",
            seen[0]
        );
        assert!(
            seen[0].contains("\r\nUser-Agent: tsuzuki/1\r\n"),
            "{}",
            seen[0]
        );
    }

    #[test]
    fn real_curl_post_form_sends_an_encoded_body() {
        let (listener, port) = local();
        let server = serve(listener, vec![ok("{}")]);
        let url = format!("http://127.0.0.1:{port}/token");

        let resp = send_with(
            curl(),
            &Request {
                method: Method::Post,
                url: &url,
                headers: &[],
                form: &[("code", "a/b c"), ("grant_type", "authorization_code")],
            },
        )
        .unwrap();

        let seen = server.join().unwrap();
        assert_eq!(resp.status, 200);
        assert!(
            seen[0].starts_with("POST /token HTTP/1.1\r\n"),
            "{}",
            seen[0]
        );
        assert!(
            seen[0].contains("\r\nContent-Type: application/x-www-form-urlencoded\r\n"),
            "{}",
            seen[0]
        );
        assert!(
            seen[0].ends_with("\r\n\r\ncode=a%2Fb%20c&grant_type=authorization_code"),
            "{}",
            seen[0]
        );
    }

    #[test]
    fn real_curl_patch_form_sends_the_patch_method_with_a_body() {
        let (listener, port) = local();
        let server = serve(listener, vec![ok("{}")]);
        let url = format!("http://127.0.0.1:{port}/list/7");

        send_with(
            curl(),
            &Request {
                method: Method::Patch,
                url: &url,
                headers: &[("Authorization", "Bearer tok")],
                form: &[("num_watched_episodes", "3")],
            },
        )
        .unwrap();

        let seen = server.join().unwrap();
        assert!(
            seen[0].starts_with("PATCH /list/7 HTTP/1.1\r\n"),
            "{}",
            seen[0]
        );
        assert!(
            seen[0].ends_with("\r\n\r\nnum_watched_episodes=3"),
            "{}",
            seen[0]
        );
    }

    #[test]
    fn real_curl_non_2xx_is_still_a_response_with_its_status_and_body() {
        let (listener, port) = local();
        let server = serve(
            listener,
            vec!["HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_string()],
        );
        let url = format!("http://127.0.0.1:{port}/");

        let resp = send_with(
            curl(),
            &Request {
                method: Method::Get,
                url: &url,
                headers: &[],
                form: &[],
            },
        )
        .unwrap();

        server.join().unwrap();
        assert_eq!((resp.status, resp.body.as_str()), (503, "no"));
    }

    #[test]
    fn real_curl_refuses_a_redirect_whose_target_is_not_https() {
        // A bearer token must never follow a redirect onto plain http.
        let (listener, port) = local();
        let server = serve(
            listener,
            vec![format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/new\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )],
        );
        let url = format!("http://127.0.0.1:{port}/old");

        let err = send_with(
            curl(),
            &Request {
                method: Method::Get,
                url: &url,
                headers: &[],
                form: &[],
            },
        )
        .err()
        .unwrap();

        server.join().unwrap();
        assert_eq!(err.0, "network error");
    }

    #[test]
    fn real_curl_connection_refused_yields_a_short_reason_without_the_url() {
        let (listener, port) = local();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}/secret/path");

        let err = send_with(
            curl(),
            &Request {
                method: Method::Get,
                url: &url,
                headers: &[],
                form: &[],
            },
        )
        .err()
        .unwrap();

        assert_eq!(err.0, "connection failed");
    }

    #[test]
    fn real_curl_dns_failure_yields_a_short_reason_without_the_url() {
        // `.invalid` is reserved (RFC 6761) and never resolves.
        let err = send_with(
            curl(),
            &Request {
                method: Method::Get,
                url: "http://nonexistent.invalid/secret/path",
                headers: &[],
                form: &[],
            },
        )
        .err()
        .unwrap();

        assert_eq!(err.0, "no internet connection (DNS lookup failed)");
    }

    #[test]
    fn real_curl_https_to_a_plaintext_server_fails_the_tls_handshake() {
        let (listener, port) = local();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                std::io::Write::write_all(&mut s, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        });
        let url = format!("https://127.0.0.1:{port}/");

        let err = send_with(
            curl(),
            &Request {
                method: Method::Get,
                url: &url,
                headers: &[],
                form: &[],
            },
        )
        .err()
        .unwrap();

        server.join().unwrap();
        assert_eq!(err.0, "connection failed");
    }

    #[test]
    fn real_curl_is_available_on_the_dev_machine() {
        assert!(program_runs(curl()));
    }
}
