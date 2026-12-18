//! Asking the user about a risky step (`--confirm ask`), as the macOS app does.
//!
//! The brain asks before anything hard to undo: sending, deleting, paying,
//! entering credentials. A headless client denies those; with `--confirm ask`
//! the Linux client shows a zenity question instead. Only an explicit "Allow"
//! approves: Deny, closing the dialog, its timeout, a missing zenity or any
//! other failure denies.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use openskydive_client_core::protocol::ConfirmRequest;
use openskydive_client_core::session::Question;

/// zenity exits 0 for the OK button only (1 cancel or close, 5 timeout).
pub fn approved(exit_code: Option<i32>) -> bool {
    exit_code == Some(0)
}

/// Seconds the dialog stays open: a little less than the brain waits, so the
/// answer arrives before the brain gives up; never under 5 s.
pub fn timeout_s(countdown_s: f64) -> u64 {
    let s = if countdown_s.is_finite() {
        countdown_s - 5.0
    } else {
        55.0
    };
    s.clamp(5.0, 300.0) as u64
}

/// The zenity arguments for one request. `--no-markup`: the summary is the
/// brain's text and is shown as is.
pub fn zenity_args(r: &ConfirmRequest) -> Vec<String> {
    let text = format!(
        "OpenSkydive wants to:\n\n{}\n\nAllow this step? It is denied in {} seconds if you do not answer.",
        r.summary.trim(),
        timeout_s(r.countdown_s)
    );
    [
        "--question",
        "--title",
        "OpenSkydive: allow this step?",
        "--ok-label",
        "Allow",
        "--cancel-label",
        "Deny",
        "--no-markup",
        "--width",
        "460",
        "--icon",
        "dialog-warning",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([
        "--text".to_string(),
        text,
        "--timeout".to_string(),
        timeout_s(r.countdown_s).to_string(),
    ])
    .collect()
}

/// Ask with zenity without blocking the session: the dialog runs as a child
/// process watched by a thread, and closing the question kills it.
pub fn ask_with_zenity(r: &ConfirmRequest) -> Question {
    let (tx, rx) = mpsc::channel();
    let child = Command::new("zenity")
        .args(zenity_args(r))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let summary = r.summary.trim().to_string();
    let Ok(child) = child else {
        eprintln!("confirm: denied, zenity could not start ({summary})");
        let _ = tx.send(false);
        return Question {
            answer: rx,
            close: Box::new(|| {}),
        };
    };
    let child = Arc::new(Mutex::new(child));
    let watched = child.clone();
    thread::spawn(move || {
        let yes = loop {
            let status = watched.lock().map(|mut c| c.try_wait());
            match status {
                Ok(Ok(Some(done))) => break approved(done.code()),
                Ok(Ok(None)) => thread::sleep(Duration::from_millis(100)),
                _ => break false,
            }
        };
        eprintln!("confirm: {} ({summary})", if yes { "allowed" } else { "denied" });
        let _ = tx.send(yes);
    });
    Question {
        answer: rx,
        close: Box::new(move || {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(summary: &str, countdown_s: f64) -> ConfirmRequest {
        ConfirmRequest {
            confirm_id: "k1".into(),
            cmd_id: Some("c1".into()),
            summary: summary.into(),
            countdown_s,
        }
    }

    #[test]
    fn only_the_allow_button_approves() {
        assert!(approved(Some(0)));
        for denied in [Some(1), Some(5), Some(-1), None] {
            assert!(!approved(denied), "{denied:?}");
        }
    }

    #[test]
    fn the_dialog_closes_before_the_brain_stops_waiting() {
        assert_eq!(timeout_s(60.0), 55);
        assert_eq!(timeout_s(3.0), 5);
        assert_eq!(timeout_s(10_000.0), 300);
        assert_eq!(timeout_s(f64::NAN), 55);
    }

    #[test]
    fn the_summary_is_shown_as_plain_text() {
        let args = zenity_args(&request("type <b>&</b> then press return (send)", 60.0));
        assert!(args.contains(&"--no-markup".to_string()));
        let text = &args[args.iter().position(|a| a == "--text").unwrap() + 1];
        assert!(text.contains("type <b>&</b> then press return (send)"));
        assert_eq!(args.last().map(String::as_str), Some("55"));
    }
}
