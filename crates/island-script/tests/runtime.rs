//! Drive real plugin threads without creating an Island or running a UI frame loop.
#[path = "runtime/discovery.rs"]
mod discovery;
#[path = "runtime/http.rs"]
mod http;
#[path = "runtime/images.rs"]
mod images;
#[path = "runtime/prefs.rs"]
mod prefs;
#[path = "runtime/publication.rs"]
mod publication;
#[path = "runtime/schema.rs"]
mod schema;
#[path = "runtime/secrets.rs"]
mod secrets;
#[path = "runtime/support.rs"]
mod support;
#[path = "runtime/threads.rs"]
mod threads;
#[path = "runtime/watchdog.rs"]
mod watchdog;
