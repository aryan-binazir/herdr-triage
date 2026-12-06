use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::ops::Failure;
use crate::store::fnv1a;

const KEPT_SECS: i64 = 24 * 60 * 60;
const POLL: Duration = Duration::from_millis(100);
const FORGOTTEN: &str = "request_ids_forgotten";
const SET_ASIDE: &str = "launches.unparsed-";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forgotten: Option<String>,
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
    forgotten: Option<String>,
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
             permissions. When it is `launches.json` that can't be read, moving it away works \
             too, and forgets the `request_id`s in it. Until then a launch without `request_id` \
             still goes through, and a retry of it launches again.",
            dir.display()
        ),
    )
}

fn naming(doing: &str, path: &Path) -> impl FnOnce(io::Error) -> io::Error {
    let told = format!("can't {doing} {}", path.display());
    move |error| io::Error::new(error.kind(), format!("{told}: {error}"))
}

impl Ledger {
    pub fn at(dir: PathBuf, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self {
            dir,
            now: Box::new(now),
        }
    }

    fn forgotten(&self) -> Option<String> {
        let now = (self.now)();
        let set_aside_at = |path: &PathBuf| {
            let name = path.file_name()?.to_str()?.strip_suffix(".json")?;
            let (at, nth) = name.strip_prefix(SET_ASIDE)?.split_once('-')?;
            let (at, nth): (i64, u64) = (at.parse().ok()?, nth.parse().ok()?);
            (now - at <= KEPT_SECS).then_some((at, nth))
        };
        let latest = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter_map(|path| Some((set_aside_at(&path)?, path)))
            .max();
        let (_, set_aside) = latest?;
        Some(format!(
            "the record of earlier launches could not be read as one and was set aside as {} \
             less than a day ago. A `request_id` used before that may be forgotten: if this is \
             the retry of an earlier launch, that launch may be there as well, so look for it \
             with herdr_threads.",
            set_aside.display()
        ))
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
        fs::create_dir_all(&self.dir)
            .map_err(naming("make", &self.dir))
            .and_then(|()| fs::read_dir(&self.dir).map_err(naming("list", &self.dir)))
            .map_err(unkept)?;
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
                    let forgotten = found.and_then(|entry| entry.forgotten.clone());
                    let told = found
                        .and_then(reused)
                        .unwrap_or_else(|| interrupted(branch));
                    return Ok(Some(Claim::Answered(told_of(forgotten, Err(told)))));
                }
                let forgotten = self.forgotten();
                let entry = Entry {
                    arguments: arguments.clone(),
                    at: now,
                    branch: None,
                    result: None,
                    forgotten: forgotten.clone(),
                };
                entries.insert(key.clone(), entry);
                Ok(Some(Claim::First(Launching {
                    ledger: self,
                    key: key.clone(),
                    arguments: arguments.clone(),
                    forgotten,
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
        fs::create_dir_all(&self.dir).map_err(naming("make", &self.dir))?;
        let lock = Held(self.open("launches.lock")?);
        let locked = lock.0.lock();
        locked.map_err(naming("lock", &self.dir.join("launches.lock")))?;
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
            Err(error) => return Err(naming("read", &kept)(error)),
        };
        let before = serde_json::to_vec(&entries)?;
        let changed = change(&mut entries);
        let after = serde_json::to_vec(&entries)?;
        if after != before {
            let new = self.dir.join("launches.json.new");
            let written = self.open("launches.json.new")?.write_all(&after);
            written.map_err(naming("write", &new))?;
            fs::rename(&new, &kept).map_err(naming("replace", &kept))?;
        }
        Ok(changed)
    }

    fn set_aside(&self, kept: &Path) -> io::Result<()> {
        let now = (self.now)();
        let mut nth = 0;
        let unused = loop {
            let aside = self.dir.join(format!("{SET_ASIDE}{now}-{nth}.json"));
            if aside.symlink_metadata().is_err() {
                break aside;
            }
            nth += 1;
        };
        fs::rename(kept, unused).map_err(naming("set aside", kept))
    }

    fn open(&self, name: &str) -> io::Result<File> {
        let path = self.dir.join(name);
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(naming("write", &path))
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
    /// What was set aside since this launch began comes first: it is the later of the two.
    fn forgotten(&self) -> Option<String> {
        self.ledger.forgotten().or_else(|| self.forgotten.clone())
    }

    fn entry_restored_if_set_aside<'e>(&self, entries: &'e mut Entries) -> &'e mut Entry {
        entries.entry(self.key.clone()).or_insert_with(|| Entry {
            arguments: self.arguments.clone(),
            at: (self.ledger.now)(),
            branch: None,
            result: None,
            forgotten: self.forgotten(),
        })
    }

    pub fn asking_for_worktree(&self, branch: &str) -> Result<(), Failure> {
        let noted = self.ledger.change(|entries| {
            self.entry_restored_if_set_aside(entries).branch = Some(branch.to_owned());
        });
        noted.map_err(|error| unkept(&self.ledger.dir, &error))
    }

    /// The answer to give, which is the one a retry gets when `remembered`.
    pub fn done(self, result: Result<Value, Failure>, remembered: bool) -> Result<Value, Failure> {
        let ledger = self.ledger;
        let told = ledger.change(|entries| {
            let told = told_of(self.forgotten(), result.clone());
            if remembered {
                let entry = self.entry_restored_if_set_aside(entries);
                entry.at = (ledger.now)();
                entry.result = Some(Kept::of(&told));
            } else {
                entries.remove(&self.key);
            }
            let _ = fs::remove_file(ledger.running(&self.key));
            told
        });
        told.unwrap_or_else(|_| told_of(self.forgotten(), result))
    }
}

/// A `request_id` lasts a day, so for a day after the record was set aside a launch that looks
/// like the first under its `request_id` may be the retry of one that was forgotten.
fn told_of(forgotten: Option<String>, answer: Result<Value, Failure>) -> Result<Value, Failure> {
    let Some(forgotten) = forgotten else {
        return answer;
    };
    match answer {
        Ok(Value::Object(mut launched)) => {
            launched.insert(FORGOTTEN.into(), forgotten.into());
            Ok(launched.into())
        }
        Ok(other) => Ok(other),
        Err(failure) => Err(failure.with(FORGOTTEN, forgotten)),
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
