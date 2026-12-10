//! Production template: an HTTP perimeter that sheds instead of dying.
//!
//! The handler admits the request through the gate as a SLOT TICKET,
//! maps every refusal to an HTTP verdict (429, 503, 400) and holds the
//! slot for the whole request.
//!
//! The node DECLARES the benign exit class: on an HTTP edge the client
//! is the one who leaves, and a client that hangs up is ordinary
//! traffic, not a server fault. So a request cancelled mid-flight is
//! counted in the ticket's own column -- no fault, no streak, no mutex
//! -- while the default stays fail-closed.
//!
//! The ticket has FOUR exits, and the perimeter uses three of them:
//!
//! * `commit()` -- the work succeeded; the slot comes home and the
//!   failure streak is wiped;
//! * `fail(kind)` -- the BACKEND failed; the node books the fault, so a
//!   downstream that stays broken opens the breaker;
//! * `cancel()` -- the CLIENT left; one lock-free counter, no fault;
//! * the bare `Drop` -- nobody declared the exit, so the node's policy
//!   decides: on this node it is the same benign exit as `cancel()`.
//!
//! Run:
//! ```powershell
//! cargo run --manifest-path templates/axum_gate/Cargo.toml
//! ```
//!
//! Try it:
//! ```powershell
//! curl.exe -X POST http://localhost:3000/charge -d "7"     # 200: committed
//! curl.exe -X POST http://localhost:3000/charge -d "0"     # 502: the ticket failed
//! curl.exe -X POST http://localhost:3000/charge -d "abc"   # 400: never admitted
//! ```

use axum::extract::State;
use axum::http::{header::RETRY_AFTER, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use snubber::{
    classify, retry_after_ms, AsyncGate, BenignExits, EnterError, FaultKind, Refusal, SnubberNode,
};
use std::time::Duration;
use tokio::time::sleep;

/// The exact advice, in the unit the crate speaks. `Retry-After` is in
/// SECONDS (RFC 9110); this one is in MILLISECONDS.
const RETRY_AFTER_MS: HeaderName = HeaderName::from_static("x-retry-after-ms");

#[derive(Clone)]
struct App {
    gate: AsyncGate,
}

/// The request: the order id in the body.
async fn charge(State(app): State<App>, body: String) -> Response {
    // The input check runs BEFORE the admission: a bad request never takes
    // a slot and never touches the downstream.
    let order_id: u64 = match body.trim().parse() {
        Ok(id) => id,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "the body must be an order id").into_response();
        }
    };

    // The admission: one slot for the whole request, as a TICKET. `Err`
    // carries the reason; `classify` turns it into an HTTP verdict.
    let ticket = match app.gate.admit_slot_async().await {
        Ok(ticket) => ticket,
        Err(err) => return verdict(&err),
    };

    // The work: a downstream call that can be CANCELLED. If the client
    // hangs up here, the request future is dropped and the ticket's bare
    // Drop runs -- and on a `ClientSide` node that is a BENIGN exit: one
    // lock-free counter, no fault, no streak, no mutex. The breaker does
    // not open because the CLIENT left.
    match call_downstream(order_id).await {
        Ok(receipt) => {
            // SUCCESS: the slot is released and the failure streak is
            // wiped. No fault, no allocation, no mutex.
            ticket.commit();
            (StatusCode::OK, format!("charged {order_id}: {receipt}")).into_response()
        }
        Err(err) => {
            // The BACKEND failed, not the client. The ticket books it (a
            // FaultRecord, the failure streak, the policy table), so a
            // downstream that stays broken opens the breaker and the next
            // request gets a 503 instead of a slow answer.
            ticket.fail(FaultKind::Timeout);
            (
                StatusCode::BAD_GATEWAY,
                format!("the downstream failed: {err}"),
            )
                .into_response()
        }
    }
}

/// The downstream call. A real one is a database or a gateway; this one
/// sleeps, so the request can be cancelled while it is in flight.
async fn call_downstream(order_id: u64) -> Result<String, &'static str> {
    sleep(Duration::from_millis(20)).await;
    if order_id == 0 {
        // A deterministic failure, so the `fail` branch is reachable.
        return Err("the downstream did not answer in time");
    }
    Ok(format!("receipt-{order_id}"))
}

/// The refusal mapper: every verdict is an HTTP status the client can act
/// on.
fn verdict(err: &EnterError) -> Response {
    match classify(err) {
        Refusal::Backoff => {
            // Capacity is full: tell the client when to come back.
            // `Retry-After` is in SECONDS (RFC 9110) and the crate's
            // advice is in MILLISECONDS -- so convert, rounding UP: a
            // client that comes back too early is a client that comes
            // back too early. The exact advice rides NEXT to it, in the
            // unit the crate actually speaks, so a client that can act
            // on milliseconds does not have to guess.
            let wait_ms = retry_after_ms(err);
            let wait_s = wait_ms.saturating_add(999) / 1000;
            let mut response =
                (StatusCode::TOO_MANY_REQUESTS, "the server is at capacity").into_response();
            if wait_s > 0 {
                if let Ok(value) = HeaderValue::from_str(&wait_s.to_string()) {
                    response.headers_mut().insert(RETRY_AFTER, value);
                }
                if let Ok(value) = HeaderValue::from_str(&wait_ms.to_string()) {
                    response.headers_mut().insert(RETRY_AFTER_MS, value);
                }
            }
            response
        }
        Refusal::FailFast => {
            // The breaker is open: the downstream is degraded.
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "the downstream is unavailable",
            )
                .into_response()
        }
        Refusal::BadRequest => {
            (StatusCode::BAD_REQUEST, "the request was rejected").into_response()
        }
        Refusal::Ignore => (StatusCode::OK, "ignored").into_response(),
        // `Refusal` is `#[non_exhaustive]`: a new verdict gets the
        // conservative answer, never a panic.
        _ => (StatusCode::SERVICE_UNAVAILABLE, "refused").into_response(),
    }
}

#[tokio::main]
async fn main() {
    // One node owns the bulkhead, the breaker and the admission.
    let node = SnubberNode::builder("http")
        .max_in_flight(64)
        // The client leaving is not a fault on this node: the perimeter
        // DECLARES the benign exit class.
        .benign_exits(BenignExits::ClientSide)
        .build();
    let gate = AsyncGate::new(node).expect("the gate accepts this node");

    let app = Router::new()
        .route("/charge", post(charge))
        .with_state(App { gate });

    let listener = tokio::net::TcpListener::bind("localhost:3000")
        .await
        .expect("bind");
    println!("listening on http://localhost:3000/charge");
    axum::serve(listener, app).await.expect("serve");
}

#[cfg(test)]
mod tests {
    //! The TEMPLATE's own contract, pinned.
    //!
    //! The crate's suite proves the primitives; these tests prove that
    //! THIS template wires them the way the guide claims -- the header
    //! units, the four exits and the handler flow. A template that drifts
    //! away from its own documentation must fail here, not in production.

    use super::*;

    /// A perimeter node: the client leaving is declared benign.
    fn perimeter() -> SnubberNode {
        SnubberNode::builder("test/http")
            .max_in_flight(8)
            .benign_exits(BenignExits::ClientSide)
            .build()
    }

    fn app(node: &SnubberNode) -> App {
        App {
            gate: AsyncGate::new(node.clone()).expect("the gate accepts this node"),
        }
    }

    #[test]
    fn the_retry_after_header_counts_in_seconds_and_the_ms_rides_next_to_it() {
        let response = verdict(&EnterError::BulkheadFull);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        // RFC 9110: the integer in `Retry-After` is SECONDS. The crate
        // advises 10 ms, so the header says 1 -- and the exact advice
        // rides next to it, in the unit the crate actually speaks.
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "1");
        assert_eq!(response.headers().get(RETRY_AFTER_MS).unwrap(), "10");
    }

    #[test]
    fn the_seconds_round_up_never_down() {
        // A second of memory pressure is EXACTLY one second: rounding up
        // must not turn 1000 ms into 2, and rounding down must not turn
        // it into 0 (a client that comes back at once).
        let response = verdict(&EnterError::MemoryPressure);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "1");
        assert_eq!(response.headers().get(RETRY_AFTER_MS).unwrap(), "1000");
    }

    #[test]
    fn a_refusal_without_advice_carries_no_retry_after_header() {
        // A stale epoch is `Ignore`: the answer is 200 and there is
        // nothing to pace -- so no header at all.
        let response = verdict(&EnterError::StaleEpoch);
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(RETRY_AFTER).is_none());
        assert!(response.headers().get(RETRY_AFTER_MS).is_none());
    }

    #[test]
    fn the_open_breaker_is_a_503_and_a_bad_input_is_a_400() {
        assert_eq!(
            verdict(&EnterError::BreakerOpen).status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            verdict(&EnterError::InvariantBreach("nope")).status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn the_handler_commits_the_ticket_and_gives_the_slot_back() {
        let node = perimeter();
        let response = charge(State(app(&node)), "7".to_string()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body");
        assert!(String::from_utf8_lossy(&body).contains("charged 7"));
        assert_eq!(
            node.in_flight(),
            0,
            "the committed ticket gives the slot back"
        );
        assert_eq!(node.slot_committed(), 1);
        assert_eq!(node.slot_failed(), 0);
    }

    #[tokio::test]
    async fn the_handler_fails_the_ticket_when_the_downstream_dies() {
        let node = perimeter();
        let response = charge(State(app(&node)), "0".to_string()).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(node.in_flight(), 0, "the failed ticket gives the slot back");
        assert_eq!(node.slot_failed(), 1, "the backend failure is booked");
        assert_eq!(node.slot_committed(), 0);
        // The fault is a NODE fault: it is in the node's own ledger, and
        // it feeds the failure streak that opens the breaker.
        let stats = node.stats();
        assert_eq!(stats.reported[FaultKind::Timeout.index()], 1);
    }

    #[tokio::test]
    async fn a_bad_body_never_takes_a_slot() {
        let node = perimeter();
        let response = charge(State(app(&node)), "abc".to_string()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(node.in_flight(), 0);
        assert_eq!(node.slot_started(), 0, "a bad request is never admitted");
    }

    #[tokio::test]
    async fn a_cancelled_request_is_a_benign_exit_and_leaves_the_breaker_closed() {
        // The template's central claim: on an HTTP edge the CLIENT is
        // the one who leaves. Three cancelled requests must NOT open the
        // breaker for the whole node.
        let node = perimeter();
        for _ in 0..3 {
            let ticket = node.admit_slot().expect("admitted");
            drop(ticket); // the client hung up: the bare Drop
        }
        assert_eq!(node.slot_benign_releases(), 3, "three benign exits");
        assert_eq!(node.slot_failed(), 0, "no fault, no streak, no mutex");
        assert_eq!(node.stats().breaker_trips, 0, "the breaker stays closed");
        assert_eq!(node.in_flight(), 0);
    }
}
