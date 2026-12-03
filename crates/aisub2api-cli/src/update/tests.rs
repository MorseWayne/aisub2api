use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn only_newer_release_without_check_flag_can_install() {
    for (check, installed, latest, expected) in [
        (true, "6.0.9", "6.0.10", false),
        (false, "6.0.9", "6.0.10", true),
        (false, "6.1.0", "6.0.10", false),
        (false, "6.0.10", "6.0.10", false),
        (false, "6.0.10+local", "6.0.10+build", false),
    ] {
        let mut applied = false;
        run_for_versions(
            check,
            &Version::parse(installed).unwrap(),
            &Version::parse(latest).unwrap(),
            |_, _| {
                applied = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(applied, expected);
    }
}

#[derive(Default)]
struct FakeDaemon {
    events: Vec<String>,
    stop_fails: bool,
    unhealthy: bool,
    foreign_candidate: bool,
}
impl Daemon for FakeDaemon {
    fn stop_original(&mut self) -> Result<()> {
        self.events.push("stop original".into());
        ensure!(!self.stop_fails, "stop refused");
        Ok(())
    }
    fn start_and_check(&mut self, exe: &Path) -> Result<()> {
        let binary = fs::read_to_string(exe)?;
        self.events.push(format!("start {binary}"));
        ensure!(binary != "new" || !self.unhealthy, "unhealthy");
        Ok(())
    }
    fn stop_failed_candidate(&mut self, _: &Path) -> Result<()> {
        self.events.push("stop candidate".into());
        ensure!(!self.foreign_candidate, "owner changed");
        Ok(())
    }
}

#[test]
fn install_and_recovery_paths_leave_expected_binary_and_service() {
    for case in ["offline", "healthy", "cant-stop", "unhealthy", "foreign"] {
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir_in(dir.path()).unwrap();
        let target = dir.path().join("aisub2api");
        let stage = work.path().join("downloaded");
        fs::write(&target, "old").unwrap();
        fs::write(&stage, "new").unwrap();
        let mut daemon = FakeDaemon {
            stop_fails: case == "cant-stop",
            unhealthy: matches!(case, "unhealthy" | "foreign"),
            foreign_candidate: case == "foreign",
            ..Default::default()
        };
        let result = apply(
            &target,
            &stage,
            work,
            (case != "offline").then_some(&mut daemon as &mut dyn Daemon),
        );
        let (success, binary, events): (_, _, &[&str]) = match case {
            "offline" => (true, "new", &[]),
            "healthy" => (true, "new", &["stop original", "start new"]),
            "cant-stop" => (false, "old", &["stop original"]),
            "unhealthy" => (
                false,
                "old",
                &["stop original", "start new", "stop candidate", "start old"],
            ),
            _ => (
                false,
                "old",
                &["stop original", "start new", "stop candidate"],
            ),
        };
        assert_eq!(result.is_ok(), success, "{case}");
        assert_eq!(fs::read_to_string(target).unwrap(), binary);
        assert_eq!(daemon.events, events);
    }
}

#[test]
fn refuses_to_run_daemon_for_mismatched_release_version() {
    let work = tempfile::tempdir().unwrap();
    let file = work.path().join("cli");
    fs::write(&file, "#!/bin/sh\nprintf 'aisub2api 1.0.0\\n'\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(check_version(&file, &Version::new(2, 0, 0)).is_err());
}

// Opt in: opens only an ephemeral loopback port, with private HOME/XDG paths.
// Build the CLI first, then run this test with AISUB2API_TEST_BINARY set to its absolute path.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts a disposable loopback daemon; requires AISUB2API_TEST_BINARY"]
fn isolated_linux_daemon_restart_and_rollback() {
    use std::time::{Duration, Instant};
    let root = tempfile::tempdir().unwrap();
    const TEST_NAME: &str = "update::tests::isolated_linux_daemon_restart_and_rollback";
    if std::env::var_os("AISUB2API_TEST_CHILD").is_none() {
        let dir = root.path();
        fs::write(dir.join("isolated-update-test"), "fixture").unwrap();
        let binary = fs::canonicalize(
            std::env::var_os("AISUB2API_TEST_BINARY").expect("set AISUB2API_TEST_BINARY"),
        )
        .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--ignored", "--nocapture"])
            .env_clear()
            .env("AISUB2API_TEST_CHILD", "1")
            .env("AISUB2API_TEST_BINARY", binary)
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let exe = root.path().join("aisub2api");
    fs::copy(std::env::var_os("AISUB2API_TEST_BINARY").unwrap(), &exe).unwrap();
    let config = aisub2api_config::Settings::config_file_path().unwrap();
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(
        fs::read(home.join("isolated-update-test")).unwrap(),
        b"fixture"
    );
    assert_eq!(config, home.join("config/aisub2api/config.toml"));
    assert!(!config.exists());
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let config_text = format!("[server]\nhost='127.0.0.1'\nport={port}\n[providers]\n");
    fs::write(&config, &config_text).unwrap();
    let pid_file = crate::pid_file_path().unwrap();
    assert!(service::Managed::detect(&exe).unwrap().is_none());
    fs::write(&pid_file, std::process::id().to_string()).unwrap(); // live unrelated test runner
    assert!(service::Managed::detect(&exe).is_err());
    fs::remove_file(&pid_file).unwrap();
    assert!(
        Command::new(&exe)
            .args(["server", "start", "--daemon"])
            .status()
            .unwrap()
            .success()
    );
    struct Cleanup<'a>(&'a Path, &'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if let Ok(id) = fs::read_to_string(self.1)
                && let Ok(id) = id.trim().parse::<u32>()
                && fs::read_link(format!("/proc/{id}/exe")).ok().as_deref() == Some(self.0)
            {
                let _ = Command::new(self.0).args(["server", "stop"]).status();
            }
        }
    }
    let _guard = Cleanup(&exe, &pid_file);
    let deadline = Instant::now() + Duration::from_secs(8);
    while !matches!(service::Managed::detect(&exe), Ok(Some(_))) {
        assert!(
            Instant::now() < deadline,
            "test daemon not ready: {:?}",
            service::Managed::detect(&exe).err()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    for simulate_bad in [false, true] {
        let before = fs::read_to_string(&pid_file).unwrap();
        let mut state = service::Managed::detect(&exe).unwrap().unwrap();
        let work = tempfile::tempdir_in(root.path()).unwrap();
        let stage = work.path().join("candidate");
        if simulate_bad {
            fs::write(&stage, "#!/bin/sh\nexit 1\n").unwrap();
        } else {
            fs::copy(&exe, &stage).unwrap();
        }
        let result = apply(&exe, &stage, work, Some(&mut state));
        assert_eq!(result.is_err(), simulate_bad, "{result:?}");
        if simulate_bad {
            assert!(
                format!("{:#}", result.unwrap_err())
                    .contains("previous version restored, restarted and healthy")
            );
        }
        assert_ne!(fs::read_to_string(&pid_file).unwrap(), before);
        assert!(service::Managed::detect(&exe).unwrap().is_some());
        assert_eq!(fs::read_to_string(&config).unwrap(), config_text);
    }
}
