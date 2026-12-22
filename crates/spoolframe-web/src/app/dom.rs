//! The few browser hooks the pages need beyond Dioxus' own events: a
//! listener on the window, scrolling to a field, and the clipboard. Never `eval`: the
//! server's Content-Security-Policy (`script-src 'self'
//! 'wasm-unsafe-eval'`) refuses JavaScript made from a string, so
//! `document::eval` throws in every real deployment.

use std::cell::Cell;

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

/// `text` put on the clipboard, where the browser lets the page.
pub(super) fn copy_text(text: &str) {
    if let Some(window) = web_sys::window() {
        let _ = window.navigator().clipboard().write_text(text);
    }
}

/// A listener on the window, removed when this is dropped: keep it in a
/// hook, and it goes with the component.
pub(super) struct Listener {
    event: &'static str,
    closure: Closure<dyn FnMut(web_sys::Event)>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(window) = web_sys::window() {
            let _ = window.remove_event_listener_with_callback(
                self.event,
                self.closure.as_ref().unchecked_ref(),
            );
        }
    }
}

/// Call `f` on each `event` on the window, until the result is dropped.
pub(super) fn listen(event: &'static str, f: impl FnMut(web_sys::Event) + 'static) -> Listener {
    let closure = Closure::<dyn FnMut(web_sys::Event)>::new(f);
    if let Some(window) = web_sys::window() {
        let _ = window.add_event_listener_with_callback(event, closure.as_ref().unchecked_ref());
    }
    Listener { event, closure }
}

/// How long a saved file's object URL stays after its link is clicked.
/// The click only starts the download: Safari ("WebKitBlobResource error
/// 1") and some Firefox versions fail it if the URL goes at once, so it
/// is revoked a minute later, as FileSaver.js does.
const SAVED_URL_MS: i32 = 60_000;

/// Start the browser's download of `blob` as a file called `name`, as a
/// link to it clicked would. This only hands the file to the browser:
/// whether it was saved, the page cannot know.
pub(super) fn save_blob(blob: &web_sys::Blob, name: &str) -> Result<(), wasm_bindgen::JsValue> {
    let url = web_sys::Url::create_object_url_with_blob(blob)?;
    let document = web_sys::window()
        .and_then(|w| w.document())
        .ok_or_else(|| wasm_bindgen::JsValue::from_str("no document"))?;
    let link: web_sys::HtmlAnchorElement = document.create_element("a")?.unchecked_into();
    link.set_href(&url);
    link.set_download(name);
    link.click();
    // Not the component's task: leaving the page must not drop the
    // revoke; a page closed before it frees the URL anyway.
    wasm_bindgen_futures::spawn_local(async move {
        super::admin::sleep(SAVED_URL_MS).await;
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    Ok(())
}

/// Whether `e` is Ctrl K, or ⌘K on a Mac.
pub(super) fn is_palette_key(e: &web_sys::Event) -> bool {
    e.dyn_ref::<web_sys::KeyboardEvent>().is_some_and(|k| {
        (k.ctrl_key() || k.meta_key()) && !k.alt_key() && k.key().eq_ignore_ascii_case("k")
    })
}

thread_local! {
    /// The open settings area's unsaved edits, for closing the tab.
    static UNSAVED: Cell<usize> = const { Cell::new(0) };
}

/// Tell the unload guard how many edits would be lost.
pub(super) fn set_unsaved(n: usize) {
    UNSAVED.with(|u| u.set(n));
}

/// Ask before the tab closes or reloads while edits are unsaved.
pub(super) fn guard_unload() -> Listener {
    listen("beforeunload", |e| {
        if UNSAVED.with(Cell::get) > 0 {
            e.prevent_default();
            if let Some(e) = e.dyn_ref::<web_sys::BeforeUnloadEvent>() {
                e.set_return_value("");
            }
        }
    })
}

/// Scroll to the field `anchor` marks once it is on the page, and mark
/// it for a moment. The page may still be loading its settings: it is
/// looked for a few times.
pub(super) fn show_field(anchor: &str) {
    let anchor = anchor.to_owned();
    dioxus::prelude::spawn(async move {
        for _ in 0..40 {
            let found = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&anchor));
            if let Some(at) = found {
                let field = at.parent_element().unwrap_or(at);
                let options = web_sys::ScrollIntoViewOptions::new();
                options.set_block(web_sys::ScrollLogicalPosition::Center);
                options.set_behavior(web_sys::ScrollBehavior::Smooth);
                field.scroll_into_view_with_scroll_into_view_options(&options);
                let _ = field.set_attribute("data-jumped", "");
                super::admin::sleep(2400).await;
                let _ = field.remove_attribute("data-jumped");
                return;
            }
            super::admin::sleep(100).await;
        }
    });
}
