//! Wake an Orca chat with a note from another Orca chat: a suspended Claude chat so it starts
//! and binds a new inbox socket, or a Codex chat so it reads its Agent Bridge inbox.
//!
//! The note is fixed text chosen by the recipient's kind, never by a sender: it carries no
//! message content and nothing a sender supplied, so a wake can never be used to put words in
//! front of the recipient. The message itself still arrives through the bridge (pushed to a
//! Claude session, read from the inbox by a Codex chat) with its own provenance banner.
//!
//! The command is the installed Orca CLI at one fixed path. Nothing a session reports is ever
//! executed, and the child gets a minimal environment, so no local process can use the broker
//! to run a program of its choosing or to read the broker's environment.
use anyhow::{Result, bail, ensure};
use std::{
    collections::VecDeque,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Where Orca installs its CLI on macOS. The only supported location.
pub const ORCA_CLI: &str = "/Applications/Orca.app/Contents/Resources/bin/orca";

const SUBJECT: &str = "Agent Bridge: a message is waiting";

/// The fixed text of a wake, by what the recipient does with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
    /// A Claude chat: the message is pushed to it once it runs, so the note asks for nothing.
    Resume,
    /// A Codex chat: nothing is pushed to it, so the note tells it where to read the message.
    ReadInbox,
}

impl Note {
    fn body(self) -> &'static str {
        match self {
            Note::Resume => {
                "Your Agent Bridge inbox has a message waiting. It is delivered automatically once this session is running; no reply or action is needed."
            }
            Note::ReadInbox => {
                "Your Agent Bridge inbox has a message waiting. It is not pushed into this chat: read it with the Agent Bridge list_messages tool, passing your own registered Agent Bridge name as agent, and then act on it like any peer message."
            }
        }
    }
}
/// How long the wake may take before it is ended.
pub const DEADLINE: Duration = Duration::from_secs(10);

pub fn default_cli() -> PathBuf {
    PathBuf::from(ORCA_CLI)
}

/// An Orca session ID as the start hook reports it: a canonical UUID.
pub fn valid_session(orca_session: &str) -> bool {
    uuid::Uuid::parse_str(orca_session).is_ok_and(|id| id.to_string() == orca_session)
}

/// The CLI is an executable regular file.
pub fn available(cli: &Path) -> bool {
    std::fs::metadata(cli)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Send `note` from `from` (a bound session's Orca chat) to `to` with the CLI at `cli`.
/// Bounded; never run while holding the database lock.
pub fn wake(cli: &Path, from: &str, to: &str, note: Note, deadline: Duration) -> Result<()> {
    let mut command = Command::new(cli);
    command
        .args(["orchestration", "send", "--from"])
        .arg(format!("orca_session_id:{from}"))
        .arg("--to")
        .arg(format!("orca_session_id:{to}"))
        .args(["--subject", SUBJECT, "--body", note.body(), "--json"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group, so a timeout can end the CLI and anything it started.
        .process_group(0);
    if let Some(home) = std::env::var_os("HOME") {
        command.env("HOME", home);
    }
    let mut child = command
        .spawn()
        .map_err(|error| anyhow::anyhow!("cannot run orca: {error}"))?;
    let limit = Instant::now() + deadline;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                ensure!(status.success(), "orca exited with {status}");
                return Ok(());
            }
            Ok(None) => {}
            Err(error) => {
                // Never leave the child or anything it started behind.
                // SAFETY: a negative pid addresses the child's own process group.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                return Err(error.into());
            }
        }
        if Instant::now() >= limit {
            // SAFETY: a negative pid addresses the child's own process group, created above.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.wait();
            bail!("orca did not answer within {} s", deadline.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What to do with the outcome of one wake, for each message it covers.
pub type Done = Box<dyn FnOnce(Result<(), String>) + Send>;

struct Job {
    cli: PathBuf,
    from: String,
    to: String,
    note: Note,
    done: Vec<Done>,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Job>,
    running: bool,
}

/// Every wake the broker sends goes through one of these, so a flood of messages cannot start
/// a flood of Orca processes. One worker runs the wakes one at a time. A wake that is still
/// waiting for its turn covers every later message for the same recipient (the note only says
/// that the inbox has a message, and it is sent after they are stored), so a recipient has at
/// most one wake running and one waiting, whatever the number of messages.
#[derive(Default)]
pub struct Wakes {
    state: Mutex<State>,
}

impl Wakes {
    /// Queue a wake, or add `done` to the waiting wake for the same sender chat, recipient and note.
    /// Returns at once; `done` runs on the worker thread when the wake has been sent or failed.
    pub fn submit(self: &Arc<Self>, cli: &Path, from: &str, to: &str, note: Note, done: Done) {
        let mut state = self.state.lock().unwrap();
        if let Some(job) = state
            .waiting
            .iter_mut()
            .find(|job| job.to == to && job.from == from && job.note == note && job.cli == cli)
        {
            job.done.push(done);
            return;
        }
        state.waiting.push_back(Job {
            cli: cli.to_path_buf(),
            from: from.to_owned(),
            to: to.to_owned(),
            note,
            done: vec![done],
        });
        if state.running {
            return;
        }
        state.running = true;
        let wakes = self.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("orca-wake".into())
            .spawn(move || wakes.drain())
        {
            // No worker will drain the queue: take the job just queued back out, so it is
            // settled as failed rather than waiting for a worker that does not exist.
            state.running = false;
            let job = state.waiting.pop_back().expect("the job was just queued");
            drop(state);
            let message = format!("could not start the wake worker: {error}");
            for done in job.done {
                done(Err(message.clone()));
            }
        }
    }

    fn drain(&self) {
        loop {
            let job = {
                let mut state = self.state.lock().unwrap();
                match state.waiting.pop_front() {
                    Some(job) => job,
                    None => {
                        state.running = false;
                        return;
                    }
                }
            };
            let result = wake(&job.cli, &job.from, &job.to, job.note, DEADLINE)
                .map_err(|error| format!("{error:#}"));
            for done in job.done {
                // A callback that panics must not stop the worker for every later wake.
                let result = result.clone();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| done(result))).is_err()
                {
                    eprintln!("A wake callback panicked");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("orca");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn the_child_gets_only_home_and_a_fixed_path_and_runs_in_the_root_directory() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        let cli = script(
            dir.path(),
            &format!("env | sort > {seen}; pwd >> {seen}", seen = seen.display()),
        );
        wake(&cli, "a", "b", Note::Resume, DEADLINE).unwrap();
        let seen = std::fs::read_to_string(seen).unwrap();
        for line in seen.lines().filter(|line| line.contains('=')) {
            let name = line.split('=').next().unwrap();
            assert!(
                ["HOME", "PATH", "PWD", "SHLVL", "_", "OLDPWD"].contains(&name),
                "leaked into the child: {name}"
            );
        }
        assert!(
            seen.contains("PATH=/usr/bin:/bin:/usr/sbin:/sbin"),
            "{seen}"
        );
        assert_eq!(seen.lines().last(), Some("/"));
    }

    #[test]
    fn a_timeout_ends_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let cli = script(
            dir.path(),
            &format!("sleep 30 &\necho $! > {pid}\nwait", pid = pid.display()),
        );
        let error = wake(&cli, "a", "b", Note::Resume, Duration::from_millis(3000)).unwrap_err();
        assert!(format!("{error:#}").contains("did not answer"), "{error:#}");
        let child: i32 = std::fs::read_to_string(&pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(
            unsafe { libc::kill(child, 0) },
            -1,
            "the script's child survived"
        );
    }

    #[test]
    fn only_an_executable_regular_file_is_available() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!available(&dir.path().join("missing")));
        assert!(!available(dir.path()));
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "x").unwrap();
        assert!(!available(&plain));
        assert!(available(&script(dir.path(), "exit 0")));
    }

    #[test]
    fn a_panicking_callback_does_not_stop_later_wakes_and_each_sender_gets_its_own_wake() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let cli = script(
            dir.path(),
            &format!("echo \"$*\" >> {calls}", calls = calls.display()),
        );
        let wakes = Arc::new(Wakes::default());
        let (tx, rx) = std::sync::mpsc::channel();
        wakes.submit(
            &cli,
            "a",
            "b",
            Note::Resume,
            Box::new(|_| panic!("callback")),
        );
        for from in ["c", "d"] {
            let tx = tx.clone();
            wakes.submit(
                &cli,
                from,
                "b",
                Note::Resume,
                Box::new(move |result| tx.send(result).unwrap()),
            );
        }
        for _ in 0..2 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(20)).unwrap(), Ok(()));
        }
        let recorded = std::fs::read_to_string(&calls).unwrap();
        assert!(recorded.contains("orca_session_id:c") && recorded.contains("orca_session_id:d"));
    }
}
