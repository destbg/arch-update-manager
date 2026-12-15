use crate::helpers::aur::is_command_available;
use crate::log_info;
use anyhow::{Context, Result, anyhow, bail, ensure};
use gio::prelude::*;
use gio::{Cancellable, spawn_blocking};
use std::fs::{File, Metadata, metadata, read_to_string};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const VERIFY_LIMIT: Duration = Duration::from_secs(30);
const MIRRORLIST: &str = "/etc/pacman.d/mirrorlist";
const STALE_AFTER_DAYS: u64 = 30;
const MIRROR_COMMANDS: &[&[&str]] = &[
    &[
        "rate-mirrors",
        "--allow-root",
        "--protocol",
        "https",
        "arch",
    ],
    &[
        "reflector",
        "--verbose",
        "--protocol",
        "https",
        "--latest",
        "20",
        "--sort",
        "rate",
    ],
];

pub fn mirrorlist_age_days() -> Option<u64> {
    let meta = metadata(MIRRORLIST).ok()?;
    let modified = meta.modified().ok()?;
    let elapsed = modified.elapsed().ok()?;
    return Some(elapsed.as_secs() / 86_400);
}

pub fn is_mirrorlist_stale() -> bool {
    return mirrorlist_age_days()
        .map(|days| days >= STALE_AFTER_DAYS)
        .unwrap_or(false);
}

pub fn mirror_refresh_command() -> Option<&'static [&'static str]> {
    return MIRROR_COMMANDS
        .iter()
        .copied()
        .find(|args| is_command_available(args[0]));
}

pub(crate) async fn refresh_mirrors(
    command: &'static [&'static str],
    cancel: &Cancellable,
    tty: OwnedFd,
) -> Result<()> {
    let cancel = cancel.clone();
    return spawn_blocking(move || run_refresh(command, &cancel, tty))
        .await
        .map_err(|_| anyhow!("The mirror refresh task stopped"))?;
}

fn run_refresh(command: &[&str], cancel: &Cancellable, tty: OwnedFd) -> Result<()> {
    cancel.set_error_if_cancelled()?;
    let list = Path::new(MIRRORLIST);
    let target = list
        .canonicalize()
        .context("Could not locate the current mirror list")?;
    let directory = target.parent().context("Missing mirror list directory")?;
    for ancestor in directory.ancestors() {
        let info = metadata(ancestor)?;
        ensure!(
            info.uid() == 0 && info.mode() & 0o022 == 0,
            "The mirror list needs an admin-owned directory with restricted write access"
        );
    }
    let original = metadata(&target)?;
    ensure!(original.is_file(), "The mirror list must be a regular file");
    let staged = NamedTempFile::new_in(directory)?.into_temp_path();
    let (program, options) = command.split_first().context("Missing mirror tool")?;
    log_info!("Starting mirror refresh with {}", program);
    let mut output = File::from(tty);
    writeln!(output, "Testing mirror speeds with {program}...")?;
    let mut rank = Command::new(program);
    rank.arg("--save")
        .arg(&staged)
        .args(options)
        .stdin(output.try_clone()?)
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?);
    let status =
        run_command(&mut rank, cancel).with_context(|| format!("Could not run {program}"))?;
    ensure!(status.success(), "{program} failed with {status}");
    writeln!(output, "Checking access to the package database...")?;
    verify_mirrors(&staged, cancel)?;
    let parent = list.parent().context("Missing backup directory")?;
    let lock = File::open(parent)?;
    lock.try_lock()
        .context("The mirror list is busy. Please retry.")?;
    let mut attrs = Command::new("cp");
    attrs
        .args(["--attributes-only", "--preserve=mode,ownership,xattr", "--"])
        .arg(&target)
        .arg(&staged);
    ensure!(
        run_command(&mut attrs, cancel)?.success(),
        "Could not preserve mirror list permissions"
    );
    let backup = NamedTempFile::new_in(parent)?.into_temp_path();
    let mut copy = Command::new("cp");
    copy.args(["--preserve=all", "--"])
        .arg(&target)
        .arg(&backup);
    ensure!(
        run_command(&mut copy, cancel)?.success(),
        "Could not back up the mirror list"
    );
    ensure!(
        list.canonicalize()? == target && same_revision(&original, &metadata(&target)?),
        "The mirror list changed during the refresh. Please retry."
    );
    cancel.set_error_if_cancelled()?;
    backup.persist(list.with_added_extension("bak"))?;
    staged
        .persist(&target)
        .context("Could not replace the mirror list")?;
    let _ = writeln!(output, "\x1b[32mMirror list refreshed successfully.\x1b[0m");
    return Ok(());
}

fn verify_mirrors(staged: &Path, cancel: &Cancellable) -> Result<()> {
    let list = read_to_string(staged)?;
    let deadline = Instant::now() + VERIFY_LIMIT;
    for line in list.lines() {
        let Some((key, server)) = line.split_once('=') else {
            continue;
        };
        let server = server.trim();
        if key.trim() != "Server" || !server.starts_with("https://") {
            continue;
        }
        let base = server
            .trim_end_matches('/')
            .replace("$repo", "core")
            .replace("$arch", "x86_64");
        let mut probe = Command::new("curl");
        probe
            .args([
                "--disable",
                "--globoff",
                "--fail",
                "--silent",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--connect-timeout",
                "3",
                "--max-time",
                "5",
                "--range",
                "0-0",
                "--output",
                "/dev/null",
                "--",
            ])
            .arg(format!("{base}/core.db"));
        if run_command(&mut probe, cancel)?.success() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    bail!("Could not reach the package database on any checked mirror");
}

fn run_command(command: &mut Command, cancel: &Cancellable) -> Result<ExitStatus> {
    cancel.set_error_if_cancelled()?;
    let mut child = command.spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if cancel.is_cancelled() {
            let _ = child.kill();
            child.wait()?;
            bail!("Mirror refresh cancelled");
        }
        sleep(Duration::from_millis(75));
    }
}

fn same_revision(old: &Metadata, new: &Metadata) -> bool {
    return old.dev() == new.dev()
        && old.ino() == new.ino()
        && old.ctime() == new.ctime()
        && old.ctime_nsec() == new.ctime_nsec();
}
