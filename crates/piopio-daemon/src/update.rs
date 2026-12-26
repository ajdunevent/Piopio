//! Making way for a newer version.
//!
//! After a Flatpak update this service would keep running as the old
//! version until it quit or the user logged out, and a new window would
//! talk to it. Flatpak marks a running version that's been superseded with
//! `/app/.updated` (and an uninstalled one with `/app/.removed`, which we
//! leave alone). This service watches for that file and, once it's there
//! and nothing is in progress (see `busy`), starts the newest version and
//! hands over to it. The window asks for the same when it finds an older
//! service (`Daemon.ReplaceWhenSafe`).
//!
//! Not the portal's update monitor: that checks the network every half
//! hour, reacts late, and skips metered connections.
//!
//! The handover, since this isn't a GApplication:
//! 1. this service starts the newest version, with `--replace`, through
//!    the portal (outside a Flatpak, or in tests, `PIOPIO_REPLACE_COMMAND`);
//! 2. that one queues for the bus name instead of giving up (main.rs);
//! 3. once it's in the queue, this one stops its accounts and releases the
//!    data lock, then the name, as it exits; the bus hands the name to the
//!    queued one, which then takes the lock.
//!
//! If the new one never shows up, this one keeps running: there's never a
//! moment with no service because a start failed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use piopio_dbus::DAEMON_BUS_NAME;
use tokio::sync::watch;
use zbus::zvariant::Value;

const FLATPAK_PORTAL: &str = "org.freedesktop.portal.Flatpak";
const FLATPAK_PATH: &str = "/org/freedesktop/portal/Flatpak";
/// Spawn's flag for running the newest installed version.
const SPAWN_LATEST_VERSION: u32 = 2;
/// How long nothing must be in progress before handing over: a message
/// queued right behind another doesn't get caught in between.
const QUIET: Duration = Duration::from_secs(5);

static REPLACING: AtomicBool = AtomicBool::new(false);

fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

/// How long after the mark appears before acting: Flatpak is still
/// finishing the update.
const SETTLE: Duration = Duration::from_secs(5);

/// Watches for a newer version being installed; then makes way for it.
pub async fn watch(connection: zbus::Connection, quit: watch::Sender<bool>) {
    if !in_flatpak() {
        return;
    }
    if wait_for_mark(std::path::Path::new("/app"), ".updated", SETTLE).await {
        tracing::info!("a newer version is installed");
        replace_when_safe(connection, quit);
    }
}

/// Waits until `name` exists in `dir`, then `settle` longer. False if it
/// can't watch.
async fn wait_for_mark(dir: &std::path::Path, name: &str, settle: Duration) -> bool {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let mark = dir.join(name);
    // The watch first, then the check: an update landing in between
    // isn't missed.
    if let Err(e) = watch_dir(dir, tx) {
        tracing::warn!("can't watch for updates: {e}");
        return false;
    }
    tracing::debug!(mark = %mark.display(), "watching for updates");
    loop {
        // Any event in the folder: only the mark itself counts (not
        // .removed, say, which means the app was uninstalled).
        if mark.exists() {
            tokio::time::sleep(settle).await;
            return true;
        }
        if rx.recv().await.is_none() {
            return false;
        }
    }
}

/// Reports every change in `dir`, from a thread blocked on inotify.
fn watch_dir(
    dir: &std::path::Path,
    tx: tokio::sync::mpsc::UnboundedSender<()>,
) -> rustix::io::Result<()> {
    use rustix::fs::inotify;
    let fd = inotify::init(inotify::CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &fd,
        dir,
        inotify::WatchFlags::CREATE
            | inotify::WatchFlags::MOVED_TO
            | inotify::WatchFlags::CLOSE_WRITE
            | inotify::WatchFlags::ATTRIB,
    )?;
    std::thread::Builder::new()
        .name("update-watch".into())
        .spawn(move || {
            let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
            let mut events = inotify::Reader::new(&fd, &mut buf);
            loop {
                match events.next() {
                    Ok(_) => {
                        if tx.send(()).is_err() {
                            return;
                        }
                    }
                    Err(rustix::io::Errno::INTR) => {}
                    Err(e) => {
                        tracing::warn!("update watch stopped: {e}");
                        return;
                    }
                }
            }
        })
        .map_err(|_| rustix::io::Errno::AGAIN)?;
    Ok(())
}

/// Whether a newer version is installed than this one: Flatpak's mark
/// (tests, outside a Flatpak, name the newer program instead).
pub fn superseded() -> bool {
    std::env::var_os("PIOPIO_REPLACE_COMMAND").is_some()
        || (in_flatpak() && std::path::Path::new("/app/.updated").exists())
}

/// Hands over to the newest installed version once nothing is in
/// progress. Once at a time; returns at once. Does nothing unless a newer
/// version is installed: then this one is the newest, and stays.
pub fn replace_when_safe(connection: zbus::Connection, quit: watch::Sender<bool>) {
    if !superseded() {
        tracing::info!("asked to make way, but this is the newest version installed");
        return;
    }
    if REPLACING.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        loop {
            crate::busy::wait_until_idle(QUIET).await;
            if !crate::busy::begin_handover() {
                continue; // something started just now
            }
            match hand_over(&connection).await {
                Ok(()) if crate::busy::idle() => {
                    tracing::info!("handing over to the newer version");
                    let _ = quit.send(true);
                    return;
                }
                Ok(()) => {
                    // A call rang meanwhile: stay. The new one gives up
                    // waiting for the name by itself.
                    tracing::info!("busy again; staying for now");
                    crate::busy::cancel_handover();
                }
                Err(e) => {
                    tracing::warn!("couldn't start the newer version, staying: {e:#}");
                    crate::busy::cancel_handover();
                    tokio::time::sleep(Duration::from_secs(600)).await;
                }
            }
        }
    });
}

/// Starts the newest version and waits until it's queued for the name.
async fn hand_over(connection: &zbus::Connection) -> anyhow::Result<()> {
    // Tests widen the moment between deciding and handing over, to send
    // something right in it.
    if let Some(ms) = std::env::var("PIOPIO_TEST_HANDOVER_PAUSE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    start_newest(connection).await?;
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let name = zbus::names::WellKnownName::try_from(DAEMON_BUS_NAME)?;
    for _ in 0..120 {
        let queued = bus.list_queued_owners(name.clone()).await?;
        if queued.len() > 1 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    anyhow::bail!("the newer version never queued for {DAEMON_BUS_NAME}")
}

/// Starts `piopio-daemon --replace` as the newest installed version.
async fn start_newest(connection: &zbus::Connection) -> anyhow::Result<()> {
    // Outside a Flatpak there's no portal to ask; tests name the program.
    if let Ok(command) = std::env::var("PIOPIO_REPLACE_COMMAND") {
        std::process::Command::new(command)
            .arg("--replace")
            .stdin(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    if !in_flatpak() {
        anyhow::bail!("not a Flatpak: nothing newer to start");
    }
    let portal = zbus::Proxy::new(connection, FLATPAK_PORTAL, FLATPAK_PATH, FLATPAK_PORTAL).await?;
    let bytes = |s: &str| {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    };
    let argv = vec![bytes("piopio-daemon"), bytes("--replace")];
    let fds: HashMap<u32, zbus::zvariant::Fd<'_>> = HashMap::new();
    let env: HashMap<&str, &str> = HashMap::new();
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    let _pid: u32 = portal
        .call(
            "Spawn",
            &(bytes("/"), argv, fds, env, SPAWN_LATEST_VERSION, options),
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn notices_the_mark_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let waiting = tokio::spawn(async move {
            wait_for_mark(&path, ".updated", Duration::from_millis(100)).await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Uninstalled, and other files: not an update.
        std::fs::write(dir.path().join(".removed"), "").unwrap();
        std::fs::write(dir.path().join("other"), "").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished());
        std::fs::write(dir.path().join(".updated"), "").unwrap();
        let noticed = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert!(noticed.unwrap().unwrap());
    }

    #[tokio::test]
    async fn notices_a_mark_already_there() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".updated"), "").unwrap();
        let noticed = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_mark(dir.path(), ".updated", Duration::from_millis(10)),
        )
        .await;
        assert!(noticed.unwrap());
    }
}
