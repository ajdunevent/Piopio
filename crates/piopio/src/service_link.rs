//! Keeping the window and the background service the same version.
//!
//! After a Flatpak update an older service can still be running when the
//! new window opens. The window checks the service's version when it
//! opens, and only an older one is replaced: a window left over from before
//! an update must never shut down the new service. A service that reports
//! its version (with ReplaceWhenSafe) is asked to make way once nothing
//! would be cut short; one too old to report it (0.2.2 and older)
//! only knows Quit, so the window waits until no call is under way, tells
//! it to quit, and the current version starts when next needed. Either
//! way the window follows the service that takes over (see
//! `Window::follow_service`).
//!
//! Nothing here starts a service: one that isn't running stays that way.

use std::rc::Rc;
use std::time::Duration;

use adw::glib;
use piopio_dbus::{DAEMON_BUS_NAME, DaemonProxy, ROOT_PATH, build_id, older_than};

use crate::client::{self, run};
use crate::window::Window;

/// This window's build.
pub fn ours() -> String {
    build_id(env!("CARGO_PKG_VERSION"), env!("PIOPIO_COMMIT"))
}

enum Running {
    /// No service, or the same version or newer: left alone.
    Fine,
    /// An older version that can make way by itself.
    Older,
    /// Too old to report its build.
    Old,
}

async fn running(bus: &zbus::Connection) -> zbus::Result<Running> {
    let dbus = zbus::fdo::DBusProxy::new(bus).await?;
    let name = zbus::names::BusName::try_from(DAEMON_BUS_NAME)?;
    if !dbus.name_has_owner(name).await? {
        return Ok(Running::Fine);
    }
    let daemon = DaemonProxy::builder(bus)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    Ok(match daemon.version().await {
        Ok(v) if older_than(&v, &ours()) => {
            glib::g_message!(
                "piopio",
                "the service is {v}, the window {}: replacing it",
                ours()
            );
            Running::Older
        }
        // The same version, or a newer one (this window predates an update).
        Ok(_) => Running::Fine,
        Err(_) => {
            glib::g_message!("piopio", "the service is 0.2.2 or older: replacing it");
            Running::Old
        }
    })
}

/// Whether the service has a call under way: its call objects.
async fn in_a_call(bus: &zbus::Connection) -> bool {
    let Ok(manager) = zbus::fdo::ObjectManagerProxy::builder(bus)
        .destination(DAEMON_BUS_NAME)
        .and_then(|b| b.path(ROOT_PATH))
    else {
        return false;
    };
    let Ok(manager) = manager.build().await else {
        return false;
    };
    manager.get_managed_objects().await.is_ok_and(|objects| {
        objects.values().any(|interfaces| {
            interfaces
                .keys()
                .any(|i| i.as_str() == "net.dunevent.Piopio.Call")
        })
    })
}

/// Checks the running service when the window opens; returns at once,
/// replacing an outdated one in the background.
pub fn replace_outdated(window: &Rc<Window>) {
    let weak = Rc::downgrade(window);
    glib::spawn_future_local(async move {
        let Ok(bus) = client::bus().await else { return };
        let found = {
            let bus = bus.clone();
            run(async move { running(&bus).await }).await
        };
        match found {
            Ok(Running::Older) => {
                let bus = bus.clone();
                let _ = run(async move { DaemonProxy::new(&bus).await?.replace_when_safe().await })
                    .await;
            }
            Ok(Running::Old) => {
                // Not in the middle of a call: an old service stops at once.
                loop {
                    let b = bus.clone();
                    if !run(async move { Ok::<_, zbus::Error>(in_a_call(&b).await) })
                        .await
                        .unwrap_or(false)
                    {
                        break;
                    }
                    glib::timeout_future(Duration::from_secs(3)).await;
                }
                let b = bus.clone();
                let quit = run(async move { DaemonProxy::new(&b).await?.quit().await }).await;
                if quit.is_err() {
                    return;
                }
                // Once it's gone, the window starts the current version.
                for _ in 0..100 {
                    let b = bus.clone();
                    let gone = run(async move {
                        let dbus = zbus::fdo::DBusProxy::new(&b).await?;
                        Ok::<_, zbus::Error>(
                            !dbus
                                .name_has_owner(zbus::names::BusName::try_from(DAEMON_BUS_NAME)?)
                                .await?,
                        )
                    })
                    .await
                    .unwrap_or(false);
                    if gone {
                        break;
                    }
                    glib::timeout_future(Duration::from_millis(100)).await;
                }
                // Starts the current version; the window follows it as it
                // takes the name (Window::follow_service).
                if weak.upgrade().is_some() {
                    let b = bus.clone();
                    let _ =
                        run(async move { DaemonProxy::new(&b).await?.list_accounts().await }).await;
                }
            }
            _ => {}
        }
    });
}
