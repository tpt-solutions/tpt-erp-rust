//! # tpt-erp-bus
//!
//! Event-processing and background-job transport for TPT ERP.
//!
//! ## Backend decision: **PostgreSQL** (our own implementation)
//!
//! Durable events and background jobs live in the same PostgreSQL database
//! that already holds ledger state, so the bus adds no new infrastructure and
//! no third-party messaging dependency. See the `postgres_impl` module (feature
//! `postgres`) for the guarantees: ordered publish, at-least-once delivery
//! with ack-based cursors, and fan-out to subscribers.
//!
//! The contracts here are object-safe traits so application code depends
//! only on the interface. [`memory`] is a fully-tested in-process
//! implementation, used for tests and single-process runs.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use futures::Stream;

pub mod memory;
#[cfg(feature = "postgres")]
pub mod postgres_impl;

/// An acknowledgement callback for a delivered message. Invoked via [`Message::try_ack`] (or
/// [`Message::ack`], which spawns it) after the handler has finished processing. For durable
/// backends this tells the broker the message was handled (at-least-once delivery). The future
/// reports whether the acknowledgement was persisted.
type AckFn = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<(), BusError>> + Send>> + Send>;

/// A transported message.
///
/// Callers must invoke [`Message::ack`] once the message has been successfully processed,
/// which is what makes durable (PostgreSQL) delivery at-least-once rather than
/// at-most-once. In-memory messages carry a no-op ack. A message that is dropped without
/// being acked remains unacknowledged on a durable backend and is redelivered when its
/// subscription is next opened (for example after a restart). The Postgres backend does not
/// redeliver within a live subscription; see `postgres_impl` for the exact guarantees.
pub struct Message {
    /// Routing subject (e.g. `orders.created`, `jobs.invoice`).
    pub subject: String,
    /// Opaque payload bytes.
    pub payload: Vec<u8>,
    /// Optional acknowledgement callback for durable backends.
    ack_fn: Option<AckFn>,
}

impl Message {
    /// Construct a message that does not require acknowledgement (in-memory bus).
    pub fn without_ack(subject: impl Into<String>, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            subject: subject.into(),
            payload: payload.into(),
            ack_fn: None,
        }
    }

    /// Construct a message with an acknowledgement callback (durable backends). `ack_fn`
    /// is invoked when [`Message::ack`] is called.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub(crate) fn with_ack(
        subject: impl Into<String>,
        payload: impl Into<Vec<u8>>,
        ack_fn: AckFn,
    ) -> Self {
        Self {
            subject: subject.into(),
            payload: payload.into(),
            ack_fn: Some(ack_fn),
        }
    }

    /// Acknowledge that this message was successfully processed, and wait until the
    /// acknowledgement is persisted. Returns an error if the durable backend could not record it;
    /// the message will then be redelivered, which at-least-once delivery already allows. No-op
    /// (always `Ok`) for in-memory messages.
    pub async fn try_ack(self) -> Result<(), BusError> {
        match self.ack_fn {
            Some(ack_fn) => ack_fn().await,
            None => Ok(()),
        }
    }

    /// Acknowledge without waiting. The durable write runs in a spawned task, and a failure is
    /// logged rather than returned. Use [`Message::try_ack`] when the caller must know. No-op for
    /// in-memory messages.
    pub fn ack(self) {
        if self.ack_fn.is_some() {
            tokio::spawn(async move {
                if let Err(e) = self.try_ack().await {
                    tracing::warn!(error = %e, "failed to persist message acknowledgement");
                }
            });
        }
    }
}

impl Clone for Message {
    fn clone(&self) -> Self {
        // Cloning fans a message out to multiple subscribers; acknowledgement is
        // per-delivery, so clones carry no ack (in-memory ack is a no-op anyway).
        Self {
            subject: self.subject.clone(),
            payload: self.payload.clone(),
            ack_fn: None,
        }
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("subject", &self.subject)
            .field("payload", &self.payload)
            .field("acks", &self.ack_fn.is_some())
            .finish()
    }
}

/// A stream of [`Message`]s yielded by a subscription.
pub type MessageStream = Pin<Box<dyn Stream<Item = Message> + Send>>;

/// Errors raised by bus backends.
#[derive(Debug, thiserror::Error)]
pub enum BusError {
    /// The backend returned a transport/storage error.
    #[error("bus backend error: {0}")]
    Backend(String),
    /// A subscription could not be established.
    #[error("subscribe failed: {0}")]
    Subscribe(String),
    /// A message payload exceeded the backend's size limit and was not published.
    #[error("payload is {actual} bytes, exceeding the {limit} byte limit")]
    PayloadTooLarge { actual: usize, limit: usize },
}

/// Pub/sub transport for domain events.
///
/// Subjects use `.` separators (`orders.created`). Subscribers may use a
/// trailing `>` for prefix matching (`orders.>` matches `orders.created`).
#[async_trait::async_trait]
pub trait EventBus: Send + Sync {
    /// Publish an event to a subject.
    async fn publish(&self, subject: &str, payload: &[u8]) -> Result<(), BusError>;

    /// Subscribe to a subject, returning a stream of matching messages.
    /// The stream lives until dropped.
    async fn subscribe(&self, subject: &str) -> Result<MessageStream, BusError>;
}

/// Background-job queue, layered on top of the event bus.
///
/// Jobs are ordinary messages on `jobs.{type}` subjects, so the same
/// durability/redelivery guarantees apply.
#[async_trait::async_trait]
pub trait JobQueue: Send + Sync {
    /// Enqueue a job of `job_type` with the given payload.
    async fn enqueue(&self, job_type: &str, payload: &[u8]) -> Result<(), BusError>;

    /// Subscribe to jobs of `job_type`, returning a stream of messages.
    async fn subscribe_jobs(&self, job_type: &str) -> Result<MessageStream, BusError>;
}
