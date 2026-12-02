//! The IPC listener: lets other programs ask this app to show a file (see `doc.md` and the `previewer` crate).
//!
//! It runs on its own threads for as long as the tray app lives and knows nothing about windows or previews: when a
//! valid request arrives it hands an [`Action`] to the [`Handler`] it was started with (`tray.rs` wires that to
//! `launcher`, the preview engine).
//!
//! * Transport: a TCP socket on 127.0.0.1 (random port), the same on Windows and Linux. Connections from
//!   other addresses are dropped.
//! * Discovery and security: `ipc.json` in the settings folder holds the port and a random token (see
//!   `previewer::endpoint`); every request must carry the token.
//! * Protocol: newline-delimited JSON, see `previewer::protocol`.
//! * Robustness: one thread per connection (at most 32), read / write time-outs, lines limited to 64 KiB, a
//!   panicking handler becomes an `internal` error instead of taking the listener down.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use previewer::{
    endpoint::{self, Endpoint},
    paths::{self, PathProblem},
    protocol::{Command, ErrorCode, Request, Response, MAX_LINE},
};

/// What a valid request asks the app to do.
pub enum Action {
    /// Show this (existing, absolute) file or folder.
    Open { path: PathBuf, new_window: bool, pin: bool },
    /// Close the current preview.
    Close,
}

/// Does the work. `Err` carries a message for the client.
pub type Handler = Arc<dyn Fn(Action) -> Result<(), String> + Send + Sync + 'static>;

const MAX_CONNECTIONS: usize = 32;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Start listening (returns at once; the work is done on background threads).
pub fn start(handler: Handler) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let token = endpoint::random_token();
    endpoint::write(&Endpoint {
        port,
        token: token.clone(),
        pid: std::process::id(),
        app: env!("CARGO_PKG_VERSION").to_string(),
        exe: std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
    })?;
    let token = Arc::new(token);
    thread::Builder::new()
        .name("ipc-listener".into())
        .spawn(move || accept_loop(listener, token, handler))?;
    Ok(())
}

/// The app is quitting: tell clients (the endpoint file says "port 0", and keeps where the app lives).
pub fn stop() {
    endpoint::mark_stopped(std::process::id());
}

fn accept_loop(listener: TcpListener, token: Arc<String>, handler: Handler) {
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(_) => {
                thread::sleep(Duration::from_millis(50)); // a hiccup (e.g. too many open files): don't spin
                continue;
            }
        };
        if !stream.peer_addr().map_or(false, |address| address.ip().is_loopback()) {
            continue;
        }
        if ACTIVE.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
            let mut stream = stream;
            let _ = stream.write_all(error(None, ErrorCode::Busy, "too many connections, try again").to_line().as_bytes());
            continue;
        }
        let (token, handler) = (token.clone(), handler.clone());
        let spawned = thread::Builder::new().name("ipc-connection".into()).spawn(move || {
            serve(stream, &token, &handler);
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// One connection: any number of requests, one answer each, until the client hangs up or sends garbage.
fn serve(stream: TcpStream, token: &str, handler: &Handler) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);
    let Ok(mut writer) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    loop {
        let mut buffer = Vec::new();
        match (&mut reader).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => return, // hung up, or too slow
            Ok(_) => {}
        }
        if buffer.len() > MAX_LINE {
            let _ = writer.write_all(error(None, ErrorCode::BadRequest, "request too long").to_line().as_bytes());
            return; // can't find the start of the next request
        }
        let Ok(text) = std::str::from_utf8(&buffer) else {
            let _ = writer.write_all(error(None, ErrorCode::BadRequest, "the request is not valid UTF-8").to_line().as_bytes());
            return;
        };
        let line = text.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let answer = respond(line, token, handler);
        if writer.write_all(answer.to_line().as_bytes()).and_then(|_| writer.flush()).is_err() {
            return;
        }
    }
}

fn error(id: Option<String>, code: ErrorCode, message: &str) -> Response {
    Response::Err { id, code, message: message.to_string() }
}

fn ok(id: Option<String>) -> Response {
    Response::Ok { id, app: Some(env!("CARGO_PKG_VERSION").to_string()), pid: Some(std::process::id()) }
}

/// Run `action` on the handler; a panic or an error becomes an `internal` answer.
fn run(handler: &Handler, action: Action, id: Option<String>) -> Response {
    match catch_unwind(AssertUnwindSafe(|| handler(action))) {
        Ok(Ok(())) => ok(id),
        Ok(Err(message)) => error(id, ErrorCode::Internal, &message),
        Err(_) => error(id, ErrorCode::Internal, "the previewer hit an internal error"),
    }
}

/// Understand one request line and answer it.
fn respond(line: &str, token: &str, handler: &Handler) -> Response {
    let request = match Request::parse(line) {
        Ok(request) => request,
        Err(e) => return Response::Err { id: e.id, code: e.code, message: e.message },
    };
    if !endpoint::tokens_match(&request.token, token) {
        return error(request.id, ErrorCode::Unauthorized, "missing or wrong token");
    }
    match request.command {
        Command::Ping => ok(request.id),
        Command::Close => run(handler, Action::Close, request.id),
        Command::Open { path, new_window, pin } => match paths::resolve(&path, false) {
            Ok(path) => run(handler, Action::Open { path, new_window, pin }, request.id),
            Err(PathProblem::Invalid(why)) => error(request.id, ErrorCode::InvalidPath, &why),
            Err(PathProblem::NotFound) => error(request.id, ErrorCode::NotFound, "no such file or folder"),
            Err(PathProblem::Unreadable(why)) => error(request.id, ErrorCode::Unreadable, &why),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler() -> (Handler, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let handler: Handler = Arc::new(move |action| {
            match action {
                Action::Open { path, new_window, pin } => {
                    log.lock().unwrap().push(format!("open {} {new_window} {pin}", path.display()))
                }
                Action::Close => log.lock().unwrap().push("close".into()),
            }
            Ok(())
        });
        (handler, seen)
    }

    #[test]
    fn answers_requests() {
        let (handler, seen) = handler();
        let file = std::env::temp_dir().join(format!("ipc test \u{e9}\u{4e2d} {}.txt", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        let path = file.to_str().unwrap().to_string();

        let open = Request {
            id: Some("1".into()),
            token: "secret".into(),
            command: Command::Open { path: path.clone(), new_window: true, pin: false },
        };
        assert!(matches!(respond(&open.to_line(), "secret", &handler), Response::Ok { .. }));
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Wrong token: refused, handler not called.
        let wrong = respond(&open.to_line(), "other", &handler);
        assert!(matches!(wrong, Response::Err { code: ErrorCode::Unauthorized, .. }));
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Missing file, relative path, garbage.
        let missing = Request {
            id: None,
            token: "secret".into(),
            command: Command::Open { path: format!("{path}.missing"), new_window: false, pin: false },
        };
        assert!(matches!(respond(&missing.to_line(), "secret", &handler), Response::Err { code: ErrorCode::NotFound, .. }));
        let relative = Request {
            id: None,
            token: "secret".into(),
            command: Command::Open { path: "relative.txt".into(), new_window: false, pin: false },
        };
        assert!(matches!(respond(&relative.to_line(), "secret", &handler), Response::Err { code: ErrorCode::InvalidPath, .. }));
        assert!(matches!(respond("nonsense", "secret", &handler), Response::Err { code: ErrorCode::BadRequest, .. }));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_panicking_handler_is_an_internal_error() {
        let handler: Handler = Arc::new(|_action: Action| -> Result<(), String> { panic!("boom") });
        let close = Request { id: None, token: "t".into(), command: Command::Close };
        assert!(matches!(respond(&close.to_line(), "t", &handler), Response::Err { code: ErrorCode::Internal, .. }));
    }
}
