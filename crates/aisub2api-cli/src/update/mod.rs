//! One-shot updater, deliberately independent of application logging and configuration migration.
mod release;
#[cfg(target_os = "linux")]
mod service;

use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use std::{fs, path::Path, process::Command};

pub(super) fn run(check: bool) -> Result<()> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let latest = release::latest()?;
    run_for_versions(check, &current, &latest, install)
}

fn run_for_versions(
    check: bool,
    current: &Version,
    latest: &Version,
    install: impl FnOnce(&Version, &Version) -> Result<()>,
) -> Result<()> {
    println!("Installed: {current} | Latest stable: {latest}");
    if !latest.cmp_precedence(current).is_gt() {
        println!("No update needed.");
        return Ok(());
    }
    if check {
        println!("Update available. Run `aisub2api update` to install it.");
        return Ok(());
    }

    install(current, latest)
}

fn install(current: &Version, latest: &Version) -> Result<()> {
    let target = std::env::current_exe()?.canonicalize()?;
    let parent = target.parent().context("missing installation directory")?;
    // Keep the lock file: unlinking a locked inode allows a second writer to lock another inode.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(".aisub2api-update.lock"))
        .context("cannot write to this installation; use its installer or package manager")?;
    lock.try_lock()
        .context("another update may be running; try again later")?;
    check_version(&target, current).context("installed executable changed; run update again")?;
    let mut staging = tempfile::Builder::new();
    staging.prefix(".aisub2api-update-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging.permissions(fs::Permissions::from_mode(0o700));
    }
    let work = staging.tempdir_in(parent)?;
    let staged = work
        .path()
        .join(format!("aisub2api{}", std::env::consts::EXE_SUFFIX));
    println!("Downloading and verifying v{latest} for this platform…");
    release::stage(latest, &staged)?;
    check_version(&staged, latest)
        .context("downloaded executable failed its version check; installation unchanged")?;

    #[cfg(target_os = "linux")]
    let mut managed = match service::Managed::detect(&target) {
        Ok(managed) => managed,
        Err(e) => {
            eprintln!(
                "Cannot safely manage the existing service: {e:#}. No process will be stopped."
            );
            None
        }
    };
    #[cfg(target_os = "linux")]
    let daemon = managed.as_mut().map(|d| d as &mut dyn Daemon);
    #[cfg(not(target_os = "linux"))]
    let daemon: Option<&mut dyn Daemon> = None;
    let restarting = daemon.is_some();
    apply(&target, &staged, work, daemon)?;
    println!("Installed aisub2api {latest} at {}.", target.display());
    if restarting {
        println!("The updated daemon is running and healthy.");
    } else {
        println!(
            "No verified local daemon was restarted or started. If running in the foreground or under a service manager, restart it manually."
        );
    }
    println!("Reopen any running TUI to use the new version.");
    Ok(())
}

fn check_version(exe: &Path, version: &Version) -> Result<()> {
    let out = Command::new(exe)
        .arg("--version")
        .output()
        .context("cannot execute binary")?;
    ensure!(
        out.status.success()
            && std::str::from_utf8(&out.stdout)?.trim() == format!("aisub2api {version}"),
        "unexpected executable version (expected aisub2api {version})"
    );
    Ok(())
}

trait Daemon {
    fn stop_original(&mut self) -> Result<()>;
    fn start_and_check(&mut self, exe: &Path) -> Result<()>;
    fn stop_failed_candidate(&mut self, exe: &Path) -> Result<()>;
}

fn replace(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(not(windows))]
    fs::rename(src, dst)?;
    #[cfg(windows)]
    {
        ensure!(
            std::env::current_exe()?.canonicalize()? == dst,
            "not the installed executable"
        );
        self_replace::self_replace(src)?;
    }
    Ok(())
}

fn apply(
    target: &Path,
    staged: &Path,
    work: tempfile::TempDir,
    daemon: Option<&mut dyn Daemon>,
) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::metadata(target)?.permissions();
        ensure!(
            perms.mode() & 0o6000 == 0,
            "refusing to update a setuid/setgid executable"
        );
        fs::set_permissions(staged, perms)?;
    }
    let Some(daemon) = daemon else {
        #[cfg(windows)]
        {
            // Windows cannot atomically rename over the running image. The helper
            // may have moved it before an error; keep a recoverable second copy.
            let backup = work.path().join("previous.exe");
            fs::copy(target, &backup).context("cannot back up installed executable")?;
            if let Err(error) = replace(staged, target) {
                if fs::hard_link(&backup, target).is_ok() {
                    return Err(error.context("update failed; previous executable restored"));
                }
                let previous = work.keep().join("previous.exe");
                return Err(error.context(format!(
                    "update failed; previous executable saved at {}",
                    previous.display()
                )));
            }
            return Ok(());
        }
        #[cfg(not(windows))]
        return replace(staged, target).context("could not replace installed executable");
    };
    let backup = work.path().join("previous");
    fs::hard_link(target, &backup)
        .or_else(|_| fs::copy(target, &backup).map(|_| ()))
        .context("cannot save previous executable; daemon unchanged")?;
    daemon
        .stop_original()
        .context("could not confirm daemon shutdown; executable unchanged, check service status")?;
    if let Err(e) = replace(staged, target) {
        return match daemon.start_and_check(target) {
            Ok(()) => Err(e.context("installation failed; previous version restarted and healthy")),
            Err(recovery) => Err(e.context(format!("installation failed; previous binary remains but service recovery failed: {recovery:#}"))),
        };
    }
    if let Err(start) = daemon.start_and_check(target) {
        let stopped = daemon.stop_failed_candidate(target);
        if let Err(restore) = replace(&backup, target) {
            let retained = work.keep();
            bail!(
                "new daemon failed: {start:#}; binary rollback failed: {restore:#}; previous binary saved at {}",
                retained.join("previous").display()
            );
        }
        stopped.context(format!("new daemon failed: {start:#}; previous binary restored; cannot confirm safe stop of the candidate, restart manually"))?;
        daemon.start_and_check(target).context(format!(
            "new daemon failed: {start:#}; previous binary restored but service recovery failed"
        ))?;
        bail!("new daemon failed: {start:#}; previous version restored, restarted and healthy");
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
