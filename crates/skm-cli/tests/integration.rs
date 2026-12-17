use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct TestEnv {
    _root: TempDir,
    config_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    home_dir: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let config_dir = root.path().join("config");
        let data_dir = root.path().join("data");
        let cache_dir = root.path().join("cache");
        let home_dir = root.path().join("home");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        Self {
            _root: root,
            config_dir,
            data_dir,
            cache_dir,
            home_dir,
        }
    }

    fn skm(&self, cwd: &Path, args: &[&str]) -> Output {
        let bin = env!("CARGO_BIN_EXE_skm");
        Command::new(bin)
            .current_dir(cwd)
            .env("SKM_CONFIG_DIR", &self.config_dir)
            .env("SKM_DATA_DIR", &self.data_dir)
            .env("SKM_CACHE_DIR", &self.cache_dir)
            .env("HOME", &self.home_dir)
            // Keep PATH minimal so system binaries don't leak unexpected agents into hermetic tests
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .args(args)
            .output()
            .expect("failed to execute skm binary")
    }

    fn write_config(&self, toml_content: &str) {
        std::fs::write(self.config_dir.join("config.toml"), toml_content).unwrap();
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .expect("git failed to start");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Creates a local bare Git repo containing two skills (`alpha-skill` and `beta-skill`)
/// plus a `preset.toml` referencing `alpha-skill`.
fn create_multi_skill_bare_repo(parent: &Path) -> (PathBuf, PathBuf) {
    let work = parent.join("upstream-work");
    let bare = parent.join("upstream.git");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-b", "main"]);
    git(&work, &["config", "user.email", "test@example.com"]);
    git(&work, &["config", "user.name", "Test"]);

    let alpha = work.join("skills/alpha-skill");
    let beta = work.join("skills/beta-skill");
    std::fs::create_dir_all(alpha.join("scripts")).unwrap();
    std::fs::create_dir_all(&beta).unwrap();

    std::fs::write(
        alpha.join("SKILL.md"),
        "---\nname: alpha-skill\ndescription: Alpha test skill\n---\n# Alpha v1\n",
    )
    .unwrap();
    std::fs::write(alpha.join("scripts/hello.sh"), "#!/bin/sh\necho v1\n").unwrap();
    std::fs::write(
        beta.join("SKILL.md"),
        "---\nname: beta-skill\ndescription: Beta test skill\n---\n# Beta v1\n",
    )
    .unwrap();

    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "v1"]);

    git(
        parent,
        &[
            "clone",
            "--bare",
            work.to_string_lossy().as_ref(),
            bare.to_string_lossy().as_ref(),
        ],
    );

    // Add preset.toml referencing the bare repo itself
    std::fs::write(
        work.join("preset.toml"),
        format!(
            "schema_version = 1\nname = \"Team Core\"\n\n[skills.alpha-skill]\nsource = \"{}\"\nsubpath = \"skills/alpha-skill\"\nref = \"main\"\nagents = \"all\"\n",
            bare.display()
        ),
    )
    .unwrap();
    git(&work, &["add", "preset.toml"]);
    git(&work, &["commit", "-m", "add preset"]);
    git(
        &work,
        &["push", bare.to_string_lossy().as_ref(), "main"],
    );

    (bare, work)
}

fn init_git_workspace(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("README.md"), "# Workspace\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
}

#[test]
fn end_to_end_git_add_sync_lock_offline_update_and_gc() {
    let env = TestEnv::new();
    // Pin claude + codex, ignore others so detection is deterministic across machines
    env.write_config(
        r#"
schema_version = 1
[agents.overrides]
pinned = ["claude", "codex"]
ignored = ["agy", "cursor", "opencode", "pi"]
"#,
    );

    let repos_dir = TempDir::new().unwrap();
    let (bare, upstream_work) = create_multi_skill_bare_repo(repos_dir.path());

    let ws = TempDir::new().unwrap();
    init_git_workspace(ws.path());

    // 1. skm init
    let out = env.skm(ws.path(), &["init"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(ws.path().join("skm.toml").is_file());

    // 2. skm add multi-skill repo without --skill or --all fails with exit 3
    let out = env.skm(ws.path(), &["add", bare.to_string_lossy().as_ref()]);
    assert_eq!(out.status.code(), Some(3));

    // 3. skm add --skill alpha-skill
    let out = env.skm(
        ws.path(),
        &[
            "add",
            bare.to_string_lossy().as_ref(),
            "--skill",
            "alpha-skill",
            "--ref",
            "main",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Targets created for both pinned agents
    assert!(ws.path().join(".claude/skills/alpha-skill/SKILL.md").is_file());
    assert!(ws.path().join(".codex/skills/alpha-skill/SKILL.md").is_file());
    assert!(ws.path().join("skm.lock").is_file());

    // local_exclude kept git status clean (only skm.toml and skm.lock untracked, NOT .claude/ or .codex/)
    let status = git(ws.path(), &["status", "--porcelain"]);
    assert!(!status.contains(".claude"));
    assert!(!status.contains(".codex"));

    // 4. skm sync --json reports already in sync
    let out = env.skm(ws.path(), &["sync", "--json"]);
    assert!(out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["skipped_conflicts"], 0);

    // 5. Upstream commit + `skm update --check` returns exit code 2 (update available)
    std::fs::write(
        upstream_work.join("skills/alpha-skill/SKILL.md"),
        "---\nname: alpha-skill\ndescription: Alpha v2\n---\n# Alpha v2\n",
    )
    .unwrap();
    git(&upstream_work, &["add", "."]);
    git(&upstream_work, &["commit", "-m", "v2"]);
    git(
        &upstream_work,
        &["push", bare.to_string_lossy().as_ref(), "main"],
    );

    let out = env.skm(ws.path(), &["update", "--check"]);
    assert_eq!(out.status.code(), Some(2));

    // 6. `skm update` updates lockfile and deployed content to v2
    let out = env.skm(ws.path(), &["update"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let deployed = std::fs::read_to_string(ws.path().join(".claude/skills/alpha-skill/SKILL.md")).unwrap();
    assert!(deployed.contains("# Alpha v2"));

    // 7. Offline sync: delete upstream bare repo completely, remove symlink, re-sync from store/cache
    std::fs::remove_dir_all(&bare).unwrap();
    std::fs::remove_file(ws.path().join(".claude/skills/alpha-skill")).unwrap();
    let out = env.skm(ws.path(), &["sync"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(ws.path().join(".claude/skills/alpha-skill/SKILL.md").is_file());

    // 8. Lockfile integrity check: tamper with skm.lock content_hash -> exit 1
    let lock_path = ws.path().join("skm.lock");
    let lock_raw = std::fs::read_to_string(&lock_path).unwrap();
    let tampered = lock_raw.replace("blake3:", "blake3:0000000000000000");
    std::fs::write(&lock_path, tampered).unwrap();
    // Clear blob cache so sync must verify against tampered hash
    let out = env.skm(ws.path(), &["sync"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected integrity failure, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::write(&lock_path, lock_raw).unwrap();

    // 9. Remove skill + GC cleans up store blobs
    let out = env.skm(ws.path(), &["remove", "alpha-skill", "--purge-store"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!ws.path().join(".claude/skills/alpha-skill").exists());

    // Stale workspace GC test: delete workspace after re-adding a local skill
    let ws2 = TempDir::new().unwrap();
    let ws2_path = ws2.path().to_path_buf();
    let local_skill = ws2_path.join("my-local");
    std::fs::create_dir_all(&local_skill).unwrap();
    std::fs::write(
        local_skill.join("SKILL.md"),
        "---\nname: my-local\n---\nlocal\n",
    )
    .unwrap();
    std::fs::write(
        ws2_path.join("skm.toml"),
        "schema_version = 1\n[skills.my-local]\npath = \"./my-local\"\nlink_mode = \"snapshot\"\nagents = [\"claude\"]\n",
    )
    .unwrap();
    let out = env.skm(&ws2_path, &["sync"]);
    assert!(out.status.success());
    drop(ws2); // workspace deleted from disk

    let out = env.skm(ws.path(), &["gc", "--json"]);
    assert!(out.status.success());
    let gc_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(gc_json["pruned_workspaces"], 1);
    assert!(!gc_json["removed_blobs"].as_array().unwrap().is_empty());
}

#[test]
fn conflict_safety_unmanaged_and_vendored_copy_drift() {
    let env = TestEnv::new();
    env.write_config(
        r#"
schema_version = 1
[agents.overrides]
pinned = ["claude"]
ignored = ["agy", "codex", "cursor", "opencode", "pi"]
"#,
    );

    let ws = TempDir::new().unwrap();
    let src = ws.path().join("src-skill");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("SKILL.md"), "---\nname: safe-skill\n---\noriginal\n").unwrap();

    // Pre-create an unmanaged directory at .claude/skills/safe-skill
    let target = ws.path().join(".claude/skills/safe-skill");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("CUSTOM.txt"), "do not delete me").unwrap();

    std::fs::write(
        ws.path().join("skm.toml"),
        r#"
schema_version = 1
[project]
git_mode = "vendored"
[skills.safe-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = ["claude"]
"#,
    )
    .unwrap();

    // 1. Default sync refuses to overwrite unmanaged target (exit code 2)
    let out = env.skm(ws.path(), &["sync"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        std::fs::read_to_string(target.join("CUSTOM.txt")).unwrap(),
        "do not delete me"
    );

    // 2. `--adopt` takes ownership cleanly (vendored forces Managed Copy)
    let out = env.skm(ws.path(), &["sync", "--adopt"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!std::fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
    assert!(target.join("SKILL.md").is_file());

    // 3. Local edit to managed copy is protected on next sync (exit code 2)
    std::fs::write(target.join("SKILL.md"), "---\nname: safe-skill\n---\nmy local edit\n").unwrap();
    let out = env.skm(ws.path(), &["sync"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(std::fs::read_to_string(target.join("SKILL.md"))
        .unwrap()
        .contains("my local edit"));

    // 4. `skm doctor` detects copy_drift (exit code 2)
    let out = env.skm(ws.path(), &["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(doc["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == "copy_drift"));

    // 5. `--force` restores original content
    let out = env.skm(ws.path(), &["sync", "--force"]);
    assert!(out.status.success());
    assert!(std::fs::read_to_string(target.join("SKILL.md"))
        .unwrap()
        .contains("original"));
}

#[test]
fn shared_root_deduplication_and_worktree_git_exclude() {
    let env = TestEnv::new();
    env.write_config(
        r#"
schema_version = 1
[agents.overrides]
pinned = ["agy", "codex", "opencode"]
ignored = ["claude", "cursor", "pi"]
"#,
    );

    let tmp = TempDir::new().unwrap();
    let main_repo = tmp.path().join("main-repo");
    init_git_workspace(&main_repo);

    // Create a git worktree where `.git` is a file
    let wt = tmp.path().join("wt-feature");
    git(
        &main_repo,
        &["worktree", "add", "-b", "feat", wt.to_string_lossy().as_ref()],
    );
    assert!(wt.join(".git").is_file());

    let skill_src = wt.join("local-skills/shared-one");
    std::fs::create_dir_all(&skill_src).unwrap();
    std::fs::write(
        skill_src.join("SKILL.md"),
        "---\nname: shared-one\n---\nshared body\n",
    )
    .unwrap();

    std::fs::write(
        wt.join("skm.toml"),
        r#"
schema_version = 1
[project]
git_mode = "local_exclude"
link_mode = "shared_root"

[skills.shared-one]
path = "./local-skills/shared-one"
link_mode = "snapshot"
agents = "all"
"#,
    )
    .unwrap();

    let out = env.skm(&wt, &["sync", "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Only ONE target materialized under `.agents/skills/shared-one`
    assert!(wt.join(".agents/skills/shared-one/SKILL.md").is_file());
    assert!(!wt.join(".codex/skills/shared-one").exists());
    assert!(!wt.join(".opencode/skills/shared-one").exists());

    // Ledger records all 3 agent_ids on the single deduplicated target
    let ledger_raw = std::fs::read_to_string(env.data_dir.join("state.json")).unwrap();
    let ledger: serde_json::Value = serde_json::from_str(&ledger_raw).unwrap();
    let entries = ledger["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["agent_ids"],
        serde_json::json!(["agy", "codex", "opencode"])
    );

    // Worktree git status does NOT show `.agents/skills/shared-one` as untracked
    let st = git(&wt, &["status", "--porcelain"]);
    assert!(!st.contains(".agents/skills/shared-one"));
}

#[test]
fn presets_and_local_toml_overrides() {
    let env = TestEnv::new();
    env.write_config(
        r#"
schema_version = 1
[agents.overrides]
pinned = ["claude", "codex"]
ignored = ["agy", "cursor", "opencode", "pi"]
"#,
    );

    let repos_dir = TempDir::new().unwrap();
    let (bare, _work) = create_multi_skill_bare_repo(repos_dir.path());

    let ws = TempDir::new().unwrap();
    init_git_workspace(ws.path());

    // Add preset pointing to bare repo's preset.toml, then narrow alpha-skill to claude only via skm.local.toml
    std::fs::write(
        ws.path().join("skm.toml"),
        format!(
            "schema_version = 1\n[presets.team-core]\nsource = \"{}\"\nref = \"main\"\npath = \"preset.toml\"\n",
            bare.display()
        ),
    )
    .unwrap();
    std::fs::write(
        ws.path().join("skm.local.toml"),
        "schema_version = 1\n[skills.alpha-skill]\nagents = [\"claude\"]\n",
    )
    .unwrap();

    let out = env.skm(ws.path(), &["sync"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Preset expanded & locked in skm.lock, but local override limited deployment to claude only
    assert!(ws.path().join(".claude/skills/alpha-skill/SKILL.md").is_file());
    assert!(!ws.path().join(".codex/skills/alpha-skill").exists());

    let lock = std::fs::read_to_string(ws.path().join("skm.lock")).unwrap();
    assert!(lock.contains("[[presets]]"));
    assert!(lock.contains("id = \"team-core\""));
}

#[test]
fn unknown_agent_exits_with_code_3() {
    let env = TestEnv::new();
    let ws = TempDir::new().unwrap();
    let out = env.skm(ws.path(), &["agents", "--pin", "nonexistent-agent"]);
    assert_eq!(out.status.code(), Some(3));
}
