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
//! Run:
//! ```powershell
//! cargo run --manifest-path templates/axum_gate/Cargo.toml
//! ```

use axum::extract::State;
use axum::http::{header::RETRY_AFTER, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use snubber::{
    classify, retry_after_ms, AsyncGate, BenignExits, EnterError, Refusal, SnubberNode,
};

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

    // ... the real work would run here ...
    ticket.commit();
    (StatusCode::OK, format!("charged {order_id}")).into_response()
}

/// The refusal mapper: every verdict is an HTTP status the client can act
/// on.
fn verdict(err: &EnterError) -> Response {
    match classify(err) {
        Refusal::Backoff => {
            // Capacity is full: tell the client when to come back.
            // `Retry-After` is in SECONDS (RFC 9110) and the crate's
            // advice is in milliseconds -- so convert, rounding UP: a
            // client that comes back too early is a client that comes
            // back too early.
            let wait_ms = retry_after_ms(err);
            let wait_s = wait_ms.saturating_add(999) / 1000;
            let mut response =
                (StatusCode::TOO_MANY_REQUESTS, "the server is at capacity").into_response();
            if wait_s > 0 {
                if let Ok(value) = HeaderValue::from_str(&wait_s.to_string()) {
                    response.headers_mut().insert(RETRY_AFTER, value);
                }
            }
            response
        }
        Refusal::FailFast => {
            // The breaker is open: the downstream is degraded.
            (StatusCode::SERVICE_UNAVAILABLE, "the downstream is unavailable").into_response()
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
