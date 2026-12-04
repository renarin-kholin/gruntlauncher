//! Implementations of Blitz's embedder traits.
//!
//! Blitz talks to its embedder through three trait objects configured on the
//! document: a [`ShellProvider`] (redraw requests, cursor, window title), a
//! [`NetProvider`] (resource fetching) and a [`NavigationProvider`] (link
//! clicks and form submissions).
//!
//! All three implementations here are passive: they record what the engine
//! asked for and let the widget pick the requests up during its normal
//! `update`/`draw` cycle. This is what keeps the integration non-blocking —
//! background fetch threads only ever touch atomics and mutex-guarded
//! queues, never the UI.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use blitz_traits::net::{
    Body, Bytes, EntryValue, FormData, NetHandler, NetProvider, Request, Url, http::header,
};
use blitz_traits::shell::ShellProvider;
use cursor_icon::CursorIcon;
use tokio::sync::Semaphore;

/// Signals emitted by the engine (often from background threads) that the
/// widget consumes on the UI thread.
#[derive(Default)]
pub(crate) struct ShellFlags {
    redraw_requested: AtomicBool,
    /// Set only when the document's content or styles actually changed
    /// (e.g. a network resource finished loading). This is distinct from
    /// `redraw_requested` which is also set for hover/scroll changes that
    /// only need a re-rasterize, not a full style+layout resolve.
    document_changed: AtomicBool,
    cursor: Mutex<CursorIcon>,
    title: Mutex<Option<String>>,
}

impl ShellFlags {
    /// Returns whether a redraw was requested since the last call, and
    /// clears the flag.
    pub fn take_redraw_request(&self) -> bool {
        self.redraw_requested.swap(false, Ordering::AcqRel)
    }

    /// Returns whether the document content changed since the last call,
    /// and clears the flag.
    pub fn take_document_changed(&self) -> bool {
        self.document_changed.swap(false, Ordering::AcqRel)
    }

    /// Signal that the document content has changed (not just scroll/hover).
    /// This triggers a full style+layout resolve on the next frame.
    pub fn notify_document_changed(&self) {
        self.document_changed.store(true, Ordering::Release);
        self.redraw_requested.store(true, Ordering::Release);
    }

    pub fn title(&self) -> Option<String> {
        self.title.lock().unwrap().clone()
    }
}

impl ShellProvider for ShellFlags {
    fn request_redraw(&self) {
        self.redraw_requested.store(true, Ordering::Release);
    }

    fn set_cursor(&self, icon: CursorIcon) {
        *self.cursor.lock().unwrap() = icon;
    }

    fn set_window_title(&self, title: String) {
        *self.title.lock().unwrap() = Some(title);
    }
}

/// The [`NetProvider`] Blitz fetches sub-resources (stylesheets, images,
/// fonts) through: HTTP(S), `file://` and `data:` URLs.
///
/// Fetches run on the crate's private tokio runtime, regardless of the
/// calling context, and share the crate's rustls-backed HTTP client.
///
/// Completions are always reported under the URL that was *requested*, not
/// the URL the client landed on after redirects. blitz-dom 0.3.0-alpha.4
/// tracks nodes waiting for an image in a map keyed by the requested URL but
/// looks them up by the URL the provider reports back, so any image served
/// via a redirect would otherwise silently never be applied.
pub(crate) struct Fetcher {
    shell: Arc<ShellFlags>,
    in_flight: Arc<AtomicUsize>,
    per_host_limits: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
}

/// Matches real browsers' per-origin cap on concurrent connections.
const PER_HOST_MAX_CONCURRENT: usize = 6;

/// Some servers refuse requests from user agents they do not recognise, so
/// resource fetches identify as a regular browser.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:60.0) Gecko/20100101 Firefox/81.0";

impl Fetcher {
    pub fn new(shell: Arc<ShellFlags>) -> Self {
        Self {
            shell,
            in_flight: Arc::default(),
            per_host_limits: Arc::default(),
        }
    }

    /// The number of in-flight fetches.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    fn host_limit(&self, url: &Url) -> Arc<Semaphore> {
        let host = url.host_str().unwrap_or_default().to_owned();
        self.per_host_limits
            .lock()
            .unwrap()
            .entry(host)
            .or_insert_with(|| Arc::new(Semaphore::new(PER_HOST_MAX_CONCURRENT)))
            .clone()
    }
}

impl NetProvider for Fetcher {
    fn fetch(&self, _doc_id: usize, mut request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        let signal = request.signal.take();
        let host_limit = self.host_limit(&request.url);
        let shell = self.shell.clone();
        let in_flight = InFlight::start(self.in_flight.clone());

        crate::runtime::handle().spawn(async move {
            let aborted = || signal.as_ref().is_some_and(|signal| signal.aborted());

            let result = match request.url.scheme() {
                "data" => fetch_data_url(&request.url),
                "file" => fetch_file(&request.url),
                _ => {
                    let _permit = host_limit.acquire().await;
                    if aborted() {
                        return;
                    }
                    fetch_http(request).await
                }
            };

            match result {
                Ok(bytes) if !aborted() => handler.bytes(url, bytes),
                Ok(_) => {}
                Err(error) => tracing::warn!(url, %error, "iced_blitzview: fetch failed"),
            }

            // Signal both redraw and document_changed so the widget knows a
            // full style+layout resolve is needed (not just a re-rasterize).
            shell.notify_document_changed();
            drop(in_flight);
        });
    }
}

/// Counts a fetch as in flight until dropped, so every exit path of the
/// fetch task (including an early return on abort) decrements the count.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn start(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(count)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn fetch_data_url(url: &Url) -> Result<Bytes, String> {
    let data_url = data_url::DataUrl::process(url.as_str()).map_err(|e| format!("{e:?}"))?;
    let (body, _fragment) = data_url.decode_to_vec().map_err(|e| format!("{e:?}"))?;
    Ok(Bytes::from(body))
}

fn fetch_file(url: &Url) -> Result<Bytes, String> {
    let path = url
        .to_file_path()
        .map_err(|()| format!("not a local file path: {url}"))?;
    std::fs::read(path)
        .map(Bytes::from)
        .map_err(|e| e.to_string())
}

async fn fetch_http(request: Request) -> Result<Bytes, String> {
    let mut builder = crate::fetch::client()
        .request(request.method, request.url)
        .headers(request.headers)
        .header(header::USER_AGENT, USER_AGENT);

    if let Some(content_type) = &request.content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }

    builder = match request.body {
        Body::Bytes(bytes) => builder.body(bytes),
        Body::Form(form) if request.content_type.as_deref() == Some(FORM_URLENCODED) => {
            builder.body(encode_form(&form))
        }
        Body::Form(_) | Body::Empty => builder,
    };

    let response = builder.send().await.map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status} for {}", response.url()));
    }
    response.bytes().await.map_err(|e| e.to_string())
}

const FORM_URLENCODED: &str = "application/x-www-form-urlencoded";

/// Encodes the text fields of a form; file fields cannot be sent
/// url-encoded and are skipped, as a browser would.
fn encode_form(form: &FormData) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for entry in &form.0 {
        if let EntryValue::String(value) = &entry.value {
            serializer.append_pair(&entry.name, value);
        }
    }
    serializer.finish()
}

/// Queues navigation requests (link clicks, form submissions) so the widget
/// can surface them to the application as messages.
///
/// The webview deliberately never navigates by itself: in the Elm
/// architecture the application owns all state transitions, so following a
/// link is the application's decision to make.
#[derive(Default)]
pub(crate) struct NavigationQueue {
    pending: Mutex<Vec<NavigationOptions>>,
}

impl NavigationQueue {
    pub fn drain(&self) -> Vec<NavigationOptions> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }
}

impl NavigationProvider for NavigationQueue {
    fn navigate_to(&self, options: NavigationOptions) {
        self.pending.lock().unwrap().push(options);
    }
}
