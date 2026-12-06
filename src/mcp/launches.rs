use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ops::Failure;
use crate::store::fnv1a;

const KEPT_SECS: i64 = 24 * 60 * 60;
const POLL: Duration = Duration::from_millis(100);
const FORGOTTEN: &str = "request_ids_forgotten";

pub struct Ledger {
    dir: PathBuf,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    set_aside: Mutex<Option<PathBuf>>,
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
    arguments: String,
    _running: Held,
}

struct Held(File);

/// A child spawned meanwhile shares the file until it execs, so closing alone may not release it.
impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn unkept(dir: &Path, error: &io::Error) -> Failure {
    Failure::new(
        "state_unavailable",
        format!(
            "can't keep track of launches: {error}. Nothing was launched. The user this server \
             runs as has to be able to read and write {} and the files in it: fix their \
             permissions, or move the file named here out of the way. Until then a launch \
             without `request_id` still goes through, and a retry of it launches again.",
            dir.display()
        ),
    )
}

/// The error with what was being done to which file: `error` alone names neither.
fn at(doing: &str, path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    let told = format!("can't {doing} {}", path.display());
    move |error| io::Error::new(error.kind(), format!("{told}: {error}"))
}

impl Ledger {
    pub fn at(dir: PathBuf, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self {
            dir,
            now: Box::new(now),
            set_aside: Mutex::default(),
        }
    }

    /// Says so in `answer` when the record of launches was set aside since this was last asked:
    /// the caller's earlier `request_id`s no longer stop a second launch.
    pub fn telling_what_was_forgotten(
        &self,
        answer: Result<Value, Failure>,
    ) -> Result<Value, Failure> {
        let set_aside = self
            .set_aside
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(set_aside) = set_aside else {
            return answer;
        };
        let told = format!(
            "the record of earlier launches could not be read as one and was set aside as {}. \
             Every `request_id` used before now is forgotten: a retry of an earlier launch \
             launches again, so look for it with herdr_threads first.",
            set_aside.display()
        );
        match answer {
            Ok(Value::Object(mut launched)) => {
                launched.insert(FORGOTTEN.into(), told.into());
                Ok(launched.into())
            }
            Ok(other) => Ok(other),
            Err(failure) => Err(failure.with(FORGOTTEN, told)),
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
                    arguments: arguments.clone(),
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
        fs::create_dir_all(&self.dir).map_err(at("make", &self.dir))?;
        let lock = Held(self.open("launches.lock")?);
        let locked = lock.0.lock();
        locked.map_err(at("lock", &self.dir.join("launches.lock")))?;
        let kept = self.dir.join("launches.json");
        let mut entries = match fs::read(&kept) {
            Ok(read) => {
                if let Ok(entries) = serde_json::from_slice(&read) {
                    entries
                } else {
                    self.set_aside(&kept)?;
                    Entries::new()
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Entries::new(),
            Err(error) => return Err(at("read", &kept)(error)),
        };
        let before = serde_json::to_vec(&entries)?;
        let changed = change(&mut entries);
        let after = serde_json::to_vec(&entries)?;
        if after != before {
            let new = self.dir.join("launches.json.new");
            let written = self.open("launches.json.new")?.write_all(&after);
            written.map_err(at("write", &new))?;
            fs::rename(&new, &kept).map_err(at("replace", &kept))?;
        }
        Ok(changed)
    }

    /// One bad write must not refuse every launch from then on, so what does not parse is kept
    /// under another name, for whoever wants to know what was in it, and the record starts over.
    fn set_aside(&self, kept: &Path) -> io::Result<()> {
        let now = (self.now)();
        let mut nth = 0;
        let aside = loop {
            let aside = self.dir.join(format!("launches.unparsed-{now}-{nth}.json"));
            if !aside.exists() {
                break aside;
            }
            nth += 1;
        };
        fs::rename(kept, &aside).map_err(at("set aside", kept))?;
        let mut first = self
            .set_aside
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        first.get_or_insert(aside);
        Ok(())
    }

    fn open(&self, name: &str) -> io::Result<File> {
        let path = self.dir.join(name);
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(at("write", &path))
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
    /// The entry is gone when the record was set aside since this launch began.
    fn entry<'e>(&self, entries: &'e mut Entries) -> &'e mut Entry {
        entries.entry(self.key.clone()).or_insert_with(|| Entry {
            arguments: self.arguments.clone(),
            at: (self.ledger.now)(),
            branch: None,
            result: None,
        })
    }

    pub fn asking_for_worktree(&self, branch: &str) -> Result<(), Failure> {
        let noted = self.ledger.change(|entries| {
            self.entry(entries).branch = Some(branch.to_owned());
        });
        noted.map_err(|error| unkept(&self.ledger.dir, &error))
    }

    pub fn done(self, result: Option<&Result<Value, Failure>>) {
        let _ = self.ledger.change(|entries| {
            match result {
                Some(result) => {
                    let entry = self.entry(entries);
                    entry.at = (self.ledger.now)();
                    entry.result = Some(Kept::of(result));
                }
                None => drop(entries.remove(&self.key)),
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
