use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::app::output;
use super::ops::Failure;

const PATIENCE: Duration = Duration::from_secs(120);

pub(super) struct Linked {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
    repository: PathBuf,
    /// Where the repository keeps this worktree's own records.
    own: PathBuf,
    /// The device and inode of the folder and of `own`: the same paths can be made again.
    made: [(u64, u64); 2],
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let said = git_bytes(dir, args)?;
    Ok(String::from_utf8_lossy(&said).trim_end().to_owned())
}

fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut git = Command::new("git");
    // Git's refusals are told apart by their wording.
    git.arg("-C").arg(dir).args(args).env("LC_ALL", "C");
    let ran = output(git, PATIENCE).map_err(|error| error.to_string())?;
    if ran.status.success() {
        return Ok(ran.stdout);
    }
    let said = String::from_utf8_lossy(&ran.stderr);
    Err(match said.trim() {
        "" => ran.status.to_string(),
        said => said.to_owned(),
    })
}

fn not_linked(path: &Path, why: &str) -> Failure {
    let path = path.display();
    Failure::new(
        "not_linked_worktree",
        format!(
            "{path} {why}. Only a linked worktree is removed, by its top folder: herdr_projects \
             marks those `linked_worktree`."
        ),
    )
}

/// Git lists only a repository's own worktrees, and removing a folder takes whatever checkout an
/// ignored path in it holds, another repository's included.
fn checkouts_inside(top: &Path) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    let mut folders = vec![top.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                if folder != top {
                    found.push(folder.to_string_lossy().into_owned());
                }
            } else if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            }
        }
    }
    found.sort();
    Ok(found)
}

impl Linked {
    pub fn at(path: &Path) -> Result<Self, Failure> {
        let unchecked = |why: String| {
            let said = format!("could not check {}: {why}", path.display());
            Failure::new("cannot_check", said)
        };
        let asked = [
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--git-dir",
        ];
        let folders = path
            .is_absolute()
            .then(|| git(path, &asked).ok())
            .flatten()
            .ok_or_else(|| not_linked(path, "is not a Git checkout"))?;
        let mut folders = folders.lines().map(fs::canonicalize);
        let mut folder = || folders.next().and_then(Result::ok);
        let (Some(top), Some(repository), Some(own)) = (folder(), folder(), folder()) else {
            return Err(unchecked("Git named folders that are not there".into()));
        };
        if fs::canonicalize(path).ok().as_ref() != Some(&top) {
            let why = format!("is inside the checkout at {}", top.display());
            return Err(not_linked(path, &why));
        }
        if own == repository {
            return Err(not_linked(path, "is a repository's own checkout"));
        }
        let inside = checkouts_inside(&top).map_err(|error| unchecked(error.to_string()))?;
        if !inside.is_empty() {
            let said = format!(
                "{} holds other Git checkouts, which would go with it, uncommitted work included: \
                 remove those first. `force` does not override this.",
                top.display()
            );
            return Err(Failure::new("holds_worktrees", said).with("worktrees", inside));
        }
        let branch = git(&top, &["symbolic-ref", "--quiet", "HEAD"]).ok();
        let branch = branch.and_then(|full| Some(full.strip_prefix("refs/heads/")?.to_owned()));
        let head = git(&top, &["rev-parse", "HEAD"]).map_err(unchecked)?;
        let made = |folder: &Path| {
            let made = fs::metadata(folder).map_err(|error| unchecked(error.to_string()))?;
            Ok::<_, Failure>((made.dev(), made.ino()))
        };
        let made = [made(&top)?, made(&own)?];
        Ok(Self {
            path: top,
            branch,
            head,
            repository,
            own,
            made,
        })
    }

    /// Whether `later`, read at the same path, is this checkout still and not one put in its
    /// place.
    pub fn is(&self, later: &Self) -> bool {
        let this = (&self.path, &self.repository, &self.own, self.made);
        this == (&later.path, &later.repository, &later.own, later.made)
    }

    /// What Git refuses to remove whatever the files there are, found before anything is closed.
    pub fn unremovable(&self) -> Option<Failure> {
        let why = if self.own.join("locked").exists() {
            "it is locked (`git worktree lock`): `git worktree unlock` it first"
        } else if fs::read_dir(self.own.join("modules")).is_ok_and(|mut held| held.next().is_some())
        {
            "it holds submodules, and Git removes no worktree that does"
        } else {
            return None;
        };
        let said = format!("Git will not remove {}: {why}.", self.path.display());
        Some(Failure::new("worktree_remove_failed", said))
    }

    pub fn holds(&self, folder: &str) -> bool {
        let folder = Path::new(folder);
        let resolved = fs::canonicalize(folder);
        resolved
            .as_deref()
            .unwrap_or(folder)
            .starts_with(&self.path)
    }

    pub fn at_risk(&self) -> Result<Vec<Failure>, Failure> {
        let unchecked = |why: String| {
            let said = format!("could not check {}: {why}", self.path.display());
            Failure::new("cannot_check", said)
        };
        let mut reasons = Vec::new();
        let status = ["status", "--porcelain", "--untracked-files=normal"];
        let changed = git(&self.path, &status).map_err(unchecked)?;
        let changed = changed.lines().count();
        if changed > 0 {
            reasons.push(Failure::new(
                "worktree_dirty",
                format!(
                    "{changed} modified or untracked file(s) there are in no commit, and `force` \
                     deletes them: have its agent commit them to keep them"
                ),
            ));
        }
        // `git status` and `git worktree remove` both pass over a changed file carrying either
        // flag: `ls-files -v` tags assume-unchanged in lower case and skip-worktree `S`.
        let tracked = git_bytes(&self.path, &["ls-files", "-v", "-z"]).map_err(unchecked)?;
        let unwatched = tracked.split(|byte| *byte == 0).filter(|entry| {
            let (tag, file) = entry.split_at(entry.len().min(2));
            let flagged = tag
                .first()
                .is_some_and(|tag| *tag == b'S' || tag.is_ascii_lowercase());
            flagged
                && self
                    .path
                    .join(OsStr::from_bytes(file))
                    .symlink_metadata()
                    .is_ok()
        });
        let unwatched = unwatched.count();
        if unwatched > 0 {
            reasons.push(Failure::new(
                "worktree_dirty",
                format!(
                    "{unwatched} file(s) there are marked assume-unchanged or skip-worktree, so \
                     Git cannot say whether they changed, and `force` deletes them as they are"
                ),
            ));
        }
        let ahead = self.commits_no_other_branch_holds().map_err(unchecked)?;
        if ahead != "0" {
            let said = match &self.branch {
                Some(branch) => format!(
                    "`{branch}` has {ahead} commit(s) no other branch holds. `force` loses none of \
                     them: the branch is kept, with those commits"
                ),
                None => format!(
                    "{ahead} commit(s) at {} are on no branch: once `force` removes the \
                     worktree, Git can discard those only its HEAD reaches. A branch put there \
                     first keeps them",
                    self.head
                ),
            };
            reasons.push(Failure::new("unmerged_commits", said));
        }
        Ok(reasons)
    }

    fn commits_no_other_branch_holds(&self) -> Result<String, String> {
        let mut same_branch = Vec::new();
        if let Some(short) = &self.branch {
            let branch = format!("refs/heads/{short}");
            for remote in git(&self.path, &["remote"])?.lines() {
                same_branch.push(format!("refs/remotes/{remote}/{short}"));
            }
            let settings = git(&self.path, &["config", "--list", "--null"])?;
            for setting in settings.split('\0') {
                let (key, spec) = setting.split_once('\n').unwrap_or((setting, ""));
                let fetch = key
                    .strip_prefix("remote.")
                    .and_then(|key| key.strip_suffix(".fetch"));
                if fetch.is_none() {
                    continue;
                }
                let Some((from, to)) = spec.trim_start_matches('+').split_once(':') else {
                    continue;
                };
                match from.split_once('*') {
                    None if from == branch || from == short => same_branch.push(to.to_owned()),
                    None => {}
                    Some((before, after)) => {
                        let middle = branch.strip_prefix(before);
                        if let Some(middle) = middle.and_then(|rest| rest.strip_suffix(after)) {
                            same_branch.push(to.replacen('*', middle, 1));
                        }
                    }
                }
            }
            let ends = ["for-each-ref", "--format=%(push) %(upstream)", &branch];
            let ends = git(&self.path, &ends)?;
            let (push, pull) = ends.split_once(' ').unwrap_or((&ends, ""));
            if !push.is_empty() && push != pull {
                same_branch.push(push.to_owned());
            }
            same_branch.push(branch);
        }
        let listed = [
            "for-each-ref",
            "--format=%(refname) %(symref)",
            "refs/heads",
            "refs/remotes",
        ];
        let listed = git(&self.path, &listed)?;
        let others = listed.lines().filter_map(|line| {
            let (name, symbolic) = line.split_once(' ').unwrap_or((line, ""));
            (symbolic.is_empty() && !same_branch.iter().any(|own| own == name)).then_some(name)
        });
        let mut counted = vec!["rev-list", "--count", "HEAD", "--not"];
        counted.extend(others);
        git(&self.path, &counted)
    }

    pub fn remove(&self, force: bool) -> Result<(), Failure> {
        let path = self.path.to_string_lossy();
        let mut asked = vec!["worktree", "remove"];
        if force {
            asked.push("--force");
        }
        asked.extend(["--", path.as_ref()]);
        let removed = git(&self.repository, &asked).map(drop);
        removed.map_err(|why| {
            let code = if why.contains("modified or untracked files") {
                "worktree_dirty"
            } else {
                "worktree_remove_failed"
            };
            Failure::new(code, format!("Git did not remove {path}: {why}"))
        })
    }

    pub fn kept(&self) -> String {
        match &self.branch {
            Some(branch) => format!("The branch `{branch}` is kept, with every commit on it."),
            None => format!("It was on no branch: its last commit was {}.", self.head),
        }
    }
}

pub(super) fn refusal(mut reasons: Vec<Failure>) -> Option<Failure> {
    let codes: Vec<String> = reasons.iter().map(|reason| reason.code.clone()).collect();
    let said: Vec<String> = reasons
        .iter()
        .map(|reason| reason.message.clone())
        .collect();
    let mut first = (!reasons.is_empty()).then(|| reasons.swap_remove(0))?;
    first.message = format!(
        "Nothing was removed. {}. `force: true` removes it all the same. Besides what is named \
         above, that deletes the files Git ignores there and ends any other agent in the \
         workspace it closes: put that to the user, and force once they agree.",
        said.join(". ")
    );
    Some(first.with("reasons", codes))
}
