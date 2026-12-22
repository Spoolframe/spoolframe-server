//! Server › Backup, the recovery sheet, and the admins' banner until
//! the server's key is saved (RFC-012).

use dioxus::prelude::*;
use spoolframe_admin_api::backup::{PASSWORD_WARNING, PHRASE_WARNING};
use spoolframe_admin_api::{AdminApiClient, BackupMade, RecoveryPhrase};

use wasm_bindgen::{JsCast, JsValue};

use super::profile::{ConfirmItsYou, asks_to_confirm};
use super::{Alert, Notice, Route, icons, plain_http_page, rpc};
use crate::backup::{
    BACKUP_WAITS, Download, PLAIN_HTTP_BACKUP, PLAIN_HTTP_PHRASE, own_password_problem, sheet_rows,
    size_label,
};
use crate::logic::ApiError;

/// Whether this page has saved the key (a backup confirmed saved, or the
/// phrase confirmed): the banner goes at once, without asking the server.
#[derive(Clone, Copy)]
pub(super) struct KeySavedHere(pub Signal<bool>);

/// The admins' banner while the server's key has not been saved:
/// "Back up", "Show recovery phrase", or "Later" for 7 days.
#[component]
pub(super) fn BackupBanner() -> Element {
    let saved_here = use_context::<KeySavedHere>().0;
    let mut later = use_signal(|| false);
    let nudge = use_resource(|| async {
        let client = rpc::client().await?;
        client.backup_nudge().await.map_err(rpc::error)
    });
    let show = nudge
        .read()
        .as_ref()
        .is_some_and(|n| n.as_ref().is_ok_and(|n| n.show));
    let sealing_waits = nudge
        .read()
        .as_ref()
        .is_some_and(|n| n.as_ref().is_ok_and(|n| n.sealing_waits));
    if !show || saved_here() || later() {
        return rsx! {};
    }
    rsx! {
        div { class: "banner no-print", role: "status",
            icons::Key {}
            span {
                b { "Back up your server's key. " }
                "Without it, a failed disk or machine means every app has to pair again."
                if sealing_waits { " {crate::backup::SEALING_WAITS}" }
            }
            Link { to: Route::BackupPage {}, "Back up" }
            Link { to: Route::RecoverySheet {}, "Show recovery phrase" }
            button {
                class: "text-ctp-subtext0 hover:text-ctp-text",
                onclick: move |_| {
                    later.set(true);
                    spawn(async move {
                        if let Ok(client) = rpc::client().await {
                            let _ = client.backup_nudge_later().await;
                        }
                    });
                },
                "Later"
            }
        }
    }
}

/// Where this tab keeps the name of a backup downloaded and not yet
/// confirmed: "Confirm it's you" with a sign-in provider leaves the page,
/// and the admin comes back to confirm it (the server still knows the
/// download).
const DOWNLOADED_KEY: &str = "spoolframe.backup.downloaded";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok().flatten()
}

/// The backup this tab downloaded and has not confirmed, if any.
fn earlier_download() -> Option<String> {
    storage()?.get_item(DOWNLOADED_KEY).ok().flatten()
}

/// Keep `file` as this tab's backup downloaded and not confirmed, or
/// forget it (`None`).
fn remember_download(file: Option<&str>) {
    let Some(storage) = storage() else {
        return;
    };
    let _ = match file {
        Some(file) => storage.set_item(DOWNLOADED_KEY, file),
        None => storage.remove_item(DOWNLOADED_KEY),
    };
}

/// Server › Backup: a password generated or the admin's own, then one
/// download.
#[component]
pub fn BackupPage() -> Element {
    let mut saved_here = use_context::<KeySavedHere>().0;
    let mut own = use_signal(|| false);
    let mut first = use_signal(String::new);
    let mut again = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let mut made = use_signal(|| None::<BackupMade>);
    let mut download = use_signal(|| Download::Waiting);
    let confirming = use_signal(|| None::<String>);
    let confirming_download = use_signal(|| None::<String>);
    let confirming_kept = use_signal(|| None::<String>);
    let mut keeping = use_signal(|| false);
    let mut kept_error = use_signal(|| None::<String>);
    let mut earlier = use_signal(earlier_download);
    let plain = plain_http_page().then_some(PLAIN_HTTP_BACKUP);
    let problem = own()
        .then(|| own_password_problem(&first(), &again()))
        .flatten();
    let attempt = use_callback(move |()| {
        busy.set(true);
        error.set(None);
        let password = own().then(|| first.cloned());
        spawn(async move {
            let result: Result<BackupMade, ApiError> = async {
                let client = rpc::client().await?;
                // A large backup outlasts a call's minute: the server goes
                // on making it, and a call again gets the same one.
                let mut waits = 0;
                loop {
                    match client.backup_create(password.clone()).await {
                        Err(jsonrpsee::core::client::Error::RequestTimeout)
                            if waits < BACKUP_WAITS =>
                        {
                            waits += 1;
                        }
                        made => return made.map_err(rpc::error),
                    }
                }
            }
            .await;
            match result {
                Ok(done) => {
                    remember_download(None);
                    earlier.set(None);
                    first.set(String::new());
                    again.set(String::new());
                    download.set(Download::Waiting);
                    made.set(Some(done));
                }
                Err(e) if asks_to_confirm(&e, confirming, "making a backup") => {}
                Err(e) => error.set(Some(e.explain())),
            }
            busy.set(false);
        });
    });
    // Fetched by the page rather than by a link the browser follows: the
    // page then knows whether the whole file came, and hands it to the
    // browser only then (review of PR #87). Whether the browser then kept
    // it, neither the page nor the server can tell: the admin checks, and
    // "I have the file" counts the key saved.
    let fetch = use_callback(move |()| {
        let Some(done) = made.peek().clone() else {
            return;
        };
        download.set(Download::Fetching);
        spawn(async move {
            match save_backup(&done.download, &done.file_name).await {
                Ok(()) => {
                    remember_download(Some(&done.file_name));
                    download.set(Download::Started);
                }
                Err(e) if asks_to_confirm(&e, confirming_download, "downloading the backup") => {
                    download.set(Download::Waiting);
                }
                Err(e) => download.set(Download::failed(e.code, e.explain())),
            }
        });
    });
    let keep = use_callback(move |()| {
        keeping.set(true);
        kept_error.set(None);
        spawn(async move {
            let result: Result<(), ApiError> = async {
                let client = rpc::client().await?;
                client.backup_saved().await.map_err(rpc::error)
            }
            .await;
            match result {
                Ok(()) => {
                    remember_download(None);
                    earlier.set(None);
                    download.set(Download::Kept);
                    saved_here.set(true);
                }
                Err(e)
                    if asks_to_confirm(&e, confirming_kept, "confirming the backup is saved") => {}
                Err(e) => kept_error.set(Some(e.explain())),
            }
            keeping.set(false);
        });
    });
    let have_the_file = rsx! {
        button {
            class: "btn-primary self-start",
            disabled: keeping(),
            onclick: move |_| keep.call(()),
            icons::Check {}
            "I have the file"
        }
    };
    let kept = rsx! {
        p { class: "m-0", icons::Check {} " Saved. The banner is gone. Keep the file somewhere other than this server." }
    };
    rsx! {
        div { class: "flex max-w-[720px] flex-col gap-[22px]",
            div { class: "page-head",
                h1 { class: "page-title page-title-admin", "Backup" }
            }
            if let Some(text) = plain {
                Notice { "{text}" }
            }
            section { class: "card",
                div { class: "card-head",
                    icons::Download {}
                    h2 { "Back up this server" }
                }
                div { class: "card-body flex flex-col gap-3 text-sm",
                    p { class: "m-0",
                        "One file holds everything needed to rebuild this server: its identity, accounts, watch state, playlists and their uploaded covers, settings and secrets. Images, subtitles and caches are left out: the server makes them again. Restore it with "
                        code { "spoolframe-server restore" }
                        "."
                    }
                    if let Some(done) = made() {
                        if let Some(password) = done.password.clone() {
                            div { class: "flex flex-col gap-1",
                                span { class: "pair-label", "Its password, shown only now" }
                                div { class: "flex items-center gap-2",
                                    span { class: "mono-value select-all", "{password}" }
                                    button {
                                        class: "btn",
                                        onclick: move |_| super::dom::copy_text(&password),
                                        icons::Copy {}
                                        "Copy"
                                    }
                                }
                                p { class: "m-0 text-xs text-ctp-subtext0", "Keep it apart from the file: together they open everything." }
                            }
                        }
                        {match download() {
                            Download::Started => rsx! {
                                p { class: "m-0", "Download started. Check that {done.file_name} is in your downloads, then confirm. The link works once: if the file is not there, make another backup." }
                                if let Some(text) = kept_error() {
                                    Alert { text }
                                }
                                div { class: "flex gap-2",
                                    {have_the_file}
                                    button {
                                        class: "btn self-start",
                                        onclick: move |_| {
                                            made.set(None);
                                            download.set(Download::Waiting);
                                        },
                                        "Make another backup"
                                    }
                                }
                            },
                            Download::Kept => kept,
                            Download::Fetching => rsx! {
                                p { class: "m-0", "Downloading {done.file_name}…" }
                            },
                            Download::Waiting => rsx! {
                                button {
                                    class: "btn-primary self-start",
                                    onclick: move |_| fetch.call(()),
                                    icons::Download {}
                                    "Download {done.file_name} ({size_label(done.size)})"
                                }
                            },
                            Download::Failed { why, again } => rsx! {
                                Alert { text: "The backup was not downloaded: {why}" }
                                div { class: "flex gap-2",
                                    if again {
                                        button {
                                            class: "btn-primary self-start",
                                            onclick: move |_| fetch.call(()),
                                            icons::Download {}
                                            "Try the download again"
                                        }
                                    }
                                    button {
                                        class: "btn self-start",
                                        onclick: move |_| {
                                            made.set(None);
                                            download.set(Download::Waiting);
                                        },
                                        "Make another backup"
                                    }
                                }
                            },
                        }}
                    } else {
                        if let Some(file) = earlier() {
                            div { class: "flex flex-col gap-2",
                                p { class: "m-0", "You downloaded {file} earlier. If it is in your downloads, confirm it here." }
                                if let Some(text) = kept_error() {
                                    Alert { text }
                                }
                                {have_the_file}
                            }
                        } else if download() == Download::Kept {
                            {kept}
                        }
                        fieldset { class: "flex flex-col gap-2 border-0 p-0",
                            label { class: "flex items-center gap-2",
                                input { r#type: "radio", name: "password", checked: !own(), onchange: move |_| own.set(false) }
                                "Generate a password (recommended)"
                            }
                            label { class: "flex items-center gap-2",
                                input { r#type: "radio", name: "password", checked: own(), onchange: move |_| own.set(true) }
                                "Use my own"
                            }
                        }
                        if own() {
                            input {
                                class: "input",
                                r#type: "password",
                                autocomplete: "new-password",
                                placeholder: "Password, at least 12 characters",
                                value: "{first}",
                                oninput: move |e| first.set(e.value()),
                            }
                            input {
                                class: "input",
                                r#type: "password",
                                autocomplete: "new-password",
                                placeholder: "The same again",
                                value: "{again}",
                                oninput: move |e| again.set(e.value()),
                            }
                            if let Some(text) = problem.clone() {
                                p { class: "m-0 text-xs text-ctp-subtext0", "{text}" }
                            }
                        }
                        Notice { "{PASSWORD_WARNING}" }
                        if let Some(text) = error() {
                            Alert { text }
                        }
                        button {
                            class: "btn-primary self-start",
                            disabled: busy() || problem.is_some(),
                            onclick: move |_| attempt.call(()),
                            if busy() { "Making the backup…" } else { "Make a backup" }
                        }
                    }
                }
            }
            section { class: "card",
                div { class: "card-head",
                    icons::KeyRound {}
                    h2 { "Recovery phrase" }
                }
                div { class: "card-body flex flex-col gap-3 text-sm",
                    p { class: "m-0", "The server's identity key as 24 words, to write down. With them, apps that paired with this server connect again without pairing. Only a backup brings back accounts, watch state and settings." }
                    Link { class: "btn self-start", to: Route::RecoverySheet {}, "Show recovery phrase" }
                }
            }
        }
        ConfirmItsYou { asking: confirming, on_confirmed: move |_| attempt.call(()) }
        ConfirmItsYou { asking: confirming_download, on_confirmed: move |_| fetch.call(()) }
        ConfirmItsYou { asking: confirming_kept, on_confirmed: move |_| keep.call(()) }
    }
}

/// Fetch the backup at `path` with the page's session cookie, and hand it
/// to the browser to save as `name` once the whole file came: an error the
/// server gave (a link used or past its time, a sign-in too old) or a
/// download cut off is the error, and nothing is saved.
async fn save_backup(path: &str, name: &str) -> Result<(), ApiError> {
    let response = gloo_net::http::Request::get(path)
        .send()
        .await
        .map_err(|e| ApiError::transport(e.to_string()))?;
    if !response.ok() {
        return Err(super::http::error_of(response).await);
    }
    let response: web_sys::Response = response.into();
    let unread = |e: JsValue| ApiError::transport(format!("{e:?}"));
    // Read by the browser into a blob, not into this page's memory.
    let blob = wasm_bindgen_futures::JsFuture::from(response.blob().map_err(unread)?)
        .await
        .map_err(unread)?;
    let blob: web_sys::Blob = blob.unchecked_into();
    super::dom::save_blob(&blob, name).map_err(unread)
}

/// The recovery sheet: one page to print, with the 24 words, the server
/// id and how to restore. The words are fetched as it opens, kept only
/// in this page's memory, and gone when it closes; nothing is saved by
/// the server or the browser.
#[component]
pub fn RecoverySheet() -> Element {
    let nav = navigator();
    let mut saved_here = use_context::<KeySavedHere>().0;
    let mut phrase = use_signal(|| None::<RecoveryPhrase>);
    let mut error = use_signal(|| None::<String>);
    let mut saved = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let confirming = use_signal(|| None::<String>);
    let confirming_saved = use_signal(|| None::<String>);
    let plain = plain_http_page().then_some(PLAIN_HTTP_PHRASE);
    // Shown only once asked for: over plain HTTP the warning comes first.
    let mut asked = use_signal(move || plain.is_none());
    let fetch = use_callback(move |()| {
        spawn(async move {
            let result: Result<RecoveryPhrase, ApiError> = async {
                let client = rpc::client().await?;
                client.recovery_phrase().await.map_err(rpc::error)
            }
            .await;
            match result {
                Ok(p) => phrase.set(Some(p)),
                Err(e) if asks_to_confirm(&e, confirming, "showing the recovery phrase") => {}
                Err(e) => error.set(Some(e.explain())),
            }
        });
    });
    use_effect(move || {
        if asked() && phrase.peek().is_none() {
            fetch.call(());
        }
    });
    let confirm_saved = use_callback(move |()| {
        busy.set(true);
        spawn(async move {
            let result: Result<(), ApiError> = async {
                let client = rpc::client().await?;
                client.recovery_phrase_saved().await.map_err(rpc::error)
            }
            .await;
            match result {
                Ok(()) => {
                    saved.set(true);
                    saved_here.set(true);
                }
                Err(e)
                    if asks_to_confirm(&e, confirming_saved, "confirming the phrase is saved") => {}
                Err(e) => error.set(Some(e.explain())),
            }
            busy.set(false);
        });
    });
    let today = crate::logic::date(super::now());
    rsx! {
        div { class: "flex max-w-[820px] flex-col gap-[22px]",
            div { class: "page-head no-print",
                h1 { class: "page-title page-title-admin", "Recovery phrase" }
            }
            if let Some(text) = plain {
                div { class: "no-print flex flex-col gap-2",
                    Notice { "{text}" }
                    if !asked() {
                        button { class: "btn self-start", onclick: move |_| asked.set(true), "Show it anyway" }
                    }
                }
            }
            if let Some(text) = error() {
                Alert { text }
            }
            if let Some(p) = phrase() {
                section { class: "card recovery-sheet",
                    div { class: "card-body flex flex-col gap-4",
                        div { class: "flex flex-col gap-1",
                            h2 { class: "m-0 text-xl font-bold", "Spoolframe server recovery sheet" }
                            span { class: "text-sm", "{p.server_name}, {today}" }
                        }
                        p { class: "m-0 text-sm font-semibold", "{PHRASE_WARNING}" }
                        table { class: "recovery-words",
                            tbody {
                                for (i, row) in sheet_rows(&p.words).into_iter().enumerate() {
                                    tr { key: "{i}",
                                        for (n, word) in row {
                                            td { key: "{n}",
                                                span { class: "recovery-n", "{n}." }
                                                span { class: "mono-value", "{word}" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        div { class: "flex flex-col gap-1 text-sm",
                            div { span { class: "pair-label", "Server id " } span { class: "mono-value", "{p.server_id}" } }
                            div { span { class: "pair-label", "Fingerprint " } span { class: "mono-value", "{p.fingerprint}" } }
                        }
                        p { class: "m-0 text-sm",
                            "To restore the server's identity, with the server stopped, run "
                            code { "spoolframe-server identity restore" }
                            " and type the 24 words and the server id. This brings back the identity only: apps that paired connect again. Accounts, watch state and settings come back only from a backup."
                        }
                    }
                }
                div { class: "no-print flex flex-wrap items-center gap-2",
                    button {
                        class: "btn",
                        onclick: move |_| {
                            if let Some(window) = web_sys::window() {
                                let _ = window.print();
                            }
                        },
                        "Print"
                    }
                    if saved() {
                        span { class: "text-sm", icons::Check {} " Saved. The banner is gone." }
                    } else {
                        button {
                            class: "btn-primary",
                            disabled: busy(),
                            onclick: move |_| confirm_saved.call(()),
                            "I have saved this"
                        }
                    }
                    button {
                        class: "btn",
                        onclick: move |_| {
                            phrase.set(None);
                            nav.push(Route::Server {});
                        },
                        "Close"
                    }
                }
            } else if asked() && error().is_none() {
                p { class: "m-0 text-sm text-ctp-subtext0 no-print", "Loading…" }
            }
        }
        ConfirmItsYou { asking: confirming, on_confirmed: move |_| fetch.call(()) }
        ConfirmItsYou { asking: confirming_saved, on_confirmed: move |_| confirm_saved.call(()) }
    }
}
