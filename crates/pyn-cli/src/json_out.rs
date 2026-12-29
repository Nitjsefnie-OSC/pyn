//! `--json`: versioned machine-readable output for the commands an integration calls (docs/cli-json.md).

use std::sync::atomic::{AtomicBool, Ordering};

use pyn_proto as api;
use serde::Serialize;
use serde_json::{Value, json};

use crate::client::ApiError;
use crate::lock_view::LockView;
use crate::plaintext::{self, Refused};

/// Bumped only for a change that breaks an existing field.
pub const VERSION: u32 = 1;

static ON: AtomicBool = AtomicBool::new(false);

pub fn set() {
    ON.store(true, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The lock that made a `lock` fail, attached to the error when `--json` is on.
#[derive(Debug)]
pub struct HeldBy(pub api::Lock);

impl std::fmt::Display for HeldBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "locked by {}", self.0.holder())
    }
}

/// A command that failed after it had changed `issue`, which the error document then carries.
#[derive(Debug)]
pub struct Partly {
    pub message: String,
    pub issue: Box<api::Issue>,
}

impl std::fmt::Display for Partly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `fields` (a JSON object) with the version added.
pub fn document(fields: Value) -> Value {
    let mut doc = json!({ "version": VERSION });
    if let (Some(doc), Value::Object(fields)) = (doc.as_object_mut(), fields) {
        doc.extend(fields);
    }
    doc
}

/// Prints `fields` (a JSON object) with the version added.
pub fn print(fields: Value) {
    println!("{}", document(fields));
}

/// Prints `{"<key>": value}` with the version added.
pub fn print_as<T: Serialize>(key: &str, value: &T) {
    print(json!({ key: value }));
}

/// The error document: the server's code and status when there is one, else the code `error`.
pub fn error_doc(e: &anyhow::Error, message: &str) -> Value {
    let mut err = match e.downcast_ref::<ApiError>() {
        Some(a) => {
            let mut err = json!({ "code": a.code, "status": a.status, "message": a.message });
            if let (Some(id), Some(fields)) = (&a.request_id, err.as_object_mut()) {
                fields.insert("request_id".into(), json!(id));
            }
            if let (Some(id), Some(fields)) = (&a.operation_id, err.as_object_mut()) {
                fields.insert("operation_id".into(), json!(id));
            }
            err
        }
        None if e.downcast_ref::<Refused>().is_some() => {
            json!({ "code": plaintext::CODE, "message": message })
        }
        None if e.downcast_ref::<crate::approvals::NotApproved>().is_some() => {
            json!({ "code": crate::approvals::CODE, "message": message })
        }
        None if e
            .downcast_ref::<crate::standalone::NotConnected>()
            .is_some()
            || e.downcast_ref::<crate::backend::NeedsPynServer>().is_some() =>
        {
            json!({ "code": crate::standalone::CODE, "message": message })
        }
        None if let Some(c) = e.downcast_ref::<crate::agents::Coded>() => {
            json!({ "code": c.code, "message": message })
        }
        None => json!({ "code": "error", "message": message }),
    };
    if let (Some(held), Some(fields)) = (e.downcast_ref::<HeldBy>(), err.as_object_mut()) {
        fields.insert("lock".into(), json!(held.0));
    }
    if let (Some(partly), Some(fields)) = (e.downcast_ref::<Partly>(), err.as_object_mut()) {
        fields.insert("issue".into(), json!(partly.issue));
    }
    json!({ "version": VERSION, "error": err })
}

pub fn print_error(e: &anyhow::Error, message: &str) {
    println!("{}", error_doc(e, message));
}
