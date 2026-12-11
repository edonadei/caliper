use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;

use caliper_core::{GitSkillSource, SkillEntry};
use caliper_runtime::skillfetch::{
    rmtree, SkillFetchError, SkillFetcher, SkillResolutionErrorKind,
};
use caliper_runtime::skills::resolve_skills;
use tempfile::TempDir;

static CWD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn skill_body(name: &str) -> String {
    format!("---\nname: {name}\ndescription: A skill for testing.\n---\n\n# {name}\n\nBody.\n")
}

fn write_skill(dir: &Path, name: &str, body: Option<&str>) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("SKILL.md");
    match body {
        Some(text) => fs::write(&path, text).unwrap(),
        None => fs::write(&path, skill_body(name)).unwrap(),
    }
    path
}

fn git(args: &[&str], cwd: &Path) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn make_origin(tmp: &Path) -> PathBuf {
    let repo = tmp.join("origin");
    fs::create_dir_all(&repo).unwrap();
    git(&["init", "-b", "main"], &repo);
    git(&["config", "user.email", "t@example.com"], &repo);
    git(&["config", "user.name", "Test"], &repo);
    write_skill(&repo, "tdd", None);
    write_skill(&repo.join("skills").join("pr-review"), "pr-review", None);
    git(&["add", "-A"], &repo);
    git(&["commit", "-m", "first"], &repo);
    repo
}

fn allow_partial_fetches(repo: &Path) {
    git(&["config", "uploadpack.allowFilter", "true"], repo);
}

fn head(repo: &Path) -> String {
    git(&["rev-parse", "HEAD"], repo)
}

fn git_src(repo: impl Into<String>, git_ref: Option<&str>, path: Option<&str>) -> GitSkillSource {
    GitSkillSource {
        repo: repo.into(),
        git_ref: git_ref.map(str::to_string),
        path: path.unwrap_or("SKILL.md").to_string(),
    }
}

#[cfg(unix)]
fn symlink(link: &Path, target: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(unix)]
fn commit_link(origin: &Path, link: &str, target: &Path) {
    symlink(&origin.join("skills").join("pr-review").join(link), target);
    git(&["add", "-A"], origin);
    git(&["commit", "-m", "link"], origin);
}

// ── fetching ─────────────────────────────────────────────────────────────────

#[test]
fn fetch_resolves_branch_and_honours_path_field() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let mut fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cache"));

    let fetched = fetcher
        .materialize(&git_src(origin.to_str().unwrap(), Some("main"), None))
        .unwrap()
        .unwrap();
    assert_eq!(fetched.sha, head(&origin));
    assert!(fs::read_to_string(&fetched.path)
        .unwrap()
        .starts_with("---"));

    let nested = fetcher
        .materialize(&git_src(
            origin.to_str().unwrap(),
            None,
            Some("skills/pr-review/SKILL.md"),
        ))
        .unwrap()
        .unwrap();
    assert!(fs::read_to_string(&nested.path)
        .unwrap()
        .contains("name: pr-review"));
}

#[test]
fn fetch_refuses_path_resolving_outside_checkout() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let mut fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cache"));
    let _checkout = fetcher
        .materialize(&git_src(origin.to_str().unwrap(), None, None))
        .unwrap()
        .unwrap();
    let outside = write_skill(&tmp.path().join("outside"), "host", None);
    let escaped = format!(
        "../../../outside/{}",
        outside.file_name().unwrap().to_str().unwrap()
    );
    let src = git_src(origin.to_str().unwrap(), None, Some(&escaped));

    let err = fetcher.materialize(&src).unwrap_err();
    assert!(err.to_string().contains("inside the repo"), "got: {err}");
}

#[test]
fn pinned_sha_is_served_from_cache_without_network() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let sha = head(&origin);
    let cache = tmp.path().join("cache");
    let src = git_src(origin.to_str().unwrap(), Some(&sha), None);

    SkillFetcher::with_cache_dir(&cache)
        .materialize(&src)
        .unwrap();
    fs::rename(&origin, tmp.path().join("origin-gone")).unwrap();

    let fetched = SkillFetcher::with_cache_dir(&cache)
        .materialize(&src)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.sha, sha);
}

#[test]
fn unreachable_uncached_source_refuses_and_bubbles_as_resolution_error() {
    let tmp = TempDir::new().unwrap();
    let nope = tmp.path().join("nope");
    let src = git_src(nope.to_str().unwrap(), Some("main"), None);

    let err = SkillFetcher::with_cache_dir(tmp.path().join("cache"))
        .materialize(&src)
        .unwrap_err();
    assert!(err.to_string().contains("could not be fetched"));

    let mut fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cache"));
    let res_err =
        resolve_skills(&[SkillEntry::Git(src)], tmp.path(), Some(&mut fetcher), &[]).unwrap_err();
    assert_eq!(res_err.kind, SkillResolutionErrorKind::Fetch);
    assert!(res_err.to_string().contains("could not be fetched"));
}

#[test]
fn unreachable_but_cached_ref_warns_immediately_and_uses_cache() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let cache = tmp.path().join("cache");
    let src = git_src(origin.to_str().unwrap(), Some("main"), None);

    let sha = SkillFetcher::with_cache_dir(&cache)
        .materialize(&src)
        .unwrap()
        .unwrap()
        .sha;
    fs::rename(&origin, tmp.path().join("origin-gone")).unwrap();

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let mut fetcher = SkillFetcher::with_cache_dir(&cache).with_on_warning(move |msg| {
        seen_cb.lock().unwrap().push(msg.to_string());
    });
    let fetched = fetcher.materialize(&src).unwrap().unwrap();

    assert_eq!(fetched.sha, sha);
    assert!(fetcher.warnings.iter().any(|w| w.contains("cached")));
    assert_eq!(*seen.lock().unwrap(), fetcher.warnings);
}

#[test]
fn offline_mode_handles_cold_and_warm_cache_and_uncached_pinned_sha() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let cache = tmp.path().join("cache");

    let mut offline_cold = SkillFetcher::with_cache_dir(&cache).offline(true);
    assert!(offline_cold
        .materialize(&git_src(origin.to_str().unwrap(), Some("main"), None))
        .unwrap()
        .is_none());
    assert!(!offline_cold.unresolved.is_empty());

    let mut offline_pin = SkillFetcher::with_cache_dir(&cache).offline(true);
    let bogus_pin = "a".repeat(40);
    assert!(offline_pin
        .materialize(&git_src(
            "https://example.invalid/nope",
            Some(&bogus_pin),
            None
        ))
        .unwrap()
        .is_none());
    assert!(!offline_pin.unresolved.is_empty());

    let pinned_src = git_src(origin.to_str().unwrap(), Some(&head(&origin)), None);
    SkillFetcher::with_cache_dir(&cache)
        .materialize(&pinned_src)
        .unwrap();

    let mut offline_warm = SkillFetcher::with_cache_dir(&cache).offline(true);
    assert!(offline_warm.materialize(&pinned_src).unwrap().is_some());
    assert!(offline_warm.unresolved.is_empty());
}

#[test]
fn hex_named_branch_and_annotated_tag_resolve_to_commit() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    git(&["branch", "abcdef1"], &origin);
    git(&["tag", "-a", "v1", "-m", "release"], &origin);

    let mut fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cache"));
    let from_branch = fetcher
        .materialize(&git_src(origin.to_str().unwrap(), Some("abcdef1"), None))
        .unwrap()
        .unwrap();
    assert_eq!(from_branch.sha, head(&origin));

    let from_tag = fetcher
        .materialize(&git_src(origin.to_str().unwrap(), Some("v1"), None))
        .unwrap()
        .unwrap();
    assert_eq!(from_tag.sha, head(&origin));
    assert_eq!(
        git(&["rev-parse", "HEAD"], &from_tag.checkout),
        from_tag.sha
    );
}

#[test]
fn hex_branch_named_after_cached_commit_is_still_resolved() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let cache = tmp.path().join("cache");

    let first = SkillFetcher::with_cache_dir(&cache)
        .materialize(&git_src(origin.to_str().unwrap(), Some("main"), None))
        .unwrap()
        .unwrap();
    let v2_body = format!("{}\nv2\n", skill_body("tdd"));
    write_skill(&origin, "tdd", Some(&v2_body));
    git(&["commit", "-qam", "second"], &origin);
    let short_branch = &first.sha[..7];
    git(&["branch", short_branch], &origin);

    let fetched = SkillFetcher::with_cache_dir(&cache)
        .materialize(&git_src(origin.to_str().unwrap(), Some(short_branch), None))
        .unwrap()
        .unwrap();
    assert_eq!(fetched.sha, head(&origin));
    assert!(fs::read_to_string(&fetched.path).unwrap().contains("v2"));
}

#[test]
fn short_pin_cached_then_served_offline_without_warning() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let cache = tmp.path().join("cache");

    let full = SkillFetcher::with_cache_dir(&cache)
        .materialize(&git_src(origin.to_str().unwrap(), Some("main"), None))
        .unwrap()
        .unwrap()
        .sha;
    let src = git_src(origin.to_str().unwrap(), Some(&full[..7]), None);
    assert_eq!(
        SkillFetcher::with_cache_dir(&cache)
            .materialize(&src)
            .unwrap()
            .unwrap()
            .sha,
        full
    );

    fs::rename(&origin, tmp.path().join("origin-gone")).unwrap();
    let mut fetcher = SkillFetcher::with_cache_dir(&cache);
    assert_eq!(fetcher.materialize(&src).unwrap().unwrap().sha, full);
    assert!(fetcher.warnings.is_empty());
}

#[test]
fn short_pin_expands_on_cold_cache_and_from_tag_and_stays_offline_after() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    allow_partial_fetches(&origin);
    let pinned = head(&origin);
    let v2_body = format!("{}\nv2\n", skill_body("tdd"));
    write_skill(&origin, "tdd", Some(&v2_body));
    git(&["commit", "-qam", "second"], &origin);

    let cache = tmp.path().join("cache");
    let src = git_src(origin.to_str().unwrap(), Some(&pinned[..12]), None);
    let fetched = SkillFetcher::with_cache_dir(&cache)
        .materialize(&src)
        .unwrap()
        .unwrap();
    assert_eq!(fetched.sha, pinned);
    assert_eq!(git(&["rev-parse", "HEAD"], &fetched.checkout), pinned);
    assert!(!fs::read_to_string(&fetched.path).unwrap().contains("v2"));

    // Now make origin unreachable: expanded short pin is served offline without warning.
    fs::rename(&origin, tmp.path().join("origin-gone")).unwrap();
    let mut warm_fetcher = SkillFetcher::with_cache_dir(&cache);
    assert_eq!(warm_fetcher.materialize(&src).unwrap().unwrap().sha, pinned);
    assert!(warm_fetcher.warnings.is_empty());

    // Reachable only from a tag.
    let tmp2 = TempDir::new().unwrap();
    let origin2 = make_origin(tmp2.path());
    allow_partial_fetches(&origin2);
    let tag_pinned = head(&origin2);
    git(&["tag", "v1"], &origin2);
    git(&["reset", "-q", "--hard", "HEAD"], &origin2);
    git(&["checkout", "-q", "--orphan", "fresh"], &origin2);
    git(&["commit", "-qm", "unrelated"], &origin2);
    git(&["branch", "-D", "main"], &origin2);

    let from_tag = SkillFetcher::with_cache_dir(tmp2.path().join("cache"))
        .materialize(&git_src(
            origin2.to_str().unwrap(),
            Some(&tag_pinned[..7]),
            None,
        ))
        .unwrap()
        .unwrap();
    assert_eq!(from_tag.sha, tag_pinned);
}

#[test]
fn short_pin_unreachable_and_no_partial_fetch_support_refuse_cleanly() {
    // 1. Dangling commit no ref reaches -> full 40-character commit hint.
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    allow_partial_fetches(&origin);
    let v2 = format!("{}\nv2\n", skill_body("tdd"));
    write_skill(&origin, "tdd", Some(&v2));
    git(&["commit", "-qam", "dangling"], &origin);
    let dangling = head(&origin);
    git(&["reset", "-q", "--hard", "HEAD~1"], &origin);
    git(&["reflog", "expire", "--expire=now", "--all"], &origin);
    git(&["gc", "-q", "--prune=now"], &origin);

    let err = SkillFetcher::with_cache_dir(tmp.path().join("cache"))
        .materialize(&git_src(
            origin.to_str().unwrap(),
            Some(&dangling[..7]),
            None,
        ))
        .unwrap_err();
    assert!(err.to_string().contains("full 40-character commit"));

    // 2. Remote without filter support -> refuses BEFORE running git fetch!
    let tmp2 = TempDir::new().unwrap();
    let origin2 = make_origin(tmp2.path());
    git(&["config", "uploadpack.allowFilter", "false"], &origin2);
    fs::write(origin2.join("big.bin"), vec![0u8; 1 << 16]).unwrap();
    git(&["add", "big.bin"], &origin2);
    git(&["commit", "-qm", "big"], &origin2);
    git(&["rm", "-q", "big.bin"], &origin2);
    git(&["commit", "-qm", "drop big"], &origin2);

    let seen_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let spy = Arc::clone(&seen_cmds);
    let mut fetcher =
        SkillFetcher::with_cache_dir(tmp2.path().join("cache")).with_on_git_cmd(move |args| {
            if let Some(sub) = args.first() {
                spy.lock().unwrap().push((*sub).to_string());
            }
        });
    let short_head = &head(&origin2)[..7];
    let err: SkillFetchError = fetcher
        .materialize(&git_src(origin2.to_str().unwrap(), Some(short_head), None))
        .unwrap_err();
    assert!(err.to_string().contains("does not support partial fetches"));
    assert!(!seen_cmds.lock().unwrap().iter().any(|c| c == "fetch"));
}

#[test]
fn concurrent_cold_fetches_of_one_commit_all_succeed() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let expected_sha = head(&origin);
    let cache = tmp.path().join("cache");
    let src = git_src(origin.to_str().unwrap(), Some("main"), None);

    for _ in 0..3 {
        let _ = rmtree(&cache);
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let c = cache.clone();
                let s = src.clone();
                thread::spawn(move || {
                    SkillFetcher::with_cache_dir(c)
                        .materialize(&s)
                        .unwrap()
                        .unwrap()
                })
            })
            .collect();
        for h in handles {
            let fetched = h.join().unwrap();
            assert_eq!(fetched.sha, expected_sha);
            assert!(fetched.path.is_file());
        }
    }
}

#[test]
fn missing_skill_md_inside_repo_refuses() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let err = SkillFetcher::with_cache_dir(tmp.path().join("cache"))
        .materialize(&git_src(
            origin.to_str().unwrap(),
            None,
            Some("skills/absent/SKILL.md"),
        ))
        .unwrap_err();
    assert!(err.to_string().contains("does not contain"));
}

#[cfg(unix)]
#[test]
fn git_symlink_escape_checks_and_allowed_internal_symlinks() {
    // 1. Companion file symlink escaping repo refuses.
    let tmp1 = TempDir::new().unwrap();
    let origin1 = make_origin(tmp1.path());
    fs::write(tmp1.path().join("host.md"), "host file").unwrap();
    commit_link(&origin1, "host.md", &tmp1.path().join("host.md"));
    let mut fetcher1 = SkillFetcher::with_cache_dir(tmp1.path().join("cache"));
    let err1 = resolve_skills(
        &[SkillEntry::Git(git_src(
            origin1.to_str().unwrap(),
            None,
            Some("skills/pr-review/SKILL.md"),
        ))],
        tmp1.path(),
        Some(&mut fetcher1),
        &[],
    )
    .unwrap_err();
    assert!(err1.to_string().contains("point outside the repo"));

    // 2. Skill directory symlink escaping repo refuses naming the dir link.
    let tmp2 = TempDir::new().unwrap();
    let origin2 = make_origin(tmp2.path());
    let host_skill = tmp2.path().join("host-skill");
    write_skill(&host_skill, "review", None);
    symlink(&origin2.join("skills").join("review"), &host_skill);
    git(&["add", "-A"], &origin2);
    git(&["commit", "-m", "link dir"], &origin2);
    let mut fetcher2 = SkillFetcher::with_cache_dir(tmp2.path().join("cache"));
    let err2 = resolve_skills(
        &[SkillEntry::Git(git_src(
            origin2.to_str().unwrap(),
            None,
            Some("skills/review/SKILL.md"),
        ))],
        tmp2.path(),
        Some(&mut fetcher2),
        &[],
    )
    .unwrap_err();
    assert!(err2.to_string().contains("skills/review"));

    // 3. Outward link inside node_modules (excluded by install) does NOT refuse.
    let tmp3 = TempDir::new().unwrap();
    let origin3 = make_origin(tmp3.path());
    fs::write(tmp3.path().join("tool"), "host tool").unwrap();
    fs::create_dir_all(
        origin3
            .join("skills")
            .join("pr-review")
            .join("node_modules"),
    )
    .unwrap();
    commit_link(&origin3, "node_modules/tool", &tmp3.path().join("tool"));
    let mut fetcher3 = SkillFetcher::with_cache_dir(tmp3.path().join("cache"));
    let refs3 = resolve_skills(
        &[SkillEntry::Git(git_src(
            origin3.to_str().unwrap(),
            None,
            Some("skills/pr-review/SKILL.md"),
        ))],
        tmp3.path(),
        Some(&mut fetcher3),
        &[],
    )
    .unwrap();
    assert_eq!(refs3.len(), 1);
    assert_eq!(refs3[0].name, "pr-review");

    // 4. Symlink to shared file INSIDE repo is allowed.
    let tmp4 = TempDir::new().unwrap();
    let origin4 = make_origin(tmp4.path());
    fs::write(origin4.join("shared.md"), "shared guide").unwrap();
    commit_link(&origin4, "guide.md", Path::new("../../shared.md"));
    let mut fetcher4 = SkillFetcher::with_cache_dir(tmp4.path().join("cache"));
    let fetched4 = fetcher4
        .materialize(&git_src(
            origin4.to_str().unwrap(),
            None,
            Some("skills/pr-review/SKILL.md"),
        ))
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read_to_string(fetched4.path.parent().unwrap().join("guide.md")).unwrap(),
        "shared guide"
    );

    // 5. Escaping SKILL.md symlink passes lexical materialize and is caught by resolve_skills.
    let tmp5 = TempDir::new().unwrap();
    let origin5 = make_origin(tmp5.path());
    let outside = write_skill(&tmp5.path().join("outside"), "escaped", None);
    fs::remove_file(origin5.join("SKILL.md")).unwrap();
    symlink(&origin5.join("SKILL.md"), &outside);
    git(&["add", "-A"], &origin5);
    git(&["commit", "-m", "symlink skill out of repo"], &origin5);
    let mut fetcher5 = SkillFetcher::with_cache_dir(tmp5.path().join("cache"));
    let src5 = git_src(origin5.to_str().unwrap(), Some("main"), None);
    assert!(fetcher5.materialize(&src5).unwrap().is_some());
    let err5 = resolve_skills(
        &[SkillEntry::Git(src5)],
        tmp5.path(),
        Some(&mut fetcher5),
        &[],
    )
    .unwrap_err();
    assert!(err5.to_string().contains("symlink"));
}

#[test]
fn clone_url_shorthand_and_cache_key_parity() {
    assert_eq!(
        SkillFetcher::clone_url("vercel-labs/agent-skills"),
        "https://github.com/vercel-labs/agent-skills"
    );
    for passthrough in [
        "https://github.com/owner/name",
        "git@github.com:owner/name.git",
        "/abs/path/to/repo",
        "./relative/repo",
        "~/repo",
        "owner/name/extra",
    ] {
        assert_eq!(SkillFetcher::clone_url(passthrough), passthrough);
    }

    let tmp = TempDir::new().unwrap();
    let fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cache"));
    let src = git_src("owner/name", Some("main"), None);
    assert_eq!(SkillFetcher::label(&src), "owner/name@main");
    let dir_name = fetcher
        .repo_dir(&src.repo)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    // Exact SHA-256 prefix matching Python hashlib.sha256(b"owner/name").hexdigest()[:12].
    assert_eq!(dir_name, "owner-name-a0a7498d306a");

    // Long repo slug keeps trailing 40 chars; all-symbol slug falls back to "repo".
    let long_repo = format!("https://example.com/{}", "a".repeat(60));
    let long_dir = fetcher
        .repo_dir(&long_repo)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(long_dir.starts_with(&format!("{}-", "a".repeat(40))));
    let sym_dir = fetcher
        .repo_dir("///")
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(sym_dir.starts_with("repo-"));
}

fn canon(path: &Path) -> PathBuf {
    let p = fs::canonicalize(path).unwrap();
    #[cfg(windows)]
    if let Some(raw) = p.to_str() {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

#[test]
fn relative_paths_pin_to_cwd_and_expand_short_pin() {
    let _g = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let orig = std::env::current_dir().unwrap();

    // 1. Relative remote pinning.
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    allow_partial_fetches(&origin);
    let pinned = head(&origin);
    let canon_tmp = canon(tmp.path());
    std::env::set_current_dir(&canon_tmp).unwrap();

    assert_eq!(SkillFetcher::remote("."), canon_tmp.to_string_lossy());
    assert_eq!(
        SkillFetcher::remote(".."),
        canon_tmp.parent().unwrap().to_string_lossy()
    );
    assert_eq!(
        SkillFetcher::remote("./origin"),
        canon_tmp.join("origin").to_string_lossy()
    );
    assert_eq!(
        SkillFetcher::remote("../origin"),
        canon_tmp.parent().unwrap().join("origin").to_string_lossy()
    );

    // Fetch via relative path and short pin.
    let mut fetcher = SkillFetcher::with_cache_dir(canon_tmp.join("cache"));
    let fetched = fetcher
        .materialize(&git_src("./origin", Some("main"), None))
        .unwrap()
        .unwrap();
    assert_eq!(fetched.sha, pinned);
    assert_eq!(fetched.repo, "./origin");
    assert_eq!(
        fetched.checkout.parent().unwrap(),
        fetcher.repo_dir("./origin")
    );

    let expanded = SkillFetcher::with_cache_dir(canon_tmp.join("cache2"))
        .materialize(&git_src("./origin", Some(&pinned[..12]), None))
        .unwrap()
        .unwrap();
    assert_eq!(expanded.sha, pinned);

    // 2. Same relative path from two directories names two repos in one shared cache.
    let tmp2 = TempDir::new().unwrap();
    let base2 = canon(tmp2.path());
    let mut shas = std::collections::HashMap::new();
    for project in ["a", "b"] {
        let repo = base2.join(project).join("origin");
        fs::create_dir_all(&repo).unwrap();
        git(&["init", "-b", "main"], &repo);
        git(&["config", "user.email", "t@example.com"], &repo);
        git(&["config", "user.name", "Test"], &repo);
        write_skill(&repo, project, None);
        git(&["add", "-A"], &repo);
        git(&["commit", "-m", "first"], &repo);
        shas.insert(project, head(&repo));
    }
    let cache = base2.join("cache");
    let rel_src = git_src("./origin", Some("main"), None);
    for project in ["a", "b"] {
        std::env::set_current_dir(base2.join(project)).unwrap();
        SkillFetcher::with_cache_dir(&cache)
            .materialize(&rel_src)
            .unwrap();
    }
    std::env::set_current_dir(base2.join("a")).unwrap();
    let from_a = SkillFetcher::with_cache_dir(&cache)
        .offline(true)
        .materialize(&rel_src)
        .unwrap()
        .unwrap();
    assert_eq!(from_a.sha, shas["a"]);
    assert_eq!(
        fs::read_to_string(&from_a.path)
            .unwrap()
            .replace("\r\n", "\n"),
        skill_body("a")
    );

    std::env::set_current_dir(&orig).unwrap();
}

#[test]
fn resolve_records_provenance_refuses_collisions_and_skips_offline_uncached() {
    let tmp = TempDir::new().unwrap();
    let origin = make_origin(tmp.path());
    let local = write_skill(&tmp.path().join("mine"), "mine", None);

    let mut fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cache"));
    let refs = resolve_skills(
        &[
            SkillEntry::Path(local.to_string_lossy().into_owned()),
            SkillEntry::Git(git_src(origin.to_str().unwrap(), Some("main"), None)),
        ],
        tmp.path(),
        Some(&mut fetcher),
        &[],
    )
    .unwrap();
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].name, "mine");
    assert_eq!(refs[0].source_kind, "path");
    assert_eq!(refs[0].git_sha, None);
    assert_eq!(refs[1].name, "tdd");
    assert_eq!(refs[1].source_kind, "git");
    assert_eq!(refs[1].git_sha.as_deref(), Some(head(&origin).as_str()));
    assert_eq!(refs[1].git_repo.as_deref(), origin.to_str());

    // Name collision between local and git skill is refused.
    let colliding = write_skill(&tmp.path().join("dup"), "tdd", None);
    let mut fetcher2 = SkillFetcher::with_cache_dir(tmp.path().join("cache"));
    let err = resolve_skills(
        &[
            SkillEntry::Path(colliding.to_string_lossy().into_owned()),
            SkillEntry::Git(git_src(origin.to_str().unwrap(), Some("main"), None)),
        ],
        tmp.path(),
        Some(&mut fetcher2),
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("both declare name"));

    // Offline resolution skips uncached git source while keeping local skills.
    let mut offline_fetcher = SkillFetcher::with_cache_dir(tmp.path().join("cold")).offline(true);
    let refs_offline = resolve_skills(
        &[
            SkillEntry::Path(local.to_string_lossy().into_owned()),
            SkillEntry::Git(git_src(origin.to_str().unwrap(), Some("main"), None)),
        ],
        tmp.path(),
        Some(&mut offline_fetcher),
        &[],
    )
    .unwrap();
    assert_eq!(refs_offline.len(), 1);
    assert_eq!(refs_offline[0].name, "mine");
    assert!(!offline_fetcher.unresolved.is_empty());
}

#[test]
fn rmtree_clears_readonly_files() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("ro");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("pack.idx");
    fs::write(&file, "readonly").unwrap();
    let mut perms = fs::metadata(&file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&file, perms).unwrap();

    rmtree(&dir).unwrap();
    assert!(!dir.exists());
}
