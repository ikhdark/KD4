use std::convert::TryInto;
use std::time::Duration;

use js_sys::Function;
use wasm_bindgen::prelude::{wasm_bindgen, Closure};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{AbortController, AbortSignal};

mod body;
mod client;
/// TODO
#[cfg(feature = "multipart")]
pub mod multipart;
mod request;
mod response;

pub use self::body::Body;
pub use self::client::{Client, ClientBuilder};
pub use self::request::{Request, RequestBuilder};
pub use self::response::Response;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = "setTimeout")]
    fn set_timeout(handler: &Function, timeout: i32) -> JsValue;

    #[wasm_bindgen(js_name = "clearTimeout")]
    fn clear_timeout(handle: JsValue) -> JsValue;
}

async fn promise<T>(
    promise: js_sys::Promise,
    abort: &AbortGuard,
) -> Result<T, crate::error::BoxError>
where
    T: JsCast,
{
    use wasm_bindgen_futures::JsFuture;

    let js_val = JsFuture::from(promise)
        .await
        .map_err(|error| abort.map_error(error))?;

    js_val
        .dyn_into::<T>()
        .map_err(|_js_val| "promise resolved to unexpected type".into())
}

/// A guard that cancels a fetch request when dropped.
struct AbortGuard {
    ctrl: AbortController,
    timeout: Option<Timeout>,
}

struct Timeout {
    id: JsValue,
    reason: js_sys::Object,
    _callback: Closure<dyn FnMut()>,
}

impl AbortGuard {
    fn new() -> crate::Result<Self> {
        Ok(AbortGuard {
            ctrl: AbortController::new()
                .map_err(crate::error::wasm)
                .map_err(crate::error::builder)?,
            timeout: None,
        })
    }

    fn signal(&self) -> AbortSignal {
        self.ctrl.signal()
    }

    fn timeout(&mut self, timeout: Duration) -> crate::Result<()> {
        let millis = timeout.as_millis().try_into().map_err(|_| {
            crate::error::builder("request timeout exceeds the browser timer's maximum delay")
        })?;
        let reason = js_sys::Object::new();
        let callback_reason = reason.clone();
        let ctrl = self.ctrl.clone();
        let callback = Closure::once(move || ctrl.abort_with_reason(callback_reason.as_ref()));
        let id = set_timeout(callback.as_ref().unchecked_ref::<Function>(), millis);
        if let Some(previous) = self.timeout.replace(Timeout {
            id,
            reason,
            _callback: callback,
        }) {
            clear_timeout(previous.id);
        }
        Ok(())
    }

    fn map_error(&self, error: JsValue) -> crate::error::BoxError {
        // Fetch also uses the signal's abort reason to reject body consumption.
        // Compare JS identity before converting to a generic Rust error.
        if let Some(timeout) = &self.timeout {
            if js_sys::Object::is(&error, timeout.reason.as_ref()) {
                return crate::error::TimedOut.into();
            }
        }
        crate::error::wasm(error)
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        self.ctrl.abort();
        if let Some(timeout) = self.timeout.take() {
            clear_timeout(timeout.id);
        }
    }
}
