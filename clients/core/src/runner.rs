//! The command line both client binaries share.
//!
//! ```text
//! openskydive-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//!                  [--yes-drive] [--confirm ask|deny] [--stdin]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. Confirmations are denied unless `--confirm ask` and the OS binary
//! can ask the user. Drive mode needs `--yes-drive`, the user's consent for
//! this run, and runs on Linux only for now.
//!
//! `--stdin` is for a hands-free listener: one session stays open, each line on
//! standard input is something the user said (already transcribed), and what
//! happens is printed as it happens (see [`listen`]). It ends when standard
//! input closes or the user presses Esc twice.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::backend::{Backends, Overlay};
use crate::fakes;
use crate::privacy::{CaptureScope, TargetBinding};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::safety::ConfirmPolicy;
use crate::session::{Client, ClientConfig, Confirmer, UserMonitor};
use crate::transport::{Transport, WsTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// `--yes-drive`: the user consents to drive mode (real pointer and
    /// keyboard) for this run.
    pub drive_consent: bool,
    /// `--confirm ask|deny`: what to answer the brain's confirmations.
    pub confirm: ConfirmPolicy,
    /// `--stdin`: hands-free voice, one spoken request per line (see [`listen`]).
    pub stdin: bool,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        drive_consent: false,
        confirm: ConfirmPolicy::Deny,
        stdin: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--yes-drive" => a.drive_consent = true,
            "--stdin" => a.stdin = true,
            "--confirm" => {
                a.confirm = match value()?.as_str() {
                    "ask" => ConfirmPolicy::Ask,
                    "deny" => ConfirmPolicy::Deny,
                    _ => return Err("confirm is ask or deny".into()),
                }
            }
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // TODO(drive): on Windows, drive stays refused until (1) a consent flow
    // exists and (2) the drive fixes from the #55 review have run on a real Windows
    // desktop: held keys left out of the modifier guard and released on Esc
    // twice, takeover, a cut-short SendInput and exit (plan::Held,
    // Input::release_all, Client's Drop); takeover firing while a batch runs
    // (Client::poll_user before every command); drive points and keys
    // refused outside the target in Private mode (keys::require_on_target).
    // All are built and tested with fakes; none has run on Windows yet.
    // On Linux the same guards run against XTest and XInput2 (or the
    // RemoteDesktop and GlobalShortcuts portals), and the consent is
    // `--yes-drive`, which the desktop task window passes only after the user
    // allowed control for that run.
    if a.mode == Mode::Drive && cfg!(target_os = "windows") {
        return Err("drive mode needs the app's consent flow, which this headless client does not have".into());
    }
    if a.mode == Mode::Drive && !a.drive_consent {
        return Err("drive mode moves your pointer and types: pass --yes-drive to allow it for this run".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT] [--mode dry-run|background|guide|drive] [--private NAME] [--seconds N] [--yes-drive] [--confirm ask|deny] [--stdin]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    match run(client_name, &a, backends) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
}

/// Connect, send one request, answer the brain until the task ends or time is up.
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(
        client_name,
        a,
        backends,
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
        },
    )
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    run_with_memory(client_name, a, backends, hooks, None)
}

/// [`run_with`] with an optional note for its Private-mode target app.
pub fn run_with_memory(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    app_note: Option<&str>,
) -> Result<Vec<String>, String> {
    run_with_extras(client_name, a, backends, hooks, app_note, Extras::default())
}

/// Where [`listen`] reports its lines.
pub type Report = Box<dyn FnMut(&str)>;

/// What an OS binary may add beyond [`RunHooks`].
#[derive(Default)]
pub struct Extras {
    /// How to ask the user about a confirmation (only with `--confirm ask`;
    /// without one it is denied).
    pub confirmer: Option<Confirmer>,
    /// Where Guide's drawings go; without one they are acknowledged only.
    pub overlay: Option<Box<dyn Overlay>>,
    /// With `--stdin`: the spoken requests. None reads standard input.
    pub requests: Option<Receiver<String>>,
    /// With `--stdin`: where [`listen`] reports. None prints to standard output.
    pub report: Option<Report>,
}

/// How long drawings may stay on screen after the task ended.
const LINGER: Duration = Duration::from_secs(7);

/// [`run_with_memory`] with the OS binary's [`Extras`].
pub fn run_with_extras(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    app_note: Option<&str>,
    extras: Extras,
) -> Result<Vec<String>, String> {
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.drive_consent = a.mode == Mode::Drive && a.drive_consent;
    cfg.confirm = a.confirm;
    if let Some(name) = &a.private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    if let Some(confirmer) = extras.confirmer {
        c.set_confirmer(confirmer);
    }
    if let Some(overlay) = extras.overlay {
        c.set_overlay(overlay);
    }
    let created = c.start(Duration::from_secs(5))?;
    let mut out = vec![format!("session {} with {}", created.session, created.brain)];
    if let (Some(app), Some(note)) = (&a.private, app_note) {
        c.set_memory(&format!("App-only note for {app}: {note}"))?;
        out.push(format!("app-only note active for {app}"));
    }
    c.capture_once()?;
    if let Some(text) = &a.text {
        c.send_text(text)?;
    }
    if a.stdin {
        let mut report = extras.report.unwrap_or_else(|| Box::new(|l: &str| println!("{l}")));
        listen(&mut c, extras.requests.unwrap_or_else(stdin_lines), &mut *report)?;
        let released = c.release_input();
        if c.stopped() {
            out.push("stopped: Esc pressed twice".into());
        }
        if !released.is_empty() {
            out.push(format!("released: {}", released.join(", ")));
        }
        return Ok(out);
    }
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let mut last_frame = Instant::now();
    let mut ended = a.text.is_none();
    while Instant::now() < deadline && !ended {
        c.poll_user()?;
        if c.stopped() {
            break;
        }
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(100))?
            && matches!(t.state.as_str(), "done" | "stopped")
        {
            ended = true;
        }
        if c.stopped() {
            break; // Esc twice while a batch ran
        }
        if last_frame.elapsed() >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = Instant::now();
        }
        c.tick_overlay();
    }
    // Leave the last drawings up until they fade, as on macOS; Esc clears
    // them, Esc twice stops.
    let linger = Instant::now() + LINGER;
    while ended && !c.stopped() && Instant::now() < linger && c.tick_overlay() {
        c.poll_user()?;
        let _ = c.pump(Duration::from_millis(100))?;
    }
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        out.push(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.clone().unwrap_or_default()
        ));
    }
    out.extend(c.said.iter().map(|s| format!("say: {s}")));
    if c.stopped() {
        out.push("stopped: Esc pressed twice".into());
    } else if !ended {
        out.push("timed out before the task ended".into());
    }
    if !released.is_empty() {
        out.push(format!("released: {}", released.join(", ")));
    }
    Ok(out)
}

/// Standard input, one line per message, read on its own thread.
fn stdin_lines() -> Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// `--stdin`: keep the session open and send each request as spoken until
/// `requests` closes or the user presses Esc twice. Prints, one line each, as
/// it happens: `ready`, then `task <id> <state> <title>`, `say: <text>` and
/// `error <code>: <message>`. Frames go to the brain only while a task is
/// active and just before each request, never while idle.
pub fn listen<T: Transport>(
    c: &mut Client<T>,
    requests: Receiver<String>,
    report: &mut dyn FnMut(&str),
) -> Result<(), String> {
    report("ready");
    let mut tasks: HashMap<String, String> = HashMap::new();
    let mut said = c.said.len();
    let mut last_frame = Instant::now();
    loop {
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        match requests.try_recv() {
            Ok(text) if !text.trim().is_empty() => {
                c.capture_once()?; // the brain plans on the screen as it is now
                last_frame = Instant::now();
                c.send_spoken(text.trim())?;
            }
            Ok(_) | Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return Ok(()),
        }
        match c.pump(Duration::from_millis(100))? {
            Some(BrainEvent::TaskUpdated(t)) => {
                let id = t.task_id.to_string();
                if tasks.get(&id) != Some(&t.state) {
                    report(&format!("task {id} {} {}", t.state, t.title));
                }
                tasks.insert(id, t.state);
            }
            Some(BrainEvent::Error(e)) => report(&format!("error {}: {}", e.code, e.message)),
            _ => {}
        }
        for s in &c.said[said..] {
            report(&format!("say: {s}"));
        }
        said = c.said.len();
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        let busy = tasks.values().any(|s| s == "active");
        if busy && last_frame.elapsed() >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = Instant::now();
        }
        c.tick_overlay();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn dry_run_is_the_default_and_drive_needs_consent() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str(), a.drive_consent, a.confirm),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL, false, ConfirmPolicy::Deny)
        );
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        let drive = parse_args(&s(&["--mode", "drive", "--yes-drive"]));
        if cfg!(target_os = "windows") {
            assert!(drive.is_err(), "Windows drive waits for its consent flow");
        } else {
            assert!(drive.unwrap().drive_consent);
        }
        assert_eq!(
            parse_args(&s(&["--confirm", "ask"])).unwrap().confirm,
            ConfirmPolicy::Ask
        );
        assert!(parse_args(&s(&["--confirm", "always"])).is_err());
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert!(parse_args(&s(&["--stdin"])).unwrap().stdin);
        assert!(!parse_args(&s(&[])).unwrap().stdin);
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }
}
