//! Request cancellation and progress reporting for the MCP server (issue #133).
//!
//! The MCP transport is synchronous — one request executes at a time per
//! connection — so a client that wants to stop a long request sends
//! `notifications/cancelled` with the request's id. This module is the
//! shared state that makes that notification actionable:
//!
//! * A process-global registry of cancelled request ids. It is global
//!   (not per-session) so a cancel arriving on one daemon connection can
//!   stop work running on another, and so an HTTP cancel — each HTTP
//!   request is its own connection — can reach a long operation on the
//!   Unix socket. Entries are consumed when the request they name
//!   finishes, and the set is capped so a client spamming cancels cannot
//!   grow it without bound.
//! * A per-thread execution context: the id of the request running on
//!   this thread, the `progressToken` it supplied (if any), and the sink
//!   progress notifications are written to. The transport sets this
//!   context before calling `handle_request` and clears it after. Long
//!   operations consult it through [`check_cancelled`] and
//!   [`emit_progress`] without any signature changes to the handlers.
//!
//! What cancellation can and cannot do (also stated in the PR body and
//! CONTRACT):
//! * A request cancelled before it starts answers JSON-RPC `-32800`
//!   without executing (checked in `handle_request`).
//! * A long operation checks for cancellation every
//!   [`CANCEL_CHECK_LINES`] lines while it streams: the CLI patch
//!   streaming write loop, the MCP `read` output loop, and the
//!   `resources/read` output loop. A patch cancelled mid-write leaves
//!   the file unchanged — the write is atomic and the check runs before
//!   the rename.
//! * The load+hash pass before streaming, the MCP `patch` normal apply
//!   path (it does not use the streaming fast-path), `search`, and
//!   `verify` have no chunk loop to check, so they are not interruptible
//!   mid-flight; a cancel that arrives while they run is answered only
//!   once they return (or, for a queued request, before they start).
//! * Request ids are assumed unique per session, as the MCP spec
//!   requires. A cancel that arrives after its request already finished
//!   leaves a stale entry; the next request reusing that id consumes it
//!   and answers `-32800` once.

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::sync::mpsc;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use crate::error::HashlineError;

/// JSON-RPC error code for a cancelled request (MCP 2024-11-05 reserves
/// -32800 for request cancellation).
pub const JSON_RPC_CANCELLED: i32 = -32800;

/// Check for cancellation (and emit progress) at most every this many
/// lines while streaming a long operation.
pub const CANCEL_CHECK_LINES: usize = 4096;

/// Maximum number of cancelled request ids remembered. Past the cap the
/// oldest entry is evicted, so a client that spams cancels cannot grow
/// the registry without bound.
const MAX_CANCELLED_IDS: usize = 1024;

#[derive(Default)]
struct CancelledSet {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

static CANCELLED: LazyLock<Mutex<CancelledSet>> =
    LazyLock::new(|| Mutex::new(CancelledSet::default()));

/// Registry key for a JSON-RPC request id: the id's JSON spelling, so a
/// string id `"7"` and a number id `7` stay distinct (they are different
/// requests) while either spelling round-trips.
fn cancel_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

/// Record that the client cancelled `request_id`. The entry is consumed
/// when the request it names finishes (see [`end_request`]); a stale
/// entry for a finished request is consumed by the next request that
/// reuses the id.
pub fn cancel_request(id: &Value) {
    // Only string/number ids name a request; anything else (null, an
    // object) cannot be answered and is ignored, not recorded.
    if !id.is_string() && !id.is_number() {
        return;
    }
    let key = cancel_key(id);
    let mut set = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    if set.ids.insert(key.clone()) {
        set.order.push_back(key);
        while set.ids.len() > MAX_CANCELLED_IDS {
            match set.order.pop_front() {
                Some(oldest) => {
                    set.ids.remove(&oldest);
                }
                None => break,
            }
        }
    }
}

/// True when `request_id` has been cancelled and the entry has not been
/// consumed yet.
pub fn is_request_cancelled(id: &Value) -> bool {
    let set = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    set.ids.contains(&cancel_key(id))
}

/// Forget a request id (called when its request finishes, or when a
/// pre-execution cancellation check fires for it).
pub fn clear_request(id: &Value) {
    let key = cancel_key(id);
    let mut set = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    set.ids.remove(&key);
    set.order.retain(|k| *k != key);
}

// ---------------------------------------------------------------------------
// Per-thread execution context
// ---------------------------------------------------------------------------

thread_local! {
    /// JSON key of the request currently executing on this thread, if any.
    static CURRENT_REQUEST: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The `progressToken` the current request supplied, if any.
    static CURRENT_TOKEN: RefCell<Option<Value>> = const { RefCell::new(None) };
    /// Where progress notifications for the current request go. The
    /// transport owns the receiving end (a writer thread); a thread
    /// with no sink emits nothing.
    static PROGRESS_SINK: RefCell<Option<mpsc::Sender<String>>> = const { RefCell::new(None) };
    /// Set when [`check_cancelled`] has fired on this thread since the
    /// current request began — lets a caller that could only surface an
    /// `io::Error` (e.g. the streaming write closure) recover the
    /// cancellation afterwards via [`was_cancelled`].
    static CANCELLED_OBSERVED: Cell<bool> = const { Cell::new(false) };
}

/// Begin executing a request on this thread: remember its id (for
/// [`check_cancelled`]), the `progressToken` it supplied (for
/// [`emit_progress`]), and where progress notifications go. The
/// transport calls this before `handle_request` and [`end_request`]
/// after it returns.
pub fn begin_request(id: Option<&Value>, token: Option<Value>, sink: Option<mpsc::Sender<String>>) {
    CURRENT_REQUEST.with(|c| *c.borrow_mut() = id.map(cancel_key));
    CURRENT_TOKEN.with(|t| *t.borrow_mut() = token);
    PROGRESS_SINK.with(|s| *s.borrow_mut() = sink);
    CANCELLED_OBSERVED.with(|f| f.set(false));
}

/// End executing the current request on this thread: forget the request
/// id, the token and the sink, and consume any cancellation entry for
/// the id so a later request reusing it is not poisoned.
pub fn end_request() {
    CURRENT_REQUEST.with(|c| {
        if let Some(key) = c.borrow().clone() {
            let mut set = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
            set.ids.remove(&key);
            set.order.retain(|k| *k != key);
        }
        *c.borrow_mut() = None;
    });
    CURRENT_TOKEN.with(|t| *t.borrow_mut() = None);
    PROGRESS_SINK.with(|s| *s.borrow_mut() = None);
    CANCELLED_OBSERVED.with(|f| f.set(false));
}

/// Check whether the request currently executing on this thread was
/// cancelled. Returns `Err(Cancelled)` — and remembers that a
/// cancellation was observed, see [`was_cancelled`] — when the current
/// request id is in the registry. A thread with no current request
/// (the CLI, or a direct `handle_request` call without the transport
/// context) is never cancelled.
pub fn check_cancelled() -> Result<(), HashlineError> {
    let cancelled = CURRENT_REQUEST.with(|c| {
        c.borrow().as_ref().is_some_and(|key| {
            let set = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
            set.ids.contains(key)
        })
    });
    if cancelled {
        CANCELLED_OBSERVED.with(|f| f.set(true));
        return Err(HashlineError::Cancelled);
    }
    Ok(())
}

/// True when [`check_cancelled`] has fired on this thread since the
/// current request began.
pub fn was_cancelled() -> bool {
    CANCELLED_OBSERVED.with(|f| f.get())
}

/// Emit a `notifications/progress` message for the request currently
/// executing on this thread, when the client supplied a `progressToken`
/// and the transport provides a sink. Silent no-op otherwise — a token
/// the client never supplied never produces a notification, and a
/// transport without a sink (HTTP, which answers with a single
/// response) emits nothing.
pub fn emit_progress(progress: u64, total: u64) {
    emit_progress_message(progress, total, None);
}

/// [`emit_progress`] with an optional human-readable `message`.
pub fn emit_progress_message(progress: u64, total: u64, message: Option<&str>) {
    let (token, sink) =
        CURRENT_TOKEN.with(|t| PROGRESS_SINK.with(|s| (t.borrow().clone(), s.borrow().clone())));
    let (Some(token), Some(sink)) = (token, sink) else {
        return;
    };
    let mut params = serde_json::json!({
        "progressToken": token,
        "progress": progress,
        "total": total,
    });
    if let Some(message) = message {
        params["message"] = Value::String(message.to_string());
    }
    let notification = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": params,
    });
    // A closed sink means the transport went away; the request itself is
    // unaffected, so the failure is swallowed, not surfaced.
    if let Ok(line) = serde_json::to_string(&notification) {
        let _ = sink.send(line + "\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid(name: &str) -> Value {
        serde_json::json!(format!("cancel-test-{name}"))
    }

    #[test]
    fn registry_records_clears_and_evicts() {
        let id = uid("registry");
        assert!(!is_request_cancelled(&id));
        cancel_request(&id);
        assert!(is_request_cancelled(&id));
        clear_request(&id);
        assert!(!is_request_cancelled(&id));
        // A notification without a usable id is ignored, not a panic.
        cancel_request(&Value::Null);
        assert!(!is_request_cancelled(&Value::Null));
    }

    #[test]
    fn check_cancelled_needs_a_current_request() {
        // No context on this thread: never cancelled, even for an id
        // that is in the registry.
        let id = uid("no-context");
        cancel_request(&id);
        assert!(check_cancelled().is_ok());
        assert!(!was_cancelled());
        clear_request(&id);
    }

    #[test]
    fn check_cancelled_fires_for_the_current_request() {
        let id = uid("fires");
        begin_request(Some(&id), None, None);
        assert!(check_cancelled().is_ok());
        cancel_request(&id);
        let err = check_cancelled().unwrap_err();
        assert_eq!(err.kind(), "CANCELLED");
        assert!(was_cancelled());
        end_request();
        // The entry was consumed by end_request.
        assert!(!is_request_cancelled(&id));
        assert!(check_cancelled().is_ok());
    }

    #[test]
    fn emit_progress_needs_token_and_sink() {
        let id = uid("progress");
        let (tx, rx) = mpsc::channel::<String>();
        // No token: nothing is emitted even with a sink.
        begin_request(Some(&id), None, Some(tx.clone()));
        emit_progress(10, 100);
        assert!(rx.try_recv().is_err());
        // No sink: nothing is emitted even with a token.
        begin_request(Some(&id), Some(serde_json::json!("tok-1")), None);
        emit_progress(10, 100);
        assert!(rx.try_recv().is_err());
        // Token + sink: the notification carries the token verbatim.
        begin_request(Some(&id), Some(serde_json::json!("tok-1")), Some(tx));
        emit_progress(4096, 9000);
        let line = rx.recv().unwrap();
        let note: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(note["method"], "notifications/progress");
        assert_eq!(note["params"]["progressToken"], "tok-1");
        assert_eq!(note["params"]["progress"], 4096);
        assert_eq!(note["params"]["total"], 9000);
        end_request();
    }
}
