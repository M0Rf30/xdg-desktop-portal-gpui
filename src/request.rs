//! `org.freedesktop.impl.portal.Request`: the object the frontend calls `Close` on to cancel
//! a pending dialog, and the response codes every request method returns.

use std::{collections::HashMap, future::Future, pin::pin, sync::Mutex};

use futures::{
    channel::oneshot,
    future::{Either, select},
};
use zbus::{Connection, OwnedObjectPath, OwnedVariant};

/// The user (or the frontend) went ahead.
pub const SUCCESS: u32 = 0;
/// The user cancelled, or the frontend closed the request.
pub const CANCELLED: u32 = 1;
/// The request failed for another reason.
pub const OTHER: u32 = 2;

/// The `a{sv}` results of a request.
pub type Results = HashMap<String, OwnedVariant>;

/// `(response, results)`, what every request method returns.
pub type Response = (u32, Results);

pub fn cancelled() -> Response {
    (CANCELLED, Results::new())
}

pub fn failed() -> Response {
    (OTHER, Results::new())
}

struct Object(Mutex<Option<oneshot::Sender<()>>>);

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Object {
    fn close(&self) {
        if let Some(tx) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
    }
}

/// Exports a Request object at `handle` for as long as `work` runs, and returns
/// `work`'s output, or [`cancelled`] when the frontend calls `Close` first. Dropping `work`
/// is how it learns it was cancelled (a dialog closes its window).
pub async fn run(
    connection: &Connection,
    handle: OwnedObjectPath,
    work: impl Future<Output = Response>,
) -> Response {
    let (tx, closed) = oneshot::channel();
    let server = connection.object_server();
    // `Ok(Some(_))`: another request owns the handle; it must keep it, and not be removed below.
    match server.at(&handle, Object(Mutex::new(Some(tx)))).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            log::warn!("request {handle} already exists");
            return failed();
        }
        Err(e) => {
            log::warn!("cannot export request {handle}: {e}");
            return failed();
        }
    }
    let response = match select(pin!(work), closed).await {
        Either::Left((response, _)) => response,
        Either::Right(_) => cancelled(),
    };
    if let Err(e) = server.remove::<Object, _>(&handle).await {
        log::debug!("request {handle} already gone: {e}");
    }
    response
}
