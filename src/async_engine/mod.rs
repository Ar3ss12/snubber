//! async_engine — Asynchronous primitives and adapters for `snubber`.
//!
//! Provides zero-runtime futures, task waker queues, pacing with custom sleep,
//! async settlement, and gateway policy evaluation for asynchronous runtimes (e.g. Tokio).

pub mod entry;
pub mod gate;
pub mod lease;
pub(crate) mod mailbox;
pub mod pace;
pub mod resource;
pub mod settle;

pub use entry::{EnterFuture, ProfiledEnterFuture, SlotPermitFuture};
pub use gate::{backpressure_of, classify, retry_after_ms, AsyncGate, GateError, Refusal};
pub use lease::{
    AsyncLease, LeaseChannel, LeaseDelivery, LeaseEvent, LeaseReceiver, LeaseSend, LeaseSender,
    RecvFuture,
};
pub use pace::enter_paced_async;
pub use resource::{
    AsyncResource, ResourceChannel, ResourceHandover, ResourceReceiver, ResourceRecvFuture,
    ResourceSend, ResourceSender, TeardownToken,
};
pub use settle::settle_async;
