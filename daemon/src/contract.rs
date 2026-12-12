//! Canonical Station v2 wire & error contract.
//!
//! Guarantees every HTTP/MCP response carries structured fault classification,
//! idempotency safety flags (`retryable`, `side_effect_uncertain`), `page_validity`,
//! and end-to-end `trace_id` correlation — while preserving full backwards
//! compatibility with v0.4/v0.5 callers (`ok`, `error`, `conflict`, `latency_ms`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use axum::{http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::leases::LeaseConflict;

pub const TRACE_HEADER: &str = "X-Station-Trace-Id";

static TRACE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a compact, sortable, zero-dependency trace ID (`st_<ts_hex>_<seq_hex>`).
pub fn generate_trace_id() -> String {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("st_{:011x}_{:04x}", ts_ms, seq & 0xffff)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FaultClass {
    TransientTransport,
    ChromeOffline,
    ContextReset,
    Timeout,
    Conflict,
    SelectorDrift,
    ChallengeBlocked,
    AuthExpired,
    PolicyDenied,
    BadRequest,
    InternalBug,
}

impl FaultClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TransientTransport => "TRANSIENT_TRANSPORT",
            Self::ChromeOffline => "CHROME_OFFLINE",
            Self::ContextReset => "CONTEXT_RESET",
            Self::Timeout => "TIMEOUT",
            Self::Conflict => "CONFLICT",
            Self::SelectorDrift => "SELECTOR_DRIFT",
            Self::ChallengeBlocked => "CHALLENGE_BLOCKED",
            Self::AuthExpired => "AUTH_EXPIRED",
            Self::PolicyDenied => "POLICY_DENIED",
            Self::BadRequest => "BAD_REQUEST",
            Self::InternalBug => "INTERNAL_BUG",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PageValidity {
    Valid,
    ChallengeCaptcha,
    LoginWall,
    HttpError,
    EmptyLoad,
    Unknown,
}

impl PageValidity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Valid => "VALID",
            Self::ChallengeCaptcha => "CHALLENGE_CAPTCHA",
            Self::LoginWall => "LOGIN_WALL",
            Self::HttpError => "HTTP_ERROR",
            Self::EmptyLoad => "EMPTY_LOAD",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpClass {
    ReadOnly,
    Mutating,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorClassification {
    pub code: &'static str,
    pub fault_class: FaultClass,
    pub retryable: bool,
    pub side_effect_uncertain: bool,
    pub http_status: u16,
    pub recovery_hint: &'static str,
}

/// Deterministic fault & idempotency classifier.
///
/// Hard Control-Theory Invariants:
/// 1. Mutating ops that already wrote to the CDP WebSocket (`sent_to_ws == true`)
///    ALWAYS yield `side_effect_uncertain = true` and `retryable = false`.
/// 2. `ChallengeBlocked`, `PolicyDenied`, `Conflict`, and `AuthExpired` are NEVER `retryable`.
pub fn classify_error(msg: &str, op_class: OpClass, sent_to_ws: bool) -> ErrorClassification {
    let low = msg.to_ascii_lowercase();

    // Hard account-safety & policy denials first
    if low.contains("read_only") || low.contains("policy_denied") || low.contains("sensitive domain") {
        return ErrorClassification {
            code: "POLICY_DENIED",
            fault_class: FaultClass::PolicyDenied,
            retryable: false,
            side_effect_uncertain: false,
            http_status: 403,
            recovery_hint: "Lease is read-only or targets a protected domain. Do not retry.",
        };
    }
    if low.contains("turnstile")
        || low.contains("captcha")
        || low.contains("verify you are human")
        || low.contains("challenge_blocked")
    {
        return ErrorClassification {
            code: "CHALLENGE_BLOCKED",
            fault_class: FaultClass::ChallengeBlocked,
            retryable: false,
            side_effect_uncertain: false,
            http_status: 429,
            recovery_hint: "Anti-bot challenge detected. Stop automated retries and cool off.",
        };
    }
    if low.contains("login_wall") || low.contains("auth_expired") || low.contains("missing or wrong x-station-token") {
        return ErrorClassification {
            code: "AUTH_EXPIRED",
            fault_class: FaultClass::AuthExpired,
            retryable: false,
            side_effect_uncertain: false,
            http_status: 401,
            recovery_hint: "Session authentication required before continuing.",
        };
    }

    // Execution context reset during navigation
    if low.contains("cannot find default execution context")
        || low.contains("execution context was destroyed")
        || low.contains("inspected target navigated")
    {
        let uncertain = op_class == OpClass::Mutating && sent_to_ws;
        return ErrorClassification {
            code: "CONTEXT_RESET",
            fault_class: FaultClass::ContextReset,
            retryable: op_class == OpClass::ReadOnly && !uncertain,
            side_effect_uncertain: uncertain,
            http_status: 503,
            recovery_hint: "Page navigated during evaluation; safe to retry only for pure reads.",
        };
    }

    // Chrome offline / supervisor circuit open
    if low.contains("no browser tab to talk to")
        || low.contains("browser-level cdp endpoint is offline")
        || low.contains("failed to query targets from cdp")
        || low.contains("circuit_open")
        || low.contains("rogue_chrome_no_cdp")
    {
        return ErrorClassification {
            code: "CHROME_OFFLINE",
            fault_class: FaultClass::ChromeOffline,
            retryable: false,
            side_effect_uncertain: op_class == OpClass::Mutating && sent_to_ws,
            http_status: 503,
            recovery_hint: "Chrome CDP is recovering or circuit-open; inspect GET /doctor.",
        };
    }

    // Timeout
    if low.contains("timed out") || low.contains("timeout") {
        let uncertain = op_class == OpClass::Mutating && sent_to_ws;
        return ErrorClassification {
            code: "CDP_TIMEOUT",
            fault_class: FaultClass::Timeout,
            retryable: false,
            side_effect_uncertain: uncertain,
            http_status: 504,
            recovery_hint: if uncertain {
                "Mutating command timed out after dispatch; verify page state before acting."
            } else {
                "Tab did not respond before deadline; inspect page state or increase timeout."
            },
        };
    }

    // Pre-send WebSocket transport drop
    if low.contains("websocket send error") || low.contains("failed to connect to tab") {
        return ErrorClassification {
            code: "TRANSIENT_TRANSPORT",
            fault_class: FaultClass::TransientTransport,
            retryable: !sent_to_ws,
            side_effect_uncertain: op_class == OpClass::Mutating && sent_to_ws,
            http_status: 503,
            recovery_hint: "CDP WebSocket reconnecting; safe to retry only when frame was not sent.",
        };
    }

    // Connection closed mid-flight
    if low.contains("closed before a reply") || low.contains("channel sender dropped") {
        let uncertain = op_class == OpClass::Mutating && sent_to_ws;
        return ErrorClassification {
            code: "TRANSIENT_TRANSPORT",
            fault_class: FaultClass::TransientTransport,
            retryable: op_class == OpClass::ReadOnly && !uncertain,
            side_effect_uncertain: uncertain,
            http_status: 503,
            recovery_hint: "Tab socket closed before reply.",
        };
    }

    // Selector drift / missing ref
    if low.contains("element not found") || low.contains("selector_drift") || low.contains("no dialog is showing") {
        return ErrorClassification {
            code: "SELECTOR_DRIFT",
            fault_class: FaultClass::SelectorDrift,
            retryable: false,
            side_effect_uncertain: false,
            http_status: 422,
            recovery_hint: "Target DOM element or state absent; refresh /snapshot.",
        };
    }

    ErrorClassification {
        code: "BAD_REQUEST",
        fault_class: FaultClass::BadRequest,
        retryable: false,
        side_effect_uncertain: op_class == OpClass::Mutating && sent_to_ws,
        http_status: 400,
        recovery_hint: "Verify request parameters and target tab via GET /tabs.",
    }
}

pub fn build_error_response(
    trace_id: &str,
    latency_ms: f64,
    msg: &str,
    op_class: OpClass,
    sent_to_ws: bool,
    page_validity: PageValidity,
) -> (StatusCode, Json<Value>) {
    let cls = classify_error(msg, op_class, sent_to_ws);
    let status = StatusCode::from_u16(cls.http_status).unwrap_or(StatusCode::BAD_REQUEST);
    (
        status,
        Json(json!({
            "ok": false,
            "trace_id": trace_id,
            "latency_ms": latency_ms,
            "error": msg,
            "code": cls.code,
            "fault_class": cls.fault_class.as_str(),
            "retryable": cls.retryable,
            "side_effect_uncertain": cls.side_effect_uncertain,
            "page_validity": page_validity.as_str(),
            "recovery_hint": cls.recovery_hint,
        })),
    )
}

pub fn build_conflict_response(
    trace_id: &str,
    latency_ms: f64,
    conflict: LeaseConflict,
) -> (StatusCode, Json<Value>) {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "ok": false,
            "trace_id": trace_id,
            "latency_ms": latency_ms,
            "error": conflict.to_error_string(),
            "conflict": conflict,
            "code": "LEASE_CONFLICT",
            "fault_class": FaultClass::Conflict.as_str(),
            "retryable": false,
            "side_effect_uncertain": false,
            "page_validity": PageValidity::Unknown.as_str(),
            "recovery_hint": "Open a dedicated window via POST /windows/new with a unique X-Station-Agent.",
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn mutating_sent_frame_is_never_retryable(msg in ".*") {
            let cls = classify_error(&msg, OpClass::Mutating, true);
            prop_assert!(!cls.retryable, "Mutating op after send must NEVER be retryable for msg={}", msg);
        }

        #[test]
        fn challenge_and_policy_errors_are_never_retryable(prefix in "[a-z ]{0,20}", kw in prop_oneof![
            Just("turnstile"),
            Just("captcha"),
            Just("verify you are human"),
            Just("read_only"),
            Just("policy_denied"),
        ]) {
            let msg = format!("{} {}", prefix, kw);
            let cls_ro = classify_error(&msg, OpClass::ReadOnly, false);
            let cls_mut = classify_error(&msg, OpClass::Mutating, false);
            prop_assert!(!cls_ro.retryable);
            prop_assert!(!cls_mut.retryable);
        }
    }

    #[test]
    fn context_reset_allows_readonly_retry_only() {
        let ro = classify_error("Cannot find default execution context", OpClass::ReadOnly, true);
        assert_eq!(ro.fault_class, FaultClass::ContextReset);
        assert!(ro.retryable);
        assert!(!ro.side_effect_uncertain);

        let mu = classify_error("Cannot find default execution context", OpClass::Mutating, true);
        assert!(!mu.retryable);
        assert!(mu.side_effect_uncertain);
    }

    #[test]
    fn timeout_after_mutating_send_marks_uncertain() {
        let mu = classify_error("CDP command timed out after 20000ms", OpClass::Mutating, true);
        assert_eq!(mu.fault_class, FaultClass::Timeout);
        assert!(!mu.retryable);
        assert!(mu.side_effect_uncertain);
    }
}
