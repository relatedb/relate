//! Numbers and errors crossing the JS boundary.

use relate::Error;
use wasm_bindgen::prelude::*;

use super::num::checked_u32;

pub(crate) fn js_u32(value: &JsValue, key: &str) -> relate::Result<u32> {
    let got = js_sys::Reflect::get(value, &JsValue::from_str(key)).map_err(js_storage)?;
    let Some(n) = got.as_f64() else {
        return Err(Error::storage(format!("OPFS prepare is missing {key}")));
    };
    checked_u32(n, key)
}

pub(crate) fn js_storage(err: JsValue) -> Error {
    Error::storage(js_message(&err))
}

pub(crate) fn js_open_err(err: JsValue) -> Error {
    let message = js_message(&err);
    if js_name(&err).as_deref() == Some("RelateLocked") {
        let path = message.trim_start_matches("storage locked:").trim();
        return Error::Locked(path.to_string());
    }
    Error::storage(message)
}

fn js_name(err: &JsValue) -> Option<String> {
    js_sys::Reflect::get(err, &JsValue::from_str("name"))
        .ok()
        .and_then(|value| value.as_string())
}

fn js_message(err: &JsValue) -> String {
    if let Some(text) = err.as_string() {
        return text;
    }
    js_sys::Reflect::get(err, &JsValue::from_str("message"))
        .ok()
        .and_then(|value| value.as_string())
        .unwrap_or_else(|| "OPFS operation failed".to_string())
}
