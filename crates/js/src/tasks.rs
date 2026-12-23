use covalence_app_tasks::{
    self as tasks, Record, RootRef,
    event::{self, Admission, Event, View},
    sandbox::{Environment, Policy, SandboxRoot, Startup},
    task::{Harness, TaskRoot, TaskSpec},
};
use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;

use crate::{
    dasl,
    errors::{self, Code},
};

// Rust derives the field definitions. These overloads relate the kind
// argument to the return type, which wasm-bindgen cannot express.
#[wasm_bindgen(typescript_custom_section)]
const OVERLOADS: &str = include_str!("tasks.d.ts");

fn error(error: tasks::Error) -> JsValue {
    match error {
        tasks::Error::Store { source } => errors::cas(source),
        error => errors::invalid(&error.to_string()),
    }
}

fn conflict(conflict: event::Conflict) -> JsValue {
    errors::error(Code::Conflict, &conflict.to_string(), None)
}

fn link<T: std::str::FromStr<Err = tasks::Error>>(cid: &str) -> Result<T, JsValue> {
    cid.parse().map_err(error)
}

fn record<R: Record>(value: &JsValue) -> Result<R, JsValue> {
    R::from_value(dasl::from_js(value)?).map_err(error)
}

fn fields(record: &impl Record) -> Result<JsValue, JsValue> {
    Ok(dasl::to_js(&record.to_value().map_err(error)?))
}

fn encode<R: Record>(value: &JsValue) -> Result<JsValue, JsValue> {
    let record: R = record(value)?;
    let cid: tasks::Link = record.link().map_err(error)?.into();
    let bytes = record.encode().map_err(error)?;
    Ok(dasl::object([
        ("cid", cid.to_string().into()),
        ("bytes", Uint8Array::from(&bytes[..]).into()),
    ])
    .into())
}

fn decode<R: Record>(cid: &str, bytes: Vec<u8>) -> Result<JsValue, JsValue> {
    let cid: tasks::Link = cid
        .parse()
        .map_err(|_| errors::invalid("expected a DASL CID"))?;
    let link = cid.try_into().map_err(error)?;
    fields(&R::decode(link, bytes.into()).map_err(error)?)
}

macro_rules! by_kind {
    ($kind:expr, $function:ident($($arg:expr),*)) => {
        match $kind {
            "environment" => $function::<Environment>($($arg),*),
            "startup" => $function::<Startup>($($arg),*),
            "policy" => $function::<Policy>($($arg),*),
            "sandbox" => $function::<SandboxRoot>($($arg),*),
            "harness" => $function::<Harness>($($arg),*),
            "spec" => $function::<TaskSpec>($($arg),*),
            "task" => $function::<TaskRoot>($($arg),*),
            "item" => $function::<tasks::Item>($($arg),*),
            "event" => $function::<Event<RootRef>>($($arg),*),
            _ => Err(errors::invalid("unknown kind of record")),
        }
    };
}

/// Check a record against its schema and return its CID and canonical bytes.
#[wasm_bindgen(js_name = encodeTaskRecord, skip_typescript)]
pub fn encode_task_record(kind: &str, record: JsValue) -> Result<JsValue, JsValue> {
    by_kind!(kind, encode(&record))
}

/// Check bytes against a CID and the schema of a record, and return its fields.
#[wasm_bindgen(js_name = decodeTaskRecord, skip_typescript)]
pub fn decode_task_record(kind: &str, cid: &str, bytes: Vec<u8>) -> Result<JsValue, JsValue> {
    by_kind!(kind, decode(cid, bytes))
}

/// Name a new run of the spec with this CID, with a random nonce.
///
/// Keep the record and use it again to retry: the same record is the same task.
#[wasm_bindgen(js_name = newTaskRoot, unchecked_return_type = "TaskRecords[\"task\"]")]
pub fn new_task_root(spec: &str) -> Result<JsValue, JsValue> {
    fields(&TaskRoot::new(link(spec)?))
}

/// Name a new standalone sandbox of the environment with this CID, with a
/// random nonce.
///
/// Keep the record and use it again to retry: the same record is the same
/// sandbox.
#[wasm_bindgen(js_name = newSandboxRoot, unchecked_return_type = "TaskRecords[\"sandbox\"]")]
pub fn new_sandbox_root(environment: &str) -> Result<JsValue, JsValue> {
    fields(&SandboxRoot::new(link(environment)?))
}

/// Return the root of a task's own sandbox. Pass the CID of the environment
/// that the task's spec links.
#[wasm_bindgen(js_name = taskSandboxRoot, unchecked_return_type = "TaskRecords[\"sandbox\"]")]
pub fn task_sandbox_root(
    #[wasm_bindgen(unchecked_param_type = "TaskRecords[\"task\"]")] task: JsValue,
    environment: &str,
) -> Result<JsValue, JsValue> {
    let task: TaskRoot = record(&task)?;
    fields(&task.sandbox(link(environment)?).map_err(error)?)
}

/// Check the JSON text of a sandbox's or task's current state.
///
/// Throws an `"invalid"` error for a missing, unknown or malformed field.
#[wasm_bindgen(js_name = parseTaskView, unchecked_return_type = "TaskView")]
pub fn parse_view(text: &str) -> Result<JsValue, JsValue> {
    let view: View<RootRef> =
        serde_json::from_str(text).map_err(|e| errors::invalid(&e.to_string()))?;
    serde_wasm_bindgen::to_value(&view).map_err(|e| errors::invalid(&e.to_string()))
}

/// The state of one sandbox or task, computed from its events in order.
///
/// One request is pending at a time. Closing overtakes a pending request and
/// takes effect at once. Closed is final.
#[wasm_bindgen(js_name = TaskLifecycle)]
pub struct Lifecycle(event::Lifecycle<RootRef>);

#[wasm_bindgen(js_class = TaskLifecycle)]
impl Lifecycle {
    /// The lifecycle of the sandbox or task with this CID, with no events yet.
    #[wasm_bindgen(constructor)]
    pub fn new(root: &str) -> Result<Lifecycle, JsValue> {
        Ok(Self(event::Lifecycle::new(link(root)?)))
    }

    /// Whether a request for a state is new, or repeats the last one. Append
    /// nothing for a repeat.
    ///
    /// Throws a `"conflict"` error if the request is not allowed.
    pub fn admit(
        &self,
        #[wasm_bindgen(unchecked_param_type = "TaskGoal")] state: &str,
    ) -> Result<bool, JsValue> {
        let admission = self
            .0
            .admit(state.parse().map_err(|_| errors::invalid("unknown goal"))?);
        Ok(admission.map_err(conflict)? == Admission::New)
    }

    /// Apply the next event.
    ///
    /// Throws a `"conflict"` error and changes nothing if the state does not
    /// allow it. When a late settled event is refused, release what it
    /// allocated.
    pub fn apply(
        &mut self,
        #[wasm_bindgen(unchecked_param_type = "TaskEvent")] event: JsValue,
    ) -> Result<(), JsValue> {
        self.0.apply(&record(&event)?).map_err(conflict)
    }

    /// The sandbox or task.
    #[wasm_bindgen(getter)]
    pub fn root(&self) -> String {
        self.0.root().to_string()
    }

    /// The current state, or `undefined` before the first request.
    #[wasm_bindgen(getter, unchecked_return_type = "TaskState | undefined")]
    pub fn state(&self) -> Option<String> {
        self.0.state().map(|state| state.to_string())
    }

    /// Whether the provider confirmed the last request.
    #[wasm_bindgen(getter, js_name = isSettled)]
    pub fn is_settled(&self) -> bool {
        self.0.is_settled()
    }

    /// Current wake generation.
    #[wasm_bindgen(getter)]
    pub fn epoch(&self) -> u32 {
        self.0.epoch()
    }

    /// Number of turns started.
    #[wasm_bindgen(getter)]
    pub fn turns(&self) -> u32 {
        self.0.turns()
    }

    /// Turn waiting for completion, if any.
    #[wasm_bindgen(getter)]
    pub fn active(&self) -> Option<u32> {
        self.0.active().map(|n| n.get())
    }

    /// Why it closed, or `undefined`.
    #[wasm_bindgen(getter, unchecked_return_type = "TaskCloseReason | undefined")]
    pub fn reason(&self) -> Option<String> {
        self.0.reason().map(|reason| reason.to_string())
    }

    /// When it expires, or `undefined` before the first request.
    #[wasm_bindgen(getter, js_name = expiresAt)]
    pub fn expires_at(&self) -> Option<String> {
        self.0
            .expires_at()
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
    }

    /// The CIDs of the attached items, in order and without repeats.
    #[wasm_bindgen(getter, unchecked_return_type = "string[]")]
    pub fn items(&self) -> Array {
        let items = self.0.items().iter();
        items.map(|item| JsValue::from(item.to_string())).collect()
    }
}
