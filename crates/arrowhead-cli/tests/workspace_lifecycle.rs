#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Output},
    time::Duration,
};

use anyhow::Result;
use arrowhead_core::workspace::load_workspace_file;
use arrowhead_daemon::DaemonRuntimeBuilder;
use tokio::time::{sleep, timeout};

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_arrowhead"))
        .arg("--vault")
        .arg(dir.join("vault"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .env("ARROWHEAD_DAEMON_PATH", dir.join("absent-daemon"))
        .args(args)
        .output()
        .expect("run arrowhead")
}

#[test]
fn reset_and_force_init_keep_workspace_sources_and_locks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let cache = root.join("vault/.arrowhead");
    fs::create_dir_all(cache.join("metrics"))?;
    let path = cache.join("workspace.toml");
    let settings = r#"# User preferences
attachments_dir = "Assets"
ignored_folders = ["Drafts"]
[metrics]
root = ".arrowhead/metrics"
day_start_hour = 4
[custom]
keep = true
"#;
    fs::write(&path, settings)?;
    let metrics = cache.join("metrics/data.metrics.ndjson");
    fs::write(&metrics, "user data")?;
    let lock = cache.join("metrics.lock");
    let held = fs::File::create(&lock)?;
    let caches = [
        "index.db",
        "index.db-shm",
        "index.db-wal",
        "index.db-journal",
    ];
    for args in [
        &["vault", "reset"][..],
        &["init", "--force", "--fts-only", "--no-start"],
        &[
            "init",
            "--force",
            "--fts-only",
            "--no-start",
            "--ignore",
            "Private",
        ],
    ] {
        for name in caches {
            fs::write(cache.join(name), "cache")?;
        }
        let out = cli(root, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for name in caches {
            assert!(!cache.join(name).exists(), "left {name}");
        }
        assert_eq!(fs::read_to_string(&metrics)?, "user data");
        assert_eq!(fs::metadata(&lock)?.ino(), held.metadata()?.ino());
        let text = fs::read_to_string(&path)?;
        if !args.contains(&"--ignore") {
            assert_eq!(text, settings);
        } else {
            assert!(text.contains("# User preferences"));
            assert!(text.contains("[custom]\nkeep = true"));
            let file = load_workspace_file(&path)?.unwrap();
            assert_eq!(file.attachments_dir.as_deref(), Some("Assets"));
            assert_eq!(file.metrics.unwrap().day_start_hour, Some(4));
            assert_eq!(file.ignored_folders, ["Private"]);
        }
    }
    let out = cli(
        root,
        &[
            "workspace",
            "set",
            "--clear-ignored",
            "--link-style",
            "relative",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let file = load_workspace_file(&path)?.unwrap();
    assert!(file.ignored_folders.is_empty());
    assert_eq!(file.link_style.as_deref(), Some("relative"));
    assert!(fs::read_to_string(&path)?.contains("[custom]\nkeep = true"));
    Ok(())
}

#[test]
fn reset_refuses_a_redirected_daemon_directory() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let cache = root.join("vault/.arrowhead");
    fs::create_dir_all(&cache)?;
    fs::write(root.join("status.json"), "foreign status")?;
    std::os::unix::fs::symlink(root, cache.join("daemon"))?;
    let out = cli(root, &["vault", "reset"]);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(root.join("status.json"))?,
        "foreign status"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_exclusions_prune_the_index_even_if_restart_fails() -> Result<()> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let root = dir.path();
    let vault = root.join("vault");
    fs::create_dir_all(vault.join("Private"))?;
    fs::write(vault.join("Private/Hidden.md"), "secret")?;
    fs::write(vault.join("Public.md"), "public")?;
    let daemon = DaemonRuntimeBuilder::new(&vault)
        .disable_embeddings()
        .spawn()
        .await?;
    timeout(Duration::from_secs(10), async {
        while !daemon
            .request_status()
            .await
            .is_ok_and(|s| s.indexed_notes == 2)
        {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let settings = vault.join(".arrowhead/workspace.toml");
    let existing = "# saved before daemon restart\nignored_folders = ['Private']\n";
    fs::write(&settings, existing)?;
    let output = cli(root, &["workspace", "set", "--ignore", "Private"]);
    let db = daemon.database();
    daemon.shutdown().await?;
    assert!(
        !output.status.success(),
        "a failed restart must be reported"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("restart"));
    assert_eq!(fs::read_to_string(settings)?, existing);
    assert_eq!(db.list_note_ids()?, ["Public"]);
    assert!(vault.join("Private/Hidden.md").exists());
    Ok(())
}
