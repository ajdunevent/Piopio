//! Sharing where you are: asks the desktop's location portal (GeoClue
//! behind it) for a fix, shows it as it gets more precise, and sends it as
//! a `geo:` link, which other XMPP apps show as a place.

use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use ashpd::desktop::location::{Accuracy, CreateSessionOptions, LocationProxy};
use futures_util::StreamExt;

use crate::client;
use crate::i18n::{fill, gettext};
use crate::styling::Geo;
use crate::window::Window;

/// How long to look before saying it can't be found.
const PATIENCE: Duration = Duration::from_secs(60);

enum Update {
    Fix(Geo),
    Failed(String),
}

/// The message for a place: `geo:` with up to six decimals (about 10 cm),
/// and how far off it may be.
pub fn geo_link(place: &Geo) -> String {
    let mut link = format!("geo:{:.6},{:.6}", place.latitude, place.longitude);
    if let Some(u) = place.uncertainty.filter(|u| *u > 0.0) {
        link.push_str(&format!(";u={}", u.round()));
    }
    link
}

/// Asks the portal for fixes until `stop` closes; each goes to `updates`.
async fn watch(updates: async_channel::Sender<Update>, stop: async_channel::Receiver<()>) {
    let fail = |why: String| {
        let updates = updates.clone();
        async move {
            let _ = updates.send(Update::Failed(why)).await;
        }
    };
    let Ok(proxy) = LocationProxy::new().await else {
        return fail(gettext(
            "Location services aren’t available on this device.",
        ))
        .await;
    };
    let options = CreateSessionOptions::default()
        .set_distance_threshold(0)
        .set_time_threshold(0)
        .set_accuracy(Accuracy::Exact);
    let Ok(session) = proxy.create_session(options).await else {
        return fail(gettext(
            "Location services aren’t available on this device.",
        ))
        .await;
    };
    let Ok(mut fixes) = proxy.receive_location_updated().await else {
        return fail(gettext(
            "Location services aren’t available on this device.",
        ))
        .await;
    };
    let started = proxy
        .start(&session, None, Default::default())
        .await
        .and_then(|r| r.response());
    if let Err(e) = started {
        let why = match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => gettext(
                "Piopio isn’t allowed to use your location. You can allow it in Settings, under Privacy.",
            ),
            _ => gettext(
                "Location services may be turned off. You can turn them on in Settings, under Privacy.",
            ),
        };
        let _ = session.close().await;
        return fail(why).await;
    }
    loop {
        let next = fixes.next();
        let stopped = stop.recv();
        futures_util::pin_mut!(next, stopped);
        match futures_util::future::select(next, stopped).await {
            futures_util::future::Either::Left((Some(fix), _)) => {
                let place = Geo {
                    latitude: fix.latitude(),
                    longitude: fix.longitude(),
                    uncertainty: Some(fix.accuracy()).filter(|a| a.is_finite() && *a > 0.0),
                };
                if updates.send(Update::Fix(place)).await.is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    let _ = session.close().await;
}

/// The Share Location dialog; `send` gets the message to send.
pub fn share(window: &Rc<Window>, send: impl Fn(String) + 'static) {
    let page = adw::StatusPage::builder()
        .icon_name("mark-location-symbolic")
        .title(gettext("Finding Your Location…"))
        .build();
    let button = gtk::Button::builder()
        .label(gettext("_Send Location"))
        .use_underline(true)
        .halign(gtk::Align::Center)
        .sensitive(false)
        .css_classes(["pill", "suggested-action"])
        .build();
    let spinner = crate::spinner();
    spinner.set_size_request(32, 32);
    let bottom = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .build();
    bottom.append(&spinner);
    bottom.append(&button);
    page.set_child(Some(&bottom));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title(gettext("Share Location"))
        .content_width(400)
        .content_height(460)
        .child(&view)
        .build();
    dialog.present(Some(&window.window));

    let (updates, received) = async_channel::unbounded();
    let (stop, stopped) = async_channel::bounded::<()>(1);
    client::runtime().spawn(watch(updates, stopped));
    // Closing the dialog stops looking (and the portal's session).
    dialog.connect_closed(move |_| {
        stop.close();
    });

    let best: Rc<std::cell::RefCell<Option<Geo>>> = Rc::default();
    {
        let (best, dialog) = (best.clone(), dialog.downgrade());
        button.connect_clicked(move |_| {
            if let Some(place) = best.borrow().as_ref() {
                send(geo_link(place));
            }
            if let Some(d) = dialog.upgrade() {
                d.close();
            }
        });
    }
    let found = Rc::new(std::cell::Cell::new(false));
    {
        let (page, spinner, found, button) = (
            page.downgrade(),
            spinner.downgrade(),
            found.clone(),
            button.downgrade(),
        );
        glib::timeout_add_local_once(PATIENCE, move || {
            if let (false, Some(page), Some(spinner)) =
                (found.get(), page.upgrade(), spinner.upgrade())
            {
                spinner.set_visible(false);
                if let Some(b) = button.upgrade() {
                    b.set_visible(false);
                }
                page.set_title(&gettext("Location Not Found"));
                page.set_description(Some(&gettext(
                    "Check that location services are on, or try again somewhere with a clearer view of the sky.",
                )));
            }
        });
    }
    let (page, button, spinner) = (page.downgrade(), button.downgrade(), spinner.downgrade());
    glib::spawn_future_local(async move {
        while let Ok(update) = received.recv().await {
            let (Some(page), Some(button), Some(spinner)) =
                (page.upgrade(), button.upgrade(), spinner.upgrade())
            else {
                break;
            };
            match update {
                Update::Fix(place) => {
                    // Keep the most precise so far; a phone's first fix is
                    // often rough.
                    let better = best.borrow().as_ref().is_none_or(|b| {
                        place.uncertainty.unwrap_or(f64::MAX) <= b.uncertainty.unwrap_or(f64::MAX)
                    });
                    if !better {
                        continue;
                    }
                    found.set(true);
                    let mut text = place.degrees();
                    if let Some(u) = place.uncertainty {
                        text.push('\n');
                        text.push_str(&fill(
                            &gettext("Within {metres} m"),
                            &[("metres", &u.round().to_string())],
                        ));
                    }
                    page.set_title(&gettext("Your Location"));
                    page.set_description(Some(&text));
                    // Still narrowing it down while it's rough.
                    spinner.set_visible(place.uncertainty.is_none_or(|u| u > 50.0));
                    button.set_sensitive(true);
                    *best.borrow_mut() = Some(place);
                }
                Update::Failed(why) => {
                    spinner.set_visible(false);
                    button.set_visible(false);
                    page.set_title(&gettext("Location Unavailable"));
                    page.set_description(Some(&why));
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_read_back_as_the_same_place() {
        let place = Geo {
            latitude: 41.878114,
            longitude: -87.629798,
            uncertainty: Some(12.4),
        };
        let link = geo_link(&place);
        assert_eq!(link, "geo:41.878114,-87.629798;u=12");
        let back = crate::styling::parse_geo(&link).unwrap();
        assert_eq!((back.latitude, back.longitude), (41.878114, -87.629798));
        assert_eq!(back.uncertainty, Some(12.0));
        let rough = Geo {
            uncertainty: None,
            ..place
        };
        assert_eq!(geo_link(&rough), "geo:41.878114,-87.629798");
    }
}
