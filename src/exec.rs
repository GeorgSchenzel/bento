//! Running things in a box: bento's own programs (`tool`) and the caller's
//! commands (`run`: `exec`, `enter`), byte-exact, with stdin, a pty, signals
//! and exit codes.

use std::io::{Read, Write as _};

use anyhow::{anyhow, bail, Context as _, Result};
use microsandbox::protocol::exec::ExecFailureKind;
use microsandbox::sandbox::Sandbox;
use microsandbox::{ExecEvent, MicrosandboxError};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;

use crate::fail;
use crate::guest::RUN;

pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Fail unless the program exited 0, with its stderr as the message.
    pub fn check(self, what: &str) -> Result<Output> {
        if self.code != 0 {
            let err = String::from_utf8_lossy(&self.stderr);
            bail!("{what}: exit {}: {}", self.code, err.trim());
        }
        Ok(self)
    }
}

/// msb's error for a program it couldn't start.
fn spawn_error(e: MicrosandboxError) -> anyhow::Error {
    match e {
        MicrosandboxError::ExecFailed(f) if f.kind == ExecFailureKind::NotFound => NotBooted.into(),
        MicrosandboxError::ExecFailed(f) => fail::fail(failed_code(f.kind), f.message.clone()),
        e => anyhow::Error::from(e).context("running a command in the box"),
    }
}

/// Run one of bento's own programs in the box (`argv[0]` by its path), as
/// root in `/`. `stdin` is written to it, then closed; a program that ends
/// before it has read all of it is judged by its exit code alone. `live`:
/// its output goes to stderr as it comes (progress), else it is collected.
/// `NotBooted` when msb doesn't find the program.
pub async fn tool(
    sb: &Sandbox,
    argv: &[&str],
    env: &[(String, String)],
    stdin: Option<Vec<u8>>,
    live: bool,
) -> Result<Output> {
    let args: Vec<String> = argv[1..].iter().map(|a| a.to_string()).collect();
    let env = env.to_vec();
    let piped = stdin.is_some();
    let mut handle = sb
        .exec_stream_with(argv[0], move |o| {
            let o = o.args(args).envs(env).cwd("/");
            if piped {
                o.stdin_pipe()
            } else {
                o.stdin_null()
            }
        })
        .await
        .map_err(spawn_error)?;
    let sink = handle.take_stdin();
    let feed = async {
        if let (Some(sink), Some(data)) = (sink, stdin) {
            for chunk in data.chunks(64 * 1024) {
                if sink.write(chunk).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        }
    };
    let collect = async {
        let (mut stdout, mut stderr) = (vec![], vec![]);
        while let Some(ev) = handle.recv().await {
            match ev {
                ExecEvent::Stdout(b) | ExecEvent::Stderr(b) if live => {
                    let _ = std::io::stderr().write_all(&b);
                }
                ExecEvent::Stdout(b) => stdout.extend_from_slice(&b),
                ExecEvent::Stderr(b) => stderr.extend_from_slice(&b),
                ExecEvent::Exited { code } => {
                    return Ok(Output {
                        code,
                        stdout,
                        stderr,
                    })
                }
                ExecEvent::Failed(f) if f.kind == ExecFailureKind::NotFound => {
                    return Err(NotBooted.into())
                }
                ExecEvent::Failed(f) => return Err(anyhow!("{}", f.message)),
                _ => {}
            }
        }
        Err(anyhow!("lost the connection to the box"))
    };
    tokio::join!(feed, collect).1
}

/// A caller's command.
pub struct Command {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    /// `-e`: set last, over `env` and a cell's own.
    pub extra: Vec<(String, String)>,
    pub stdin: bool,
    pub tty: bool,
    /// A cell and its box's name: the command runs in the cell.
    pub cell: Option<(String, String)>,
}

/// The box hasn't booted: msb found no bento-run in it (guest::BOOTED).
#[derive(Debug)]
pub struct NotBooted;

impl std::fmt::Display for NotBooted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the box hasn't booted")
    }
}

impl std::error::Error for NotBooted {}

/// bento-run's arguments for a caller's command: the cell it enters first
/// (its cgroup, network namespace and env), each `-e`, the dir, the command.
pub fn run_args(cmd: &Command) -> Vec<String> {
    let mut argv = vec![];
    if let Some((cell, box_name)) = &cmd.cell {
        argv.extend(["-c", cell, "-b", box_name].map(String::from));
    }
    for (k, v) in &cmd.extra {
        argv.extend(["-e".to_string(), format!("{k}={v}")]);
    }
    argv.push(cmd.cwd.clone());
    argv.extend(cmd.argv.iter().cloned());
    argv
}

/// The exit code `bento exec` returns for the command's code as msb
/// reports it: negative is a signal.
pub fn exit_code(code: i32) -> u8 {
    match code {
        c if c < 0 => (128 + (-c).min(127)) as u8,
        c if c <= 255 => c as u8,
        _ => fail::OTHER,
    }
}

/// The exit code for a command that couldn't start.
pub fn failed_code(kind: ExecFailureKind) -> u8 {
    match kind {
        ExecFailureKind::NotFound => 127,
        ExecFailureKind::PermissionDenied | ExecFailureKind::NotExecutable => 126,
        _ => fail::OTHER,
    }
}

/// Run a caller's command through bento-run; returns its exit code.
/// `NotBooted` when the box has no bento-run: nothing ran.
pub async fn run(sb: &Sandbox, cmd: &Command) -> Result<u8> {
    // bento-run changes to the dir itself: msb would fail the spawn with
    // ENOENT (127) for a missing one, and the contract says 125
    let mut argv = run_args(cmd);
    let env = cmd.env.clone();
    let (stdin, tty) = (cmd.stdin, cmd.tty);
    let mut handle = sb
        .exec_stream_with(RUN, move |o| {
            let o = o
                .args(std::mem::take(&mut argv))
                .envs(env)
                .cwd("/")
                .tty(tty);
            if stdin {
                o.stdin_pipe()
            } else {
                o.stdin_null()
            }
        })
        .await
        .map_err(spawn_error)?;
    let control = handle.control();

    let _raw = if tty { RawMode::enter() } else { None };
    if tty {
        if let Some((rows, cols)) = window_size() {
            let _ = control.resize(rows, cols).await;
        }
    }

    // stdin: a blocking reader thread, fed to the box with flow control
    let feeder = if stdin {
        let sink = handle.take_stdin().context("no stdin")?;
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        std::thread::spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Some(tokio::spawn(async move {
            while let Some(chunk) = rx.recv().await {
                if sink.write(&chunk).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        }))
    } else {
        None
    };

    use tokio::signal::unix::{signal, SignalKind};
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigwinch = signal(SignalKind::window_change())?;

    let mut out = tokio::io::stdout();
    let mut err = tokio::io::stderr();
    let (mut out_ok, mut err_ok) = (true, true);
    let code = loop {
        tokio::select! {
            ev = handle.recv() => match ev {
                Some(ExecEvent::Stdout(b)) => {
                    if out_ok {
                        out_ok = out.write_all(&b).await.is_ok() && out.flush().await.is_ok();
                    }
                }
                Some(ExecEvent::Stderr(b)) => {
                    if err_ok {
                        err_ok = err.write_all(&b).await.is_ok() && err.flush().await.is_ok();
                    }
                }
                Some(ExecEvent::Exited { code }) => break exit_code(code),
                Some(ExecEvent::Failed(f)) if f.kind == ExecFailureKind::NotFound => {
                    return Err(NotBooted.into());
                }
                Some(ExecEvent::Failed(f)) => {
                    drop(_raw);
                    eprintln!("bento: {}", f.message);
                    break failed_code(f.kind);
                }
                Some(_) => {}
                // the box went away under the command
                None => break 128 + 9,
            },
            _ = sigint.recv() => { let _ = control.signal(libc::SIGINT).await; }
            _ = sigterm.recv() => { let _ = control.signal(libc::SIGTERM).await; }
            _ = sighup.recv() => { let _ = control.signal(libc::SIGHUP).await; }
            _ = sigwinch.recv(), if tty => {
                if let Some((rows, cols)) = window_size() {
                    let _ = control.resize(rows, cols).await;
                }
            }
        }
    };
    if let Some(f) = feeder {
        f.abort();
    }
    Ok(code)
}

fn window_size() -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [1, 0, 2] {
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_row > 0 {
            return Some((ws.ws_row, ws.ws_col));
        }
    }
    None
}

/// The host terminal in raw mode until dropped (the box's pty does the
/// line discipline).
struct RawMode {
    saved: libc::termios,
}

impl RawMode {
    fn enter() -> Option<RawMode> {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut t) } != 0 {
            return None;
        }
        let saved = t;
        unsafe { libc::cfmakeraw(&mut t) };
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) } != 0 {
            return None;
        }
        Some(RawMode { saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.saved) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(0), 0);
        assert_eq!(exit_code(3), 3);
        assert_eq!(exit_code(255), 255);
        assert_eq!(exit_code(-9), 137);
        assert_eq!(exit_code(-1), 129);
        assert_eq!(exit_code(143), 143);
        assert_eq!(exit_code(300), fail::OTHER);
        assert_eq!(failed_code(ExecFailureKind::NotFound), 127);
        assert_eq!(failed_code(ExecFailureKind::PermissionDenied), 126);
        assert_eq!(failed_code(ExecFailureKind::BadCwd), fail::OTHER);
    }

    #[test]
    fn bento_runs_arguments() {
        let mut cmd = Command {
            argv: vec!["ls".into(), "-l".into()],
            cwd: "/workspace/c1".into(),
            env: vec![],
            extra: vec![],
            stdin: false,
            tty: false,
            cell: None,
        };
        assert_eq!(run_args(&cmd), ["/workspace/c1", "ls", "-l"]);
        cmd.cell = Some(("c1".into(), "b".into()));
        cmd.extra = vec![("A".into(), "x y".into())];
        assert_eq!(
            run_args(&cmd),
            ["-c", "c1", "-b", "b", "-e", "A=x y", "/workspace/c1", "ls", "-l"]
        );
    }

}
