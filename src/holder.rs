//! The processes that hold a session's writer lock.
//!
//! A headless run belongs to a detached holder: `heinzel hold`, which
//! [`launch`] starts in a session of its own. The holder outlives its caller,
//! whether that is a shell that closes or a tool call that kills its process
//! group. It takes the writer lock, runs the agent, and records each
//! transition in the state file. When the agent exits, the holder records
//! how the run ended, and the lock goes with the holder.
//!
//! An interactive [`open`] holds the lock in the foreground instead, for as
//! long as the agent runs in the caller's terminal.
//!
//! The lock is the one-writer rule. A second writer finds it held and is
//! refused, whether it is a continue or an open.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Child, Command, Stdio};
use std::time::SystemTime;

use heinzel_runtime::{self as runtime, Ended, Headless, Problems, STDERR_TAIL, Turn, Watch};

use crate::config::Config;
use crate::state::{Snapshot, State};
use crate::store::{Acquired, HOME_VAR, Home, Key, Record, SessionDir, WriterLock};

/// The internal command that runs a holder.
pub const HOLD_COMMAND: &str = "hold";

/// What a holder reports to the caller that launched it, as the one line it
/// prints. Any other line is an error, which the line states.
const REPORT_STARTED: &str = "started";
const REPORT_BUSY: &str = "busy";

/// How a launch went.
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    /// The holder runs the agent, and the state says `running`.
    Started,
    /// Another writer holds the session.
    Busy,
}

/// The refusal a second writer gets.
pub fn busy(key: &Key) -> String {
    format!(
        "{:?} has a writer already: a headless run or an open holds it, and a session takes one \
writer at a time",
        key.as_str()
    )
}

/// Start a detached holder for a headless run of the session in `dir`, and
/// hand it `message`. Returns once the holder has reported.
///
/// The run continues the session when the record names a session id, and
/// opens one when it does not: a first run that never reported an id left
/// nothing to continue.
pub fn launch(home: &Home, dir: &SessionDir, message: &str) -> Result<Launch, String> {
    let exe = env::current_exe().map_err(|e| format!("cannot find the heinzel program: {e}"))?;
    let log = append_to(&dir.holder_log())?;
    let mut command = Command::new(exe);
    command
        .args([HOLD_COMMAND, dir.key().as_str()])
        .env(HOME_VAR, home.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(log);
    // SAFETY: the closure runs in the child between fork and exec, where
    // only async-signal-safe calls are sound. It makes one, `setsid`, and
    // touches no memory it shares with the parent.
    //
    // `setsid` puts the holder in a session and a process group of its own,
    // with no terminal. A signal to the caller's group, or the hangup of the
    // caller's terminal, does not reach it.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start the holder: {e}"))?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(message.as_bytes()),
        None => Err(io::Error::other("the holder has no stdin")),
    };
    let mut report = String::new();
    if let Some(stdout) = child.stdout.take() {
        BufReader::new(stdout)
            .read_line(&mut report)
            .map_err(|e| format!("cannot read the holder's report: {e}"))?;
    }
    written.map_err(|e| format!("cannot hand the message to the holder: {e}"))?;
    match report.trim_end() {
        REPORT_STARTED => Ok(Launch::Started),
        REPORT_BUSY => Ok(Launch::Busy),
        "" => Err(format!(
            "the holder ended before it reported: see {}",
            dir.holder_log().display()
        )),
        error => Err(error.to_string()),
    }
}

/// Run as the holder of one headless run of `key`. The message comes on
/// stdin, and the report goes to stdout as one line.
pub fn hold(home: &Home, key: &Key) -> Result<(), String> {
    let mut message = String::new();
    io::stdin()
        .read_to_string(&mut message)
        .map_err(|e| format!("cannot read the message: {e}"))?;
    let dir = home.session(key);
    let lock = match dir.acquire() {
        Ok(Acquired::Held(lock)) => lock,
        Ok(Acquired::Busy) => return report(REPORT_BUSY),
        Err(e) => {
            report(&e)?;
            return Err(e);
        }
    };
    match Run::start(home, &lock, &message) {
        Ok(run) => {
            // The agent runs, and the state says so. A caller that is gone
            // before it reads the report changes neither, so the holder
            // follows the run all the same.
            let _ = report(REPORT_STARTED);
            run.follow(&lock)
        }
        Err(e) => {
            report(&e)?;
            Err(e)
        }
    }
}

/// Print the one line of the report.
fn report(line: &str) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", line.replace('\n', " "))
        .and_then(|()| stdout.flush())
        .map_err(|e| format!("cannot report to the caller: {e}"))
}

/// A headless run in progress.
struct Run {
    child: Child,
    watch: Box<dyn Watch>,
    record: Record,
    run: u32,
    done_before: DoneMark,
    /// How long the agent's stderr file was before this run.
    stderr_start: u64,
}

impl Run {
    /// Spawn the agent and record the session as running.
    ///
    /// An error before heinzel writes the message for the agent leaves the
    /// state as it was: no run happened. A failure to write the message, or
    /// to spawn the agent, is a run that failed, and says so.
    fn start(home: &Home, lock: &WriterLock, message: &str) -> Result<Self, String> {
        let dir = lock.dir();
        let run = lock.next_run()?;
        let record = dir.read_record()?;
        let config = Config::load(home)?;
        let settings = config.runtime(record.runtime);
        let profile = settings.profile(&record.profile)?;
        let turn = match record.session_id.as_deref() {
            Some(session_id) => Turn::Resume { session_id },
            None => Turn::Fresh {
                name: Some(dir.key().as_str()),
                session_id: None,
            },
        };
        let done_before = DoneMark::of(&record.done_file);
        let adapter = record.runtime.adapter();
        let headless = Headless {
            turn,
            profile,
            model: record.model.as_deref(),
        };
        let args = adapter.headless_args(&headless)?;
        let stderr = append_to(&dir.agent_stderr())?;
        let stderr_start = stderr
            .metadata()
            .map_err(|e| format!("cannot read {}: {e}", dir.agent_stderr().display()))?
            .len();
        let mut command = runtime::command(&settings.program, &record.cwd);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(stderr)
            // The agent leads a process group, so a stop reaches what it
            // started too.
            .process_group(0);
        let agent_lock = lock.new_agent_lock()?;
        let inherited = agent_lock.as_raw_fd();
        // SAFETY: the closure runs in the child between fork and exec, where
        // only async-signal-safe calls are sound. It makes one, `fcntl`, on
        // a descriptor the child holds, and touches no shared memory.
        //
        // Clearing close-on-exec hands the agent lock to the agent. The
        // lock is then held for as long as the agent, or a process it
        // started, lives.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(inherited, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let watch = adapter.watch(&headless);
        let spawned = runtime::message_stdin(message).and_then(|stdin| {
            command
                .stdin(stdin)
                .spawn()
                .map_err(|e| format!("cannot start {}: {e}", settings.program.display()))
        });
        // The holder's own copy goes, so only the agent's side holds the
        // lock from here on.
        drop(agent_lock);
        let child = match spawned {
            Ok(child) => child,
            Err(reason) => {
                lock.write_state(&Snapshot::now(
                    run,
                    State::Failed {
                        reason: reason.clone(),
                    },
                    Vec::new(),
                ))?;
                return Err(reason);
            }
        };
        let running = State::Running {
            holder_pid: process::id(),
            agent_pid: child.id(),
        };
        let mut run = Self {
            child,
            watch,
            record,
            run,
            done_before,
            stderr_start,
        };
        if let Err(e) = lock.write_state(&Snapshot::now(run.run, running, Vec::new())) {
            // An agent that no state names is one nobody could stop. The
            // run ends here.
            let _ = run.child.kill();
            let _ = run.child.wait();
            return Err(e);
        }
        Ok(run)
    }

    /// Read the agent's output until it exits, then record how the run
    /// ended.
    fn follow(mut self, lock: &WriterLock) -> Result<(), String> {
        let dir = lock.dir();
        let mut problems = Problems::default();
        let mut log = match append_to(&dir.stream_log()) {
            Ok(log) => Some(log),
            Err(e) => {
                problems.add(e);
                None
            }
        };
        if let Some(stdout) = self.child.stdout.take() {
            let mut reader = BufReader::new(stdout);
            let mut bytes = Vec::new();
            loop {
                bytes.clear();
                match reader.read_until(b'\n', &mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        // Dropping the reader closes the pipe, so the agent
                        // cannot block on a full one while the holder waits.
                        problems.add(format!("cannot read the agent's output: {e}"));
                        break;
                    }
                }
                if let Some(file) = &mut log
                    && let Err(e) = file.write_all(&bytes)
                {
                    problems.add(format!("cannot write {}: {e}", dir.stream_log().display()));
                    log = None;
                }
                if let Some(id) = runtime::read_line(self.watch.as_mut(), &bytes, &mut problems)
                    && self.record.session_id.as_deref() != Some(id.as_str())
                {
                    self.record.session_id = Some(id);
                    if let Err(e) = lock.write_record(&self.record) {
                        problems.add(format!("cannot record the session id: {e}"));
                    }
                }
            }
        }
        let ended = match self.child.wait() {
            Ok(exit) => self.watch.end(exit, self.record.session_id.as_deref()),
            Err(e) => Ended::Failed(format!("lost the agent process: {e}")),
        };
        let ended = match ended {
            Ended::Failed(reason) => {
                let stderr =
                    stderr_tail(&dir.agent_stderr(), self.stderr_start).unwrap_or_else(|e| {
                        problems.add(e);
                        String::new()
                    });
                Ended::Failed(runtime::with_stderr(reason, &stderr))
            }
            ended => ended,
        };
        let state = settle(
            dir.stop_requested(self.run),
            self.done_before.written_since(&self.record.done_file),
            ended,
        );
        lock.write_state(&Snapshot::now(self.run, state, problems.into_list()))
    }
}

/// The state a headless run ended in. A stop outranks the done file, and
/// the done file outranks whatever the runtime says: the caller asked for
/// the one and set the other as the sign of done.
fn settle(stop_requested: bool, done: bool, ended: Ended) -> State {
    if stop_requested {
        return State::Stopped;
    }
    if done {
        return State::Done;
    }
    match ended {
        // The state file holds no answer: the caller of a long run reads
        // the done file and the session.
        Ended::Completed { .. } => State::Question,
        Ended::Failed(reason) => State::Failed { reason },
        Ended::Limited { resets_at } => State::Limited { resets_at },
    }
}

/// Open the session in `dir` interactively: run the agent in this terminal,
/// in the session's directory, and hold the writer lock until it exits.
///
/// An open runs no permission profile. A person answers the agent's
/// prompts, so the runtime's own defaults apply.
pub fn open(home: &Home, dir: &SessionDir) -> Result<Snapshot, String> {
    let lock = match dir.acquire()? {
        Acquired::Held(lock) => lock,
        Acquired::Busy => return Err(busy(dir.key())),
    };
    let run = lock.next_run()?;
    let record = dir.read_record()?;
    let session_id = record.session_id.as_deref().ok_or_else(|| {
        format!(
            "{:?} has no session id to open: its first run never reported one",
            dir.key().as_str()
        )
    })?;
    let config = Config::load(home)?;
    let program = &config.runtime(record.runtime).program;
    let done_before = DoneMark::of(&record.done_file);
    let mut command = runtime::command(program, &record.cwd);
    command.args(record.runtime.adapter().interactive_args(session_id));
    lock.write_state(&Snapshot::now(
        run,
        State::Open {
            holder_pid: process::id(),
        },
        Vec::new(),
    ))?;
    let state = match command.status() {
        Ok(_) if done_before.written_since(&record.done_file) => State::Done,
        Ok(_) => State::Closed,
        Err(e) => State::Failed {
            reason: format!("cannot start {}: {e}", program.display()),
        },
    };
    let snapshot = Snapshot::now(run, state, Vec::new());
    lock.write_state(&snapshot)?;
    Ok(snapshot)
}

/// When the done file was last written, or `None` while it does not exist.
/// A run counts as done when the file exists after it and was not the same
/// file before it, so a done file from an earlier run does not count.
#[derive(Debug, PartialEq, Eq)]
struct DoneMark(Option<SystemTime>);

impl DoneMark {
    fn of(path: &Path) -> Self {
        Self(fs::metadata(path).and_then(|meta| meta.modified()).ok())
    }

    fn written_since(&self, path: &Path) -> bool {
        let now = Self::of(path);
        now.0.is_some() && now != *self
    }
}

/// The end of what the file at `path` holds after its first `start` bytes,
/// trimmed: at most [`STDERR_TAIL`] bytes.
fn stderr_tail(path: &Path, start: u64) -> Result<String, String> {
    let read = || {
        let mut file = File::open(path)?;
        let limit = STDERR_TAIL as u64;
        let tail = file.metadata()?.len().saturating_sub(limit);
        file.seek(SeekFrom::Start(start.max(tail)))?;
        let mut bytes = Vec::new();
        // A process the agent left behind may still write to the file.
        file.take(limit).read_to_end(&mut bytes)?;
        Ok::<_, io::Error>(bytes)
    };
    let bytes = read().map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

fn append_to(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Each stop is its own state, and the order between them holds.
    #[test]
    fn each_ending_settles_into_its_own_state() {
        let failed = || Ended::Failed("x".to_string());
        let completed = || Ended::Completed { answer: None };
        assert_eq!(settle(true, true, completed()), State::Stopped);
        assert_eq!(settle(false, true, failed()), State::Done);
        assert_eq!(
            settle(false, true, Ended::Limited { resets_at: None }),
            State::Done
        );
        assert_eq!(settle(false, false, completed()), State::Question);
        assert_eq!(
            settle(false, false, failed()),
            State::Failed {
                reason: "x".to_string()
            }
        );
        assert_eq!(
            settle(false, false, Ended::Limited { resets_at: Some(9) }),
            State::Limited { resets_at: Some(9) }
        );
    }

    /// A done file that existed before the run, untouched, is not a sign
    /// that this run is done.
    #[test]
    fn only_a_done_file_written_during_the_run_counts() {
        let path = env::temp_dir().join(format!("heinzel-done-{}", process::id()));
        let _ = fs::remove_file(&path);
        let absent = DoneMark::of(&path);
        assert!(!absent.written_since(&path));
        fs::write(&path, "done").unwrap();
        assert!(absent.written_since(&path));
        let present = DoneMark::of(&path);
        assert!(!present.written_since(&path));
        let later = SystemTime::now() + Duration::from_secs(5);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(present.written_since(&path));
        fs::remove_file(&path).unwrap();
    }
}
