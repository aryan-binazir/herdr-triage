use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ops::Failure;
use crate::store::fnv1a;

const KEPT_SECS: i64 = 24 * 60 * 60;
const POLL: Duration = Duration::from_millis(100);

pub struct Ledger {
    dir: PathBuf,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    arguments: String,
    at: i64,
    branch: Option<String>,
    result: Option<Kept>,
}

#[derive(Serialize, Deserialize)]
enum Kept {
    Launched(Value),
    Failed {
        code: String,
        message: String,
        detail: Map<String, Value>,
    },
}

type Entries = BTreeMap<String, Entry>;

pub enum Claim<'a> {
    First(Launching<'a>),
    Answered(Result<Value, Failure>),
}

pub struct Launching<'a> {
    ledger: &'a Ledger,
    key: String,
    _running: Held,
}

struct Held(File);

/// A child spawned meanwhile shares the file until it execs, so closing alone may not release it.
impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn unkept(dir: &std::path::Path, error: &io::Error) -> Failure {
    Failure::new(
        "state_unavailable",
        format!(
            "can't keep track of launches in {}: {error}. Nothing was launched.",
            dir.display()
        ),
    )
}

impl Ledger {
    pub fn at(dir: PathBuf, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self {
            dir,
            now: Box::new(now),
        }
    }

    pub fn claim(
        &self,
        [herdr, asker, request_id]: [&str; 3],
        arguments: &Value,
        within: Duration,
        unheard: &AtomicBool,
    ) -> Result<Claim<'_>, Failure> {
        let unkept = |error: io::Error| unkept(&self.dir, &error);
        let deadline = Instant::now() + within;
        let key = Value::from(vec![herdr, asker, request_id]).to_string();
        let arguments = digest(arguments);
        loop {
            let claimed = self.change(|entries| {
                let now = (self.now)();
                self.expire(entries, now);
                let reused = |entry: &Entry| (entry.arguments != arguments).then(reused);
                let found = entries.get(&key);
                if let Some(result) = found.and_then(|entry| entry.result.as_ref()) {
                    let answer = found.and_then(reused).map_or_else(|| result.answer(), Err);
                    return Ok(Some(Claim::Answered(answer)));
                }
                let Some(running) = self.lock_unless_running(&key)? else {
                    let other = found.and_then(reused);
                    return Ok(other.map(|reused| Claim::Answered(Err(reused))));
                };
                if let Some(branch) = found.and_then(|entry| entry.branch.as_deref()) {
                    let _ = fs::remove_file(self.running(&key));
                    let told = found
                        .and_then(reused)
                        .unwrap_or_else(|| interrupted(branch));
                    return Ok(Some(Claim::Answered(Err(told))));
                }
                let entry = Entry {
                    arguments: arguments.clone(),
                    at: now,
                    branch: None,
                    result: None,
                };
                entries.insert(key.clone(), entry);
                Ok(Some(Claim::First(Launching {
                    ledger: self,
                    key: key.clone(),
                    _running: running,
                })))
            });
            if let Some(claim) = claimed.and_then(|claimed| claimed).map_err(unkept)? {
                return Ok(claim);
            }
            if unheard.load(Ordering::Relaxed) {
                return Err(Failure::new(
                    "cancelled",
                    "the client stopped listening before this launch began",
                ));
            }
            if Instant::now() >= deadline {
                return Err(Failure::new(
                    "launch_under_way",
                    "another server process is still running the launch this `request_id` \
                     began: call again with the same `request_id` for its answer.",
                ));
            }
            thread::sleep(POLL);
        }
    }

    fn expire(&self, entries: &mut Entries, now: i64) {
        entries.retain(|key, entry| {
            if now - entry.at <= KEPT_SECS {
                return true;
            }
            let running =
                entry.result.is_none() && !matches!(self.lock_unless_running(key), Ok(Some(_)));
            if !running {
                let _ = fs::remove_file(self.running(key));
            }
            running
        });
    }

    fn change<T>(&self, change: impl FnOnce(&mut Entries) -> T) -> io::Result<T> {
        fs::create_dir_all(&self.dir)?;
        let lock = Held(self.open("launches.lock")?);
        lock.0.lock()?;
        let kept = self.dir.join("launches.json");
        let mut entries: Entries = match fs::read(&kept) {
            Ok(read) => serde_json::from_slice(&read).map_err(|error| {
                io::Error::other(format!("{} does not parse: {error}", kept.display()))
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Entries::new(),
            Err(error) => return Err(error),
        };
        let before = serde_json::to_vec(&entries)?;
        let changed = change(&mut entries);
        let after = serde_json::to_vec(&entries)?;
        if after != before {
            self.open("launches.json.new")?.write_all(&after)?;
            fs::rename(self.dir.join("launches.json.new"), kept)?;
        }
        Ok(changed)
    }

    fn open(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(self.dir.join(name))
    }

    fn running(&self, key: &str) -> PathBuf {
        self.dir.join(running_name(key))
    }

    fn lock_unless_running(&self, key: &str) -> io::Result<Option<Held>> {
        let running = Held(self.open(&running_name(key))?);
        match running.0.try_lock() {
            Ok(()) => Ok(Some(running)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Launching<'_> {
    pub fn asking_for_worktree(&self, branch: &str) -> Result<(), Failure> {
        let noted = self.ledger.change(|entries| {
            if let Some(entry) = entries.get_mut(&self.key) {
                entry.branch = Some(branch.to_owned());
            }
        });
        noted.map_err(|error| unkept(&self.ledger.dir, &error))
    }

    pub fn done(self, result: Option<&Result<Value, Failure>>) {
        let _ = self.ledger.change(|entries| {
            match (result, entries.get_mut(&self.key)) {
                (Some(result), Some(entry)) => {
                    entry.at = (self.ledger.now)();
                    entry.result = Some(Kept::of(result));
                }
                _ => drop(entries.remove(&self.key)),
            }
            let _ = fs::remove_file(self.ledger.running(&self.key));
        });
    }
}

impl Kept {
    fn of(result: &Result<Value, Failure>) -> Self {
        match result.clone() {
            Ok(launched) => Self::Launched(launched),
            Err(failure) => Self::Failed {
                code: failure.code,
                message: failure.message,
                detail: failure.detail,
            },
        }
    }

    fn answer(&self) -> Result<Value, Failure> {
        match self {
            Self::Launched(launched) => Ok(launched.clone()),
            Self::Failed {
                code,
                message,
                detail,
            } => Err(Failure {
                code: code.clone(),
                message: message.clone(),
                detail: detail.clone(),
            }),
        }
    }
}

fn running_name(key: &str) -> String {
    format!("launching-{:016x}.lock", fnv1a(key.as_bytes()))
}

fn reused() -> Failure {
    Failure::new(
        "request_id_reused",
        "this `request_id` was used within the last day for a launch with other arguments, so \
         nothing was launched. A retry repeats the first call exactly; a new launch needs a new \
         `request_id`.",
    )
}

fn interrupted(branch: &str) -> Failure {
    let told = format!(
        "the server process that began this launch stopped before it finished, after asking \
         for a worktree on branch `{branch}`. Nothing was launched now. What it opened may \
         still be there: herdr_projects lists the project's workspaces and herdr_threads the \
         threads. To launch again, use a new `request_id`."
    );
    Failure::new("launch_interrupted", told).with("branch", branch)
}

fn digest(arguments: &Value) -> String {
    let sorted: BTreeMap<&String, &Value> = arguments.as_object().into_iter().flatten().collect();
    let written = serde_json::to_string(&sorted).unwrap_or_default();
    format!("{:016x}", fnv1a(written.as_bytes()))
}
