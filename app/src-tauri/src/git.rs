use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use git2::{Delta, DiffOptions, Oid, Patch, Repository, Sort, StatusEntry, StatusOptions};

use base64::Engine;

use crate::error::{AppError, AppResult};
use crate::models::{
    ChangeSet, CommitInfo, ConflictFile, ConflictInfo, DiffHunk, DiffLine, FileChange, FileDiff,
    GitLogEntry, GitTagInfo, RemoteInfo, Repo, StashEntry, WorktreeInfo,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Build a `git` command that won't flash a console window on Windows.
fn git_cmd() -> Command {
    let cmd = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = cmd;
        cmd.creation_flags(CREATE_NO_WINDOW);
        return cmd;
    }
    #[allow(unreachable_code)]
    cmd
}

/// Normalize a path to a forward-slash string (used as both `path` and `id`).
fn norm(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// ---------- Per-repository operation lock ----------
//
// Two git processes writing to the same repository at once corrupt each other's
// work: a `fetch` racing a `pull` rewrites FETCH_HEAD mid-pull ("fatal: Cannot
// fast-forward to multiple branches"), both fight over ref locks ("cannot lock
// ref 'refs/remotes/origin/main'"), or loose-object writes fail ("fatal: failed
// to write object"). The UI can legitimately fire overlapping operations — e.g.
// Fetch All while a row's Pull is running, or a Git Board fetch while the
// Changes page pulls — so every write/network operation takes this lock and
// operations on the same repository run one after another, while different
// repositories still run fully in parallel.

type RepoLockMap = HashMap<String, std::sync::Arc<Mutex<()>>>;
static REPO_LOCKS: OnceLock<Mutex<RepoLockMap>> = OnceLock::new();

/// Lock key for `path`: the repository's *common* git dir, so linked worktrees
/// (which share refs and objects with their main checkout) serialize together.
/// Lower-cased on Windows, where paths are case-insensitive.
fn repo_lock_key(path: &Path) -> String {
    // A linked worktree's git dir (`.git/worktrees/<name>`) holds a `commondir`
    // file pointing (usually relatively) at the shared main `.git`.
    let dir = match Repository::open(path) {
        Ok(r) => {
            let gd = r.path().to_path_buf();
            match std::fs::read_to_string(gd.join("commondir")) {
                Ok(s) if !s.trim().is_empty() => gd.join(s.trim()),
                _ => gd,
            }
        }
        Err(_) => path.to_path_buf(),
    };
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let key = norm(&dir);
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// Run `f` while holding the operation lock for the repository at `path`.
/// Blocks (on the calling blocking-pool thread) until any other operation on the
/// same repository has finished.
pub fn with_repo_lock<T>(path: &Path, f: impl FnOnce() -> T) -> T {
    let lock = {
        let mut map = REPO_LOCKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(repo_lock_key(path)).or_default().clone()
    };
    // A panic inside a previous holder only poisons the guard; the repository
    // itself is fine, so keep going rather than wedging every later operation.
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

fn short_oid(oid: git2::Oid) -> String {
    let s = oid.to_string();
    s.chars().take(7).collect()
}

/// Compute live information for a repository at `path`.
pub fn repo_info(path: &Path, watched: bool, tags: Vec<String>) -> AppResult<Repo> {
    let repo = Repository::open(path)?;

    let head = repo.head().ok();
    let branch = match &head {
        Some(h) if h.is_branch() => h.shorthand().unwrap_or("HEAD").to_string(),
        Some(h) => h.target().map(short_oid).unwrap_or_else(|| "(detached)".into()),
        None => "(no commits)".into(),
    };

    let (ahead, behind) = ahead_behind(&repo).unwrap_or((0, 0));

    let remote_url = remote_url_of(&repo, "origin");
    let remote = remote_url.as_deref().map(clean_remote).unwrap_or_default();
    let provider = detect_provider(remote_url.as_deref().unwrap_or("")).to_string();

    let status = if is_dirty(&repo) { "dirty" } else { "clean" }.to_string();

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| norm(path));

    let id = norm(path);

    Ok(Repo {
        id: id.clone(),
        name,
        path: id,
        branch,
        remote,
        provider,
        status,
        ahead,
        behind,
        last_fetch: last_fetch(path),
        watched,
        tags,
    })
}

/// URL of remote `name`. libgit2 refuses to load a remote whose config it can't
/// parse — notably negative fetch refspecs such as `^refs/heads/Users/*`, which
/// git itself supports — so fall back to the raw `remote.<name>.url` setting
/// instead of treating the repository as having no remote.
fn remote_url_of(repo: &Repository, name: &str) -> Option<String> {
    match repo.find_remote(name) {
        Ok(remote) => remote.url().map(str::to_string),
        Err(_) => repo.config().ok()?.get_string(&format!("remote.{name}.url")).ok(),
    }
}

/// Full ref name of the upstream of `branch` (a full `refs/heads/…` name), e.g.
/// `refs/remotes/origin/main`; `None` when it has none. libgit2 can't resolve an
/// upstream on a remote it can't load (see `remote_url_of`), so ask git then.
fn upstream_of(repo: &Repository, branch: &str) -> Option<String> {
    match repo.branch_upstream_name(branch) {
        Ok(name) => name.as_str().map(str::to_string),
        Err(e) if e.code() == git2::ErrorCode::NotFound => None,
        Err(_) => {
            let short = branch.strip_prefix("refs/heads/")?;
            let dir = repo.workdir().unwrap_or_else(|| repo.path());
            let out = git_cmd()
                .arg("-C")
                .arg(dir)
                .args(["rev-parse", "--symbolic-full-name", &format!("{short}@{{upstream}}")])
                .stderr(Stdio::null())
                .output()
                .ok()?;
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (out.status.success() && !name.is_empty()).then_some(name)
        }
    }
}

fn ahead_behind(repo: &Repository) -> Option<(u32, u32)> {
    let head = repo.head().ok()?;
    if !head.is_branch() {
        return None;
    }
    let local = head.target()?;
    let upstream_name = upstream_of(repo, head.name()?)?;
    let upstream = repo.find_reference(&upstream_name).ok()?;
    let upstream_oid = upstream.target()?;
    let (a, b) = repo.graph_ahead_behind(local, upstream_oid).ok()?;
    Some((a as u32, b as u32))
}

fn is_dirty(repo: &Repository) -> bool {
    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .include_ignored(false)
        .exclude_submodules(true);
    match repo.statuses(Some(&mut opts)) {
        Ok(statuses) => !statuses.is_empty(),
        Err(_) => false,
    }
}

fn clean_remote(url: &str) -> String {
    let s = url.trim();
    // scp-like: git@host:owner/repo(.git)
    if let Some(rest) = s.strip_prefix("git@") {
        let replaced = rest.replacen(':', "/", 1);
        return replaced.trim_end_matches('/').trim_end_matches(".git").to_string();
    }
    let mut s = s;
    for p in ["https://", "http://", "ssh://", "git://"] {
        if let Some(r) = s.strip_prefix(p) {
            s = r;
            break;
        }
    }
    // strip an embedded "user@" before the first '/'
    if let (Some(at), Some(slash)) = (s.find('@'), s.find('/')) {
        if at < slash {
            s = &s[at + 1..];
        }
    }
    s.trim_end_matches('/').trim_end_matches(".git").to_string()
}

fn detect_provider(url: &str) -> &'static str {
    let u = url.to_lowercase();
    if u.contains("github.com") {
        "github"
    } else if u.contains("dev.azure.com") || u.contains("visualstudio.com") {
        "azure"
    } else {
        "other"
    }
}

fn last_fetch(path: &Path) -> Option<String> {
    let fetch_head = path.join(".git").join("FETCH_HEAD");
    let meta = std::fs::metadata(&fetch_head).ok()?;
    let modified = meta.modified().ok()?;
    Some(humanize_since(modified))
}

fn humanize_since(t: SystemTime) -> String {
    let secs = SystemTime::now()
        .duration_since(t)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3_600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86_400 {
        format!("{} h ago", secs / 3_600)
    } else if secs < 172_800 {
        "Yesterday".to_string()
    } else if secs < 604_800 {
        format!("{} d ago", secs / 86_400)
    } else {
        format!("{} w ago", secs / 604_800)
    }
}

// ---------- Discovery ----------

fn should_skip(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "node_modules"
                | "target"
                | "bin"
                | "obj"
                | "dist"
                | "build"
                | "vendor"
                | "packages"
                | "__pycache__"
        )
}

fn scan_dir(dir: &Path, depth: u32, max_depth: u32, out: &mut Vec<PathBuf>) {
    if depth > max_depth {
        return;
    }
    if dir.join(".git").exists() {
        out.push(dir.to_path_buf());
        return; // don't descend into a repository
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip(&name) {
            continue;
        }
        scan_dir(&p, depth + 1, max_depth, out);
    }
}

/// Discover repositories (directories containing `.git`) under the given roots.
pub fn scan(roots: &[PathBuf], max_depth: u32) -> Vec<String> {
    let mut found = Vec::new();
    for root in roots {
        if root.is_dir() {
            scan_dir(root, 0, max_depth, &mut found);
        }
    }
    found.sort();
    found.dedup();
    found.iter().map(|p| norm(p)).collect()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Curated set of common developer roots that actually exist on this machine.
/// Used for a first-run scan so the user sees real repositories immediately.
pub fn default_scan_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir() {
        for name in [
            "source/repos",
            "Projects",
            "projects",
            "git",
            "dev",
            "code",
            "repos",
            "GitHub",
            "src",
            "work",
        ] {
            let p = home.join(name);
            if p.is_dir() {
                roots.push(p);
            }
        }
    }
    for p in [
        r"D:\GitHub",
        r"C:\GitHub",
        r"D:\source\repos",
        r"D:\repos",
        r"D:\dev",
        r"D:\work",
        r"C:\source\repos",
    ] {
        let pb = PathBuf::from(p);
        if pb.is_dir() {
            roots.push(pb);
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

// ---------- Network operations (system git) ----------

/// Extra attempts after a transient ref-lock collision with another Git process
/// (e.g. an editor's background fetch). Each attempt is a full network round
/// trip, so keep this small.
const REF_LOCK_RETRIES: u32 = 2;

/// Run a git command that fetches from a remote (`fetch`, `pull`), retrying once
/// a failure a second attempt can fix has been dealt with: a prune that tripped
/// over refs differing only in case (see `prune_case_variant_refs`), or a ref
/// lock briefly held by another Git process. Never retries once the command has
/// left a merge/rebase in progress (a conflicted pull).
fn run_fetching_git(path: &Path, args: &[&str]) -> AppResult<std::process::Output> {
    let was_in_progress = merge_or_rebase_in_progress(path);
    let mut pruned_case_variants = false;
    let mut lock_retries = 0;
    loop {
        let output = git_cmd().arg("-C").arg(path).args(args).output()?;
        if output.status.success() || (!was_in_progress && merge_or_rebase_in_progress(path)) {
            return Ok(output);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !pruned_case_variants && prune_case_variant_refs(path, &stderr) {
            pruned_case_variants = true;
        } else if lock_retries < REF_LOCK_RETRIES && is_remote_ref_lock_contention(&stderr) {
            lock_retries += 1;
            std::thread::sleep(Duration::from_millis(500 * u64::from(lock_retries)));
        } else {
            return Ok(output);
        }
    }
}

/// `run_fetching_git`, mapping a failure to git's error output.
fn run_fetching(path: &Path, args: &[&str]) -> AppResult<()> {
    let output = run_fetching_git(path, args)?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(AppError::msg(if err.is_empty() {
        format!("git {} failed", args.join(" "))
    } else {
        err
    }))
}

/// Whether a merge or rebase is in progress — what a pull that stopped on
/// conflicts leaves behind. Read from the repository rather than git's output,
/// which is localized.
fn merge_or_rebase_in_progress(path: &Path) -> bool {
    use git2::RepositoryState as S;
    Repository::open(path).is_ok_and(|repo| {
        matches!(
            repo.state(),
            S::Merge | S::Rebase | S::RebaseInteractive | S::RebaseMerge | S::ApplyMailboxOrRebase
        )
    })
}

/// Since Git 2.44, `fetch --prune` deletes every stale remote-tracking ref in a
/// single ref transaction. On a case-insensitive file system, refs whose names
/// differ only in case (common on Azure DevOps: `Users/me/x` next to
/// `users/me/x`) share one lock file, so when two of them are stale the
/// transaction locks itself out ("cannot lock ref … File exists") and every
/// fetch and pull fails the same way, however often it's retried.
///
/// When git's error names such a ref, prune its remote here instead, never
/// deleting two case variants in one transaction, so a retry has nothing left
/// to trip over. Staleness is decided against `git ls-remote` with the remote's
/// fetch refspecs, as git's own prune does, so live refs are never removed.
/// Returns whether anything was pruned.
fn prune_case_variant_refs(path: &Path, git_stderr: &str) -> bool {
    let Ok(repo) = Repository::open(path) else {
        return false;
    };
    if !repo.config().and_then(|c| c.get_bool("core.ignorecase")).unwrap_or(false) {
        return false;
    }
    let tracking = remote_tracking_refs(path);
    // Ref names are never translated, so this works whatever git's UI language.
    let implicated: Vec<&str> = case_variant_groups(&tracking)
        .into_iter()
        .flatten()
        .filter(|name| git_stderr.contains(name))
        .collect();
    if implicated.is_empty() {
        return false;
    }
    let Ok(remotes) = repo.remotes() else {
        return false;
    };
    let mut stale = Vec::new();
    for name in remotes.iter().flatten() {
        let Ok(remote) = repo.find_remote(name) else {
            continue;
        };
        let specs: Vec<git2::Refspec> = remote
            .refspecs()
            .filter(|s| matches!(s.direction(), git2::Direction::Fetch))
            // Also skips negative (`^…`) refspecs.
            .filter(|s| s.src().is_some_and(|src| src.starts_with("refs/")))
            .collect();
        if !implicated.iter().any(|r| specs.iter().any(|s| s.dst_matches(r))) {
            continue;
        }
        match stale_tracking_refs(path, name, &specs, &tracking) {
            Some(refs) => stale.extend(refs),
            None => return false,
        }
    }
    delete_refs_case_safely(path, &stale)
}

/// Remote-tracking refs as git lists them, excluding symbolic refs such as
/// `refs/remotes/origin/HEAD`.
fn remote_tracking_refs(path: &Path) -> Vec<String> {
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["for-each-ref", "--format=%(refname)%09%(symref)", "refs/remotes/"])
        .output();
    match output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(_, symref)| symref.is_empty())
            .map(|(name, _)| name.to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// Groups of names that differ only in letter case (groups of two or more).
fn case_variant_groups(names: &[String]) -> Vec<Vec<&str>> {
    let mut groups: HashMap<String, Vec<&str>> = HashMap::new();
    for name in names {
        groups.entry(name.to_lowercase()).or_default().push(name);
    }
    groups.into_values().filter(|g| g.len() > 1).collect()
}

/// The refs among `tracking` that `remote`'s fetch refspecs map to a ref the
/// remote no longer has — what `git fetch --prune` would delete. `None` when the
/// remote can't be listed (offline, authentication).
fn stale_tracking_refs(
    path: &Path,
    remote: &str,
    specs: &[git2::Refspec],
    tracking: &[String],
) -> Option<Vec<String>> {
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["ls-remote", "--refs", remote])
        .args(specs.iter().filter_map(|s| s.src()))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    let advertised: HashSet<&str> = listing
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .collect();
    let is_stale = |name: &str| {
        let mut matching = specs.iter().filter(|s| s.dst_matches(name)).peekable();
        matching.peek().is_some()
            && matching.all(|s| {
                s.rtransform(name)
                    .ok()
                    .and_then(|src| src.as_str().map(|src| !advertised.contains(src)))
                    .unwrap_or(false)
            })
    };
    Some(tracking.iter().filter(|name| is_stale(name)).cloned().collect())
}

/// Delete `refs` with `git update-ref`, never two case variants of one name in
/// the same transaction (see `prune_case_variant_refs`). Returns whether any
/// were deleted.
fn delete_refs_case_safely(path: &Path, refs: &[String]) -> bool {
    use std::io::Write;
    let mut deleted = false;
    for round in case_safe_rounds(refs) {
        let input: String = round.iter().map(|r| format!("delete {r}\n")).collect();
        let ok = git_cmd()
            .arg("-C")
            .arg(path)
            .args(["update-ref", "--no-deref", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(input.as_bytes())?;
                }
                child.wait()
            })
            .is_ok_and(|status| status.success());
        if !ok {
            break;
        }
        deleted = true;
    }
    deleted
}

/// Split `names` into rounds that never hold two names differing only in case.
fn case_safe_rounds(names: &[String]) -> Vec<Vec<&str>> {
    let mut rounds: Vec<Vec<&str>> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for name in names {
        let n = seen.entry(name.to_lowercase()).or_insert(0);
        if rounds.len() <= *n {
            rounds.push(Vec::new());
        }
        rounds[*n].push(name);
        *n += 1;
    }
    rounds
}

fn is_remote_ref_lock_contention(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("refs/remotes/")
        && (error.contains("cannot lock ref")
            || error.contains("could not lock ref")
            || (error.contains("unable to create")
                && error.contains(".lock")
                && error.contains("file exists")))
}

/// Fetch the current branch's remote. Prunes remote-tracking branches that were
/// deleted on the server (like GitHub Desktop) so branch lists don't keep
/// offering branches that no longer exist. Local branches are never touched.
pub fn fetch(path: &Path) -> AppResult<()> {
    run_fetching(path, &["fetch", "--prune"])
}

/// Fetch the current branch's remote, pruning stale remote-tracking branches.
pub fn fetch_prune(path: &Path) -> AppResult<()> {
    run_fetching(path, &["fetch", "--prune"])
}

/// Fetch every configured remote (pruning deleted branches, see `fetch`).
pub fn fetch_all(path: &Path) -> AppResult<()> {
    run_fetching(path, &["fetch", "--all", "--prune"])
}

/// Push the current branch to its upstream. When the branch has no upstream
/// yet, publish it to `origin` and set tracking (`-u origin <branch>`).
pub fn push(path: &Path) -> AppResult<()> {
    let repo = Repository::open(path)?;
    let head = repo.head()?;
    if !head.is_branch() {
        return Err(AppError::msg("Not on a branch — cannot push a detached HEAD."));
    }
    let branch = head.shorthand().unwrap_or("HEAD").to_string();
    let has_upstream = head.name().and_then(|n| upstream_of(&repo, n)).is_some();

    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path).arg("push");
    if !has_upstream {
        cmd.args(["-u", "origin", &branch]);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Pull the current branch from its upstream. `rebase` false uses `--ff-only`
/// (avoids surprise merge commits, matching the default Pull button); `rebase`
/// true replays local commits on top instead (`git pull --rebase`), which can
/// leave a rebase in progress on conflicts (handled by the conflict resolver).
pub fn pull(path: &Path, rebase: bool) -> AppResult<()> {
    let was_in_progress = merge_or_rebase_in_progress(path);
    // `--prune` is passed through to the fetch step so deleted remote branches
    // drop out of branch lists here too (see `fetch`).
    let strategy = if rebase { "--rebase" } else { "--ff-only" };
    let output = run_fetching_git(path, &["pull", "--prune", strategy])?;
    pull_result(path, &output, was_in_progress)
}

/// Pull from an explicit `remote`/`branch` instead of the tracked upstream
/// (`git pull <remote> <branch>`). Merges or rebases per the user's git config;
/// conflicts are left in progress for the resolver, as with `pull`.
pub fn pull_from(path: &Path, remote: &str, branch: &str) -> AppResult<()> {
    let remote = remote.trim();
    let branch = branch.trim();
    if remote.is_empty() || branch.is_empty() {
        return Err(AppError::msg("Enter a remote and a branch."));
    }
    let was_in_progress = merge_or_rebase_in_progress(path);
    let output = run_fetching_git(path, &["pull", remote, branch])?;
    pull_result(path, &output, was_in_progress)
}

/// Map a finished `git pull` to a result. A pull that stopped on conflicts left
/// its merge/rebase in progress on purpose — not an error: the caller refreshes
/// ConflictInfo and the UI opens the conflict resolver.
fn pull_result(path: &Path, output: &std::process::Output, was_in_progress: bool) -> AppResult<()> {
    if output.status.success() || (!was_in_progress && merge_or_rebase_in_progress(path)) {
        return Ok(());
    }
    Err(AppError::msg(pull_error_message(
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )))
}

/// User-facing message for a failed pull.
fn pull_error_message(stdout: &str, stderr: &str) -> String {
    let err = stderr.trim();
    // git prints "Not possible to fast-forward", "Diverging branches can't be
    // fast-forwarded" or "… reconcile divergent branches", so match ignoring case.
    let lower = err.to_ascii_lowercase();
    if lower.contains("not possible to fast-forward")
        || lower.contains("diverging branches")
        || lower.contains("divergent branches")
    {
        "Local and remote have diverged, so this pull can't fast-forward. Use Pull (Rebase), \
         or merge the remote branch, then try again."
            .to_string()
    } else if !err.is_empty() {
        err.to_string()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        "Pull failed.".to_string()
    }
}

/// Push the current branch to an explicit `remote`/`branch` (`git push <remote>
/// HEAD:<branch>`), setting it as the upstream.
pub fn push_to(path: &Path, remote: &str, branch: &str) -> AppResult<()> {
    let remote = remote.trim();
    let branch = branch.trim();
    if remote.is_empty() || branch.is_empty() {
        return Err(AppError::msg("Enter a remote and a branch."));
    }
    run_git(path, &["push", "-u", remote, &format!("HEAD:{branch}")])
}

/// Merge `branch` into the current branch (`git merge --no-edit <branch>`).
/// When the merge results in conflicts, this is NOT treated as a hard error —
/// the merge is left in-progress (MERGE_HEAD + conflict markers written to the
/// working tree) for the conflict resolver to handle, matching how `pull`
/// leaves a diverged branch for the user rather than failing silently.
pub fn merge_branch(path: &Path, branch: &str) -> AppResult<()> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err(AppError::msg("Choose a branch to merge."));
    }
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["merge", "--no-edit", branch])
        .output()?;
    if !output.status.success() {
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        if out.contains("CONFLICT") || out.contains("Automatic merge failed") {
            // Left in-progress on purpose — the caller refreshes ConflictInfo.
            return Ok(());
        }
        let msg = if !err.trim().is_empty() {
            err.trim().to_string()
        } else if !out.trim().is_empty() {
            out.trim().to_string()
        } else {
            format!("Merge of \"{branch}\" failed.")
        };
        return Err(AppError::msg(msg));
    }
    Ok(())
}

/// Rebase the current branch onto `onto` (`git rebase <onto>`). Like
/// `merge_branch`, a conflicting rebase is left in-progress rather than
/// treated as an error — the conflict resolver handles it (`kind` reports
/// "rebase").
pub fn rebase_branch(path: &Path, onto: &str) -> AppResult<()> {
    let onto = onto.trim();
    if onto.is_empty() {
        return Err(AppError::msg("Choose a branch to rebase onto."));
    }
    let output = git_cmd().arg("-C").arg(path).args(["rebase", onto]).output()?;
    if !output.status.success() {
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        if out.contains("CONFLICT") || err.contains("CONFLICT") || out.contains("could not apply") {
            return Ok(());
        }
        let msg = if !err.trim().is_empty() {
            err.trim().to_string()
        } else if !out.trim().is_empty() {
            out.trim().to_string()
        } else {
            format!("Rebase onto \"{onto}\" failed.")
        };
        return Err(AppError::msg(msg));
    }
    Ok(())
}

/// Delete a branch on the `origin` remote (`git push origin --delete <branch>`).
pub fn delete_remote_branch(path: &Path, branch: &str) -> AppResult<()> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err(AppError::msg("Choose a branch to delete."));
    }
    run_git(path, &["push", "origin", "--delete", branch])
}

// ===================== Merge-conflict resolution =====================

/// Run a git subcommand at `path`, mapping a non-zero exit to its stderr.
fn run_git(path: &Path, args: &[&str]) -> AppResult<()> {
    run_git_env(path, args, &[])
}

fn run_git_env(path: &Path, args: &[&str], env: &[(&str, &str)]) -> AppResult<()> {
    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(AppError::msg(if err.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            err
        }));
    }
    Ok(())
}

/// Conflicted paths from the index (sorted, deduped, forward slashes).
fn conflicted_files(repo: &Repository) -> Vec<String> {
    let mut files = Vec::new();
    if let Ok(index) = repo.index() {
        if let Ok(conflicts) = index.conflicts() {
            for c in conflicts.flatten() {
                let entry = c.our.or(c.their).or(c.ancestor);
                if let Some(e) = entry {
                    let p = String::from_utf8_lossy(&e.path).replace('\\', "/");
                    if !files.contains(&p) {
                        files.push(p);
                    }
                }
            }
        }
    }
    files.sort();
    files
}

/// Extract the branch name from a "Merge branch 'X'" / "Merge remote-tracking
/// branch 'origin/X'" message line.
fn parse_merge_branch(msg: &str) -> Option<String> {
    let start = msg.find('\'')? + 1;
    let rest = &msg[start..];
    let end = rest.find('\'')?;
    let name = &rest[..end];
    Some(name.rsplit('/').next().unwrap_or(name).to_string())
}

/// Best-effort human label for the "theirs" side of an in-progress operation.
fn theirs_label(git_dir: &Path, kind: &str) -> String {
    let read_first = |rel: &str| -> Option<String> {
        std::fs::read_to_string(git_dir.join(rel))
            .ok()
            .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
            .filter(|s| !s.is_empty())
    };
    match kind {
        "rebase" => read_first("rebase-merge/head-name")
            .map(|s| s.rsplit('/').next().unwrap_or(&s).to_string())
            .unwrap_or_else(|| "rebase".to_string()),
        "cherry-pick" => read_first("CHERRY_PICK_HEAD")
            .map(|s| s.chars().take(7).collect())
            .unwrap_or_else(|| "cherry-pick".to_string()),
        "revert" => read_first("REVERT_HEAD")
            .map(|s| s.chars().take(7).collect())
            .unwrap_or_else(|| "revert".to_string()),
        _ => {
            if let Some(msg) = read_first("MERGE_MSG") {
                if let Some(name) = parse_merge_branch(&msg) {
                    return name;
                }
            }
            read_first("MERGE_HEAD")
                .map(|s| s.chars().take(7).collect())
                .unwrap_or_else(|| "incoming".to_string())
        }
    }
}

/// Inspect a repo for an in-progress merge/rebase/cherry-pick/revert that left
/// conflicts. `kind` is "none" when the index has no conflicts.
pub fn conflict_state(path: &Path) -> AppResult<ConflictInfo> {
    let repo = Repository::open(path)?;
    let git_dir = repo.path().to_path_buf();
    let files = conflicted_files(&repo);

    let kind = if git_dir.join("MERGE_HEAD").exists() {
        "merge"
    } else if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        "rebase"
    } else if git_dir.join("CHERRY_PICK_HEAD").exists() {
        "cherry-pick"
    } else if git_dir.join("REVERT_HEAD").exists() {
        "revert"
    } else if files.is_empty() {
        "none"
    } else {
        "merge"
    };

    let ours = repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().map(|s| s.to_string()))
        .unwrap_or_else(|| "HEAD".to_string());
    let theirs = theirs_label(&git_dir, kind);

    Ok(ConflictInfo {
        kind: kind.to_string(),
        ours,
        theirs,
        files,
    })
}

/// Read the three sides + the working-tree (marker) content of a conflicted file.
pub fn conflict_file(path: &Path, file: &str) -> AppResult<ConflictFile> {
    let repo = Repository::open(path)?;
    let index = repo.index()?;
    let target = file.replace('\\', "/");

    let read_blob = |entry: &Option<git2::IndexEntry>| -> (String, bool) {
        if let Some(e) = entry {
            if let Ok(blob) = repo.find_blob(e.id) {
                if blob.is_binary() {
                    return (String::new(), true);
                }
                return (String::from_utf8_lossy(blob.content()).to_string(), false);
            }
        }
        (String::new(), false)
    };

    let (mut base, mut ours, mut theirs, mut binary) =
        (String::new(), String::new(), String::new(), false);
    if let Ok(conflicts) = index.conflicts() {
        for c in conflicts.flatten() {
            let p = c
                .our
                .as_ref()
                .or(c.their.as_ref())
                .or(c.ancestor.as_ref())
                .map(|e| String::from_utf8_lossy(&e.path).replace('\\', "/"));
            if p.as_deref() == Some(target.as_str()) {
                let (b, bb) = read_blob(&c.ancestor);
                let (o, ob) = read_blob(&c.our);
                let (t, tb) = read_blob(&c.their);
                base = b;
                ours = o;
                theirs = t;
                binary = bb || ob || tb;
                break;
            }
        }
    }
    let merged = if binary {
        String::new()
    } else {
        std::fs::read_to_string(path.join(&target)).unwrap_or_default()
    };
    Ok(ConflictFile {
        path: target,
        base,
        ours,
        theirs,
        merged,
        binary,
    })
}

/// Resolve a conflicted file by taking one whole side ("ours"|"theirs"), then stage it.
pub fn resolve_conflict_side(path: &Path, file: &str, side: &str) -> AppResult<()> {
    let flag = if side == "theirs" { "--theirs" } else { "--ours" };
    run_git(path, &["checkout", flag, "--", file])?;
    run_git(path, &["add", "--", file])
}

/// Resolve a conflicted file with explicit merged content, then stage it.
pub fn resolve_conflict_content(path: &Path, file: &str, content: &str) -> AppResult<()> {
    std::fs::write(path.join(file), content)
        .map_err(|e| AppError::msg(format!("Couldn't write {file}: {e}")))?;
    run_git(path, &["add", "--", file])
}

/// Abort the in-progress merge/rebase/cherry-pick/revert, restoring the prior state.
pub fn conflict_abort(path: &Path, kind: &str) -> AppResult<()> {
    let op = match kind {
        "rebase" => "rebase",
        "cherry-pick" => "cherry-pick",
        "revert" => "revert",
        _ => "merge",
    };
    run_git(path, &[op, "--abort"])
}

/// Finish the in-progress operation once all conflicts are resolved (staged).
pub fn conflict_continue(path: &Path, kind: &str) -> AppResult<()> {
    let env = [("GIT_EDITOR", "true"), ("GIT_SEQUENCE_EDITOR", "true")];
    match kind {
        "rebase" => run_git_env(path, &["rebase", "--continue"], &env),
        "cherry-pick" => run_git_env(path, &["cherry-pick", "--continue"], &env),
        "revert" => run_git_env(path, &["revert", "--continue"], &env),
        // A merge is completed by committing the prepared MERGE_MSG.
        _ => run_git(path, &["commit", "--no-edit"]),
    }
}

fn repo_name_from_url(url: &str) -> String {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("repository")
        .trim_end_matches(".git")
        .to_string()
}

/// Clone `url` into `parent_dir`, returning the new repository directory.
pub fn clone(url: &str, parent_dir: &Path) -> AppResult<PathBuf> {
    let output = git_cmd()
        .arg("clone")
        .arg(url)
        .current_dir(parent_dir)
        .output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(parent_dir.join(repo_name_from_url(url)))
}

/// Resolve the working-directory root of the repository containing `path`.
/// Accepts the repo root or any subfolder; errors clearly when `path` is not
/// inside a Git repository. The returned path is normalized (no trailing
/// separator) so it matches paths produced by discovery scans.
pub fn resolve_repo_root(path: &Path) -> AppResult<PathBuf> {
    if !path.exists() {
        return Err(AppError::msg("That folder no longer exists."));
    }
    let repo = Repository::discover(path)
        .map_err(|_| AppError::msg("That folder is not a Git repository."))?;
    match repo.workdir() {
        // `components().collect()` strips any trailing separator from workdir().
        Some(wd) => Ok(wd.components().collect::<PathBuf>()),
        None => Err(AppError::msg("Bare repositories are not supported.")),
    }
}

/// List branch names for the repository at `path`: local branches plus
/// remote-tracking branches (with their remote prefix stripped, e.g.
/// `origin/feature/x` -> `feature/x`), deduplicated and sorted. This matches
/// GitHub Desktop, where a freshly cloned repo still lists every branch even
/// though only the default one exists locally. Checking out a remote-only name
/// works because `git checkout <name>` auto-creates a local tracking branch.
pub fn list_branches(path: &Path) -> AppResult<Vec<String>> {
    use std::collections::BTreeSet;
    let repo = Repository::open(path)?;
    let mut names: BTreeSet<String> = BTreeSet::new();

    for item in repo.branches(Some(git2::BranchType::Local))? {
        let (branch, _) = item?;
        if let Some(name) = branch.name()? {
            names.insert(name.to_string());
        }
    }

    for item in repo.branches(Some(git2::BranchType::Remote))? {
        let (branch, _) = item?;
        if let Some(full) = branch.name()? {
            // Strip the leading "<remote>/" segment; skip the symbolic HEAD ref.
            if let Some((_, rest)) = full.split_once('/') {
                if rest != "HEAD" && !rest.is_empty() {
                    names.insert(rest.to_string());
                }
            }
        }
    }

    Ok(names.into_iter().collect())
}

/// Check out an existing local branch in the repository at `path`.
///
/// When `stash` is true, the current working-tree changes (including untracked
/// files) are stashed before switching — tagged with the branch they were left
/// on — so they stay behind on that branch (GitHub Desktop's "Leave my changes
/// on <branch>"). When false, uncommitted changes are carried to the target by
/// git's default checkout ("Bring my changes"). After switching, a change set
/// previously left on the target branch is auto-restored when the working tree
/// is clean, so returning to a branch brings its stashed work back.
pub fn checkout(path: &Path, branch: &str, stash: bool) -> AppResult<()> {
    if stash {
        let current = head_branch_name(path).unwrap_or_default();
        let msg = format!("{AUTOSTASH_TAG}{current}");
        let output = git_cmd()
            .arg("-C")
            .arg(path)
            .args(["stash", "push", "--include-untracked", "-m", &msg])
            .output()?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            let out = String::from_utf8_lossy(&output.stdout);
            // "nothing to stash" is not a real failure — just proceed to switch.
            if !err.contains("No local changes") && !out.contains("No local changes") {
                return Err(AppError::msg(err.trim().to_string()));
            }
        }
    }

    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["checkout", branch])
        .output()?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        // "Bring my changes": git's plain checkout refuses when a locally
        // modified file also differs between branches ("would be overwritten
        // by checkout"). Carry the changes over by stashing, switching, then
        // popping so they are merged onto the target (GitHub Desktop behavior).
        if !stash && err.contains("would be overwritten by checkout") {
            return checkout_carry_via_stash(path, branch);
        }
        return Err(AppError::msg(err.trim().to_string()));
    }

    restore_autostash(path, branch);
    Ok(())
}

/// Carry the working-tree changes to `branch` when a plain checkout is refused
/// because locally modified files differ between branches. Stashes (including
/// untracked files), switches, then pops the stash so the changes are merged
/// onto the target branch. A pop conflict is left in the working tree for the
/// user to resolve rather than being treated as an error.
fn checkout_carry_via_stash(path: &Path, branch: &str) -> AppResult<()> {
    let stash_out = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", "push", "--include-untracked"])
        .output()?;
    if !stash_out.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&stash_out.stderr).trim().to_string(),
        ));
    }

    let checkout_out = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["checkout", branch])
        .output()?;
    if !checkout_out.status.success() {
        // Restore the working tree to its prior state before surfacing the error.
        let _ = git_cmd().arg("-C").arg(path).args(["stash", "pop"]).output();
        return Err(AppError::msg(
            String::from_utf8_lossy(&checkout_out.stderr).trim().to_string(),
        ));
    }

    let pop_out = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", "pop"])
        .output()?;
    if !pop_out.status.success() {
        let err = String::from_utf8_lossy(&pop_out.stderr);
        // A merge conflict on pop means the changes were carried over but need
        // manual resolution — that is expected, not a failure. Any other error
        // is surfaced.
        if !err.contains("conflict") && !err.contains("CONFLICT") {
            return Err(AppError::msg(err.trim().to_string()));
        }
    }

    Ok(())
}

/// Prefix used to tag DevCenter-created "leave my changes" stashes so they can
/// be recognized and auto-restored when the user returns to that branch.
const AUTOSTASH_TAG: &str = "DevCenter autostash @ ";

/// The short name of the currently checked-out branch, if HEAD is on a branch.
fn head_branch_name(path: &Path) -> Option<String> {
    let repo = Repository::open(path).ok()?;
    let head = repo.head().ok()?;
    if head.is_branch() {
        head.shorthand().map(|s| s.to_string())
    } else {
        None
    }
}

/// Pop a DevCenter-tagged stash that was left on `branch`, if the working tree is
/// currently clean. Best-effort: any failure is ignored so the stash is never
/// lost (the user can still restore it manually).
fn restore_autostash(path: &Path, branch: &str) {
    if let Ok(repo) = Repository::open(path) {
        if is_dirty(&repo) {
            return; // carried changes present — don't risk a conflicting pop
        }
    }
    let wanted = format!("{AUTOSTASH_TAG}{branch}");
    let list = match git_cmd().arg("-C").arg(path).args(["stash", "list"]).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return,
    };
    // Each line looks like: "stash@{0}: On <branch>: DevCenter autostash @ <branch>"
    for line in list.lines() {
        if let Some((refname, rest)) = line.split_once(':') {
            if rest.trim_end().ends_with(&wanted) {
                let _ = git_cmd()
                    .arg("-C")
                    .arg(path)
                    .args(["stash", "pop", refname.trim()])
                    .output();
                return;
            }
        }
    }
}

/// Create a new branch named `name`, starting from `base`, and check it out, in
/// the repository at `path`. Delegates to system `git checkout -b <name> <base>`
/// so the new branch starts at the base branch's tip and the working tree is
/// updated. When `base` is empty the new branch starts from the current HEAD.
/// Surfaces git's own error (e.g. invalid name, branch already exists, or a
/// dirty working tree that would conflict).
pub fn create_branch(path: &Path, name: &str, base: &str) -> AppResult<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::msg("Branch name is required.".to_string()));
    }
    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path).args(["checkout", "-b", name]);
    let base = base.trim();
    if !base.is_empty() {
        cmd.arg(base);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Rename branch `old` to `new` in the repository at `path`. Delegates to system
/// `git branch -m <old> <new>` (works for the current branch too). Surfaces
/// git's own error (e.g. invalid name or a destination that already exists).
pub fn rename_branch(path: &Path, old: &str, new: &str) -> AppResult<()> {
    let new = new.trim();
    if new.is_empty() {
        return Err(AppError::msg("Branch name is required.".to_string()));
    }
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["branch", "-m", old, new])
        .output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Delete the local branch `name` in the repository at `path`. Uses `git branch
/// -d` (safe; refuses to delete a branch with unmerged commits) unless `force`
/// is set, which uses `-D`. The currently checked-out branch cannot be deleted —
/// git surfaces a clear error in that case.
pub fn delete_branch(path: &Path, name: &str, force: bool) -> AppResult<()> {
    let flag = if force { "-D" } else { "-d" };
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["branch", flag, name])
        .output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    // The local branch is gone, but its remote-tracking ref (e.g. `origin/<name>`)
    // lingers until a prune — and because the branch list merges local and
    // remote-tracking names, the just-deleted branch would keep showing in the
    // switch dropdown. Drop those stale local tracking refs so it disappears
    // immediately. Best-effort: a later fetch restores the ref if the branch
    // still exists on the remote.
    prune_local_tracking_refs(path, name);
    Ok(())
}

/// Delete local remote-tracking references (`refs/remotes/<remote>/<name>`) for a
/// branch name, across every remote. Best-effort — any error is ignored.
fn prune_local_tracking_refs(path: &Path, name: &str) {
    let repo = match Repository::open(path) {
        Ok(r) => r,
        Err(_) => return,
    };
    let remotes = match repo.remotes() {
        Ok(r) => r,
        Err(_) => return,
    };
    for remote in remotes.iter().flatten() {
        let refname = format!("refs/remotes/{remote}/{name}");
        if let Ok(mut r) = repo.find_reference(&refname) {
            let _ = r.delete();
        }
    }
}

/// Whether Git has a credential helper configured for `url`.
///
/// `git credential fill` only performs a browser sign-in when a helper (Git
/// Credential Manager, `osxkeychain`, `libsecret`, …) is configured. With no
/// helper, Git falls back to an interactive terminal prompt, which in a GUI app
/// either blocks until the timeout or dies with an opaque error. Checking first
/// lets us fail immediately with an explanation instead.
pub fn has_credential_helper(url: &str) -> bool {
    let out = git_cmd()
        .args(["config", "--get-urlmatch", "credential.helper", url])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match out {
        // A helper explicitly set to the empty string resets the list, meaning
        // "no helper" — treat that the same as unconfigured.
        Ok(o) => o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty(),
        Err(_) => false,
    }
}

/// The platform-specific advice shown when no credential helper is available.
/// Git Credential Manager ships with Git for Windows and is a common install on
/// macOS, but on Linux nothing is configured out of the box.
#[cfg(target_os = "linux")]
const NO_HELPER_HINT: &str = "Git has no credential helper configured, so browser sign-in isn't \
     available. Install Git Credential Manager (https://aka.ms/gcm) and run \
     `git-credential-manager configure`, or install `git-credential-libsecret` and run \
     `git config --global credential.helper libsecret`. Otherwise paste a token below.";

/// The platform-specific advice shown when no credential helper is available.
#[cfg(not(target_os = "linux"))]
const NO_HELPER_HINT: &str = "Git has no credential helper configured, so browser sign-in isn't \
     available. Install Git Credential Manager (https://aka.ms/gcm), or paste a token below.";

/// Retrieve a credential for `url` from Git Credential Manager via
/// `git credential fill` — the same mechanism Git uses for clone/fetch. If GCM
/// has a cached credential (e.g. from a previous clone) it returns immediately;
/// otherwise GCM launches its interactive browser sign-in. The wait is bounded
/// by a timeout so an unfinished sign-in can never hang the app, and the child
/// is killed on timeout so no stray git/GCM process is left behind.
///
/// `url` should be the collection URL (e.g. `https://dev.azure.com/myorg` or
/// `https://github.com`); the host and path are passed to the helper with
/// `useHttpPath=true` so GCM can disambiguate per-organization Azure DevOps
/// credentials.
pub fn credential_fill(url: &str) -> AppResult<(String, String)> {
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::Duration;

    // Split "https://host/path" into host and (optional) path.
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h.to_string(), p.trim_end_matches('/').to_string()),
        None => (rest.to_string(), String::new()),
    };

    // Bail out before spawning anything if there's nothing that can sign us in.
    // This is the common case on Linux, where GCM isn't installed by default.
    let probe_url = if path.is_empty() {
        format!("https://{host}")
    } else {
        format!("https://{host}/{path}")
    };
    if !has_credential_helper(&probe_url) {
        return Err(AppError::msg(NO_HELPER_HINT));
    }

    let mut child = git_cmd()
        .args(["-c", "credential.useHttpPath=true", "credential", "fill"])
        // Never let Git fall back to its own terminal prompt: there is no
        // console attached to the app, so a prompt would block until the
        // timeout below (or read EOF and fail with a cryptic message).
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        // git credential protocol: a blank line terminates the request.
        let mut req = format!("protocol=https\nhost={host}\n");
        if !path.is_empty() {
            req.push_str(&format!("path={path}\n"));
        }
        req.push('\n');
        let _ = stdin.write_all(req.as_bytes());
        // stdin is dropped here, closing the pipe so git proceeds.
    }

    // Drain stderr on its own thread: the helper can be chatty and a full pipe
    // would deadlock the child. The text is kept for the error message.
    let stderr_handle = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = se.read_to_end(&mut buf);
            buf
        })
    });

    // Share the child so the waiter thread can read output while we retain the
    // ability to kill it on timeout.
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    let waiter = std::sync::Arc::clone(&child);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut status_ok = false;
        if let Ok(mut c) = waiter.lock() {
            use std::io::Read;
            if let Some(mut so) = c.stdout.take() {
                let _ = so.read_to_end(&mut out);
            }
            status_ok = c.wait().map(|s| s.success()).unwrap_or(false);
        }
        let _ = tx.send((status_ok, out));
    });

    let (ok, stdout) = match rx.recv_timeout(Duration::from_secs(180)) {
        Ok(v) => v,
        Err(_) => {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
            return Err(AppError::msg(
                "Timed out waiting for Git sign-in. Complete the browser prompt and retry, or paste a token.",
            ));
        }
    };

    if !ok {
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default();
        // Git reports a helper binary it can't launch as "... is not a git
        // command" or a shell "command not found" — the same dead end as having
        // no helper at all. Match narrowly so ordinary provider errors (e.g.
        // "repository not found") don't get the wrong advice.
        let missing_helper = stderr.contains("is not a git command")
            || stderr.contains("command not found")
            || (stderr.contains("credential-") && stderr.contains("No such file or directory"));
        if missing_helper {
            return Err(AppError::msg(NO_HELPER_HINT));
        }
        // Git only asks the user directly once every helper declined to supply a
        // credential; with no terminal attached (GIT_TERMINAL_PROMPT=0) that is
        // reported as "unable to get password from user". The helper exists but
        // couldn't complete the sign-in, so the raw text would only confuse.
        if stderr.contains("unable to get password")
            || stderr.contains("terminal prompts disabled")
        {
            return Err(AppError::msg(format!(
                "Git's credential helper couldn't complete the sign-in for {host}. \
                 Finish any browser prompt it opened and retry, or paste a token below."
            )));
        }
        // Keep the tail of the helper's own output — it usually names the real
        // problem (locked keyring, cancelled sign-in, network failure).
        let mut tail: Vec<&str> = stderr.lines().rev().take(3).collect();
        tail.reverse();
        let detail = tail.join(" ");
        return Err(AppError::msg(if detail.is_empty() {
            format!("Git couldn't sign in to {host}. Try cloning a repo from there first, or paste a token.")
        } else {
            format!("Git couldn't sign in to {host}: {detail} — try cloning a repo from there first, or paste a token.")
        }));
    }

    let mut username = String::new();
    let mut password = String::new();
    for line in String::from_utf8_lossy(&stdout).lines() {
        if let Some(v) = line.strip_prefix("username=") {
            username = v.to_string();
        } else if let Some(v) = line.strip_prefix("password=") {
            password = v.to_string();
        }
    }
    if password.is_empty() {
        return Err(AppError::msg(format!("Git returned no token for {host}.")));
    }
    Ok((username, password))
}

// ---------- Changes page: status, diff, commit, history ----------

/// Humanize a Unix timestamp (seconds) as a relative time.
fn humanize_epoch(secs: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = (now - secs).max(0) as u64;
    if diff < 60 {
        "just now".into()
    } else if diff < 3_600 {
        format!("{} min ago", diff / 60)
    } else if diff < 86_400 {
        format!("{} h ago", diff / 3_600)
    } else if diff < 172_800 {
        "yesterday".into()
    } else if diff < 604_800 {
        format!("{} d ago", diff / 86_400)
    } else if diff < 2_592_000 {
        format!("{} w ago", diff / 604_800)
    } else {
        format!("{} mo ago", diff / 2_592_000)
    }
}

/// Collapse git2's per-file status flags into a single label + rename source.
fn classify_status(s: git2::Status, entry: &StatusEntry) -> (String, Option<String>) {
    use git2::Status as St;
    let mut old_path = None;
    if s.intersects(St::INDEX_RENAMED | St::WT_RENAMED) {
        if let Some(delta) = entry.head_to_index().or_else(|| entry.index_to_workdir()) {
            old_path = delta
                .old_file()
                .path()
                .map(|p| p.to_string_lossy().replace('\\', "/"));
        }
    }
    let status = if s.contains(St::CONFLICTED) {
        "conflicted"
    } else if s.contains(St::WT_NEW) && !s.contains(St::INDEX_NEW) {
        "untracked"
    } else if s.contains(St::INDEX_NEW) {
        "new"
    } else if s.intersects(St::WT_DELETED | St::INDEX_DELETED) {
        "deleted"
    } else if s.intersects(St::INDEX_RENAMED | St::WT_RENAMED) {
        "renamed"
    } else if s.intersects(St::WT_MODIFIED | St::INDEX_MODIFIED) {
        "modified"
    } else if s.intersects(St::WT_TYPECHANGE | St::INDEX_TYPECHANGE) {
        "typechange"
    } else {
        "modified"
    };
    (status.to_string(), old_path)
}

/// The staged (index) portion of a status entry, if any — i.e. what differs
/// between HEAD and the index. Returns `None` when nothing is staged.
fn staged_change(s: git2::Status, entry: &StatusEntry, path: &str) -> Option<FileChange> {
    use git2::Status as St;
    let status = if s.contains(St::INDEX_NEW) {
        "new"
    } else if s.contains(St::INDEX_MODIFIED) {
        "modified"
    } else if s.contains(St::INDEX_DELETED) {
        "deleted"
    } else if s.contains(St::INDEX_RENAMED) {
        "renamed"
    } else if s.contains(St::INDEX_TYPECHANGE) {
        "typechange"
    } else {
        return None;
    };
    let old_path = if s.contains(St::INDEX_RENAMED) {
        entry.head_to_index().and_then(|d| {
            d.old_file()
                .path()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
    } else {
        None
    };
    Some(FileChange {
        path: path.to_string(),
        old_path,
        status: status.to_string(),
    })
}

/// The unstaged (working-tree) portion of a status entry, if any — i.e. what
/// differs between the index and the working tree (including untracked files).
fn unstaged_change(s: git2::Status, entry: &StatusEntry, path: &str) -> Option<FileChange> {
    use git2::Status as St;
    let status = if s.contains(St::CONFLICTED) {
        "conflicted"
    } else if s.contains(St::WT_NEW) {
        "untracked"
    } else if s.contains(St::WT_MODIFIED) {
        "modified"
    } else if s.contains(St::WT_DELETED) {
        "deleted"
    } else if s.contains(St::WT_RENAMED) {
        "renamed"
    } else if s.contains(St::WT_TYPECHANGE) {
        "typechange"
    } else {
        return None;
    };
    let old_path = if s.contains(St::WT_RENAMED) {
        entry.index_to_workdir().and_then(|d| {
            d.old_file()
                .path()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
    } else {
        None
    };
    Some(FileChange {
        path: path.to_string(),
        old_path,
        status: status.to_string(),
    })
}

/// List the working-tree changes for a repo (everything that would be committed
/// if all files were selected), GitHub-Desktop style.
pub fn working_changes(path: &Path) -> AppResult<ChangeSet> {
    let repo = Repository::open(path)?;
    let branch = match repo.head() {
        Ok(h) if h.is_branch() => h.shorthand().unwrap_or("HEAD").to_string(),
        Ok(h) => h.target().map(short_oid).unwrap_or_else(|| "HEAD".into()),
        Err(_) => "main".to_string(),
    };

    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true)
        .include_ignored(false)
        .exclude_submodules(true);

    let statuses = repo.statuses(Some(&mut opts))?;
    let mut files = Vec::new();
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    for entry in statuses.iter() {
        let s = entry.status();
        if s.is_ignored() {
            continue;
        }
        let path_str = match entry.path() {
            Some(p) => p.replace('\\', "/"),
            None => continue,
        };
        let (status, old_path) = classify_status(s, &entry);
        files.push(FileChange {
            path: path_str.clone(),
            old_path,
            status,
        });
        if let Some(fc) = staged_change(s, &entry, &path_str) {
            staged.push(fc);
        }
        if let Some(fc) = unstaged_change(s, &entry, &path_str) {
            unstaged.push(fc);
        }
    }
    let by_path = |a: &FileChange, b: &FileChange| a.path.to_lowercase().cmp(&b.path.to_lowercase());
    files.sort_by(by_path);
    staged.sort_by(by_path);
    unstaged.sort_by(by_path);

    // Sync state vs upstream (for the Push/Pull controls on the Changes page).
    let has_upstream = repo
        .head()
        .ok()
        .and_then(|h| h.name().map(|n| n.to_string()))
        .and_then(|n| upstream_of(&repo, &n))
        .is_some();
    let (ahead, behind) = ahead_behind(&repo).unwrap_or((0, 0));

    let stashes = stash_list(path).unwrap_or_default();

    Ok(ChangeSet {
        branch: Some(branch),
        summary: None,
        author: None,
        when: None,
        files,
        staged,
        unstaged,
        stashes,
        ahead,
        behind,
        has_upstream,
    })
}

/// List the saved stashes for the repo at `path` (most recent first). Returns an
/// empty list when there are none. Parses `git stash list` with a unit-separated
/// format so messages containing spaces/colons stay intact.
pub fn stash_list(path: &Path) -> AppResult<Vec<StashEntry>> {
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", "list", "--format=%gd%x1f%ct%x1f%gs"])
        .output()?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    for line in text.lines() {
        let mut parts = line.split('\u{1f}');
        let selector = parts.next().unwrap_or("");
        let ts = parts.next().unwrap_or("");
        let subject = parts.next().unwrap_or("");
        let index = selector
            .trim_start_matches("stash@{")
            .trim_end_matches('}')
            .parse::<usize>()
            .unwrap_or(entries.len());
        let when = ts.parse::<i64>().ok().map(humanize_epoch).unwrap_or_default();
        let (branch, message) = parse_stash_subject(subject);
        entries.push(StashEntry {
            index,
            message,
            branch,
            when,
        });
    }
    Ok(entries)
}

/// Split a stash subject ("On <branch>: <msg>" or "WIP on <branch>: <msg>") into
/// its branch and message parts. Falls back to the whole subject when it doesn't
/// match the expected shape.
fn parse_stash_subject(subject: &str) -> (String, String) {
    let s = subject.trim();
    let rest = s
        .strip_prefix("WIP on ")
        .or_else(|| s.strip_prefix("On "))
        .unwrap_or(s);
    match rest.split_once(": ") {
        Some((branch, msg)) => (branch.trim().to_string(), msg.trim().to_string()),
        None => (String::new(), s.to_string()),
    }
}

/// Save the current changes to a new stash. Includes untracked files when
/// `include_untracked` is set. A blank `message` lets git auto-generate the
/// usual "WIP on <branch>" subject.
pub fn stash_push(path: &Path, message: &str, include_untracked: bool) -> AppResult<()> {
    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path).args(["stash", "push"]);
    if include_untracked {
        cmd.arg("--include-untracked");
    }
    let message = message.trim();
    if !message.is_empty() {
        cmd.arg("-m").arg(message);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Run a `git stash <op> stash@{index}` operation (op = "apply" | "pop" | "drop").
fn stash_op(path: &Path, op: &str, index: usize) -> AppResult<()> {
    let stash_ref = format!("stash@{{{index}}}");
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", op, &stash_ref])
        .output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Apply or pop a stash, preserving the original staged/unstaged split via
/// `--index` (so files that were staged come back staged). When git can't
/// reinstate the index it aborts cleanly — nothing is applied and the stash is
/// kept — so on that failure we safely retry without `--index` (the changes
/// still come back, just unstaged).
fn stash_restore(path: &Path, op: &str, index: usize) -> AppResult<()> {
    let stash_ref = format!("stash@{{{index}}}");
    let with_index = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", op, "--index", &stash_ref])
        .output()?;
    if with_index.status.success() {
        return Ok(());
    }
    let plain = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", op, &stash_ref])
        .output()?;
    if plain.status.success() {
        return Ok(());
    }
    let plain_err = String::from_utf8_lossy(&plain.stderr).trim().to_string();
    let idx_err = String::from_utf8_lossy(&with_index.stderr).trim().to_string();
    Err(AppError::msg(if plain_err.is_empty() {
        idx_err
    } else {
        plain_err
    }))
}

/// Apply a stash to the working tree (keeping the staged split) without removing
/// it from the stash list.
pub fn stash_apply(path: &Path, index: usize) -> AppResult<()> {
    stash_restore(path, "apply", index)
}

/// Apply a stash (keeping the staged split) and remove it from the stash list.
pub fn stash_pop(path: &Path, index: usize) -> AppResult<()> {
    stash_restore(path, "pop", index)
}

/// Delete a stash without applying it (destructive — confirm in the UI first).
pub fn stash_drop(path: &Path, index: usize) -> AppResult<()> {
    stash_op(path, "drop", index)
}

/// Stash only the staged changes (`git stash push --staged`), leaving unstaged
/// changes in the working tree.
pub fn stash_push_staged(path: &Path, message: &str) -> AppResult<()> {
    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path).args(["stash", "push", "--staged"]);
    let message = message.trim();
    if !message.is_empty() {
        cmd.arg("-m").arg(message);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Raw unified diff for a stash (`git stash show -p`), for the "View Stash…"
/// action. Returned as-is (not parsed into a ChangeSet) since it's shown as
/// plain text.
pub fn stash_show(path: &Path, index: usize) -> AppResult<String> {
    let stash_ref = format!("stash@{{{index}}}");
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["stash", "show", "-p", &stash_ref])
        .output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Delete every stash (`git stash clear`) — destructive, confirm in the UI first.
pub fn stash_clear(path: &Path) -> AppResult<()> {
    run_git(path, &["stash", "clear"])
}

/// Stage files into the index (`git add -A`). An empty `files` list stages
/// everything (the working tree). Handles new, modified, deleted and renamed
/// paths.
pub fn stage(path: &Path, files: &[String]) -> AppResult<()> {
    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path);
    if files.is_empty() {
        cmd.args(["add", "-A"]);
    } else {
        cmd.args(["add", "-A", "--"]);
        for f in files {
            cmd.arg(f);
        }
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Unstage files (move them back from the index to the working tree, keeping the
/// edits). An empty `files` list unstages everything. Uses `git restore
/// --staged`, falling back to `git rm --cached` on an unborn branch (no HEAD).
pub fn unstage(path: &Path, files: &[String]) -> AppResult<()> {
    let unborn = Repository::open(path).map(|r| r.head().is_err()).unwrap_or(false);
    let mut cmd = git_cmd();
    cmd.arg("-C").arg(path);
    if unborn {
        cmd.args(["rm", "--cached", "-r", "-q", "--"]);
    } else {
        cmd.args(["restore", "--staged", "--"]);
    }
    if files.is_empty() {
        cmd.arg(".");
    } else {
        for f in files {
            cmd.arg(f);
        }
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Discard unstaged working-tree changes: revert tracked files to the index/HEAD
/// state and delete untracked files. An empty `files` list discards everything.
/// Destructive — the caller is expected to confirm first. Best-effort: a benign
/// failure on one phase (e.g. `restore` on an untracked-only set) doesn't block
/// the other, so mixed selections are fully discarded.
pub fn discard(path: &Path, files: &[String]) -> AppResult<()> {
    // Revert tracked files (drops unstaged edits, keeps any staged version).
    let mut restore = git_cmd();
    restore.arg("-C").arg(path).args(["restore", "--"]);
    if files.is_empty() {
        restore.arg(".");
    } else {
        for f in files {
            restore.arg(f);
        }
    }
    let _ = restore.output();

    // Remove untracked files and directories.
    let mut clean = git_cmd();
    clean.arg("-C").arg(path).args(["clean", "-fd", "--"]);
    if !files.is_empty() {
        for f in files {
            clean.arg(f);
        }
    }
    let _ = clean.output();
    Ok(())
}

/// MIME type for a path's image extension, or None when it isn't a raster image
/// we can preview inline in the diff viewer.
fn image_mime(path: &str) -> Option<&'static str> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" | "cur" => "image/x-icon",
        "avif" => "image/avif",
        "tif" | "tiff" => "image/tiff",
        _ => return None,
    })
}

/// Raw bytes for one side of a diff: the stored blob when the side exists in the
/// object database, otherwise the working-tree file on disk (the "after" side of
/// an unstaged or untracked change isn't a committed blob yet).
fn diff_side_bytes(repo: &Repository, f: &git2::DiffFile) -> Option<Vec<u8>> {
    let oid = f.id();
    if !oid.is_zero() {
        if let Ok(blob) = repo.find_blob(oid) {
            return Some(blob.content().to_vec());
        }
    }
    let abs = repo.workdir()?.join(f.path()?);
    std::fs::read(abs).ok()
}

/// Build a `data:` URL so the webview can render an image inline.
fn image_data_url(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// Convert a git2 `Diff` into our serializable `FileDiff` for one file. For image
/// files the before/after bytes are attached as `data:` URLs so the UI can show a
/// visual preview instead of an inert "binary file" message.
fn build_file_diff(repo: &Repository, diff: &git2::Diff, file: &str) -> AppResult<FileDiff> {
    // Don't base64 enormous images into the IPC payload; fall back to the binary
    // message for anything bigger.
    const MAX_IMAGE_BYTES: usize = 24 * 1024 * 1024;
    let want = file.replace('\\', "/");
    let mut result = FileDiff {
        path: want.clone(),
        binary: false,
        additions: 0,
        deletions: 0,
        hunks: Vec::new(),
        old_image: None,
        new_image: None,
    };
    for (idx, delta) in diff.deltas().enumerate() {
        let dpath = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(|p| p.to_string_lossy().replace('\\', "/"));
        if dpath.as_deref() != Some(want.as_str()) {
            continue;
        }

        // A binary delta (images, etc.) has no usable text patch — when the patch
        // is missing we fall through to the image/binary handling below.
        let patch = if delta.flags().is_binary() {
            None
        } else {
            Patch::from_diff(diff, idx)?
        };

        if let Some(patch) = patch {
            for h in 0..patch.num_hunks() {
                let (hunk, nlines) = patch.hunk(h)?;
                let header = String::from_utf8_lossy(hunk.header())
                    .trim_end_matches(['\n', '\r'])
                    .to_string();
                let mut lines = Vec::with_capacity(nlines);
                for l in 0..nlines {
                    let line = patch.line_in_hunk(h, l)?;
                    let origin = line.origin();
                    // Skip libgit2's synthetic "no newline at end of file"
                    // markers. These use the EOFNL line origins ('=', '<', '>')
                    // and carry only the "\ No newline at end of file" notice —
                    // never real file content (which always uses ' ', '+', '-').
                    // Matching on the origin guarantees no actual line is dropped.
                    if matches!(origin, '=' | '<' | '>') {
                        continue;
                    }
                    let kind = match origin {
                        '+' => {
                            result.additions += 1;
                            "add"
                        }
                        '-' => {
                            result.deletions += 1;
                            "del"
                        }
                        _ => "ctx",
                    };
                    let content = String::from_utf8_lossy(line.content())
                        .trim_end_matches(['\n', '\r'])
                        .to_string();
                    lines.push(DiffLine {
                        kind: kind.to_string(),
                        content,
                        old_lineno: line.old_lineno(),
                        new_lineno: line.new_lineno(),
                    });
                }
                result.hunks.push(DiffHunk { header, lines });
            }
            return Ok(result);
        }

        // Binary file. Attach before/after previews when it's a known image type.
        result.binary = true;
        if let Some(mime) = image_mime(&want) {
            result.old_image = diff_side_bytes(repo, &delta.old_file())
                .filter(|b| !b.is_empty() && b.len() <= MAX_IMAGE_BYTES)
                .map(|b| image_data_url(mime, &b));
            result.new_image = diff_side_bytes(repo, &delta.new_file())
                .filter(|b| !b.is_empty() && b.len() <= MAX_IMAGE_BYTES)
                .map(|b| image_data_url(mime, &b));
        }
        return Ok(result);
    }
    Ok(result)
}

/// Diff a single file. When `staged` is true, show the staged diff (HEAD vs the
/// index); otherwise show the unstaged diff (index vs the working tree,
/// including untracked content) — matching VS Code's split source-control view.
pub fn file_diff(path: &Path, file: &str, staged: bool, context: u32) -> AppResult<FileDiff> {
    let repo = Repository::open(path)?;
    let mut opts = DiffOptions::new();
    opts.context_lines(context).pathspec(file);
    let diff = if staged {
        let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
        repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut opts))?
    } else {
        opts.include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        repo.diff_index_to_workdir(None, Some(&mut opts))?
    };
    build_file_diff(&repo, &diff, file)
}

/// Commit the staged index with `summary` (+ optional `description`) using the
/// system `git` (so the user's configured identity and hooks apply). When `all`
/// is true, everything is staged first (`git add -A`) — used when the user
/// commits without having staged anything. Returns the new short hash.
/// Commit the index. `all` stages everything first (`git add -A`). `amend`
/// rewrites the current HEAD commit instead of creating a new one. `signoff`
/// appends a `Signed-off-by` trailer (`git commit -s`).
pub fn commit(
    path: &Path,
    summary: &str,
    description: &str,
    all: bool,
    amend: bool,
    signoff: bool,
) -> AppResult<String> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(AppError::msg("Enter a commit summary."));
    }
    let repo = Repository::open(path)?;

    if all {
        let out = git_cmd().arg("-C").arg(path).args(["add", "-A"]).output()?;
        if !out.status.success() {
            return Err(AppError::msg(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
    }

    // Commit whatever is staged (the index).
    let mut c = git_cmd();
    c.arg("-C").arg(path).arg("commit");
    if amend {
        c.arg("--amend");
    }
    if signoff {
        c.arg("--signoff");
    }
    c.arg("-m").arg(summary);
    if !description.trim().is_empty() {
        c.arg("-m").arg(description.trim());
    }
    let out = c.output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let msg = if stderr.is_empty() { stdout } else { stderr };
        return Err(AppError::msg(if msg.is_empty() {
            "Commit failed.".to_string()
        } else {
            msg
        }));
    }

    Ok(repo.head().ok().and_then(|h| h.target()).map(short_oid).unwrap_or_default())
}

/// Undo the current HEAD commit (soft reset to its parent) so its changes
/// move back into the index (Staged Changes) instead of being lost. Only the
/// most recent commit can be undone this way — undoing an older commit would
/// require rewriting everything after it.
pub fn undo_commit(path: &Path, sha: &str) -> AppResult<()> {
    let repo = Repository::open(path)?;
    let head_oid = repo
        .head()
        .ok()
        .and_then(|h| h.target())
        .ok_or_else(|| AppError::msg("No commits to undo."))?;
    let target_oid =
        Oid::from_str(sha).map_err(|_| AppError::msg("Invalid commit reference."))?;
    if head_oid != target_oid {
        return Err(AppError::msg(
            "Only the most recent commit can be undone.",
        ));
    }
    let commit = repo.find_commit(head_oid)?;
    let parent = commit
        .parent(0)
        .map_err(|_| AppError::msg("Can't undo the first commit in the repository."))?;
    repo.reset(parent.as_object(), git2::ResetType::Soft, None)?;
    Ok(())
}

/// Recent commit history (newest first), up to `limit` entries.
pub fn log(path: &Path, limit: usize) -> AppResult<Vec<CommitInfo>> {
    let repo = Repository::open(path)?;
    if repo.head().is_err() {
        return Ok(Vec::new());
    }
    let unpushed = unpushed_oids(&repo, limit);
    let tags = tag_map(&repo);
    let mut walk = repo.revwalk()?;
    walk.push_head()?;
    walk.set_sorting(Sort::TIME)?;
    let mut out = Vec::new();
    for oid in walk.take(limit) {
        let oid = oid?;
        let c = repo.find_commit(oid)?;
        out.push(CommitInfo {
            id: short_oid(oid),
            hash: oid.to_string(),
            summary: c.summary().unwrap_or("(no message)").to_string(),
            author: c.author().name().unwrap_or("unknown").to_string(),
            when: humanize_epoch(c.time().seconds()),
            unpushed: unpushed.contains(&oid),
            tags: tags.get(&oid).cloned().unwrap_or_default(),
        });
    }
    Ok(out)
}

/// OIDs of commits on HEAD that haven't been pushed to the upstream branch
/// (the commits in `@{upstream}..HEAD`). When the branch has no upstream
/// (unpublished), every reachable commit is treated as unpushed — matching the
/// "Publish branch" behaviour in GitHub Desktop.
fn unpushed_oids(repo: &Repository, limit: usize) -> HashSet<Oid> {
    let mut set = HashSet::new();
    let upstream_oid = repo
        .head()
        .ok()
        .filter(|h| h.is_branch())
        .and_then(|h| h.name().map(|n| n.to_string()))
        .and_then(|n| upstream_of(repo, &n))
        .and_then(|u| repo.find_reference(&u).ok())
        .and_then(|r| r.target());
    let mut walk = match repo.revwalk() {
        Ok(w) => w,
        Err(_) => return set,
    };
    if walk.push_head().is_err() {
        return set;
    }
    if let Some(up) = upstream_oid {
        let _ = walk.hide(up);
    }
    for oid in walk.take(limit).flatten() {
        set.insert(oid);
    }
    set
}

/// Map every tagged commit OID to the tag names pointing at it (annotated tags
/// are peeled through to the commit they reference).
fn tag_map(repo: &Repository) -> HashMap<Oid, Vec<String>> {
    let mut map: HashMap<Oid, Vec<String>> = HashMap::new();
    if let Ok(names) = repo.tag_names(None) {
        for name in names.iter().flatten() {
            if let Ok(commit) = repo
                .revparse_single(name)
                .and_then(|obj| obj.peel_to_commit())
            {
                map.entry(commit.id()).or_default().push(name.to_string());
            }
        }
    }
    map
}

/// The files changed in a single commit (vs its first parent) plus its metadata.
pub fn commit_changes(path: &Path, sha: &str) -> AppResult<ChangeSet> {
    let repo = Repository::open(path)?;
    let commit = repo.revparse_single(sha)?.peel_to_commit()?;
    let tree = commit.tree()?;
    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let mut opts = DiffOptions::new();
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))?;

    let files = diff_to_files(&diff);

    let summary = commit.summary().unwrap_or("").to_string();
    let author = commit.author().name().unwrap_or("unknown").to_string();
    let when = humanize_epoch(commit.time().seconds());
    Ok(ChangeSet {
        branch: None,
        summary: Some(summary),
        author: Some(author),
        when: Some(when),
        files,
        staged: Vec::new(),
        unstaged: Vec::new(),
        stashes: Vec::new(),
        ahead: 0,
        behind: 0,
        has_upstream: false,
    })
}

/// Diff a single file within a commit (vs its first parent).
pub fn commit_file_diff(path: &Path, sha: &str, file: &str, context: u32) -> AppResult<FileDiff> {
    let repo = Repository::open(path)?;
    let commit = repo.revparse_single(sha)?.peel_to_commit()?;
    let tree = commit.tree()?;
    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let mut opts = DiffOptions::new();
    opts.context_lines(context).pathspec(file);
    let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))?;
    build_file_diff(&repo, &diff, file)
}

/// Convert a tree-to-tree diff into the normalized, path-sorted FileChange list.
fn diff_to_files(diff: &git2::Diff) -> Vec<FileChange> {
    let mut files = Vec::new();
    for delta in diff.deltas() {
        let status = match delta.status() {
            Delta::Added | Delta::Copied => "new",
            Delta::Deleted => "deleted",
            Delta::Renamed => "renamed",
            Delta::Typechange => "typechange",
            _ => "modified",
        };
        let p = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(|x| x.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let old_path = if delta.status() == Delta::Renamed {
            delta
                .old_file()
                .path()
                .map(|x| x.to_string_lossy().replace('\\', "/"))
        } else {
            None
        };
        files.push(FileChange {
            path: p,
            old_path,
            status: status.to_string(),
        });
    }
    files.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));
    files
}

/// Resolve a PR branch name to a commit, trying the local ref first and then the
/// `origin/` remote-tracking ref (PR head/base branches are often only present
/// as remote refs after a fetch).
fn resolve_branch_commit<'r>(repo: &'r Repository, name: &str) -> AppResult<git2::Commit<'r>> {
    let candidates = [
        name.to_string(),
        format!("refs/heads/{name}"),
        format!("origin/{name}"),
        format!("refs/remotes/origin/{name}"),
    ];
    for cand in candidates {
        if let Ok(commit) = repo
            .revparse_single(&cand)
            .and_then(|obj| obj.peel_to_commit())
        {
            return Ok(commit);
        }
    }
    Err(AppError::msg(format!(
        "Branch \"{name}\" was not found locally. Fetch the repository to view this pull request's changes."
    )))
}

/// The two trees for a PR's three-dot diff (`base...head`): the merge-base of
/// base and head as the "before" tree and head's tree as "after", so only the
/// changes head introduces relative to base are shown.
fn pr_diff_trees<'r>(
    repo: &'r Repository,
    base: &str,
    head: &str,
) -> AppResult<(git2::Tree<'r>, git2::Tree<'r>)> {
    let base_commit = resolve_branch_commit(repo, base)?;
    let head_commit = resolve_branch_commit(repo, head)?;
    let before_oid = repo
        .merge_base(base_commit.id(), head_commit.id())
        .unwrap_or_else(|_| base_commit.id());
    let before = repo.find_commit(before_oid)?.tree()?;
    let after = head_commit.tree()?;
    Ok((before, after))
}

/// The files changed by a pull request (the `base...head` diff).
pub fn pr_changes(path: &Path, base: &str, head: &str) -> AppResult<ChangeSet> {
    let repo = Repository::open(path)?;
    let (before, after) = pr_diff_trees(&repo, base, head)?;
    let mut opts = DiffOptions::new();
    let diff = repo.diff_tree_to_tree(Some(&before), Some(&after), Some(&mut opts))?;
    Ok(ChangeSet {
        branch: Some(head.to_string()),
        summary: None,
        author: None,
        when: None,
        files: diff_to_files(&diff),
        staged: Vec::new(),
        unstaged: Vec::new(),
        stashes: Vec::new(),
        ahead: 0,
        behind: 0,
        has_upstream: false,
    })
}

/// Diff a single file within a pull request (the `base...head` diff).
pub fn pr_file_diff(path: &Path, base: &str, head: &str, file: &str, context: u32) -> AppResult<FileDiff> {
    let repo = Repository::open(path)?;
    let (before, after) = pr_diff_trees(&repo, base, head)?;
    let mut opts = DiffOptions::new();
    opts.context_lines(context).pathspec(file);
    let diff = repo.diff_tree_to_tree(Some(&before), Some(&after), Some(&mut opts))?;
    build_file_diff(&repo, &diff, file)
}

// ===================== Remote =====================

/// The raw URL of the `origin` remote (unlike `Repo.remote`, this is NOT
/// stripped of scheme/credentials — it's meant for copying/re-pasting as-is).
pub fn remote_url(path: &Path) -> AppResult<String> {
    let repo = Repository::open(path)?;
    remote_url_of(&repo, "origin")
        .ok_or_else(|| AppError::msg("This repository has no \"origin\" remote."))
}

/// Point `origin` at a new URL, creating the remote if it doesn't exist yet.
pub fn set_remote_url(path: &Path, url: &str) -> AppResult<()> {
    let url = url.trim();
    if url.is_empty() {
        return Err(AppError::msg("Enter a remote URL."));
    }
    let repo = Repository::open(path)?;
    // Check by name: `find_remote` also fails for remotes libgit2 can't load
    // (see `remote_url_of`), and re-creating one of those would be refused.
    if repo.remotes()?.iter().flatten().any(|name| name == "origin") {
        repo.remote_set_url("origin", url)?;
    } else {
        repo.remote("origin", url)?;
    }
    Ok(())
}

/// All configured remotes.
pub fn list_remotes(path: &Path) -> AppResult<Vec<RemoteInfo>> {
    let repo = Repository::open(path)?;
    let mut out = Vec::new();
    for name in repo.remotes()?.iter().flatten() {
        out.push(RemoteInfo {
            name: name.to_string(),
            url: remote_url_of(&repo, name).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Add a new remote.
pub fn add_remote(path: &Path, name: &str, url: &str) -> AppResult<()> {
    let name = name.trim();
    let url = url.trim();
    if name.is_empty() || url.is_empty() {
        return Err(AppError::msg("Enter a remote name and URL."));
    }
    let repo = Repository::open(path)?;
    repo.remote(name, url)?;
    Ok(())
}

/// Remove a remote.
pub fn remove_remote(path: &Path, name: &str) -> AppResult<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::msg("Choose a remote to remove."));
    }
    let repo = Repository::open(path)?;
    repo.remote_delete(name)?;
    Ok(())
}

// ===================== Tags =====================

/// All tags in the repository (lightweight and annotated), newest name first.
pub fn list_git_tags(path: &Path) -> AppResult<Vec<GitTagInfo>> {
    let repo = Repository::open(path)?;
    let mut out = Vec::new();
    if let Ok(names) = repo.tag_names(None) {
        for name in names.iter().flatten() {
            let Ok(obj) = repo.revparse_single(name) else { continue };
            let (target, message) = match obj.as_tag() {
                Some(tag) => (
                    short_oid(tag.target_id()),
                    tag.message().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
                ),
                None => (short_oid(obj.id()), None),
            };
            out.push(GitTagInfo { name: name.to_string(), target, message });
        }
    }
    out.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(out)
}

/// Create a tag at `target` (a branch/commit ref, or empty for HEAD). Annotated
/// when `message` is non-empty, lightweight otherwise.
pub fn create_tag(path: &Path, name: &str, target: &str, message: &str) -> AppResult<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::msg("Enter a tag name."));
    }
    let repo = Repository::open(path)?;
    let obj = if target.trim().is_empty() {
        repo.head()?.peel(git2::ObjectType::Commit)?
    } else {
        repo.revparse_single(target.trim())?.peel(git2::ObjectType::Commit)?
    };
    let message = message.trim();
    if message.is_empty() {
        repo.tag_lightweight(name, &obj, false)?;
    } else {
        let sig = repo
            .signature()
            .or_else(|_| git2::Signature::now("DevCenter", "devcenter@local"))?;
        repo.tag(name, &obj, &sig, message, false)?;
    }
    Ok(())
}

/// Delete a tag.
pub fn delete_tag(path: &Path, name: &str) -> AppResult<()> {
    let repo = Repository::open(path)?;
    repo.tag_delete(name)?;
    Ok(())
}

/// Check out a tag (detached HEAD, like any other non-branch ref).
pub fn checkout_tag(path: &Path, name: &str) -> AppResult<()> {
    run_git(path, &["checkout", &format!("tags/{name}")])
}

/// Delete a tag on the `origin` remote (`git push origin --delete tag <name>`).
pub fn delete_remote_tag(path: &Path, name: &str) -> AppResult<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::msg("Enter a tag name."));
    }
    run_git(path, &["push", "origin", "--delete", "tag", name])
}

/// Push all local tags to `origin` (`git push origin --tags`).
pub fn push_tags(path: &Path) -> AppResult<()> {
    run_git(path, &["push", "origin", "--tags"])
}

// ===================== Worktrees =====================

/// All linked worktrees for this repository (the main working directory first).
pub fn list_worktrees(path: &Path) -> AppResult<Vec<WorktreeInfo>> {
    let output = git_cmd()
        .arg("-C")
        .arg(path)
        .args(["worktree", "list", "--porcelain"])
        .output()?;
    if !output.status.success() {
        return Err(AppError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut result = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_branch: Option<String> = None;
    let mut cur_locked = false;
    let mut first = true;
    let flush = |path: &mut Option<String>, branch: &mut Option<String>, locked: &mut bool, first: &mut bool, out: &mut Vec<WorktreeInfo>| {
        if let Some(p) = path.take() {
            let name = Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| p.clone());
            out.push(WorktreeInfo {
                name,
                path: p.replace('\\', "/"),
                branch: branch.take(),
                is_main: *first,
                locked: *locked,
            });
            *first = false;
        }
        *locked = false;
    };
    for line in text.lines() {
        if line.is_empty() {
            flush(&mut cur_path, &mut cur_branch, &mut cur_locked, &mut first, &mut result);
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            cur_path = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("branch ") {
            cur_branch = Some(rest.trim_start_matches("refs/heads/").to_string());
        } else if line == "locked" || line.starts_with("locked ") {
            cur_locked = true;
        }
    }
    flush(&mut cur_path, &mut cur_branch, &mut cur_locked, &mut first, &mut result);
    Ok(result)
}

/// Add a new linked worktree at `target_path` checked out to `branch`.
/// `create_branch` creates `branch` (from HEAD) instead of checking out an
/// existing one.
pub fn add_worktree(path: &Path, target_path: &str, branch: &str, create_branch: bool) -> AppResult<()> {
    let target_path = target_path.trim();
    let branch = branch.trim();
    if target_path.is_empty() {
        return Err(AppError::msg("Choose a folder for the new worktree."));
    }
    if branch.is_empty() {
        return Err(AppError::msg("Enter a branch name."));
    }
    let mut args: Vec<&str> = vec!["worktree", "add"];
    if create_branch {
        args.push("-b");
        args.push(branch);
        args.push(target_path);
    } else {
        args.push(target_path);
        args.push(branch);
    }
    run_git(path, &args)
}

/// Remove a linked worktree. `force` discards uncommitted changes in it.
pub fn remove_worktree(path: &Path, target_path: &str, force: bool) -> AppResult<()> {
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(target_path);
    run_git(path, &args)
}

// ===================== "Show Git Output" activity log =====================
// A lightweight, best-effort, in-memory record of the git actions the app has
// run (newest first, capped) — purely for the "Show Git Output" panel. Not
// persisted; cleared on restart.

const GIT_LOG_CAP: usize = 300;
static GIT_LOG: OnceLock<Mutex<VecDeque<GitLogEntry>>> = OnceLock::new();

fn git_log_store() -> &'static Mutex<VecDeque<GitLogEntry>> {
    GIT_LOG.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn now_clock() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let t = secs % 86_400;
    format!("{:02}:{:02}:{:02}", t / 3600, (t % 3600) / 60, t % 60)
}

/// Record one action in the activity log. Never fails the caller — logging is
/// best-effort.
pub fn record_action(path: &Path, action: &str, result: &Result<(), String>) {
    let repo = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| norm(path));
    let entry = GitLogEntry {
        time: now_clock(),
        repo,
        action: action.to_string(),
        ok: result.is_ok(),
        detail: result.as_ref().err().cloned(),
    };
    if let Ok(mut log) = git_log_store().lock() {
        log.push_front(entry);
        while log.len() > GIT_LOG_CAP {
            log.pop_back();
        }
    }
}

/// A snapshot of the activity log, newest first.
pub fn action_log() -> Vec<GitLogEntry> {
    git_log_store()
        .lock()
        .map(|l| l.iter().cloned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp directory, removed on drop.
    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(name: &str) -> Self {
            isolate_git_config();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("dgc-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Sandbox(dir)
        }

        fn join(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Keep the developer's own git config (signing, hooks, `pull.rebase`, …)
    /// out of the tests, without leaving a config file behind.
    fn isolate_git_config() {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
            std::env::set_var("GIT_CONFIG_GLOBAL", null_device);
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            for (key, value) in [
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ] {
                std::env::set_var(key, value);
            }
        });
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = git_cmd().arg("-C").arg(dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Replace a bare repository's branches with `branches`, all at `oid`.
    /// Writing packed-refs directly lets names that differ only in case coexist,
    /// even on a case-insensitive file system (as they do on Azure DevOps).
    fn set_branches(bare: &Path, oid: &str, branches: &[&str]) {
        let mut names: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
        names.sort();
        let body: String = names.iter().map(|n| format!("{oid} {n}\n")).collect();
        std::fs::write(
            bare.join("packed-refs"),
            format!("# pack-refs with: peeled fully-peeled sorted \n{body}"),
        )
        .unwrap();
        let heads = bare.join("refs").join("heads");
        let _ = std::fs::remove_dir_all(&heads);
        std::fs::create_dir_all(&heads).unwrap();
    }

    fn commit_file(repo: &Path, contents: &str, message: &str) {
        std::fs::write(repo.join("file.txt"), contents).unwrap();
        git(repo, &["add", "file.txt"]);
        git(repo, &["commit", "-q", "-m", message]);
    }

    #[test]
    fn recognizes_git_ref_lock_collisions() {
        assert!(is_remote_ref_lock_contention(
            "error: cannot lock ref 'refs/remotes/origin/main': File exists"
        ));
        assert!(is_remote_ref_lock_contention(
            "error: could not lock ref 'refs/remotes/origin/main': File exists"
        ));
        assert!(is_remote_ref_lock_contention(
            "fatal: Unable to create 'repo/.git/refs/remotes/origin/main.lock': File exists."
        ));
        assert!(is_remote_ref_lock_contention(
            "error: could not delete references: cannot lock ref 'refs/remotes/origin/users/bipul/contract-svc-infra': Unable to create 'repo/.git/refs/remotes/origin/users/bipul/contract-svc-infra.lock': File exists."
        ));
        assert!(!is_remote_ref_lock_contention(
            "fatal: Authentication failed for remote"
        ));
        assert!(!is_remote_ref_lock_contention(
            "error: cannot lock ref 'refs/heads/main': File exists"
        ));
    }

    #[test]
    fn remotes_with_negative_refspecs_still_resolve() {
        let sb = Sandbox::new("neg-refspec");
        let (seed, local) = (sb.join("seed"), sb.join("local"));
        let bare = sb.join("remote.git").to_string_lossy().to_string();
        git(&sb.0, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(&sb.0, &["init", "-q", "-b", "main", "seed"]);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&seed, &["push", "-q", &bare, "main"]);
        git(&sb.0, &["clone", "-q", "remote.git", "local"]);
        git(&local, &["commit", "-q", "--allow-empty", "-m", "unpushed"]);
        // Valid for git, but libgit2 1.8 refuses to load the remote at all.
        git(&local, &["config", "--add", "remote.origin.fetch", "^refs/heads/Users/*"]);
        let origin = git(&local, &["config", "remote.origin.url"]);

        let info = repo_info(&local, false, Vec::new()).unwrap();
        assert_eq!((info.ahead, info.behind), (1, 0));
        assert!(working_changes(&local).unwrap().has_upstream);
        assert_eq!(remote_url(&local).unwrap(), origin);
        let remotes = list_remotes(&local).unwrap();
        assert_eq!((remotes.len(), remotes[0].url.as_str()), (1, origin.as_str()));

        set_remote_url(&local, "https://microsoftit.visualstudio.com/OneITVSO/_git/Sample").unwrap();
        let info = repo_info(&local, false, Vec::new()).unwrap();
        assert_eq!(info.provider, "azure");
        assert_eq!(info.remote, "microsoftit.visualstudio.com/OneITVSO/_git/Sample");
    }

    #[test]
    fn explains_diverged_pulls_whatever_git_capitalizes() {
        for stderr in [
            "fatal: Not possible to fast-forward, aborting.",
            "hint: Diverging branches can't be fast-forwarded, you need to either:",
            "fatal: Need to specify how to reconcile divergent branches.",
        ] {
            assert!(pull_error_message("", stderr).contains("diverged"), "{stderr}");
        }
        assert_eq!(
            pull_error_message("", "fatal: Authentication failed\n"),
            "fatal: Authentication failed"
        );
        assert_eq!(pull_error_message("", ""), "Pull failed.");
    }

    #[test]
    fn never_deletes_two_case_variants_in_one_round() {
        let names = ["o/Users/a/x", "o/gone", "o/users/a/x", "o/USERS/a/x", "o/main"].map(String::from);
        assert_eq!(
            case_safe_rounds(&names),
            vec![vec!["o/Users/a/x", "o/gone", "o/main"], vec!["o/users/a/x"], vec!["o/USERS/a/x"]]
        );
        let groups = case_variant_groups(&names);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 3);
    }

    #[test]
    fn pull_recovers_when_prune_hits_refs_differing_only_in_case() {
        let sb = Sandbox::new("case-prune");
        let (remote, seed, local) = (sb.join("remote.git"), sb.join("seed"), sb.join("local"));
        let remote_url = remote.to_string_lossy().to_string();
        git(&sb.0, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(&sb.0, &["init", "-q", "-b", "main", "seed"]);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&seed, &["push", "-q", &remote_url, "main"]);
        let first = git(&seed, &["rev-parse", "HEAD"]);
        set_branches(
            &remote,
            &first,
            &["main", "Users/a/x", "users/a/x", "Users/b/live", "users/b/live", "gone"],
        );
        git(&sb.0, &["clone", "-q", "remote.git", "local"]);

        // On the server: both case variants of `a/x` and `gone` are deleted, the
        // live pair stays, and `main` gets a commit to fast-forward to.
        set_branches(&remote, &first, &["main", "Users/b/live", "users/b/live"]);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "second"]);
        git(&seed, &["push", "-q", &remote_url, "main"]);

        pull(&local, false).expect("pull should recover from the case-variant prune collision");

        assert_eq!(git(&local, &["rev-parse", "HEAD"]), git(&seed, &["rev-parse", "HEAD"]));
        let refs = git(&local, &["for-each-ref", "--format=%(refname)", "refs/remotes/origin/"]);
        let refs: Vec<&str> = refs.lines().collect();
        for kept in ["main", "Users/b/live", "users/b/live"] {
            let name = format!("refs/remotes/origin/{kept}");
            assert!(refs.contains(&name.as_str()), "{kept} was pruned: {refs:?}");
        }
        for gone in ["Users/a/x", "users/a/x", "gone"] {
            let name = format!("refs/remotes/origin/{gone}");
            assert!(!refs.contains(&name.as_str()), "{gone} was kept: {refs:?}");
        }
    }

    #[test]
    fn conflicted_pulls_are_left_in_progress_for_the_resolver() {
        let sb = Sandbox::new("pull-conflict");
        let (seed, local) = (sb.join("seed"), sb.join("local"));
        let remote_url = sb.join("remote.git").to_string_lossy().to_string();
        git(&sb.0, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(&sb.0, &["init", "-q", "-b", "main", "seed"]);
        commit_file(&seed, "base\n", "base");
        git(&seed, &["push", "-q", &remote_url, "main"]);
        git(&sb.0, &["clone", "-q", "remote.git", "local"]);
        commit_file(&seed, "theirs\n", "theirs");
        git(&seed, &["push", "-q", &remote_url, "main"]);
        commit_file(&local, "ours\n", "ours");

        let err = pull(&local, false).unwrap_err().to_string();
        assert!(err.contains("diverged"), "{err}");
        assert!(!merge_or_rebase_in_progress(&local));

        pull(&local, true).expect("a rebase that stops on conflicts is not an error");
        assert!(merge_or_rebase_in_progress(&local));
        git(&local, &["rebase", "--abort"]);

        git(&local, &["config", "pull.rebase", "false"]);
        pull_from(&local, "origin", "main").expect("a merge that stops on conflicts is not an error");
        assert!(merge_or_rebase_in_progress(&local));

        // An operation that was already in progress is a real error.
        assert!(pull(&local, false).is_err());
    }
}
