use crate::database::job::Job;
use crate::parser::parse_workflow;
use crate::util::{default_config_path, default_repo_work_path};
use crate::webhook::{Webhook, WebhookConfig, WebhookType};
use chrono::Local;
use config::Config;
use std::collections::HashMap;
use std::env::consts::OS;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{exit, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};
use tokio::sync::mpsc::Sender;

// Lightweight Git client abstraction for easier testing
trait GitClient {
    fn has_remote_branch(&self, work_dir: &str, branch: &str) -> bool;
    fn remote_default_branch(&self, work_dir: &str) -> Option<String>;
    fn remote_branches(&self, work_dir: &str) -> Vec<String>;
}

struct SystemGitClient {}

impl GitClient for SystemGitClient {
    fn has_remote_branch(&self, work_dir: &str, branch: &str) -> bool {
        let remote_ref = format!("refs/remotes/origin/{}", branch);
        match Command::new("git")
            .arg("-C")
            .arg(work_dir)
            .arg("show-ref")
            .arg("--verify")
            .arg("--quiet")
            .arg(&remote_ref)
            .output()
        {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }

    fn remote_default_branch(&self, work_dir: &str) -> Option<String> {
        match network_git_output(
            Command::new("git")
                .arg("-C")
                .arg(work_dir)
                .arg("remote")
                .arg("show")
                .arg("origin"),
        ) {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                stdout
                    .lines()
                    .find(|l| l.contains("HEAD branch:"))
                    .map(|l| l.replace("HEAD branch:", ""))
                    .map(|s| s.trim().to_string())
            }
            _ => None,
        }
    }

    fn remote_branches(&self, work_dir: &str) -> Vec<String> {
        match Command::new("git")
            .arg("-C")
            .arg(work_dir)
            .arg("branch")
            .arg("-r")
            .output()
        {
            Ok(output) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                stdout
                    .lines()
                    .filter_map(|l| {
                        let trimmed = l.trim();
                        if trimmed.is_empty() || trimmed.contains("->") {
                            None
                        } else {
                            Some(trimmed.replace("origin/", ""))
                        }
                    })
                    .collect()
            }
            _ => vec![],
        }
    }
}

// Struct to represent a repository
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct Repo {
    pub name: String,
    pub path: String,
    pub work_dir: String,
    pub last_sha: Option<String>,
    pub target_branch: String,
    pub triggered_branches: Vec<String>,
    pub ssh_key_path: Option<String>,
    pub branch_exclusions: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct Repos {
    pub path: String,
    pub target_branch: Option<String>,
    pub ssh_key_path: Option<String>,
    pub branch_exclusions: Option<String>,
}

impl Default for Repo {
    fn default() -> Repo {
        Repo {
            name: "".to_string(),
            path: "".to_string(),
            work_dir: "".to_string(),
            last_sha: None,
            target_branch: "".to_string(),
            triggered_branches: vec![],
            ssh_key_path: None,
            branch_exclusions: None,
        }
    }
}

impl Repo {
    pub fn new(
        name: String,
        path: String,
        work_dir: String,
        last_sha: Option<String>,
        target_branch: String,
    ) -> Repo {
        Repo {
            name,
            path,
            work_dir,
            last_sha,
            target_branch,
            triggered_branches: vec![],
            ssh_key_path: None,
            branch_exclusions: None,
        }
    }

    pub fn prepare(&mut self) {
        // clone if not exist
        println!("Preparing {}", self.name);
        // Build SSH command, optionally with a specific identity file. Set
        // PHANTOMCI_KNOWN_HOSTS=<file> to verify host keys against a pinned known_hosts file.
        let ssh_cmd = build_git_ssh_command(
            self.ssh_key_path.as_deref(),
            env::var("PHANTOMCI_KNOWN_HOSTS").ok().as_deref(),
        );
        env::set_var("GIT_SSH_COMMAND", ssh_cmd);
        if !Path::new(&self.work_dir).exists()
            && fs::create_dir_all(Path::new(&self.work_dir)).is_ok()
        {
            println!("Created directory: {}", self.work_dir);
            println!("Cloning: {}", self.work_dir);
            self.clone_repo();
            self.get_default_branch();
        }

        // A failed clone removes the work dir. Leave the retry to the poll loop: resolving the
        // branch here would clone again at once (fetch_pull re-clones a missing repo) and keep
        // the remaining repos waiting for a second timeout.
        if !Path::new(&format!("{}/.git", self.work_dir)).exists() {
            eprintln!(
                "Skipping initial branch resolution for {}: not cloned yet, will retry on next poll",
                self.name
            );
            return;
        }

        // Only resolve branch if target_branch is not empty
        // If it's empty, we monitor all branches and don't want to fix it to one here.
        if !self.target_branch.is_empty() {
            let branch = self.target_branch.clone();
            self.last_sha = self.git_latest_sha(&branch);
        }
    }

    // Resolve an effective branch based on a preferred branch name and remote state.
    // Behavior:
    // - If preferred is empty: use remote default if available.
    // - If preferred exists on remote: use it.
    // - Else: fall back to remote default if available.
    // - Update self.target_branch consistently when a choice is made.
    fn resolve_effective_branch_with(
        &mut self,
        preferred: &str,
        git: &dyn GitClient,
    ) -> Option<String> {
        let p = preferred.trim();

        if p.is_empty() {
            if let Some(def) = git.remote_default_branch(&self.work_dir) {
                println!(
                    "Using remote default branch '{}' for {}",
                    def, self.path
                );
                self.target_branch = def.clone();
                return Some(def);
            }
            return None;
        }

        if git.has_remote_branch(&self.work_dir, p) {
            if self.target_branch != p {
                println!("Using preferred branch '{}' for {}", p, self.path);
            }
            self.target_branch = p.to_string();
            return Some(p.to_string());
        }

        // Fallback to remote default
        if let Some(def) = git.remote_default_branch(&self.work_dir) {
            if def != p {
                // Expected fallback -> info-level style
                println!(
                    "Preferred branch '{}' not found; falling back to remote default '{}'",
                    p, def
                );
            }
            self.target_branch = def.clone();
            return Some(def);
        }

        // Both missing -> error
        eprintln!(
            "Neither preferred branch '{}' nor remote default branch exist for {}",
            p, self.path
        );
        None
    }

    pub async fn send_webhook(&self, message: String, repo: &Repo) {
        let title = repo
            .path
            .rsplit('/')
            .next()
            .unwrap_or(repo.path.as_str());

        if let Ok(discord_url) = env::var("DISCORD_WEBHOOK_URL") {
            let webhook = Webhook::new(WebhookConfig::new(
                title,
                discord_url.as_str(),
                WebhookType::Discord,
                &message,
            ));
            webhook.send().await;
        }
        if let Ok(slack_url) = env::var("SLACK_WEBHOOK_URL") {
            let webhook = Webhook::new(WebhookConfig::new(
                title,
                slack_url.as_str(),
                WebhookType::Slack,
                &message,
            ));
            webhook.send().await;
        }
        if let Ok(custom_url) = env::var("CUSTOM_WEBHOOK_URL") {
            let webhook = Webhook::new(WebhookConfig::new(
                title,
                custom_url.as_str(),
                WebhookType::Custom,
                &message,
            ));
            webhook.send().await;
        }
    }

    pub fn check_repo_changes(&mut self) {
        if self.target_branch.is_empty() {
            let git = SystemGitClient {};
            if let Err(e) = self.fetch_pull() {
                eprintln!("Error during git fetch for {}: {}", self.path, e);
                return;
            }
            let branches = git.remote_branches(&self.work_dir);
            let exclusions: Vec<String> = self.branch_exclusions.as_ref()
                .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
                .unwrap_or_default();

            for branch in branches {
                if exclusions.contains(&branch) {
                    continue;
                }
                self.check_branch_changes(&branch);
            }
        } else {
            let branch = self.target_branch.clone();
            self.check_branch_changes(&branch);
        }
    }

    fn check_branch_changes(&mut self, branch: &str) {
        if let Some(latest_sha) = self.git_latest_sha(branch) {
            // read last known SHA from DB (empty string if none)
            let last_sha = self.get_sha_by_repo(branch);

            if last_sha.is_empty() {
                // first-time initialization
                self.set_sha_by_repo(branch, latest_sha.clone());
                if self.target_branch == branch || self.target_branch.is_empty() {
                    self.last_sha = Some(latest_sha);
                }
                return;
            }

            if last_sha != latest_sha {
                // Persist the new SHA first
                self.set_sha_by_repo(branch, latest_sha.clone());

                // Mark branch as triggered
                self.triggered_branches.push(branch.to_string());
                if self.target_branch == branch || self.target_branch.is_empty() {
                    self.last_sha = Some(latest_sha.clone());
                }

                println!("========================================================");
                println!("{}", Local::now().format("%Y-%m-%d %H:%M:%S"));
                println!(
                    "Change detected in repo: {} [branch: {}]\nNew SHA: {}",
                    self.path, branch, latest_sha
                );
                println!("========================================================");
            }
        }
    }

    // Check for changes in a repository and handle them
    pub async fn check_repo_triggered(&mut self, tx_clone: Sender<String>) {
        let branches = self.triggered_branches.clone();
        self.triggered_branches.clear();

        for branch in branches {
            Job::update_start_time(self.path.clone(), branch.clone());

            // Ensure working copy is updated to the latest remote state for the branch
            if let Err(e) = self.pull_branch(&branch) {
                eprintln!(
                    "Failed to update working tree for {} on {}: {}",
                    self.path, branch, e
                );
            }

            // Mark job running and trigger workflow processing
            Job::update_status(
                self.path.clone(),
                branch.clone(),
                "running".to_string(),
            );

            // Parse workflow file
            let repo_name = self
                .path
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_string();
            if let Some(base) = default_repo_work_path(repo_name) {
                let wp = format!("{}/workflow/{}.toml", base, branch);
                let workflow_path = Path::new(&wp);
                if workflow_path.exists() {
                    if let Some(wp_str) = workflow_path.to_str() {
                        // Temporarily set target_branch so parse_workflow uses the correct one if needed
                        let old_target = self.target_branch.clone();
                        self.target_branch = branch.clone();
                        parse_workflow(wp_str, self.to_owned(), tx_clone.clone()).await;
                        self.target_branch = old_target;
                    } else {
                        eprintln!("Invalid workflow path");
                    }
                } else {
                    eprintln!("Workflow file not found at {}", wp);
                }
            } else {
                eprintln!("Failed to determine default repo work path; skipping workflow parse");
            }
        }
    }

    pub fn git_latest_sha(&mut self, branch: &str) -> Option<String> {
        if let Err(e) = self.fetch_pull() {
            eprintln!("Error during git fetch: {}", e);
            // Do not continue if fetch failed; prevent using potentially stale data
            return None;
        }

        // Resolve an effective branch using remote existence/defaults
        let git = SystemGitClient {};
        let resolved = self.resolve_effective_branch_with(branch, &git);
        let Some(effective) = resolved else {
            eprintln!(
                "Unable to resolve a branch for repo {}; neither preferred nor remote default exists",
                self.path
            );
            return None;
        };

        // Now safe to rev-parse origin/<effective>
        let cmd_desc = format!("git -C {} rev-parse origin/{}", &self.work_dir, effective);
        match Command::new("git")
            .arg("-C")
            .arg(&self.work_dir)
            .arg("rev-parse")
            .arg(format!("origin/{}", effective))
            .output()
        {
            Ok(output) if output.status.success() => {
                Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
            }
            Ok(output) => {
                let code = output.status.code().unwrap_or(-1);
                eprintln!(
                    "git rev-parse failed (exit code {})\ncommand: {}\nstderr: {}\nstdout: {}",
                    code,
                    cmd_desc,
                    String::from_utf8_lossy(&output.stderr),
                    String::from_utf8_lossy(&output.stdout)
                );
                None
            }
            Err(err) => {
                eprintln!("Failed to execute {}: {}", cmd_desc, err);
                None
            }
        }
    }

    pub fn fetch_pull(&mut self) -> Result<(), anyhow::Error> {
        // Ensure we have a valid repo directory
        let git_dir = format!("{}/.git", self.work_dir);
        if !Path::new(&git_dir).exists() {
            // Attempt a fresh clone if the repo is missing
            self.clone_repo();
        }

        // Ensure the remote URL is correct (some environments may have stale/malformed origin)
        let current_url = Command::new("git")
            .arg("-C")
            .arg(&self.work_dir)
            .arg("remote")
            .arg("get-url")
            .arg("origin")
            .output();

        let needs_update = match current_url {
            Ok(o) if o.status.success() => {
                let url = String::from_utf8_lossy(&o.stdout).trim().to_string();
                url != self.path
            }
            _ => true, // no origin or failed; ensure it's set below
        };

        if needs_update {
            // Try to set the correct origin URL
            let _ = Command::new("git")
                .arg("-C")
                .arg(&self.work_dir)
                .arg("remote")
                .arg("remove")
                .arg("origin")
                .output();
            let set_out = Command::new("git")
                .arg("-C")
                .arg(&self.work_dir)
                .arg("remote")
                .arg("add")
                .arg("origin")
                .arg(&self.path)
                .output()?;
            if !set_out.status.success() {
                anyhow::bail!(
                    "failed to set origin: {}",
                    String::from_utf8_lossy(&set_out.stderr)
                );
            }
        }

        // Depth 1 on every fetch: after a force-push the new tip shares no history with the
        // old one, and a fetch without --depth would download all of it into the shallow clone.
        let out = network_git_output(
            Command::new("git")
                .arg("-C")
                .arg(&self.work_dir)
                .arg("fetch")
                .arg("--depth=1")
                .arg("--all")
                .arg("--prune"),
        )?;
        if !out.status.success() {
            let code = out.status.code().unwrap_or(-1);
            let cmd_desc = format!("git -C {} fetch --all --prune", &self.work_dir);
            anyhow::bail!(
                "git fetch failed (exit code {})\ncommand: {}\nstderr: {}\nstdout: {}",
                code,
                cmd_desc,
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout)
            );
        }
        Ok(())
    }

    pub fn pull_branch(&mut self, branch: &str) -> Result<(), anyhow::Error> {
        // Ensure the local branch exists and is set to track the remote branch
        let checkout_output = Command::new("git")
            .arg("-C")
            .arg(&self.work_dir)
            .arg("checkout")
            .arg("-B")
            .arg(branch)
            .arg(format!("origin/{}", branch))
            .output()?;
        if !checkout_output.status.success() {
            eprintln!(
                "git checkout -B failed for {}/{}\nstderr: {}\nstdout: {}",
                self.path,
                branch,
                String::from_utf8_lossy(&checkout_output.stderr),
                String::from_utf8_lossy(&checkout_output.stdout)
            );
        }

        // Move to the tip that fetch_pull just fetched. A `git pull` would fetch again without
        // --depth, and after a force-push that downloads the whole new history.
        let reset_output = Command::new("git")
            .arg("-C")
            .arg(&self.work_dir)
            .arg("reset")
            .arg("--hard")
            .arg(format!("origin/{}", branch))
            .output()?;
        if !reset_output.status.success() {
            let code = reset_output.status.code().unwrap_or(-1);
            anyhow::bail!(
                "git reset --hard origin/{} failed (exit code {})\nstderr: {}\nstdout: {}",
                branch,
                code,
                String::from_utf8_lossy(&reset_output.stderr),
                String::from_utf8_lossy(&reset_output.stdout)
            );
        }

        println!("Updated working copy for {} on branch {}", self.path, branch);
        Ok(())
    }

    pub fn write_repo_to_config(&mut self) {
        let name = self.path.rsplit('/').next().unwrap();
        let config_entry = format!(
            "[{}]\n\
    path = \"{}\"\n\
    target_branch = \"{}\"\n\
    ssh_key_path = \"{}\"\n\n\
    ",
            name,
            self.path,
            self.target_branch,
            self.ssh_key_path.clone().unwrap_or_default()
        );
        if let Some(config_path) = default_config_path() {
            let repo_config = format!("{}Repo.toml", config_path);
            if Path::new(&repo_config.as_str()).exists() {
                if let Ok(mut f) = OpenOptions::new().append(true).open(repo_config) {
                    if let Err(e) = f.write_all(config_entry.as_ref()) {
                        println!("{:?}", e);
                    }
                }
            }
        }
    }

    fn clone_repo(&mut self) {
        // Determine parent directory robustly
        let parent = Path::new(&self.work_dir)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| Path::new("/").to_path_buf());

        if let Err(e) = std::fs::create_dir_all(&parent) {
            eprintln!("Failed to create directory {}: {}", parent.display(), e);
        }
        // Work copies are shallow: workflows build the checked-out tree and read HEAD, never
        // history. Full history made a fresh clone of a large repo take 12.5 minutes.
        // --no-single-branch is required because --depth alone implies --single-branch, which
        // would fetch only the remote's default branch and break target_branch and its fallback.
        match network_git_output(
            Command::new("git")
                .arg("-C")
                .arg(&parent)
                .arg("clone")
                .arg("--depth=1")
                .arg("--no-single-branch")
                .arg(&self.path)
                .arg(&self.work_dir), // explicitly clone into target dir
        ) {
            Ok(output) => {
                let git_repo_path = format!("{}/.git", self.work_dir);
                if output.status.success() && Path::new(&git_repo_path).exists() {
                    let code = output.status.code().unwrap_or(0);
                    println!("git clone succeeded (exit code {}): {}", code, self.path);
                } else {
                    let code = output.status.code().unwrap_or(-1);
                    eprintln!(
                        "git clone failed (exit code {}) for {}\ncommand: git -C {} clone {} {}\nstderr: {}\nstdout: {}",
                        code,
                        self.path,
                        parent.display(),
                        self.path,
                        self.work_dir,
                        String::from_utf8_lossy(&output.stderr),
                        String::from_utf8_lossy(&output.stdout)
                    );
                    let _ = fs::remove_dir_all(Path::new(&self.work_dir));
                }
            }
            Err(err) => {
                eprintln!(
                    "Failed to execute git clone for {}: {}\ncommand: git -C {} clone {} {}",
                    self.path,
                    err,
                    parent.display(),
                    self.path,
                    self.work_dir
                );
                let _ = fs::remove_dir_all(Path::new(&self.work_dir));
            }
        }
    }

    fn get_default_branch(&mut self) -> String {
        let mut head_branch = "master".to_string();

        let cmd_desc = format!("git -C {} remote show origin", &self.work_dir);
        match network_git_output(
            Command::new("git")
                .arg("-C")
                .arg(&self.work_dir)
                .arg("remote")
                .arg("show")
                .arg("origin"),
        ) {
            Ok(output) => {
                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    if let Some(s) = stdout
                        .lines()
                        .find(|l| l.contains("HEAD branch:"))
                        .map(|l| l.replace("HEAD branch:", ""))
                    {
                        head_branch = s.trim().to_string();
                        // Informational log only; not an error
                        println!("Resolved remote default branch: {}", head_branch);
                    }
                } else {
                    let code = output.status.code().unwrap_or(-1);
                    eprintln!(
                        "git remote show origin failed (exit code {})\ncommand: {}\nstderr: {}\nstdout: {}",
                        code,
                        cmd_desc,
                        String::from_utf8_lossy(&output.stderr),
                        String::from_utf8_lossy(&output.stdout)
                    );
                }
            }
            Err(err) => {
                eprintln!("Failed to execute {}: {}", cmd_desc, err);
            }
        }

        head_branch
    }

    fn get_sha_by_repo(&self, branch: &str) -> String {
        let repo = String::from(&self.path);
        let jobs = Job::get_jobs_by_repo(repo, branch.to_string());
        let mut sha = String::new();
        for job in jobs {
            sha = job.sha;
        }
        sha
    }

    fn set_sha_by_repo(&self, branch: &str, latest_sha: String) {
        Job::update_sha(
            String::from(&self.path),
            branch.to_string(),
            latest_sha.clone(),
        );
    }
}

pub fn load_repos_from_config(config_dir: &str) -> Vec<Repo> {
    let repo_config = format!("{}Repo.toml", &config_dir);
    let mut repos = vec![];
    if let Ok(config_file) = Config::builder()
        .add_source(config::File::with_name(repo_config.as_str()))
        .build()
    {
        if let Ok(map) = config_file.try_deserialize::<HashMap<String, Repos>>() {
            map.iter().for_each(|r| {
                // println!("{:?}", r);
                repos.push(Repo {
                    name: r.0.to_string(),
                    path: r.1.path.to_string(),
                    work_dir: repo_work_dir(r.1),
                    last_sha: None,
                    // When not specified in config, leave empty so we can resolve remote default later
                    target_branch: r.1
                        .to_owned()
                        .target_branch
                        .unwrap_or("".to_string()),
                    triggered_branches: vec![],
                    ssh_key_path: r.1.ssh_key_path.clone().and_then(|s| {
                        let t = s.trim().to_string();
                        if t.is_empty() { None } else { Some(t) }
                    }),
                    branch_exclusions: r.1.branch_exclusions.clone(),
                })
            });
            repos
        } else {
            vec![]
        }
    } else {
        let repo_config = format!("{}Repo.toml", &config_dir);
        create_default_config(&repo_config);
        println!(
            "Config not found !! default config created, please edit;\n{}",
            repo_config
        );
        exit(1);
    }
}

pub fn create_default_config(path: &String) {
    let default_config = r#"
## Example repo configuration
##[sys-compare]
##path = "git@github.com:helloimalemur/sys-compare"
##target_branch = ""  # Optional; if empty or omitted, PhantomCI will monitor all branches
##branch_exclusions = "main,dev"  # Optional; only used when target_branch is empty
##ssh_key_path = "/home/youruser/.ssh/id_ed25519"  # Optional: specify a custom SSH key

"#;
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(default_config.as_ref());
    }
}

pub fn repo_work_dir(repo: &Repos) -> String {
    let rand = rand::random::<u64>();
    let cur_user = whoami::username().unwrap_or_else(|_| "unknown".to_string());
    // Resolve a stable repo name tail or fall back to random
    let repo_name = repo
        .path
        .rsplit('/')
        .next()
        .map(|s| s.to_string())
        .unwrap_or_else(|| rand.to_string());

    if cur_user.contains("root") {
        match OS {
            "linux" => format!("/root/.cache/phantom_ci/{}", repo_name),
            "macos" => format!(
                "/var/root/.cache/phantom_ci/{}",
                repo_name
            ),
            &_ => format!("/tmp/phantom_ci/{}", repo_name),
        }
    } else {
        match OS {
            "linux" => format!(
                "/home/{}/.cache/phantom_ci/{}",
                cur_user, repo_name
            ),
            "macos" => format!(
                "/Users/{}/Library/Caches/com.helloimalemur.phantom_ci/{}",
                cur_user, repo_name
            ),
            &_ => format!("/tmp/phantom_ci/{}", repo_name),
        }
    }
}

/// Single-quote `s` for the shell that interprets `GIT_SSH_COMMAND`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Compose `GIT_SSH_COMMAND`.
///
/// - With a non-empty `known_hosts` file the server's host key must match it
///   (`StrictHostKeyChecking=yes`), so a machine-in-the-middle cannot feed the runner malicious
///   commits (which would then be executed as build steps).
/// - Without it the previous behaviour is kept (`StrictHostKeyChecking=no`) for compatibility.
/// - `BatchMode=yes` makes ssh fail instead of waiting for a prompt that nobody can answer.
/// Upper bound for one network git command (clone, fetch, pull, `remote show`).
/// Override with PHANTOMCI_GIT_TIMEOUT_SECS. The SSH keepalive in `build_git_ssh_command`
/// catches a dead link within about a minute; this ceiling catches a server that keeps the
/// SSH session alive while its git process hangs, which keepalives cannot detect.
/// It must stay well above the slowest healthy clone: a 237 MB repo took 12.5 minutes,
/// most of it silent while the server built the pack.
const DEFAULT_GIT_NETWORK_TIMEOUT_SECS: u64 = 1800;

fn git_network_timeout() -> Duration {
    parse_timeout_secs(
        env::var("PHANTOMCI_GIT_TIMEOUT_SECS").ok().as_deref(),
        DEFAULT_GIT_NETWORK_TIMEOUT_SECS,
    )
}

/// Seconds from an env value; empty, zero or unparsable values fall back to `default_secs`.
pub(crate) fn parse_timeout_secs(raw: Option<&str>, default_secs: u64) -> Duration {
    Duration::from_secs(
        raw.and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
            .unwrap_or(default_secs),
    )
}

/// Run a git command that talks to the remote, bounded by `git_network_timeout()`.
/// A hung clone used to block `Command::output()` forever, and because repos are prepared
/// one after another, that stopped polling for every repo.
fn network_git_output(cmd: &mut Command) -> std::io::Result<Output> {
    output_with_timeout(cmd, git_network_timeout())
}

/// Like `Command::output()`, but kills the command (and the ssh it spawned) after `timeout`
/// and returns an `ErrorKind::TimedOut` error.
pub(crate) fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group, so a timeout also kills the ssh child git started. That child
    // inherits our stderr pipe, and the reader thread would block on it if only git died.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let stdout_reader = drain_pipe(child.stdout.take());
    let stderr_reader = drain_pipe(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            // SAFETY: kill(2) with a negative pid signals that process group. The group id is
            // the pid of our child, which has not been reaped yet, so it is still ours.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out after {}s", timeout.as_secs()),
            ));
        }
        thread::sleep(Duration::from_millis(100));
    };
    Ok(Output {
        status,
        stdout: stdout_reader.join().unwrap_or_default(),
        stderr: stderr_reader.join().unwrap_or_default(),
    })
}

fn drain_pipe<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

/// Transport options for every git-over-SSH call. Without them a connection that stalls
/// after it is established (dropped NAT entry, packet loss, server stuck mid-pack) leaves
/// ssh, and the git command waiting on it, blocked forever.
const SSH_TRANSPORT_OPTS: &str =
    "-o ConnectTimeout=30 -o ServerAliveInterval=15 -o ServerAliveCountMax=4";

pub(crate) fn build_git_ssh_command(key: Option<&str>, known_hosts: Option<&str>) -> String {
    let mut cmd = format!("ssh -o BatchMode=yes {}", SSH_TRANSPORT_OPTS);
    match known_hosts.map(str::trim).filter(|s| !s.is_empty()) {
        Some(file) => cmd.push_str(&format!(
            " -o StrictHostKeyChecking=yes -o UserKnownHostsFile={}",
            sh_quote(file)
        )),
        None => cmd.push_str(" -o StrictHostKeyChecking=no"),
    }
    if let Some(k) = key.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.push_str(&format!(" -i {}", sh_quote(k)));
    }
    cmd
}

#[cfg(test)]
mod tests {
    #[test]
    fn git_ssh_command_defaults_stay_compatible() {
        assert_eq!(
            build_git_ssh_command(None, None),
            "ssh -o BatchMode=yes -o ConnectTimeout=30 -o ServerAliveInterval=15 \
             -o ServerAliveCountMax=4 -o StrictHostKeyChecking=no"
        );
        assert_eq!(
            build_git_ssh_command(Some("/root/.ssh/id_ed25519"), Some("  ")),
            "ssh -o BatchMode=yes -o ConnectTimeout=30 -o ServerAliveInterval=15 \
             -o ServerAliveCountMax=4 -o StrictHostKeyChecking=no -i '/root/.ssh/id_ed25519'"
        );
    }

    #[test]
    fn git_ssh_command_always_bounds_stalled_connections() {
        for c in [
            build_git_ssh_command(None, None),
            build_git_ssh_command(Some("/k/id"), Some("/etc/phantomci/known_hosts")),
        ] {
            assert!(c.contains("-o ConnectTimeout=30"), "{c}");
            assert!(c.contains("-o ServerAliveInterval=15"), "{c}");
            assert!(c.contains("-o ServerAliveCountMax=4"), "{c}");
        }
    }

    #[test]
    fn timeout_secs_parsing() {
        let d = DEFAULT_GIT_NETWORK_TIMEOUT_SECS;
        let default = Duration::from_secs(d);
        assert_eq!(parse_timeout_secs(None, d), default);
        assert_eq!(parse_timeout_secs(Some(""), d), default);
        assert_eq!(parse_timeout_secs(Some("0"), d), default);
        assert_eq!(parse_timeout_secs(Some("abc"), d), default);
        assert_eq!(parse_timeout_secs(Some(" 120 "), d), Duration::from_secs(120));
        assert_eq!(parse_timeout_secs(None, 7), Duration::from_secs(7));
    }

    #[cfg(unix)]
    #[test]
    fn output_with_timeout_returns_output_of_fast_commands() {
        let out = output_with_timeout(
            Command::new("sh")
                .arg("-c")
                .arg("echo out; echo err >&2; exit 3"),
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
    }

    #[cfg(unix)]
    #[test]
    fn output_with_timeout_kills_hung_command_and_its_children() {
        // The background `sleep` holds stderr open the way ssh does under git; the call must
        // still return at the deadline instead of waiting for that pipe to close.
        let start = Instant::now();
        let err = output_with_timeout(
            Command::new("sh").arg("-c").arg("sleep 300 & sleep 300"),
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn git_ssh_command_pins_host_keys_when_configured() {
        let c = build_git_ssh_command(Some("/k/id"), Some("/etc/phantomci/known_hosts"));
        assert!(c.contains("StrictHostKeyChecking=yes"), "{c}");
        assert!(c.contains("UserKnownHostsFile='/etc/phantomci/known_hosts'"), "{c}");
        assert!(!c.contains("StrictHostKeyChecking=no"), "{c}");
        assert!(c.ends_with("-i '/k/id'"), "{c}");
    }

    #[test]
    fn git_ssh_command_quotes_paths() {
        let c = build_git_ssh_command(Some("/a b/it's"), Some("/x y/known"));
        assert!(c.contains("'/x y/known'"), "{c}");
        assert!(c.contains("'/a b/it'\\''s'"), "{c}");
    }

    use super::*;

    struct MockGitClient {
        present: Vec<String>,
        default: Option<String>,
    }

    impl GitClient for MockGitClient {
        fn has_remote_branch(&self, _work_dir: &str, branch: &str) -> bool {
            self.present.iter().any(|b| b == branch)
        }
        fn remote_default_branch(&self, _work_dir: &str) -> Option<String> {
            self.default.clone()
        }
        fn remote_branches(&self, _work_dir: &str) -> Vec<String> {
            self.present.clone()
        }
    }

    fn dummy_repo() -> Repo {
        Repo {
            name: "test".into(),
            path: "git@example.com:org/repo.git".into(),
            work_dir: "/tmp/phantom_ci-test".into(),
            last_sha: None,
            target_branch: "".into(),
            triggered_branches: vec![],
            ssh_key_path: None,
            branch_exclusions: None,
        }
    }

    #[test]
    fn resolver_uses_preferred_when_exists() {
        let mut repo = dummy_repo();
        repo.target_branch = "stale".into();
        let git = MockGitClient {
            present: vec!["feature".into()],
            default: Some("main".into()),
        };
        let res = repo.resolve_effective_branch_with("feature", &git);
        assert_eq!(res.as_deref(), Some("feature"));
        assert_eq!(repo.target_branch, "feature");
    }

    #[test]
    fn resolver_falls_back_to_default_when_preferred_missing() {
        let mut repo = dummy_repo();
        let git = MockGitClient {
            present: vec![],
            default: Some("main".into()),
        };
        let res = repo.resolve_effective_branch_with("feature", &git);
        assert_eq!(res.as_deref(), Some("main"));
        assert_eq!(repo.target_branch, "main");
    }

    #[test]
    fn resolver_none_when_both_missing() {
        let mut repo = dummy_repo();
        let git = MockGitClient {
            present: vec![],
            default: None,
        };
        let res = repo.resolve_effective_branch_with("feature", &git);
        assert!(res.is_none());
        // target_branch should remain unchanged (empty)
        assert_eq!(repo.target_branch, "");
    }

    #[test]
    fn resolver_uses_default_when_preferred_empty() {
        let mut repo = dummy_repo();
        let git = MockGitClient {
            present: vec![],
            default: Some("main".into()),
        };
        let res = repo.resolve_effective_branch_with("", &git);
        assert_eq!(res.as_deref(), Some("main"));
        assert_eq!(repo.target_branch, "main");
    }
}

#[cfg(test)]
mod clone_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Scratch directory under the system temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir =
                env::temp_dir().join(format!("phantom_ci-{}-{}-{}", std::process::id(), n, name));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A bare remote whose HEAD is `main`, and a non-bare clone used to author commits.
    struct Upstream {
        bare: PathBuf,
        work: PathBuf,
    }

    impl Upstream {
        fn new(scratch: &Scratch) -> Upstream {
            let bare = scratch.0.join("remote.git");
            let work = scratch.0.join("upstream-work");
            git(
                &scratch.0,
                &[
                    "init",
                    "-q",
                    "--bare",
                    "--initial-branch=main",
                    bare.to_str().unwrap(),
                ],
            );
            git(
                &scratch.0,
                &[
                    "init",
                    "-q",
                    "--initial-branch=main",
                    work.to_str().unwrap(),
                ],
            );
            git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
            Upstream { bare, work }
        }

        fn url(&self) -> String {
            format!("file://{}", self.bare.display())
        }

        /// Commits `content` to `file` on the working clone's current branch and returns the sha.
        fn commit(&self, file: &str, content: &str) -> String {
            fs::write(self.work.join(file), content).unwrap();
            git(&self.work, &["add", "-A"]);
            git(&self.work, &["commit", "-q", "-m", file]);
            git(&self.work, &["rev-parse", "HEAD"])
        }
    }

    fn repo_for(upstream: &Upstream, work_dir: &Path, target: &str) -> Repo {
        Repo {
            name: "test".to_string(),
            path: upstream.url(),
            work_dir: work_dir.display().to_string(),
            target_branch: target.to_string(),
            last_sha: None,
            triggered_branches: vec![],
            ssh_key_path: None,
            branch_exclusions: None,
        }
    }

    #[test]
    fn clone_keeps_only_the_tip_and_picks_up_new_commits() {
        let s = Scratch::new("tip");
        let up = Upstream::new(&s);
        up.commit("a.txt", "a");
        up.commit("b.txt", "b");
        let tip = up.commit("c.txt", "c");
        git(&up.work, &["push", "-q", "origin", "main"]);

        let work = s.0.join("work");
        let mut repo = repo_for(&up, &work, "main");
        repo.clone_repo();
        assert_eq!(
            git(&work, &["rev-parse", "--is-shallow-repository"]),
            "true"
        );
        assert_eq!(git(&work, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(repo.git_latest_sha("main").as_deref(), Some(tip.as_str()));

        let next = up.commit("d.txt", "d");
        git(&up.work, &["push", "-q", "origin", "main"]);
        assert_eq!(repo.git_latest_sha("main").as_deref(), Some(next.as_str()));
        repo.pull_branch("main").unwrap();
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), next);
        assert_eq!(git(&work, &["rev-list", "--count", "HEAD"]), "1");
    }

    #[test]
    fn force_push_is_fetched_without_the_new_history() {
        let s = Scratch::new("force");
        let up = Upstream::new(&s);
        up.commit("a.txt", "a");
        up.commit("b.txt", "b");
        git(&up.work, &["push", "-q", "origin", "main"]);

        let work = s.0.join("work");
        let mut repo = repo_for(&up, &work, "main");
        repo.clone_repo();

        // Rewrite main as an unrelated three-commit history and force-push it.
        git(&up.work, &["checkout", "-q", "--orphan", "rewritten"]);
        up.commit("x1.txt", "1");
        up.commit("x2.txt", "2");
        let new_tip = up.commit("x3.txt", "3");
        git(&up.work, &["push", "-q", "-f", "origin", "rewritten:main"]);

        assert_eq!(
            repo.git_latest_sha("main").as_deref(),
            Some(new_tip.as_str())
        );
        repo.pull_branch("main").unwrap();
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), new_tip);
        assert_eq!(git(&work, &["rev-list", "--count", "origin/main"]), "1");
        assert_eq!(git(&work, &["status", "--porcelain"]), "");
    }

    #[test]
    fn existing_full_clone_still_updates() {
        let s = Scratch::new("full");
        let up = Upstream::new(&s);
        up.commit("a.txt", "a");
        up.commit("b.txt", "b");
        git(&up.work, &["push", "-q", "origin", "main"]);

        // A work copy as cloned before the shallow change.
        let work = s.0.join("work");
        let url = up.url();
        git(&s.0, &["clone", "-q", url.as_str(), work.to_str().unwrap()]);
        assert_eq!(git(&work, &["rev-list", "--count", "HEAD"]), "2");

        let mut repo = repo_for(&up, &work, "main");
        let next = up.commit("c.txt", "c");
        git(&up.work, &["push", "-q", "origin", "main"]);
        assert_eq!(repo.git_latest_sha("main").as_deref(), Some(next.as_str()));
        repo.pull_branch("main").unwrap();
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), next);
    }

    #[test]
    fn empty_target_branch_clones_every_branch_shallowly() {
        let s = Scratch::new("any");
        let up = Upstream::new(&s);
        up.commit("a.txt", "a");
        up.commit("b.txt", "b");
        git(&up.work, &["push", "-q", "origin", "main"]);
        git(&up.work, &["checkout", "-q", "-b", "feature"]);
        up.commit("f1.txt", "f1");
        let feature = up.commit("f2.txt", "f2");
        git(&up.work, &["push", "-q", "origin", "feature"]);
        git(&up.work, &["checkout", "-q", "main"]);

        let work = s.0.join("work");
        let mut repo = repo_for(&up, &work, "");
        repo.clone_repo();
        let mut branches = SystemGitClient {}.remote_branches(&work.display().to_string());
        branches.sort();
        assert_eq!(branches, vec!["feature".to_string(), "main".to_string()]);
        assert_eq!(git(&work, &["rev-list", "--count", "origin/feature"]), "1");
        assert_eq!(
            repo.git_latest_sha("feature").as_deref(),
            Some(feature.as_str())
        );
    }

    #[test]
    fn missing_target_branch_falls_back_to_remote_default() {
        let s = Scratch::new("fallback");
        let up = Upstream::new(&s);
        up.commit("a.txt", "a");
        let tip = up.commit("b.txt", "b");
        git(&up.work, &["push", "-q", "origin", "main"]);

        let work = s.0.join("work");
        let mut repo = repo_for(&up, &work, "deploy");
        repo.clone_repo();
        assert_eq!(repo.git_latest_sha("deploy").as_deref(), Some(tip.as_str()));
        assert_eq!(repo.target_branch, "main");
    }
}
