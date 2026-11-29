//! Libraries › Plex servers and its Watch sync page (P9-12), as the
//! WebPlexServers, WebPlexWatchSync and WebPlexStates boards draw them:
//! each Plex server's status, token, libraries and path mapping (the one
//! place mappings are edited), the last path check, and watch sync per
//! person and per source.

use dioxus::prelude::*;
use spoolframe_admin_api::{
    AdminApiClient, LibrariesOverview, LibraryEntry, PlexServerEntry, PlexSyncOverview,
    SyncDirection,
};

use super::admin::{Said, Toast, say};
use super::profile::{ConfirmItsYou, asks_to_confirm};
use super::wizard::{Account, AccountPanel, sign_in_with_plex};
use super::{Alert, Field, Route, icons, now, rpc};
use crate::libraries::{items_line, kind_title};
use crate::logic::ApiError;
use crate::plex_servers::{remove_text, server_line, sources_on};
use crate::plex_sync::{
    DIRECTIONS, direction_changed, direction_name, direction_of, direction_value, last_run_line,
    linked_as, panel_name, schedule_line,
};

async fn overview() -> Result<LibrariesOverview, ApiError> {
    let client = rpc::client().await?;
    client.libraries().await.map_err(rpc::error)
}

async fn sync_overview() -> Result<PlexSyncOverview, ApiError> {
    let client = rpc::client().await?;
    client.plex_sync_overview().await.map_err(rpc::error)
}

#[component]
pub fn PlexServers() -> Element {
    let mut list = use_resource(overview);
    let toast = use_signal(|| None::<Said>);
    let mut removing = use_signal(|| None::<PlexServerEntry>);
    let mut tokening = use_signal(|| None::<PlexServerEntry>);
    let mut mapping = use_signal(|| None::<(LibraryEntry, PlexServerEntry)>);
    // Sign in with Plex on a token row: the server whose token it is for,
    // the sign-in, and its "Confirm it's you".
    let mut signing = use_signal(|| None::<PlexServerEntry>);
    let mut account = use_signal(|| Account::Idle);
    let confirming = use_signal(|| None::<String>);
    let apply = use_callback(move |()| {
        let Some(server) = signing.peek().clone() else {
            return;
        };
        spawn(async move {
            let kept = async {
                let client = rpc::client().await?;
                client
                    .plex_server_token_from_account(server.id.clone())
                    .await
                    .map_err(rpc::error)
            };
            match kept.await {
                Ok(()) => {
                    say(
                        toast,
                        true,
                        format!("{}'s token is the one Plex gave your account", server.name),
                    );
                    signing.set(None);
                    account.set(Account::Idle);
                    list.restart();
                }
                Err(e)
                    if asks_to_confirm(
                        &e,
                        confirming,
                        &format!("changing {}'s token", server.name),
                    ) => {}
                Err(e) => account.set(Account::Failed(e.explain())),
            }
        });
    });
    let mut sign_in = move |server: PlexServerEntry| {
        signing.set(Some(server));
        sign_in_with_plex(account, false, None, move || apply.call(()));
    };
    let current = list.read().clone();
    rsx! {
        div { class: "flex flex-col gap-[22px]",
            div { class: "page-head",
                h1 { class: "page-title page-title-admin", "Plex servers" }
                Link { class: "btn-add", to: Route::AddLibrary { back: "plex".into() },
                    icons::Plus { size: 16 }
                    "Add a Plex server"
                }
            }
            super::playlists::LibrariesTabs { here: "plex" }
            p { class: "lede m-0 max-w-[760px]",
                "A Plex server's libraries can be sources; Spoolframe reads their files itself."
            }
            match current {
                None => rsx! { p { class: "text-ctp-subtext0", "Loading…" } },
                Some(Err(error)) => rsx! {
                    Alert { text: format!("Couldn't load the Plex servers: {}", error.explain()) }
                },
                Some(Ok(o)) => rsx! {
                    if o.servers.is_empty() {
                        section { class: "card empty",
                            icons::Server { size: 40 }
                            b { "No Plex server yet" }
                            span { "Add one, then choose which of its libraries are sources." }
                        }
                    }
                    for server in o.servers.clone() {
                        ServerCard {
                            key: "{server.id}",
                            server: server.clone(),
                            overview: o.clone(),
                            on_remove: {
                                let server = server.clone();
                                move |_| removing.set(Some(server.clone()))
                            },
                            on_token: {
                                let server = server.clone();
                                move |_| tokening.set(Some(server.clone()))
                            },
                            on_sign_in: {
                                let server = server.clone();
                                move |_| sign_in(server.clone())
                            },
                            on_map: move |pair: (LibraryEntry, PlexServerEntry)| mapping.set(Some(pair)),
                        }
                    }
                    if let Some(first) = o.servers.first() {
                        // The first server's mapping is the `plex.path_mapping`
                        // setting, with its marks and the settings save bar.
                        section { class: "card", aria_label: "Path mapping",
                            div { class: "card-body form gap-[18px]",
                                div { class: "flex flex-col gap-1",
                                    h2 { class: "m-0 text-lg font-semibold", "Path mapping · {first.name}" }
                                    p { class: "m-0 text-sm text-ctp-subtext0",
                                        "Where {first.name}'s files are on this server. Spoolframe plays the files itself, so every Plex path must map to one here."
                                    }
                                }
                                super::wizard::PathsForm { mode: super::wizard::Mode::Settings, on_done: move |_| list.restart() }
                            }
                        }
                    }
                    super::admin::PathCheck {}
                    section { class: "card",
                        div { class: "card-body row",
                            span { class: "text-sm", "Who syncs watch state with Plex: each person, and each source." }
                            Link { class: "lib-name inline-flex items-center gap-1", to: Route::PlexWatchSync {},
                                "Watch sync"
                                icons::ChevronRight { size: 15 }
                            }
                        }
                    }
                    if let Some(server) = removing() {
                        RemoveServer {
                            text: remove_text(&server, &o),
                            server,
                            on_done: move |said: Option<(bool, String)>| {
                                removing.set(None);
                                if let Some((ok, text)) = said {
                                    say(toast, ok, text);
                                    list.restart();
                                }
                            },
                        }
                    }
                },
            }
        }
        if let Some(server) = tokening() {
            SetToken {
                server,
                on_done: move |said: Option<(bool, String)>| {
                    tokening.set(None);
                    if let Some((ok, text)) = said {
                        say(toast, ok, text);
                        list.restart();
                    }
                },
            }
        }
        if let Some(server) = signing() {
            div { class: "scrim",
                section { class: "dialog w-[480px]", role: "dialog",
                    div { class: "dialog-head",
                        icons::Server { size: 22 }
                        h1 { "Sign in with Plex for {server.name}" }
                    }
                    span { class: "hint",
                        "Plex gives your account a token for {server.name}; it replaces the one kept now, in its own file on the server."
                    }
                    AccountPanel {
                        account: account(),
                        token_set: false,
                        on_sign_in: {
                            let server = server.clone();
                            move |_| sign_in(server.clone())
                        },
                        on_cancel: move |_| {
                            signing.set(None);
                            account.set(Account::Idle);
                        },
                    }
                    div { class: "dialog-actions",
                        button {
                            class: "btn-dialog btn-dialog-grey",
                            onclick: move |_| {
                                signing.set(None);
                                account.set(Account::Idle);
                            },
                            "Close"
                        }
                    }
                }
            }
        }
        ConfirmItsYou { asking: confirming, on_confirmed: move |_| apply.call(()) }
        if let Some((library, server)) = mapping() {
            super::libraries::PathMapping {
                library,
                server,
                on_done: move |said: Option<(bool, String)>| {
                    mapping.set(None);
                    if let Some((ok, text)) = said {
                        say(toast, ok, text);
                        list.restart();
                    }
                },
            }
        }
        Toast { said: toast }
    }
}

/// One Plex server: its status, its token, and its libraries, each a
/// source or not.
#[component]
fn ServerCard(
    server: PlexServerEntry,
    overview: LibrariesOverview,
    on_remove: EventHandler<()>,
    on_token: EventHandler<()>,
    on_sign_in: EventHandler<()>,
    on_map: EventHandler<(LibraryEntry, PlexServerEntry)>,
) -> Element {
    let rows = sources_on(&server, &overview);
    let first = server.id == "plex";
    rsx! {
        section { class: "card", aria_label: "{server.name}",
            div { class: "card-head flex-wrap",
                span { class: "flex flex-col gap-0.5",
                    h2 { "{server.name}" }
                    span { class: "text-xs text-ctp-subtext0",
                        if first { "Plex Media Server · the first Plex server added" } else { "Plex Media Server" }
                    }
                }
                if !server.locked && !overview.locked {
                    button { class: "btn", onclick: move |_| on_remove.call(()), icons::Trash { size: 15 } "Remove" }
                }
            }
            div { class: "card-body",
                div { class: "row",
                    b { "Status" }
                    if server.status.reachable {
                        span { class: "state state-ok lib-state", icons::CircleCheck { size: 15 } "Reachable · {server_line(&server)}" }
                    } else {
                        span { class: "state state-bad lib-state",
                            icons::CircleX { size: 15 }
                            "Can't be reached: {server.status.error.clone().unwrap_or_default()}"
                        }
                    }
                }
                div { class: "row",
                    span { class: "row-what",
                        b { "Token" }
                        span { class: "row-sub", "Changing it asks you to confirm it's you." }
                    }
                    span { class: "row-do",
                        span { class: "pill", if server.token_set { "Set" } else { "Not set" } }
                        if !server.token_locked {
                            button { class: "btn", onclick: move |_| on_sign_in.call(()), "Sign in with Plex" }
                            button { class: "btn", onclick: move |_| on_token.call(()), "Set token" }
                        }
                    }
                }
            }
        }
        section { class: "card", aria_label: "Libraries on {server.name}",
            div { class: "card-head",
                span { class: "flex flex-col gap-0.5",
                    h2 { "Libraries on {server.name}" }
                    span { class: "text-xs text-ctp-subtext0", "Which of {server.name}'s libraries are sources, and the library each one goes into." }
                }
            }
            div { class: "card-body",
                if !server.status.reachable && rows.is_empty() {
                    span { class: "hint", "{server.name} has to answer before its libraries can be listed." }
                } else {
                    table { class: "table",
                        thead {
                            tr {
                                th { "Plex library" }
                                th { "Source" }
                                th { "Size" }
                                th {}
                            }
                        }
                        tbody {
                            for row in rows {
                                tr { key: "{row.section}",
                                    td { b { "{row.title}" } }
                                    td {
                                        match &row.source {
                                            Some(source) => rsx! {
                                                Link { class: "lib-name", to: Route::Libraries {},
                                                    "{kind_title(source.kind)} › {source.name}"
                                                }
                                            },
                                            None if row.supported => rsx! {
                                                span { class: "flex flex-col",
                                                    span { class: "text-xs text-ctp-subtext0", "Not a source" }
                                                    if !overview.locked {
                                                        Link { class: "lib-name text-xs", to: Route::AddLibrary { back: "plex".into() }, "Add as a source" }
                                                    }
                                                }
                                            },
                                            None => rsx! { span { class: "text-xs text-ctp-subtext0", "Not supported" } },
                                        }
                                    }
                                    td {
                                        match (row.kind, row.items) {
                                            (Some(kind), Some(items)) => rsx! { "{items_line(kind, Some(items))}" },
                                            _ => rsx! { "—" },
                                        }
                                    }
                                    td {
                                        // Another server's mapping is per source,
                                        // edited here: the first's is the card below.
                                        if let Some(source) = row.source.clone().filter(|_| !first && !server.locked) {
                                            button {
                                                class: "btn",
                                                disabled: !server.status.reachable,
                                                onclick: {
                                                    let server = server.clone();
                                                    move |_| on_map.call((source.clone(), server.clone()))
                                                },
                                                icons::Link { size: 15 }
                                                "Path mapping"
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
    }
}

/// WebPlexStates, 1 and 2: removing a server, the only one too, after a
/// confirm and a recent sign-in.
#[component]
fn RemoveServer(
    server: PlexServerEntry,
    text: String,
    on_done: EventHandler<Option<(bool, String)>>,
) -> Element {
    let mut error = use_signal(|| None::<String>);
    let mut busy = use_signal(|| false);
    let confirming = use_signal(|| None::<String>);
    let attempt = {
        let (id, name) = (server.id.clone(), server.name.clone());
        use_callback(move |()| {
            busy.set(true);
            let (id, name) = (id.clone(), name.clone());
            spawn(async move {
                let removed = async {
                    let client = rpc::client().await?;
                    client.plex_server_remove(id).await.map_err(rpc::error)
                };
                match removed.await {
                    Ok(()) => {
                        on_done.call(Some((true, format!("{name} removed · watch state kept"))))
                    }
                    Err(e) => {
                        if !asks_to_confirm(&e, confirming, &format!("removing {name}")) {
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
            section { class: "dialog w-[480px]", role: "dialog",
                div { class: "dialog-head dialog-head-danger",
                    icons::Trash { size: 22 }
                    h1 { "Remove {server.name}?" }
                }
                p { "{text}" }
                if let Some(text) = error() {
                    Alert { text }
                }
                div { class: "dialog-actions",
                    button { class: "btn-dialog btn-dialog-grey", onclick: move |_| on_done.call(None), "Cancel" }
                    button { class: "btn-dialog btn-dialog-outline text-ctp-red", disabled: busy(), onclick: move |_| attempt.call(()), "Remove {server.name}" }
                }
            }
        }
        ConfirmItsYou { asking: confirming, on_confirmed: move |_| attempt.call(()) }
    }
}

/// A Plex server's token, kept as a secret: never shown, only replaced.
#[component]
fn SetToken(server: PlexServerEntry, on_done: EventHandler<Option<(bool, String)>>) -> Element {
    let token = use_signal(String::new);
    let mut error = use_signal(|| None::<String>);
    let mut busy = use_signal(|| false);
    let confirming = use_signal(|| None::<String>);
    let attempt = {
        let (id, name) = (server.id.clone(), server.name.clone());
        use_callback(move |()| {
            busy.set(true);
            let (id, name) = (id.clone(), name.clone());
            spawn(async move {
                let set = async {
                    let client = rpc::client().await?;
                    client
                        .plex_server_set_token(id, token().trim().to_owned())
                        .await
                        .map_err(rpc::error)
                };
                match set.await {
                    Ok(()) => on_done.call(Some((true, format!("{name}'s token saved")))),
                    Err(e) => {
                        if !asks_to_confirm(&e, confirming, &format!("changing {name}'s token")) {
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
            form {
                class: "dialog w-[440px]",
                role: "dialog",
                onsubmit: move |e: FormEvent| {
                    e.prevent_default();
                    attempt.call(());
                },
                div { class: "dialog-head",
                    icons::Key { size: 22 }
                    h1 { "{server.name}'s token" }
                }
                Field { label: "Plex token", value: token, kind: "password", autocomplete: "off" }
                span { class: "hint", "Kept as a secret on the server; it is never shown again." }
                if let Some(text) = error() {
                    Alert { text }
                }
                div { class: "dialog-actions",
                    button { class: "btn-dialog btn-dialog-grey", r#type: "button", onclick: move |_| on_done.call(None), "Cancel" }
                    button { class: "btn-dialog btn-dialog-primary", r#type: "submit", disabled: busy() || token().trim().is_empty(), "Save" }
                }
            }
        }
        ConfirmItsYou { asking: confirming, on_confirmed: move |_| attempt.call(()) }
    }
}

/// Libraries › Plex servers › Watch sync: each person's direction per
/// Plex server, and the Plex sources each can leave out.
#[component]
pub fn PlexWatchSync() -> Element {
    let mut people = use_resource(sync_overview);
    let mut list = use_resource(overview);
    let toast = use_signal(|| None::<Said>);
    let mut asking = use_signal(|| false);
    let mut unlinking = use_signal(|| None::<(String, String)>);
    let directed = move |(username, server, direction): (String, String, SyncDirection)| {
        spawn(async move {
            let set = async {
                let client = rpc::client().await?;
                client
                    .user_plex_sync_set_direction(username, server, direction)
                    .await
                    .map_err(rpc::error)
            };
            if let Err(e) = set.await {
                say(toast, false, e.explain());
            }
            people.restart();
        });
    };
    let excluded = move |(library, out): (LibraryEntry, bool)| {
        let sync = if out {
            SyncDirection::Off
        } else {
            SyncDirection::Both
        };
        spawn(async move {
            let set = async {
                let client = rpc::client().await?;
                client
                    .library_set_sync(library.id.clone(), sync)
                    .await
                    .map_err(rpc::error)
            };
            match set.await {
                Ok(()) => say(toast, true, direction_changed(&library.name, sync)),
                Err(e) => say(toast, false, e.explain()),
            }
            list.restart();
        });
    };
    let servers = list
        .read()
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .map(|o| o.servers.clone())
        .unwrap_or_default();
    let current = people.read().clone();
    let sources = list.read().clone();
    rsx! {
        div { class: "flex flex-col gap-[22px]",
            div { class: "page-head",
                h1 { class: "page-title page-title-admin", "Watch sync" }
            }
            super::playlists::LibrariesTabs { here: "plex" }
            p { class: "lede m-0 max-w-[760px]",
                "Watch state between Spoolframe and Plex, per person. Plex sources can be left out."
            }
            section { class: "card", aria_label: "People",
                div { class: "card-head flex-wrap",
                    span { class: "flex flex-col gap-0.5",
                        h2 { "People" }
                        span { class: "text-xs text-ctp-subtext0",
                            "Each person links their own Plex account and chooses, per Plex server, which way their watch state syncs. Admins can unlink, never link."
                            if let Some(Ok(o)) = &current {
                                " {schedule_line(o.interval_secs)}"
                            }
                        }
                    }
                    button { class: "btn", onclick: move |_| asking.set(true), icons::RotateCcw {} "Sync everyone" }
                }
                div { class: "card-body",
                    match current {
                        None => rsx! { p { class: "m-0 text-sm text-ctp-subtext0", "Loading…" } },
                        Some(Err(e)) => rsx! { Alert { text: e.explain() } },
                        Some(Ok(o)) => rsx! {
                            table { class: "table",
                                thead {
                                    tr {
                                        th { "Person" }
                                        th { "Plex account" }
                                        for server in servers.iter() {
                                            th { key: "{server.id}", "{server.name}" }
                                        }
                                        th { "Last run" }
                                        th {}
                                    }
                                }
                                tbody {
                                    for user in o.users {
                                        tr { key: "{user.username}",
                                            td { b { "{panel_name(&user)}" } }
                                            td {
                                                match &user.link {
                                                    Some(l) => rsx! { span { class: "state state-ok lib-state", title: "{linked_as(l)}", icons::CircleCheck { size: 15 } "Linked" } },
                                                    None => rsx! { span { class: "text-xs text-ctp-subtext0", "Not linked" } },
                                                }
                                            }
                                            for server in servers.iter() {
                                                td { key: "{server.id}",
                                                    if user.link.is_some() {
                                                        select {
                                                            class: "sync-select",
                                                            aria_label: "{panel_name(&user)} on {server.name}",
                                                            onchange: {
                                                                let (username, id) = (user.username.clone(), server.id.clone());
                                                                move |e: FormEvent| {
                                                                    if let Some(d) = direction_of(&e.value()) {
                                                                        directed((username.clone(), id.clone(), d));
                                                                    }
                                                                }
                                                            },
                                                            for d in DIRECTIONS {
                                                                option {
                                                                    value: "{direction_value(d)}",
                                                                    selected: user.directions.iter().any(|x| x.server == server.id && x.direction == d),
                                                                    "{direction_name(d)}"
                                                                }
                                                            }
                                                        }
                                                    } else {
                                                        "—"
                                                    }
                                                }
                                            }
                                            td { class: "text-xs", "{last_run_line(now(), &user)}" }
                                            td {
                                                if user.link.as_ref().is_some_and(|l| !l.by_config) {
                                                    button {
                                                        class: "btn",
                                                        onclick: {
                                                            let (username, name) = (user.username.clone(), panel_name(&user));
                                                            move |_| unlinking.set(Some((username.clone(), name.clone())))
                                                        },
                                                        "Unlink"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        },
                    }
                }
            }
            section { class: "card", aria_label: "Sources",
                div { class: "card-head",
                    span { class: "flex flex-col gap-0.5",
                        h2 { "Sources" }
                        span { class: "text-xs text-ctp-subtext0", "Plex sources. Each person's direction applies to all of them, except a source excluded here." }
                    }
                }
                div { class: "card-body",
                    match sources {
                        None => rsx! { p { class: "m-0 text-sm text-ctp-subtext0", "Loading…" } },
                        Some(Err(e)) => rsx! { Alert { text: e.explain() } },
                        Some(Ok(o)) => rsx! {
                            table { class: "table",
                                thead {
                                    tr {
                                        th { "Source" }
                                        th { "Library" }
                                        th { "Exclude from Plex sync" }
                                    }
                                }
                                tbody {
                                    for library in o.libraries.clone() {
                                        tr { key: "{library.id}",
                                            td { b { "{library.name}" } span { class: "row-sub block", "{library.server_name}" } }
                                            td { "{kind_title(library.kind)}" }
                                            td {
                                                button {
                                                    class: "switch",
                                                    r#type: "button",
                                                    role: "switch",
                                                    disabled: o.locked,
                                                    aria_checked: "{library.sync == SyncDirection::Off}",
                                                    aria_label: "Exclude {library.name} from Plex sync",
                                                    onclick: {
                                                        let library = library.clone();
                                                        move |_| {
                                                            let out = library.sync != SyncDirection::Off;
                                                            excluded((library.clone(), out));
                                                        }
                                                    },
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        },
                    }
                }
            }
            super::plex::SyncExplained {}
        }
        if asking() {
            SyncEveryone {
                linked: people
                    .read()
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map_or(0, |o| o.users.iter().filter(|u| u.link.is_some()).count()),
                on_done: move |said: Option<(bool, String)>| {
                    asking.set(false);
                    if let Some((ok, text)) = said {
                        say(toast, ok, text);
                        people.restart();
                    }
                },
            }
        }
        if let Some((username, name)) = unlinking() {
            super::plex::UnlinkDialog {
                title: format!("Unlink {name}'s Plex account?"),
                text: format!("Their watch state stops syncing with Plex. Nothing already synced is undone, here or in Plex. Only {name} can link it again, from My profile."),
                username: Some(username),
                on_done: move |done: Option<Result<(), String>>| {
                    unlinking.set(None);
                    match done {
                        Some(Ok(())) => {
                            say(toast, true, format!("{name}'s Plex account unlinked"));
                            people.restart();
                        }
                        Some(Err(why)) => say(toast, false, why),
                        None => {}
                    }
                },
            }
        }
        Toast { said: toast }
    }
}

/// WebPlexStates, 3: Sync everyone, asked first.
#[component]
fn SyncEveryone(linked: usize, on_done: EventHandler<Option<(bool, String)>>) -> Element {
    let mut busy = use_signal(|| false);
    let people = if linked == 1 {
        "person".to_owned()
    } else {
        "people".to_owned()
    };
    rsx! {
        div { class: "scrim",
            section { class: "dialog w-[440px]", role: "dialog",
                div { class: "dialog-head",
                    icons::RotateCcw { size: 22 }
                    h1 { "Sync everyone now?" }
                }
                p {
                    "Watch sync runs now for the {linked} {people} who linked Plex, each in the direction they chose. Where both sides changed, the newer one wins. Sources excluded from Plex sync are left out."
                }
                div { class: "dialog-actions",
                    button { class: "btn-dialog btn-dialog-grey", onclick: move |_| on_done.call(None), "Cancel" }
                    button {
                        class: "btn-dialog btn-dialog-primary",
                        disabled: busy(),
                        onclick: move |_| {
                            busy.set(true);
                            spawn(async move {
                                let said = super::plex::sync_now(None).await;
                                on_done.call(Some(said));
                            });
                        },
                        "Sync now"
                    }
                }
            }
        }
    }
}
