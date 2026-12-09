//! Production template: an HTTP perimeter that sheds instead of dying.
//!
//! The handler admits the request through the gate, maps every refusal to
//! an HTTP verdict (429, 503, 400) and holds the slot for the whole
//! request.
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
use snubber::{classify, retry_after_ms, AsyncGate, EnterError, Refusal, SnubberNode};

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

    // The admission: one slot for the whole request. `Err` carries the
    // reason; `classify` turns it into an HTTP verdict.
    let guard = match app.gate.admit_auto(|| rollback(order_id)) {
        Ok(guard) => guard,
        Err(err) => return verdict(&err),
    };

    // ... the real work would run here ...
    guard.commit();
    (StatusCode::OK, format!("charged {order_id}")).into_response()
}

/// The refusal mapper: every verdict is an HTTP status the client can act
/// on.
fn verdict(err: &EnterError) -> Response {
    match classify(err) {
        Refusal::Backoff => {
            // Capacity is full: tell the client when to come back.
            let wait = retry_after_ms(err);
            let mut response =
                (StatusCode::TOO_MANY_REQUESTS, "the server is at capacity").into_response();
            if let Ok(value) = HeaderValue::from_str(&wait.to_string()) {
                response.headers_mut().insert(RETRY_AFTER, value);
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

/// The rollback: it runs if the request unwinds before the commit.
fn rollback(order_id: u64) {
    println!("[charge] rolling back order {order_id}");
}

#[tokio::main]
async fn main() {
    // One node owns the bulkhead, the breaker and the admission.
    let node = SnubberNode::builder("http")
        .max_in_flight(64)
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
