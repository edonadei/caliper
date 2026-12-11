//! Materializing git skill sources into a commit-addressed cache (docs/adr/0016, docs/adr/0017).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use caliper_core::GitSkillSource;
use regex::Regex;
use sha2::{Digest, Sha256};
use thiserror::Error;
use walkdir::WalkDir;

use crate::fs_util::{expand_tilde, home_dir, lexical_abspath, resolve_path};

const GIT_TIMEOUT_SECS: u64 = 120;

fn rel_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\.\.?($|[/\\])").expect("valid regex"))
}

fn oid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9a-f]{7,40}\z").expect("valid regex"))
}

fn shorthand_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9][A-Za-z0-9._-]*\z")
            .expect("valid regex")
    })
}

fn slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("valid regex"))
}

fn filter_cap_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"< fetch=[^\n]*\bfilter\b").expect("valid regex"))
}

fn is_checkout(path: &Path) -> bool {
    path.join(".git").join("HEAD").is_file()
}

/// Remove a directory tree, clearing read-only permissions on files/directories first.
pub fn rmtree(path: &Path) -> io::Result<()> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    for e in WalkDir::new(path)
        .contents_first(true)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        clear_readonly(e.path());
    }
    clear_readonly(path);
    fs::remove_dir_all(path)
}

fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(
                clippy::permissions_set_readonly_false,
                reason = "git pack/object files inside temp cache must be writable before removal"
            )]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

/// Error kind distinguishing resolution, git fetch, and ablation errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillResolutionErrorKind {
    Resolution,
    Fetch,
    Ablation,
}

/// Error raised when a skill neighbourhood cannot be resolved, fetched, or ablated.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct SkillResolutionError {
    pub message: String,
    pub title: Option<String>,
    pub kind: SkillResolutionErrorKind,
}

impl SkillResolutionError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            title: None,
            kind: SkillResolutionErrorKind::Resolution,
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

/// Error raised when a git skill source cannot be resolved or fetched.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct SkillFetchError(pub String);

impl From<SkillFetchError> for SkillResolutionError {
    fn from(err: SkillFetchError) -> Self {
        Self {
            message: err.0,
            title: None,
            kind: SkillResolutionErrorKind::Fetch,
        }
    }
}

/// A materialized git skill source inside the local commit-addressed cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedSkill {
    pub path: PathBuf,
    pub sha: String,
    pub repo: String,
    pub checkout: PathBuf,
}

type WarningCallback = Box<dyn FnMut(&str) + Send>;
type GitCmdCallback = Box<dyn FnMut(&[&str]) + Send>;

/// Materializes git skill sources into `<cache_root>/<slug>-<hash>/<sha>/`.
pub struct SkillFetcher {
    pub root: PathBuf,
    pub offline: bool,
    pub warnings: Vec<String>,
    pub unresolved: Vec<String>,
    on_warning: Option<WarningCallback>,
    on_git_cmd: Option<GitCmdCallback>,
}

impl Default for SkillFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl SkillFetcher {
    /// Construct a fetcher using `CALIPER_CACHE_DIR`, `XDG_CACHE_HOME`, or `~/.cache/caliper/skills`.
    pub fn new() -> Self {
        Self::with_options(None, false)
    }

    /// Construct a fetcher rooted directly at `cache_dir`.
    pub fn with_cache_dir(cache_dir: impl Into<PathBuf>) -> Self {
        Self::with_options(Some(cache_dir.into()), false)
    }

    /// Construct a fetcher with optional `cache_dir` override and `offline` flag.
    pub fn with_options(cache_dir: Option<PathBuf>, offline: bool) -> Self {
        let root = match cache_dir {
            Some(dir) => dir,
            None => default_cache_root(),
        };
        Self {
            root,
            offline,
            warnings: Vec::new(),
            unresolved: Vec::new(),
            on_warning: None,
            on_git_cmd: None,
        }
    }

    /// Configure offline mode (never contacts remotes; returns cached checkout or records unresolved).
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Register a callback invoked immediately whenever a stale-cache warning is recorded.
    pub fn with_on_warning<F>(mut self, callback: F) -> Self
    where
        F: FnMut(&str) + Send + 'static,
    {
        self.on_warning = Some(Box::new(callback));
        self
    }

    /// Register an observer invoked before each `git` subcommand (useful for testing/diagnostics).
    pub fn with_on_git_cmd<F>(mut self, callback: F) -> Self
    where
        F: FnMut(&[&str]) + Send + 'static,
    {
        self.on_git_cmd = Some(Box::new(callback));
        self
    }

    /// Materialize `src` into the cache, returning `Ok(None)` in offline mode when uncached.
    pub fn materialize(
        &mut self,
        src: &GitSkillSource,
    ) -> Result<Option<FetchedSkill>, SkillFetchError> {
        let label = Self::label(src);
        let repo_dir = self.repo_dir(&src.repo);
        let (maybe_sha, stale) = self.resolve_sha(src, &label, &repo_dir)?;
        let Some(sha) = maybe_sha else {
            self.unresolved.push(label);
            return Ok(None);
        };

        let checkout = repo_dir.join(&sha);
        if !is_checkout(&checkout) {
            let prefix = format!(".{}-", &sha[..sha.len().min(12)]);
            let scratch = self.create_scratch_repo(&repo_dir, &prefix, &src.repo, false)?;
            self.git(
                &["fetch", "-q", "--depth", "1", "origin", &sha],
                Some(scratch.path()),
                None,
            )?;
            self.git(
                &["checkout", "-q", "FETCH_HEAD"],
                Some(scratch.path()),
                None,
            )?;
            if checkout.exists() && !is_checkout(&checkout) {
                let _ = rmtree(&checkout);
            }
            if fs::rename(scratch.path(), &checkout).is_err() && !is_checkout(&checkout) {
                fs::rename(scratch.path(), &checkout).map_err(|err| {
                    SkillFetchError(format!("{label}: failed to install cache: {err}"))
                })?;
            }
        }

        let skill_md = checkout.join(&src.path);
        // Lexical containment check; symlinks are diagnosed later in resolve_skills (docs/adr/0027).
        if !lexical_abspath(&skill_md).starts_with(lexical_abspath(&checkout)) {
            return Err(SkillFetchError(format!(
                "{label}: '{}' not inside the repo.",
                src.path
            )));
        }
        if !skill_md.is_file() {
            return Err(SkillFetchError(format!(
                "{label} does not contain '{}'.",
                src.path
            )));
        }
        if stale {
            let short = &sha[..sha.len().min(7)];
            let msg = format!("{label}: remote unreachable; using cached {short}");
            self.warnings.push(msg.clone());
            if let Some(ref mut cb) = self.on_warning {
                cb(&msg);
            }
        }

        Ok(Some(FetchedSkill {
            path: skill_md,
            sha,
            repo: src.repo.clone(),
            checkout,
        }))
    }

    fn resolve_sha(
        &mut self,
        src: &GitSkillSource,
        label: &str,
        repo_dir: &Path,
    ) -> Result<(Option<String>, bool), SkillFetchError> {
        let ref_opt = src.git_ref.as_deref().filter(|s| !s.is_empty());
        let key = ref_opt.unwrap_or("HEAD");
        let oid = ref_opt.filter(|r| oid_re().is_match(r));

        let memo_path = repo_dir.join("refs.txt");
        let mut memo = read_memo(&memo_path);
        let remembered = memo
            .get(key)
            .filter(|cached| is_checkout(&repo_dir.join(cached)))
            .cloned();

        let mut prefix: Option<String> = None;
        if let Some(oid_str) = oid {
            let hit = if oid_str.len() == 40 && is_checkout(&repo_dir.join(oid_str)) {
                Some(oid_str.to_string())
            } else {
                remembered.clone()
            };
            if let Some(h) = hit {
                if h.starts_with(oid_str) {
                    return Ok((Some(h), false));
                }
            }
            if repo_dir.is_dir() {
                let mut entries: Vec<PathBuf> = fs::read_dir(repo_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .collect();
                entries.sort();
                prefix = entries.into_iter().find_map(|entry| {
                    let name = entry.file_name()?.to_str()?;
                    (name.starts_with(oid_str) && is_checkout(&entry)).then(|| name.to_string())
                });
            }
        }

        let fallback = remembered.or_else(|| prefix.clone());
        if self.offline {
            let is_stale = fallback.is_some();
            return Ok((fallback, is_stale));
        }

        let remote = Self::remote(&src.repo);
        let peeled_key = format!("{key}^{{}}");
        let out = match self.git(&["ls-remote", &remote, key, &peeled_key], None, None) {
            Ok(stdout) => stdout,
            Err(exc) => {
                if let Some(fb) = fallback {
                    return Ok((Some(fb), true));
                }
                return Err(SkillFetchError(format!(
                    "{label} could not be fetched: {exc}"
                )));
            }
        };

        let mut shas: HashMap<&str, &str> = HashMap::new();
        for line in out.lines() {
            if let Some((sha_col, name_col)) = line.trim().split_once('\t') {
                shas.insert(name_col, sha_col);
            }
        }
        let head_ref = format!("refs/heads/{key}");
        let peeled_tag = format!("refs/tags/{key}^{{}}");
        let tag_ref = format!("refs/tags/{key}");
        let candidates = [
            key,
            head_ref.as_str(),
            peeled_tag.as_str(),
            tag_ref.as_str(),
        ];
        let mut sha = candidates
            .iter()
            .find_map(|name| shas.get(name).map(|s| (*s).to_string()));

        if sha.is_none() {
            if let Some(oid_str) = oid {
                sha = match prefix {
                    Some(p) => Some(p),
                    None if oid_str.len() == 40 => Some(oid_str.to_string()),
                    None => Some(self.expand_short_pin(src, label)?),
                };
            }
        }

        let Some(resolved_sha) = sha else {
            return Err(SkillFetchError(format!(
                "{label}: remote has no ref '{key}'."
            )));
        };

        memo.insert(key.to_string(), resolved_sha.clone());
        write_memo(&memo_path, &memo);
        Ok((Some(resolved_sha), false))
    }

    fn create_scratch_repo(
        &mut self,
        parent: &Path,
        prefix: &str,
        repo: &str,
        bare: bool,
    ) -> Result<ScratchDir, SkillFetchError> {
        fs::create_dir_all(parent)
            .map_err(|err| SkillFetchError(format!("cannot create cache dir: {err}")))?;
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)
            .map_err(|err| SkillFetchError(format!("cannot create scratch dir: {err}")))?
            .keep();
        let scratch = ScratchDir(dir);
        if bare {
            self.git(&["init", "-q", "--bare"], Some(scratch.path()), None)?;
        } else {
            self.git(&["init", "-q"], Some(scratch.path()), None)?;
        }
        let remote = Self::remote(repo);
        self.git(
            &["remote", "add", "origin", &remote],
            Some(scratch.path()),
            None,
        )?;
        Ok(scratch)
    }

    fn expand_short_pin(
        &mut self,
        src: &GitSkillSource,
        label: &str,
    ) -> Result<String, SkillFetchError> {
        let hint = "full 40-character commit";
        let root = self.root.clone();
        let scratch = self.create_scratch_repo(&root, ".expand-", &src.repo, true)?;
        let trace = scratch.path().join("trace.pkt");
        let trace_str = trace.to_string_lossy().into_owned();
        let env = [
            ("GIT_TRACE_PACKET", trace_str.as_str()),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "protocol.version"),
            ("GIT_CONFIG_VALUE_0", "2"),
        ];
        self.git(
            &["ls-remote", "origin", "refs/caliper/none"],
            Some(scratch.path()),
            Some(&env),
        )?;
        let pkt = fs::read(&trace)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if !filter_cap_re().is_match(&pkt) {
            return Err(SkillFetchError(format!(
                "{label}: does not support partial fetches ({hint})"
            )));
        }

        let short_ref = src.git_ref.as_deref().unwrap_or("");
        let fetch_res = self.git(
            &["fetch", "-q", "--filter=tree:0", "--tags", "origin"],
            Some(scratch.path()),
            None,
        );
        if let Err(exc) = fetch_res {
            return Err(SkillFetchError(format!(
                "{label}: cannot expand '{short_ref}' ({exc}); {hint}"
            )));
        }
        let rev = format!("{short_ref}^{{commit}}");
        match self.git(&["rev-parse", "--verify", &rev], Some(scratch.path()), None) {
            Ok(out) => Ok(out.trim().to_string()),
            Err(exc) => Err(SkillFetchError(format!(
                "{label}: cannot expand '{short_ref}' ({exc}); {hint}"
            ))),
        }
    }

    /// Expand bare `owner/name` shorthand into a GitHub HTTPS URL; leave all other forms untouched.
    pub fn clone_url(repo: &str) -> String {
        if shorthand_re().is_match(repo) {
            format!("https://github.com/{repo}")
        } else {
            repo.to_string()
        }
    }

    /// Resolve a repo string into the remote passed to `git` (pinning relative paths to CWD).
    pub fn remote(repo: &str) -> String {
        let remote = Self::clone_url(repo);
        if rel_re().is_match(&remote) {
            resolve_path(Path::new(&remote))
                .to_string_lossy()
                .into_owned()
        } else {
            remote
        }
    }

    /// Compute the deterministic `<slug>-<12-hex-sha256>` cache directory for `repo`.
    pub fn repo_dir(&self, repo: &str) -> PathBuf {
        let key = if rel_re().is_match(repo) {
            Self::remote(repo)
        } else {
            repo.to_string()
        };
        let digest = hex::encode(Sha256::digest(key.as_bytes()));
        let replaced = slug_re().replace_all(&key, "-");
        let trimmed = replaced.trim_matches('-');
        let tail = &trimmed[trimmed.len().saturating_sub(40)..];
        let slug = if tail.is_empty() { "repo" } else { tail };
        self.root.join(format!("{slug}-{}", &digest[..12]))
    }

    /// Format a display label `<repo>@<ref>` or `<repo>` preserving the spec's original string.
    pub fn label(src: &GitSkillSource) -> String {
        match src.git_ref.as_deref() {
            Some(r) if !r.is_empty() => format!("{}@{r}", src.repo),
            _ => src.repo.clone(),
        }
    }

    fn git(
        &mut self,
        args: &[&str],
        cwd: Option<&Path>,
        extra_env: Option<&[(&str, &str)]>,
    ) -> Result<String, SkillFetchError> {
        if let Some(ref mut cb) = self.on_git_cmd {
            cb(args);
        }
        Self::run_git(args, cwd, extra_env)
    }

    /// Run `git -c core.longpaths=true <args>` with a 120s timeout and return stdout.
    pub(crate) fn run_git(
        args: &[&str],
        cwd: Option<&Path>,
        extra_env: Option<&[(&str, &str)]>,
    ) -> Result<String, SkillFetchError> {
        let subcmd = args.first().copied().unwrap_or("git");
        let mut cmd = Command::new("git");
        cmd.arg("-c").arg("core.longpaths=true").args(args);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        if let Some(env_pairs) = extra_env {
            for &(k, v) in env_pairs {
                cmd.env(k, v);
            }
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SkillFetchError("git is not installed.".to_string()));
            }
            Err(err) => {
                return Err(SkillFetchError(format!("git {subcmd} failed: {err}")));
            }
        };

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        let out_thread = thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let err_thread = thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + Duration::from_secs(GIT_TIMEOUT_SECS);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return Err(SkillFetchError(format!("git {subcmd} failed: {err}")));
                }
            }
        };

        let stdout_bytes = out_thread.join().unwrap_or_default();
        let stderr_bytes = err_thread.join().unwrap_or_default();

        let Some(status) = status else {
            return Err(SkillFetchError(format!(
                "git {subcmd} timed out after {GIT_TIMEOUT_SECS}s"
            )));
        };

        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let source = if stderr.trim().is_empty() {
                stdout.as_str()
            } else {
                stderr.as_ref()
            };
            let detail = source.trim().lines().next().unwrap_or("error");
            return Err(SkillFetchError(format!("git {subcmd} failed: {detail}")));
        }

        Ok(stdout)
    }
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = rmtree(&self.0);
        }
    }
}

fn default_cache_root() -> PathBuf {
    let base = match std::env::var_os("CALIPER_CACHE_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => expand_tilde(Path::new(&dir)),
        None => {
            let xdg = match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
                Some(dir) => PathBuf::from(dir),
                None => home_dir().join(".cache"),
            };
            xdg.join("caliper")
        }
    };
    base.join("skills")
}

fn read_memo(memo_path: &Path) -> BTreeMap<String, String> {
    let mut memo = BTreeMap::new();
    let Ok(text) = fs::read_to_string(memo_path) else {
        return memo;
    };
    for line in text.lines() {
        if let Some((ref_k, sha_v)) = line.split_once('\t') {
            if !ref_k.is_empty() && !sha_v.is_empty() {
                memo.insert(ref_k.to_string(), sha_v.to_string());
            }
        }
    }
    memo
}

fn write_memo(memo_path: &Path, memo: &BTreeMap<String, String>) {
    let Some(parent) = memo_path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let mut lines = String::new();
    for (k, v) in memo {
        lines.push_str(k);
        lines.push('\t');
        lines.push_str(v);
        lines.push('\n');
    }
    let tmp = parent.join(format!(
        ".refs.{}.{:?}.tmp",
        std::process::id(),
        thread::current().id()
    ));
    if fs::write(&tmp, &lines).is_ok() && fs::rename(&tmp, memo_path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}
