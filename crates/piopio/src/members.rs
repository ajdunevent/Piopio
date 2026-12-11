//! The Members page of a group chat's Conversation Details: everyone in
//! the room's records and everyone in the room now, with what owners,
//! admins and moderators may do to each.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{gio, glib, gtk};
use piopio_dbus::{Dict, RoomProxy, RosterProxy};
use zbus::zvariant::OwnedObjectPath;

use crate::client::{self, run};
use crate::i18n::{fill, gettext};
use crate::window::Window;

fn text(dict: &Dict, key: &str) -> String {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

/// One person on the page.
#[derive(Clone, Debug, Default, PartialEq)]
struct Person {
    name: String,
    /// Their bare address, when the room shows it to us.
    jid: String,
    /// Their nickname in the room, while they're in it.
    nick: String,
    /// owner, admin, member, none (a guest) or outcast (banned).
    affiliation: String,
    online: bool,
    is_self: bool,
}

/// What we may do in the room.
#[derive(Clone, Debug, Default)]
struct Us {
    affiliation: String,
    role: String,
    members_only: bool,
    /// Owners besides us, so we may step down.
    other_owners: bool,
}

fn rank(affiliation: &str) -> u8 {
    match affiliation {
        "owner" => 3,
        "admin" => 2,
        "member" => 1,
        _ => 0,
    }
}

/// online, offline, banned; then owner, admin, member, guest; then name.
fn order(a: &Person, b: &Person) -> std::cmp::Ordering {
    let group = |p: &Person| match (p.affiliation.as_str(), p.online) {
        ("outcast", _) => 2,
        (_, true) => 0,
        _ => 1,
    };
    group(a)
        .cmp(&group(b))
        .then(rank(&b.affiliation).cmp(&rank(&a.affiliation)))
        .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
}

/// The actions we may take on `p`, as (action name, label).
fn actions(us: &Us, p: &Person) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let (ours, theirs) = (rank(&us.affiliation), rank(&p.affiliation));
    let owner = us.affiliation == "owner";
    let manager = owner || us.affiliation == "admin";
    if p.affiliation == "outcast" {
        if manager {
            out.push(("unban", gettext("Unban")));
        }
        return out;
    }
    if p.is_self {
        // Stepping down, while someone else owns the room.
        if owner && us.other_owners {
            out.push(("admin", gettext("Make Admin")));
            out.push(("member", gettext("Make Member")));
        }
        return out;
    }
    let known = !p.jid.is_empty();
    if owner && known {
        if p.affiliation != "owner" {
            out.push(("owner", gettext("Make Owner")));
        }
        if p.affiliation != "admin" {
            out.push(("admin", gettext("Make Admin")));
        }
        if p.affiliation != "member" {
            out.push(("member", gettext("Make Member")));
        }
    } else if manager && known && p.affiliation == "none" {
        // A guest in an open room: membership lasts, and lets them back in
        // should the room become private.
        out.push(("member", gettext("Make Member")));
    }
    if p.online && us.role == "moderator" && ours > theirs {
        out.push(("kick", gettext("Kick")));
    }
    if known && us.members_only && manager && (owner || ours > theirs) && theirs >= 1 {
        out.push(("remove", gettext("Remove")));
    }
    if known && manager && (owner || ours > theirs) {
        out.push(("ban", gettext("Ban")));
    }
    out
}

fn standing(p: &Person) -> String {
    match p.affiliation.as_str() {
        "owner" => gettext("Owner"),
        "admin" => gettext("Admin"),
        "member" => gettext("Member"),
        "outcast" => gettext("Banned"),
        _ => gettext("Guest"),
    }
}

/// Everyone, from the room's records, who is in it now, and our contacts'
/// names.
fn people(members: &[Dict], occupants: &[Dict], contacts: &[Dict], our_nick: &str) -> Vec<Person> {
    let contact_name = |jid: &str| {
        contacts
            .iter()
            .find(|c| text(c, "jid") == jid)
            .map(|c| text(c, "name"))
            .filter(|n| !n.is_empty())
    };
    let mut out: Vec<Person> = members
        .iter()
        .map(|m| Person {
            jid: text(m, "jid"),
            nick: String::new(),
            affiliation: text(m, "affiliation"),
            name: text(m, "nick"),
            online: false,
            is_self: false,
        })
        .collect();
    for o in occupants {
        let (jid, nick) = (text(o, "jid"), text(o, "nick"));
        let found = out
            .iter_mut()
            .find(|p| !jid.is_empty() && p.jid == jid && p.affiliation != "outcast");
        let person = match found {
            Some(p) => p,
            None => {
                out.push(Person {
                    jid: jid.clone(),
                    affiliation: text(o, "affiliation"),
                    ..Default::default()
                });
                out.last_mut().expect("just added")
            }
        };
        person.online = true;
        person.nick = nick.clone();
        person.is_self |= nick == our_nick;
    }
    for p in &mut out {
        p.name = contact_name(&p.jid)
            .or_else(|| (!p.nick.is_empty()).then(|| p.nick.clone()))
            .or_else(|| (!p.name.is_empty()).then(|| p.name.clone()))
            .unwrap_or_else(|| p.jid.clone());
    }
    out.sort_by(order);
    out
}

struct Data {
    people: Vec<Person>,
    us: Us,
    /// Whether the room showed us its records, or only who's in it now.
    full: bool,
}

async fn fetch(room: RoomProxy<'static>, roster: RosterProxy<'static>) -> zbus::Result<Data> {
    let members = room.get_members().await;
    let full = members.is_ok();
    let members = members.unwrap_or_default();
    let occupants = room.get_occupants().await.unwrap_or_default();
    let contacts = roster.get_contacts().await.unwrap_or_default();
    let nick = room.nick().await.unwrap_or_default();
    let people = people(&members, &occupants, &contacts, &nick);
    let us = Us {
        affiliation: room.affiliation().await.unwrap_or_default(),
        role: room.role().await.unwrap_or_default(),
        members_only: room.members_only().await.unwrap_or(false),
        other_owners: people
            .iter()
            .any(|p| p.affiliation == "owner" && !p.is_self),
    };
    Ok(Data { people, us, full })
}

struct Page {
    page: adw::PreferencesPage,
    /// Members, guests (open rooms) and the banned.
    groups: [adw::PreferencesGroup; 3],
    invite: gtk::Button,
    rows: RefCell<Vec<adw::ActionRow>>,
    room: RoomProxy<'static>,
    roster: RosterProxy<'static>,
    window: std::rc::Weak<Window>,
}

/// The Members page. It stays hidden unless the room shows us its members.
/// With `show_in`, the dialog turns to it once it's loaded.
pub fn page(
    window: &Rc<Window>,
    room_path: OwnedObjectPath,
    roster: RosterProxy<'static>,
    show_in: Option<adw::PreferencesDialog>,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title(gettext("People"))
        .icon_name("system-users-symbolic")
        .build();
    let invite = gtk::Button::builder()
        .label(gettext("_Invite…"))
        .use_underline(true)
        .valign(gtk::Align::Center)
        .visible(false)
        .css_classes(["flat"])
        .build();
    let groups = [
        adw::PreferencesGroup::builder()
            .title(gettext("Members"))
            .header_suffix(&invite)
            .build(),
        adw::PreferencesGroup::builder()
            .title(gettext("Guests"))
            .visible(false)
            .build(),
        adw::PreferencesGroup::builder()
            .title(gettext("Banned"))
            .visible(false)
            .build(),
    ];
    for g in &groups {
        page.add(g);
    }
    let window = Rc::downgrade(window);
    let p = page.clone();
    glib::spawn_future_local(async move {
        let Ok(room) = run(async move {
            let bus = client::bus().await?;
            RoomProxy::builder(&bus).path(room_path)?.build().await
        })
        .await
        else {
            return;
        };
        let this = Rc::new(Page {
            page: p,
            groups,
            invite,
            rows: RefCell::default(),
            room: room.clone(),
            roster,
            window,
        });
        this.refresh().await;
        {
            let weak = Rc::downgrade(&this);
            this.invite.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.ask_invite();
                }
            });
        }
        if let Some(dialog) = show_in {
            dialog.set_visible_page(&this.page);
        }
        // Kept current while open: people come and go, standings change.
        let changes = client::forward(move || async move {
            use futures_util::StreamExt;
            let occupants = room.receive_occupants_changed().await.ok()?;
            let members = room.receive_members_changed().await.ok()?;
            Some(futures_util::stream::select(
                occupants.map(|_| ()),
                members.map(|_| ()),
            ))
        });
        // Until the dialog is closed (the page then has no window).
        while changes.recv().await.is_ok() {
            if this.page.root().is_none() {
                break;
            }
            this.refresh().await;
        }
    });
    page
}

impl Page {
    async fn refresh(self: &Rc<Self>) {
        let (room, roster) = (self.room.clone(), self.roster.clone());
        let Ok(data) = run(fetch(room, roster)).await else {
            return;
        };
        for row in self.rows.borrow_mut().drain(..) {
            for g in &self.groups {
                if row.ancestor(adw::PreferencesGroup::static_type()).as_ref()
                    == Some(g.upcast_ref::<gtk::Widget>())
                {
                    g.remove(&row);
                }
            }
        }
        let mut counts = [0; 3];
        for person in &data.people {
            let index = match person.affiliation.as_str() {
                "outcast" => 2,
                "none" => 1,
                _ => 0,
            };
            counts[index] += 1;
            let row = self.row(person, &data.us);
            self.groups[index].add(&row);
            self.rows.borrow_mut().push(row);
        }
        self.groups[0].set_description(
            (!data.full)
                .then(|| gettext("Full member list unavailable"))
                .as_deref(),
        );
        self.groups[1].set_visible(counts[1] > 0);
        self.groups[2].set_visible(counts[2] > 0);
        // Anyone may invite to an open room; to a private one, only those
        // who can make the invitee a member.
        let manager = data.us.affiliation == "owner" || data.us.affiliation == "admin";
        self.invite.set_visible(!data.us.members_only || manager);
    }

    /// Asks whom to invite, with an optional message.
    fn ask_invite(self: &Rc<Self>) {
        let address = adw::EntryRow::builder()
            .title(gettext("Address"))
            .input_purpose(gtk::InputPurpose::Email)
            .build();
        let message = adw::EntryRow::builder()
            .title(gettext("Message (Optional)"))
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        list.append(&address);
        list.append(&message);
        let alert = adw::AlertDialog::builder()
            .heading(gettext("Invite"))
            .body(gettext(
                "They’ll get a message with the group chat’s address.",
            ))
            .extra_child(&list)
            .build();
        alert.add_responses(&[
            ("cancel", &gettext("_Cancel")),
            ("invite", &gettext("_Invite")),
        ]);
        alert.set_response_appearance("invite", adw::ResponseAppearance::Suggested);
        alert.set_default_response(Some("invite"));
        alert.set_response_enabled("invite", false);
        {
            let alert = alert.clone();
            address.connect_changed(move |e| {
                let text = e.text();
                let ok = text.trim().contains('@') && !text.trim().contains(' ');
                alert.set_response_enabled("invite", ok);
            });
        }
        let this = Rc::downgrade(self);
        alert.connect_response(Some("invite"), move |_, _| {
            let Some(this) = this.upgrade() else { return };
            let who = address.text().trim().to_owned();
            let reason = message.text().trim().to_owned();
            glib::spawn_future_local(async move {
                let (room, target) = (this.room.clone(), who.clone());
                let result = run(async move { room.invite(&target, &reason).await }).await;
                if let Some(w) = this.window.upgrade() {
                    match result {
                        Ok(()) => w.toast(&fill(&gettext("Invited {who}"), &[("who", &who)])),
                        Err(e) => w.toast(&client::explain(&e)),
                    }
                }
                this.refresh().await;
            });
        });
        alert.present(Some(&self.page));
    }

    fn row(self: &Rc<Self>, p: &Person, us: &Us) -> adw::ActionRow {
        // Their standing; their address on hover.
        let subtitle = if p.is_self {
            fill(&gettext("{standing} (You)"), &[("standing", &standing(p))])
        } else {
            standing(p)
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&p.name).as_str())
            .subtitle(glib::markup_escape_text(&subtitle).as_str())
            .build();
        if !p.jid.is_empty() && p.jid != p.name {
            row.set_tooltip_text(Some(&p.jid));
        }
        // Offline and banned: dimmed.
        if !p.online {
            row.add_css_class("dim-label");
        }
        row.add_prefix(&adw::Avatar::new(32, Some(&p.name), true));
        let actions = actions(us, p);
        if actions.is_empty() {
            return row;
        }
        // Standing changes, then putting someone out.
        let (standing, out) = (gio::Menu::new(), gio::Menu::new());
        let group = gio::SimpleActionGroup::new();
        for (name, label) in actions {
            let section = if matches!(name, "kick" | "remove" | "ban") {
                &out
            } else {
                &standing
            };
            section.append(Some(&label), Some(&format!("member.{name}")));
            let action = gio::SimpleAction::new(name, None);
            let (this, person) = (Rc::downgrade(self), p.clone());
            action.connect_activate(move |_, _| {
                if let Some(this) = this.upgrade() {
                    this.act(name, &person);
                }
            });
            group.add_action(&action);
        }
        let menu = gio::Menu::new();
        for section in [standing, out] {
            if section.n_items() > 0 {
                menu.append_section(None, &section);
            }
        }
        row.insert_action_group("member", Some(&group));
        row.add_suffix(
            &gtk::MenuButton::builder()
                .icon_name("view-more-symbolic")
                .tooltip_text(gettext("Actions"))
                .menu_model(&menu)
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build(),
        );
        row
    }

    /// Asks first where it can't simply be undone, then does it.
    fn act(self: &Rc<Self>, action: &'static str, p: &Person) {
        let who = &p.name;
        let confirm = match action {
            "remove" => Some((
                fill(&gettext("Remove {who}?"), &[("who", who)]),
                gettext("They can’t come back unless someone invites them again."),
                gettext("_Remove"),
            )),
            "ban" => Some((
                fill(&gettext("Ban {who}?"), &[("who", who)]),
                gettext("They’re put out and can’t come back until someone unbans them."),
                gettext("_Ban"),
            )),
            "owner" => Some((
                fill(&gettext("Make {who} an Owner?"), &[("who", who)]),
                gettext("Owners have full control of the group chat, including over you."),
                gettext("_Make Owner"),
            )),
            "admin" | "member" if p.is_self => Some((
                gettext("Step Down?"),
                gettext(
                    "You’ll no longer own this group chat. Only another owner can make you an owner again.",
                ),
                gettext("_Step Down"),
            )),
            _ => None,
        };
        let this = self.clone();
        let person = p.clone();
        let go = move || {
            let (this, person) = (this.clone(), person.clone());
            glib::spawn_future_local(async move {
                let room = this.room.clone();
                let result = run(async move {
                    match action {
                        "kick" => room.kick(&person.nick).await,
                        "remove" | "unban" => room.set_affiliation(&person.jid, "none").await,
                        "ban" => room.set_affiliation(&person.jid, "outcast").await,
                        other => room.set_affiliation(&person.jid, other).await,
                    }
                })
                .await;
                if let Err(e) = result
                    && let Some(w) = this.window.upgrade()
                {
                    w.toast(&client::explain(&e));
                }
                this.refresh().await;
            });
        };
        let Some((heading, body, label)) = confirm else {
            go();
            return;
        };
        let alert = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .build();
        alert.add_responses(&[("cancel", &gettext("_Cancel")), ("go", &label)]);
        alert.set_response_appearance(
            "go",
            if action == "owner" {
                adw::ResponseAppearance::Suggested
            } else {
                adw::ResponseAppearance::Destructive
            },
        );
        alert.set_default_response(Some("cancel"));
        alert.connect_response(Some("go"), move |_, _| go());
        alert.present(Some(&self.page));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, affiliation: &str, online: bool) -> Person {
        Person {
            name: name.into(),
            jid: format!("{}@example.org", name.to_lowercase()),
            nick: if online { name.into() } else { String::new() },
            affiliation: affiliation.into(),
            online,
            is_self: false,
        }
    }

    #[test]
    fn sorted_by_presence_then_standing_then_name() {
        let mut list = [
            person("zed", "member", true),
            person("Bo", "outcast", false),
            person("amy", "member", false),
            person("Cy", "owner", false),
            person("dee", "none", true),
            person("Al", "admin", true),
            person("ann", "member", true),
        ];
        list.sort_by(order);
        let names: Vec<&str> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Al", "ann", "zed", "dee", "Cy", "amy", "Bo"]);
    }

    fn names(list: Vec<(&'static str, String)>) -> Vec<&'static str> {
        list.into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn actions_follow_our_standing() {
        let owner = Us {
            affiliation: "owner".into(),
            role: "moderator".into(),
            members_only: true,
            other_owners: false,
        };
        let admin = Us {
            affiliation: "admin".into(),
            ..owner.clone()
        };
        let member = Us {
            affiliation: "member".into(),
            role: "participant".into(),
            ..owner.clone()
        };
        let m = person("m", "member", true);
        let a = person("a", "admin", true);
        assert_eq!(
            names(actions(&owner, &m)),
            ["owner", "admin", "kick", "remove", "ban"]
        );
        assert_eq!(
            names(actions(&owner, &a)),
            ["owner", "member", "kick", "remove", "ban"]
        );
        assert_eq!(names(actions(&admin, &m)), ["kick", "remove", "ban"]);
        assert!(actions(&admin, &a).is_empty());
        assert!(actions(&member, &m).is_empty());
        // Offline: no kick. Open room: no remove.
        let open = Us {
            members_only: false,
            ..admin.clone()
        };
        assert_eq!(
            names(actions(&open, &person("m", "member", false))),
            ["ban"]
        );
        // A guest whose address the room hides can only be kicked.
        let guest = Person {
            jid: String::new(),
            ..person("g", "none", true)
        };
        assert_eq!(names(actions(&admin, &guest)), ["kick"]);
        // With its address: membership for a guest in an open room.
        assert_eq!(
            names(actions(&open, &person("g", "none", true))),
            ["member", "kick", "ban"]
        );
        assert_eq!(
            names(actions(&admin, &person("b", "outcast", false))),
            ["unban"]
        );
        // Ourselves: only stepping down, while someone else owns it.
        let me = Person {
            is_self: true,
            ..person("me", "owner", true)
        };
        assert!(actions(&owner, &me).is_empty());
        let shared = Us {
            other_owners: true,
            ..owner.clone()
        };
        assert_eq!(names(actions(&shared, &me)), ["admin", "member"]);
    }

    #[test]
    fn occupants_join_the_records() {
        let dict = |pairs: &[(&str, &str)]| -> Dict {
            pairs
                .iter()
                .map(|(k, v)| {
                    (
                        (*k).to_owned(),
                        zbus::zvariant::OwnedValue::from(zbus::zvariant::Str::from(*v).to_owned()),
                    )
                })
                .collect()
        };
        let members = [
            dict(&[
                ("jid", "kai@example.org"),
                ("affiliation", "owner"),
                ("nick", ""),
            ]),
            dict(&[
                ("jid", "lou@example.org"),
                ("affiliation", "member"),
                ("nick", ""),
            ]),
        ];
        let occupants = [
            dict(&[
                ("nick", "Kai"),
                ("jid", "kai@example.org"),
                ("affiliation", "owner"),
            ]),
            dict(&[("nick", "visitor"), ("jid", ""), ("affiliation", "none")]),
        ];
        let contacts = [dict(&[("jid", "lou@example.org"), ("name", "Lou Lee")])];
        let list = people(&members, &occupants, &contacts, "Kai");
        let summary: Vec<(String, bool, bool)> = list
            .iter()
            .map(|p| (p.name.clone(), p.online, p.is_self))
            .collect();
        assert_eq!(
            summary,
            [
                ("Kai".to_owned(), true, true),
                ("visitor".to_owned(), true, false),
                ("Lou Lee".to_owned(), false, false),
            ]
        );
    }
}
