//! Users and devices › Sharing (P9-12), as the WebSharing and
//! WebSharingStates boards draw it: the guests who watch here with their
//! own identity (P7-06), the sources picked for each besides those shared
//! with everyone, editing what each can watch, and removing their access.

use dioxus::prelude::*;
use spoolframe_admin_api::{
    AdminApiClient, LibrariesOverview, LibraryEntry, PortableGrant, SourceSharingChange,
};

use super::admin::{Said, Toast, say};
use super::invites::{RevokeGrant, guest_name};
use super::profile::{ConfirmItsYou, asks_to_confirm};
use super::{Alert, Route, icons, rpc};
use crate::libraries::kind_title;
use crate::logic::ApiError;
use crate::sources::{KINDS, everyone_line, narrowed_to, of_kind, people_with, picked_for};

async fn grants() -> Result<Vec<PortableGrant>, ApiError> {
    let client = rpc::client().await?;
    client.grant_list().await.map_err(rpc::error)
}

async fn overview() -> Result<LibrariesOverview, ApiError> {
    let client = rpc::client().await?;
    client.libraries().await.map_err(rpc::error)
}

/// A guest as sources name them: `portable:<id>`.
fn principal(guest: &PortableGrant) -> String {
    format!("portable:{}", guest.id)
}

#[component]
pub fn Sharing() -> Element {
    let mut guests = use_resource(grants);
    let mut sources = use_resource(overview);
    let toast = use_signal(|| None::<Said>);
    let mut editing = use_signal(|| None::<PortableGrant>);
    let mut revoking = use_signal(|| None::<PortableGrant>);
    let libraries = sources
        .read()
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .map(|o| o.libraries.clone())
        .unwrap_or_default();
    rsx! {
        div { class: "flex flex-col gap-[22px]",
            div { class: "page-head",
                h1 { class: "page-title page-title-admin", "Sharing" }
                Link { class: "btn-add", to: Route::Invites {},
                    icons::Plus { size: 16 }
                    "Invite someone"
                }
            }
            p { class: "lede m-0 max-w-[760px]",
                "People who watch here with their own identity, and which sources each can watch besides those shared with everyone. A library shows them only the sources you share. They have no account here, so they aren't in Users and can't be given a role."
            }
            match guests.read().clone() {
                None => rsx! { p { class: "text-ctp-subtext0", "Loading…" } },
                Some(Err(e)) => rsx! { Alert { text: e.explain() } },
                Some(Ok(all)) if all.is_empty() => rsx! {
                    section { class: "card empty",
                        icons::Users { size: 40 }
                        b { "No one shares this server yet" }
                        span { "Invite a friend with their own identity: they watch what you choose, with no account here." }
                        Link { class: "btn-dialog btn-dialog-primary", to: Route::Invites {},
                            icons::Plus { size: 16 }
                            "Invite someone"
                        }
                    }
                },
                Some(Ok(all)) => rsx! {
                    section { class: "table-card",
                        table { class: "table",
                            thead {
                                tr {
                                    th { "Person" }
                                    th { "Can watch" }
                                    th { "Devices" }
                                    th { "Added" }
                                    th {}
                                }
                            }
                            tbody {
                                for guest in all {
                                    {
                                        let (picked, everyone) = picked_for(&libraries, &principal(&guest));
                                        rsx! {
                                            tr { key: "{guest.id}",
                                                td {
                                                    span { class: "flex flex-col",
                                                        b { "{guest_name(&guest)}" }
                                                        span { class: "font-mono text-xs text-ctp-subtext0", "{guest.fingerprint}" }
                                                    }
                                                }
                                                td {
                                                    span { class: "flex flex-col gap-1",
                                                        span { class: "flex flex-wrap gap-1",
                                                            for name in picked {
                                                                span { key: "{name}", class: "pill", "{name}" }
                                                            }
                                                        }
                                                        if let Some(line) = everyone_line(everyone) {
                                                            span { class: "text-xs text-ctp-subtext0", "{line}" }
                                                        }
                                                    }
                                                }
                                                td { "{guest.live_sessions}" }
                                                td { if guest.invite_id.is_some() { "via invite" } else { "—" } }
                                                td { class: "end",
                                                    span { class: "flex justify-end gap-2",
                                                        button {
                                                            class: "btn",
                                                            disabled: libraries.is_empty(),
                                                            onclick: {
                                                                let guest = guest.clone();
                                                                move |_| editing.set(Some(guest.clone()))
                                                            },
                                                            "Edit"
                                                        }
                                                        button {
                                                            class: "btn-revoke",
                                                            onclick: {
                                                                let guest = guest.clone();
                                                                move |_| revoking.set(Some(guest.clone()))
                                                            },
                                                            "Remove access"
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    p { class: "m-0 max-w-[760px] text-sm text-ctp-subtext0",
                        "Each source is shared with everyone (every user and guest, also people added later) or with the people picked for it. A new source starts as everyone's. Here you see the sources picked for each person; a source's own Sharing, in Libraries, sets everyone. Removing access keeps their watch history here, so inviting them again picks up where they were."
                    }
                },
            }
        }
        if let Some(guest) = editing() {
            WhatTheyWatch {
                guest,
                libraries: libraries.clone(),
                on_done: move |said: Option<(bool, String)>| {
                    editing.set(None);
                    if let Some((ok, text)) = said {
                        say(toast, ok, text);
                        sources.restart();
                    }
                },
            }
        }
        if let Some(guest) = revoking() {
            RevokeGrant {
                guest,
                on_done: move |said: Option<(bool, String)>| {
                    revoking.set(None);
                    if let Some((ok, text)) = said {
                        say(toast, ok, text);
                        guests.restart();
                    }
                },
            }
        }
        Toast { said: toast }
    }
}

/// WebSharingStates 1: what one guest can watch, a tick per source not
/// shared with everyone; everyone's are marked, and set on the source.
#[component]
fn WhatTheyWatch(
    guest: PortableGrant,
    libraries: Vec<LibraryEntry>,
    on_done: EventHandler<Option<(bool, String)>>,
) -> Element {
    let who = principal(&guest);
    let name = guest_name(&guest);
    let mut ticked = use_signal({
        let (libraries, who) = (libraries.clone(), who.clone());
        move || {
            libraries
                .iter()
                .filter(|l| narrowed_to(l, &who))
                .map(|l| l.id.clone())
                .collect::<Vec<_>>()
        }
    });
    let mut error = use_signal(|| None::<String>);
    let mut busy = use_signal(|| false);
    let confirming = use_signal(|| None::<String>);
    let attempt = {
        let (libraries, who, name) = (libraries.clone(), who.clone(), name.clone());
        use_callback(move |()| {
            // Only the sources whose tick changed, each with its other
            // people kept.
            let changes: Vec<(String, SourceSharingChange)> = libraries
                .iter()
                .filter(|l| l.sharing.as_ref().is_some_and(|s| !s.everyone))
                .filter(|l| narrowed_to(l, &who) != ticked().contains(&l.id))
                .map(|l| {
                    (
                        l.id.clone(),
                        SourceSharingChange {
                            everyone: false,
                            people: people_with(l, &who, ticked().contains(&l.id)),
                            pairs: None,
                        },
                    )
                })
                .collect();
            let name = name.clone();
            busy.set(true);
            spawn(async move {
                let saved = async {
                    let client = rpc::client().await?;
                    for (source, change) in changes {
                        client
                            .source_sharing_set(source, change)
                            .await
                            .map_err(rpc::error)?;
                    }
                    Ok::<(), ApiError>(())
                };
                match saved.await {
                    Ok(()) => on_done.call(Some((true, format!("What {name} can watch is saved")))),
                    Err(e) => {
                        if !asks_to_confirm(
                            &e,
                            confirming,
                            &format!("changing what {name} can watch"),
                        ) {
                            error.set(Some(e.explain()));
                        }
                    }
                }
                busy.set(false);
            });
        })
    };
    rsx! {
        div { class: "scrim",
            section { class: "dialog w-[520px]", role: "dialog",
                div { class: "dialog-head",
                    icons::Film { size: 22 }
                    h1 { "What {name} can watch" }
                }
                div { class: "flex flex-col gap-2",
                    for kind in KINDS {
                        if !of_kind(&libraries, kind).is_empty() {
                            b { key: "{kind_title(kind)}", class: "text-sm", "{kind_title(kind)}" }
                            for (_, library) in of_kind(&libraries, kind) {
                                if library.sharing.as_ref().is_some_and(|s| s.everyone) {
                                    span { key: "{library.id}", class: "flex items-center gap-2 pl-6 text-sm",
                                        "{library.name}"
                                        span { class: "text-xs text-ctp-subtext0", "Plex · {library.server_name}" }
                                        span { class: "pill ml-auto", "Everyone" }
                                    }
                                } else {
                                    label { key: "{library.id}", class: "flex items-center gap-2 text-sm",
                                        input {
                                            r#type: "checkbox",
                                            checked: ticked().contains(&library.id),
                                            onchange: {
                                                let id = library.id.clone();
                                                move |e: FormEvent| {
                                                    let mut now = ticked();
                                                    now.retain(|x| x != &id);
                                                    if e.checked() {
                                                        now.push(id.clone());
                                                    }
                                                    ticked.set(now);
                                                }
                                            },
                                        }
                                        "{library.name}"
                                        span { class: "text-xs text-ctp-subtext0", "Plex · {library.server_name}" }
                                    }
                                }
                            }
                        }
                    }
                }
                span { class: "hint",
                    "Sources marked Everyone already include {name}; to leave them out, pick people in that source's Sharing, in Libraries. Tick a source to add {name} to its people. A film in two sources shows to them if either one is theirs."
                }
                if let Some(text) = error() {
                    Alert { text }
                }
                div { class: "dialog-actions",
                    button { class: "btn-dialog btn-dialog-grey", onclick: move |_| on_done.call(None), "Cancel" }
                    button { class: "btn-dialog btn-dialog-primary", disabled: busy(), onclick: move |_| attempt.call(()), "Save" }
                }
            }
        }
        ConfirmItsYou { asking: confirming, on_confirmed: move |_| attempt.call(()) }
    }
}
