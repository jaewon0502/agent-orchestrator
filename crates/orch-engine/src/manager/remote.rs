//! The remote of the person's repository on GitHub (DESIGN.md §25.6 'Draft PR'): what it is and
//! whether a draft pull request can be opened there ([`Remote::look`]), and the push and the pull
//! request themselves ([`Remote::publish`]).
//!
//! Unlike every other git of the manager these run with the person's own environment and
//! settings, since the credentials are theirs. The folder's settings still name no program for
//! them and lead them nowhere else: its hooks are off, only `https` and `ssh` are transports, and
//! a folder that sets a credential helper, an ssh command, a proxy or how TLS is checked is
//! refused ([`folder::steers_push`]). Nothing goes through a shell, nothing asks at a terminal,
//! and each command has a time limit.

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use orch_store::work::RepoRow;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::landing::{is_ancestor, is_work_tree, resolve_ref_commit, validate_owned_dir};
use crate::phase0::folder::{self, FolderGuard};
use crate::stacks::Tools;

/// The limit of a question to git or gh, and of the push.
const ASK: Duration = Duration::from_secs(30);
const PUSH: Duration = Duration::from_secs(600);
/// The most an answer is read.
const MAX_ANSWER: u64 = 1 << 20;
/// What gh exits with when it has no login.
const GH_NO_LOGIN: i32 = 4;

/// Why no draft pull request can be opened, or was not. The screens have words for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Why {
    /// No remote on GitHub that is read and written at one place.
    NoRemote,
    /// The folder's settings name a program that a push would run, or lead it elsewhere.
    FolderConfig,
    NoGh,
    NoLogin,
    /// GitHub did not say what the repository is.
    NoAccess,
    /// The login cannot write to it, or it is archived.
    NoPush,
    /// Something that a look finds stood in the way of a push, and the last look finds nothing.
    NotReady,
    /// The remote is not the one the person said yes to, or everyone can read it now.
    Changed,
    /// The branch the pull request goes to is not there.
    NoBase,
    /// The branch is there with other commits.
    BranchTaken,
    PushFailed,
    /// The branch is pushed, the pull request is not open.
    PrFailed,
    /// One model wrote and judged the goal.
    OneJudge,
}

impl Why {
    fn word(self) -> String {
        let word = serde_json::to_value(self).ok();
        let word = word.as_ref().and_then(Value::as_str);
        word.unwrap_or_default().to_owned()
    }

    /// What the screens know it by.
    pub(super) fn code(self) -> String {
        format!("draft_pr:{}", self.word())
    }

    /// The same, for one that holds now and had a try fail before.
    pub(super) fn code_after_a_try(self) -> String {
        format!("draft_pr:failed:{}", self.word())
    }

    /// Whether a look at the remote finds it, so that the last look knows better than the last
    /// push whether it still holds. Nothing was pushed then: a push looks first.
    pub(super) fn seen_by_looking(self) -> bool {
        matches!(
            self,
            Self::NoRemote
                | Self::FolderConfig
                | Self::NoGh
                | Self::NoLogin
                | Self::NoAccess
                | Self::NoPush
        )
    }

    /// Whether the person can change it at any moment, so that it is worth asking again soon.
    pub(super) fn may_pass(self) -> bool {
        matches!(self, Self::NoGh | Self::NoLogin | Self::NoAccess)
    }
}

/// The remote as it was last seen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Found {
    /// The name git has for it.
    pub remote: Option<String>,
    /// `owner/name` on GitHub.
    pub slug: Option<String>,
    /// Whether everyone can read it. `None`: GitHub did not say.
    pub public: Option<bool>,
    /// Its default branch, which orch never pushes to.
    pub default_branch: Option<String>,
    /// Why no draft pull request can be opened there.
    pub why_not: Option<Why>,
}

impl Found {
    fn not(why: Why) -> Self {
        Self {
            remote: None,
            slug: None,
            public: None,
            default_branch: None,
            why_not: Some(why),
        }
    }
}

/// What the person said yes to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Order {
    pub remote: String,
    pub slug: String,
    /// Whether everyone can read it, also when nobody could tell.
    pub public: bool,
    pub branch: String,
    /// The branch the pull request goes to.
    pub base: String,
    pub sha: String,
    pub commits: u64,
}

impl Order {
    /// Where the push goes, in the names the person knows.
    pub(crate) fn place(&self) -> String {
        format!("{} (github.com/{}) {}", self.remote, self.slug, self.branch)
    }
}

/// How [`Remote::publish`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Published {
    /// The address of the draft pull request, made now or open before.
    Open(String),
    /// Whether the commits are on the remote although it failed, and the last that git or gh
    /// said about it.
    Failed {
        why: Why,
        pushed: bool,
        said: String,
    },
    /// The manager ends. The next one goes on.
    Stopped,
}

/// The person's git and gh, for one repository of theirs.
pub(super) struct Remote<'a> {
    pub tools: &'a Tools,
    pub repo: &'a RepoRow,
    pub guard: &'a FolderGuard,
    pub cancel: &'a AtomicBool,
    /// What the last command that failed said.
    pub said: RefCell<String>,
}

struct Ran {
    /// `None` when it did not end by itself in time.
    code: Option<i32>,
    out: String,
    err: String,
}

impl Ran {
    fn ok(self) -> Option<String> {
        (self.code == Some(0)).then_some(self.out)
    }
}

impl Remote<'_> {
    /// Look at the remote without changing anything.
    pub(super) fn look(&self) -> Found {
        let Some((remote, slug)) = self.on_github() else {
            return Found::not(Why::NoRemote);
        };
        let mut found = Found {
            remote: Some(remote),
            slug: Some(slug.clone()),
            ..Found::not(Why::FolderConfig)
        };
        if folder::steers_push(Path::new(&self.repo.source_path)) != Some(false) {
            return found;
        }
        let place = format!("github.com/{slug}");
        let fields = "nameWithOwner,visibility,viewerPermission,isArchived,defaultBranchRef";
        let told = match self.gh(&["repo", "view", &place, "--json", fields], "") {
            Ok(told) => told,
            Err(why) => {
                found.why_not = Some(why);
                return found;
            }
        };
        let told: Value = serde_json::from_str(&told).unwrap_or_default();
        let word = |name: &str| told[name].as_str().unwrap_or_default();
        // A repository that was renamed answers to its old name too.
        if is_slug(word("nameWithOwner")) {
            found.slug = Some(word("nameWithOwner").to_owned());
        }
        found.public = match word("visibility") {
            "PUBLIC" => Some(true),
            "PRIVATE" | "INTERNAL" => Some(false),
            _ => None,
        };
        found.default_branch = told["defaultBranchRef"]["name"].as_str().map(str::to_owned);
        let writes = matches!(word("viewerPermission"), "ADMIN" | "MAINTAIN" | "WRITE");
        found.why_not = (!writes || told["isArchived"] != false).then_some(Why::NoPush);
        found
    }

    /// Push the commit of `order` to its branch and open a draft pull request for it. Each step
    /// looks first at what is there, so one that was done before is not done again.
    pub(super) fn publish(&self, order: &Order, title: &str, body: &str) -> Published {
        let mut pushed = false;
        let done = self.try_publish(order, title, body, &mut pushed);
        match done {
            Ok(url) => Published::Open(url),
            Err(_) if self.cancel.load(Ordering::Relaxed) => Published::Stopped,
            Err(why) => Published::Failed {
                why,
                pushed,
                said: self.said.take(),
            },
        }
    }

    fn try_publish(
        &self,
        order: &Order,
        title: &str,
        body: &str,
        pushed: &mut bool,
    ) -> Result<String, Why> {
        let found = self.look();
        if let Some(why) = found.why_not {
            return Err(why);
        }
        let same = found.remote.as_ref() == Some(&order.remote)
            && found.slug.as_ref() == Some(&order.slug);
        if !same || (found.public != Some(false) && !order.public) {
            return Err(Why::Changed);
        }
        let full_ref = format!("refs/heads/{}", order.branch);
        if order.branch == order.base || found.default_branch.as_ref() == Some(&order.branch) {
            return Err(Why::BranchTaken);
        }
        let there = self.heads(order).ok_or(Why::PushFailed)?;
        if !there.iter().any(|(name, _)| *name == order.base) {
            return Err(Why::NoBase);
        }
        let tip = |heads: &[(String, String)]| {
            let of = heads.iter().find(|(name, _)| *name == order.branch);
            of.map(|(_, sha)| sha.clone())
        };
        let source = Path::new(&self.repo.source_path);
        match tip(&there) {
            Some(sha) if sha == order.sha => *pushed = true,
            // Not even known here, so somebody else made it.
            Some(sha)
                if resolve_ref_commit(source, &sha).is_none()
                    || !is_ancestor(source, &sha, &order.sha) =>
            {
                return Err(Why::BranchTaken);
            }
            _ => {
                let refspec = format!("{}:{full_ref}", order.sha);
                let args = [
                    "push",
                    "--porcelain",
                    "--no-verify",
                    "--no-follow-tags",
                    "--no-signed",
                    "--recurse-submodules=no",
                    "--",
                    &order.remote,
                    &refspec,
                ];
                *pushed = self.git(&args, PUSH).and_then(Ran::ok).is_some()
                    // A connection lost at the end can hide that it went through.
                    || self.heads(order).is_some_and(|now| tip(&now).as_ref() == Some(&order.sha));
                if !*pushed {
                    return Err(Why::PushFailed);
                }
            }
        }
        if let Some(url) = self.open_pull_request(order)? {
            return Ok(url);
        }
        let place = format!("github.com/{}", order.slug);
        let mut args = vec!["pr", "create", "--draft", "--repo", &place];
        args.extend(["--head", &order.branch, "--base", &order.base]);
        args.extend(["--title", title, "--body-file", "-"]);
        let made = self.gh(&args, body);
        let url = made.ok().and_then(|out| {
            let line = out.lines().map(str::trim).rfind(|line| !line.is_empty());
            line.filter(|url| is_pull_request(url)).map(str::to_owned)
        });
        match url {
            Some(url) => Ok(url),
            // The answer can be lost after GitHub made it.
            None => self.open_pull_request(order)?.ok_or(Why::PrFailed),
        }
    }

    /// The open pull request of the branch, if there is one.
    fn open_pull_request(&self, order: &Order) -> Result<Option<String>, Why> {
        let place = format!("github.com/{}", order.slug);
        let mut args = vec!["pr", "list", "--repo", &place, "--state", "open"];
        args.extend(["--head", &order.branch, "--json", "url,isCrossRepository"]);
        let told = self.gh(&args, "").map_err(|_| Why::PrFailed)?;
        let all: Vec<Value> = serde_json::from_str(&told).map_err(|_| Why::PrFailed)?;
        // A fork can have a branch of the same name.
        let own = all.iter().filter(|pr| pr["isCrossRepository"] == false);
        let url = own.filter_map(|pr| pr["url"].as_str()).next();
        Ok(url.filter(|url| is_pull_request(url)).map(str::to_owned))
    }

    /// The branch and the base of `order` on the remote, each with its commit.
    fn heads(&self, order: &Order) -> Option<Vec<(String, String)>> {
        let [branch, base] = [&order.branch, &order.base].map(|b| format!("refs/heads/{b}"));
        let args = ["ls-remote", "--", &order.remote, &branch, &base];
        let told = self.git(&args, ASK)?.ok()?;
        let heads = told.lines().filter_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            Some((name.strip_prefix("refs/heads/")?.to_owned(), sha.to_owned()))
        });
        Some(heads.collect())
    }

    /// The remote's name and its `owner/name`: the one the default branch follows, else
    /// `origin`, else the only one.
    fn on_github(&self) -> Option<(String, String)> {
        let source = validate_owned_dir(Path::new(&self.repo.source_path)).ok()?;
        if !folder::repository_still_allowed(&source, self.guard) || !is_work_tree(&source) {
            return None;
        }
        let told = self.git(&["remote"], ASK)?.ok()?;
        let all: Vec<&str> = told.lines().collect();
        let followed = format!("branch.{}.remote", self.repo.default_branch);
        let followed = self.git(&["config", "--get", &followed], ASK)?.ok();
        let followed = followed.as_deref().map(str::trim);
        let named = |name: &str| all.iter().copied().find(|r| *r == name);
        let remote = followed
            .and_then(named)
            .or_else(|| named("origin"))
            .or(match all[..] {
                [only] => Some(only),
                _ => None,
            })?;
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
        if remote.starts_with('-') || !remote.chars().all(plain) {
            return None;
        }
        // Read and written at one place, or what is looked at is not what is pushed to.
        let mut slugs = Vec::new();
        for side in [&["--push", "--all"][..], &["--all"]] {
            let args = [&["remote", "get-url"], side, &["--", remote]].concat();
            let urls = self.git(&args, ASK)?.ok()?;
            slugs.extend(urls.lines().map(github_slug));
        }
        match &slugs[..] {
            [Some(written), Some(read)] if written.eq_ignore_ascii_case(read) => {
                Some((remote.to_owned(), written.clone()))
            }
            _ => None,
        }
    }

    /// Run the person's git in their repository. `None` when it cannot start.
    fn git(&self, args: &[&str], limit: Duration) -> Option<Ran> {
        let source = Path::new(&self.repo.source_path);
        let mut command = Command::new(self.tools.find("git")?);
        command.arg("-C").arg(source);
        for off in ["core.hooksPath=/dev/null", "core.fsmonitor=false"] {
            command.args(["-c", off]);
        }
        for off in folder::hook_overrides(source)? {
            command.args(["-c", &off]);
        }
        command
            .args(args)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            // Empty: no program of `core.askPass` either.
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_ALLOW_PROTOCOL", "https:ssh")
            .env("GIT_NO_LAZY_FETCH", "1");
        self.run(&mut command, "", limit).ok()
    }

    /// What the person's gh answers, or why it does not.
    fn gh(&self, args: &[&str], input: &str) -> Result<String, Why> {
        let mut command = Command::new(self.tools.find("gh").ok_or(Why::NoGh)?);
        command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .env_remove("GH_FORCE_TTY");
        let ran = self.run(&mut command, input, ASK);
        let ran = ran.map_err(|_| Why::NoAccess)?;
        // A login that ended is told only in words.
        if ran.code == Some(GH_NO_LOGIN) || ran.code != Some(0) && ran.err.contains("gh auth login")
        {
            return Err(Why::NoLogin);
        }
        ran.ok().ok_or(Why::NoAccess)
    }

    /// Run `command` in a session of its own, so that nothing asks at the manager's terminal,
    /// from `/`. It ends with its children after `limit` or once `cancel` is set.
    fn run(&self, command: &mut Command, input: &str, limit: Duration) -> io::Result<Ran> {
        let file = || tempfile::tempfile();
        let (mut stdin, mut out, mut err) = (file()?, file()?, file()?);
        stdin.write_all(input.as_bytes())?;
        stdin.rewind()?;
        command
            .current_dir("/")
            .env("PATH", self.tools.path())
            .stdin(stdin)
            .stdout(Stdio::from(out.try_clone()?))
            .stderr(Stdio::from(err.try_clone()?));
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let deadline = Instant::now() + limit;
        let code = loop {
            if let Some(status) = child.try_wait()? {
                break status.code();
            }
            if Instant::now() >= deadline || self.cancel.load(Ordering::Relaxed) {
                if let Ok(group) = i32::try_from(child.id()) {
                    // SAFETY: the child leads this group and was not reaped, so the id is its.
                    unsafe { libc::killpg(group, libc::SIGKILL) };
                }
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let text = |file: &mut File| -> io::Result<String> {
            let mut bytes = Vec::new();
            file.rewind()?;
            file.take(MAX_ANSWER).read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        };
        let ran = Ran {
            code,
            out: text(&mut out)?,
            err: text(&mut err)?,
        };
        if ran.code != Some(0) {
            self.said.replace(ran.err.clone());
        }
        Ok(ran)
    }
}

/// `owner/name` of a GitHub repository behind `url`, as git and the person write it.
fn github_slug(url: &str) -> Option<String> {
    let https = url.strip_prefix("https://").map(|rest| ("/", rest));
    let ssh = url.strip_prefix("ssh://").map(|rest| ("/", rest));
    let (end, rest) = https
        .or(ssh)
        .or_else(|| (!url.contains("://")).then_some((":", url)))?;
    let (host, path) = rest.split_once(end)?;
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "github.com" | "github.com:22" | "ssh.github.com:443"
    ) {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    is_slug(path).then(|| path.to_owned())
}

fn is_slug(text: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with('-')
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    text.split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

fn is_pull_request(url: &str) -> bool {
    let rest = url.strip_prefix("https://github.com/");
    rest.and_then(|rest| rest.split_once("/pull/"))
        .is_some_and(|(slug, n)| {
            is_slug(slug) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::github_slug;

    #[test]
    fn only_a_repository_on_github_has_a_slug() {
        for url in [
            "git@github.com:me/app.git",
            "github.com:me/app",
            "ssh://git@github.com/me/app.git",
            "ssh://git@ssh.github.com:443/me/app.git",
            "https://github.com/me/app/",
            "https://me:token@GitHub.com/me/app.git",
        ] {
            assert_eq!(github_slug(url).as_deref(), Some("me/app"), "{url}");
        }
        for url in [
            "https://github.com@example.com/me/app",
            "https://github.com.example.com/me/app",
            "http://github.com/me/app",
            "ext::sh -c x github.com/me/app",
            "/tmp/github.com/me/app",
            "https://github.com/me",
            "https://github.com/me/app/tree/main",
            "git@github.com:--upload-pack/app",
        ] {
            assert_eq!(github_slug(url), None, "{url}");
        }
    }
}
