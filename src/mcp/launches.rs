use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::{self, DeserializeOwned, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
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

/// What this version does not know, kept as the text it was read as, which no reading of it
/// here can change or refuse.
type Unknown = BTreeMap<String, Box<RawValue>>;

#[derive(Serialize)]
struct Entry {
    arguments: String,
    at: i64,
    branch: Option<String>,
    result: Option<Kept>,
    #[serde(skip_serializing_if = "Option::is_none")]
    forgotten: Option<String>,
    #[serde(flatten)]
    unknown: Unknown,
}

#[derive(Serialize, Deserialize)]
enum Kept {
    Launched(Value),
    Failed(KeptFailure),
}

#[derive(Serialize)]
struct KeptFailure {
    code: String,
    message: String,
    detail: Map<String, Value>,
    #[serde(flatten)]
    unknown: Unknown,
}

/// A newer server may share the directory, so what it wrote is written back as it was read.
#[derive(Default, Serialize)]
struct Record {
    #[serde(flatten)]
    unknown: Unknown,
    #[serde(flatten)]
    entries: BTreeMap<String, Entry>,
}

/// A field that is absent reads as `null` does.
fn known<T: DeserializeOwned, E: de::Error>(fields: &mut Unknown, name: &str) -> Result<T, E> {
    let written = fields.remove(name);
    let read = serde_json::from_str(written.as_deref().map_or("null", RawValue::get));
    read.map_err(|error| E::custom(format!("{name}: {error}")))
}

/// Reads the fields of one thing, refusing one of those named that is written twice.
struct Fields(&'static [&'static str]);

impl<'de> Visitor<'de> for Fields {
    type Value = Unknown;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("fields, those known written once")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unknown, A::Error> {
        let mut fields = Unknown::new();
        while let Some(name) = map.next_key::<String>()? {
            if self.0.contains(&name.as_str()) && fields.contains_key(&name) {
                return Err(de::Error::custom(format!("{name} is written twice")));
            }
            fields.insert(name, map.next_value()?);
        }
        Ok(fields)
    }
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let known_fields = &["arguments", "at", "branch", "result", "forgotten"];
        let mut fields = deserializer.deserialize_map(Fields(known_fields))?;
        Ok(Self {
            arguments: known(&mut fields, "arguments")?,
            at: known(&mut fields, "at")?,
            branch: known(&mut fields, "branch")?,
            result: known(&mut fields, "result")?,
            forgotten: known(&mut fields, "forgotten")?,
            unknown: fields,
        })
    }
}

impl<'de> Deserialize<'de> for KeptFailure {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let known_fields = &["code", "message", "detail"];
        let mut fields = deserializer.deserialize_map(Fields(known_fields))?;
        Ok(Self {
            code: known(&mut fields, "code")?,
            message: known(&mut fields, "message")?,
            detail: known(&mut fields, "detail")?,
            unknown: fields,
        })
    }
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Read;

        impl<'de> Visitor<'de> for Read {
            type Value = Record;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("the record of launches")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Record, A::Error> {
                let mut record = Record::default();
                while let Some(key) = map.next_key::<String>()? {
                    if serde_json::from_str::<[String; 3]>(&key).is_ok() {
                        record.entries.insert(key, map.next_value()?);
                    } else {
                        record.unknown.insert(key, map.next_value()?);
                    }
                }
                Ok(record)
            }
        }

        deserializer.deserialize_map(Read)
    }
}

pub enum Claim<'a> {
    First(Launching<'a>),
    Answered(Result<Value, Failure>),
}

pub struct Launching<'a> {
    ledger: &'a Ledger,
    key: String,
    arguments: String,
    set_aside: RefCell<Vec<PathBuf>>,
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

    fn set_aside_lately(&self) -> io::Result<Option<PathBuf>> {
        let now = (self.now)();
        let set_aside_at = |path: &Path| {
            let name = path.file_name()?.to_str()?.strip_suffix(".json")?;
            let (at, nth) = name.strip_prefix(SET_ASIDE)?.split_once('-')?;
            let (at, nth): (i64, u64) = (at.parse().ok()?, nth.parse().ok()?);
            (now - at <= KEPT_SECS).then_some((at, nth))
        };
        let mut latest = None;
        for entry in fs::read_dir(&self.dir).map_err(naming("list", &self.dir))? {
            let path = entry.map_err(naming("list", &self.dir))?.path();
            if let Some(at) = set_aside_at(&path) {
                latest = latest.max(Some((at, path)));
            }
        }
        Ok(latest.map(|(_, path)| path))
    }

    /// Whichever way this ends, the caller hears of a record this call set aside.
    pub fn claim(
        &self,
        key: [&str; 3],
        arguments: &Value,
        within: Duration,
        unheard: &AtomicBool,
    ) -> Result<Claim<'_>, Failure> {
        let mut set_aside = Vec::new();
        let claimed = self.claim_noting(key, arguments, within, unheard, &mut set_aside);
        let Some(forgotten) = says_set_aside(&set_aside) else {
            return claimed;
        };
        match claimed {
            Ok(Claim::Answered(answer)) => {
                let named = |told: &str| {
                    let mut set_aside = set_aside.iter();
                    set_aside.all(|set_aside| told.contains(&*set_aside.to_string_lossy()))
                };
                let forgotten = match told(&answer) {
                    Some(told) if named(told) => return Ok(Claim::Answered(answer)),
                    Some(told) => format!("{forgotten} {told}"),
                    None => forgotten,
                };
                Ok(Claim::Answered(told_of(Some(forgotten), answer)))
            }
            Ok(first) => Ok(first),
            Err(failure) => Err(failure.with(FORGOTTEN, forgotten)),
        }
    }

    fn claim_noting(
        &self,
        [herdr, asker, request_id]: [&str; 3],
        arguments: &Value,
        within: Duration,
        unheard: &AtomicBool,
        set_aside: &mut Vec<PathBuf>,
    ) -> Result<Claim<'_>, Failure> {
        let unkept = |error: io::Error| unkept(&self.dir, &error);
        let deadline = Instant::now() + within;
        let key = Value::from(vec![herdr, asker, request_id]).to_string();
        let arguments = digest(arguments);
        loop {
            let claimed = self.change(|record, just_set_aside| {
                if let Some(just_set_aside) = just_set_aside {
                    set_aside.push(just_set_aside.to_owned());
                }
                let now = (self.now)();
                self.expire(&mut record.entries, now);
                let reused = |entry: &Entry| (entry.arguments != arguments).then(reused);
                let found = record.entries.get(&key);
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
                let known = if set_aside.is_empty() {
                    let lately = self.set_aside_lately().inspect_err(|_| {
                        let _ = fs::remove_file(self.running(&key));
                    })?;
                    lately.into_iter().collect()
                } else {
                    set_aside.clone()
                };
                let unknown = record.entries.remove(&key).map(|begun| begun.unknown);
                let entry = Entry {
                    arguments: arguments.clone(),
                    at: now,
                    branch: None,
                    result: None,
                    forgotten: says_set_aside(&known),
                    unknown: unknown.unwrap_or_default(),
                };
                record.entries.insert(key.clone(), entry);
                Ok(Some(Claim::First(Launching {
                    ledger: self,
                    key: key.clone(),
                    arguments: arguments.clone(),
                    set_aside: RefCell::new(known),
                    _running: running,
                })))
            });
            if let Some(claim) = claimed.map_err(unkept)? {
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

    fn expire(&self, entries: &mut BTreeMap<String, Entry>, now: i64) {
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

    /// `change` is handed the path the record was set aside as when this is what did it, and
    /// nothing is written when it fails.
    fn change<T>(
        &self,
        change: impl FnOnce(&mut Record, Option<&Path>) -> io::Result<T>,
    ) -> io::Result<T> {
        fs::create_dir_all(&self.dir).map_err(naming("make", &self.dir))?;
        let lock = Held(self.open("launches.lock")?);
        let locked = lock.0.lock();
        locked.map_err(naming("lock", &self.dir.join("launches.lock")))?;
        let kept = self.dir.join("launches.json");
        let (mut record, set_aside) = match fs::read(&kept) {
            Ok(read) => match serde_json::from_slice(&read) {
                Ok(record) => (record, None),
                Err(_) => (Record::default(), Some(self.set_aside(&kept)?)),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Record::default(), None),
            Err(error) => return Err(naming("read", &kept)(error)),
        };
        let before = serde_json::to_vec(&record)?;
        let changed = change(&mut record, set_aside.as_deref())?;
        let after = serde_json::to_vec(&record)?;
        if after != before {
            let new = self.dir.join("launches.json.new");
            let written = self.open("launches.json.new")?.write_all(&after);
            written.map_err(naming("write", &new))?;
            fs::rename(&new, &kept).map_err(naming("replace", &kept))?;
        }
        Ok(changed)
    }

    fn set_aside(&self, kept: &Path) -> io::Result<PathBuf> {
        let now = (self.now)();
        let mut nth = 0;
        let unused = loop {
            let aside = self.dir.join(format!("{SET_ASIDE}{now}-{nth}.json"));
            match aside.symlink_metadata() {
                Ok(_) => nth += 1,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break aside,
                Err(error) => return Err(naming("look for", &aside)(error)),
            }
        };
        fs::rename(kept, &unused).map_err(naming("set aside", kept))?;
        Ok(unused)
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
    /// A record set aside since this launch began took this launch's entry with it, whether
    /// this change did it or another server's.
    fn learn_of_set_aside(&self, record: &Record, just_set_aside: Option<&Path>) -> io::Result<()> {
        let later = match just_set_aside {
            Some(just_set_aside) => Some(just_set_aside.to_owned()),
            None if record.entries.contains_key(&self.key) => None,
            None => self.ledger.set_aside_lately()?,
        };
        let mut known = self.set_aside.borrow_mut();
        if let Some(later) = later.filter(|later| !known.contains(later)) {
            known.push(later);
        }
        Ok(())
    }

    fn forgotten(&self) -> Option<String> {
        says_set_aside(&self.set_aside.borrow())
    }

    fn entry_restored_if_set_aside<'e>(&self, record: &'e mut Record) -> &'e mut Entry {
        record
            .entries
            .entry(self.key.clone())
            .or_insert_with(|| Entry {
                arguments: self.arguments.clone(),
                at: (self.ledger.now)(),
                branch: None,
                result: None,
                forgotten: self.forgotten(),
                unknown: Unknown::new(),
            })
    }

    pub fn asking_for_worktree(&self, branch: &str) -> Result<(), Failure> {
        let noted = self.ledger.change(|record, just_set_aside| {
            self.learn_of_set_aside(record, just_set_aside)?;
            self.entry_restored_if_set_aside(record).branch = Some(branch.to_owned());
            Ok(())
        });
        noted.map_err(|error| unkept(&self.ledger.dir, &error))
    }

    /// The answer to give, which is the one a retry gets when `remembered`.
    pub fn done(self, result: Result<Value, Failure>, remembered: bool) -> Result<Value, Failure> {
        let ledger = self.ledger;
        let told = ledger.change(|record, just_set_aside| {
            // The launch is over and is answered either way, with what is known by now.
            let _ = self.learn_of_set_aside(record, just_set_aside);
            let told = told_of(self.forgotten(), result.clone());
            if remembered {
                let entry = self.entry_restored_if_set_aside(record);
                entry.at = (ledger.now)();
                entry.result = Some(Kept::of(&told));
            } else {
                record.entries.remove(&self.key);
            }
            let _ = fs::remove_file(ledger.running(&self.key));
            Ok(told)
        });
        told.unwrap_or_else(|_| told_of(self.forgotten(), result))
    }
}

fn told(answer: &Result<Value, Failure>) -> Option<&str> {
    match answer {
        Ok(launched) => launched.get(FORGOTTEN)?.as_str(),
        Err(failure) => failure.detail.get(FORGOTTEN)?.as_str(),
    }
}

fn says_set_aside(set_aside: &[PathBuf]) -> Option<String> {
    let named: Vec<String> = set_aside
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    (!named.is_empty()).then(|| {
        format!(
            "the record of earlier launches could not be read as one and was set aside as {} \
             less than a day ago. A `request_id` used before that may be forgotten: if this is \
             the retry of an earlier launch, that launch may be there as well, so look for it \
             with herdr_threads.",
            named.join(" and ")
        )
    })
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
            Err(failure) => Self::Failed(KeptFailure {
                code: failure.code,
                message: failure.message,
                detail: failure.detail,
                unknown: Unknown::new(),
            }),
        }
    }

    fn answer(&self) -> Result<Value, Failure> {
        match self {
            Self::Launched(launched) => Ok(launched.clone()),
            Self::Failed(failed) => Err(Failure {
                code: failed.code.clone(),
                message: failed.message.clone(),
                detail: failed.detail.clone(),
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
