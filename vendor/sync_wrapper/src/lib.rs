//! A wrapper that makes any value `Sync` by exposing only exclusive (`&mut`) access to it.
//!
//! Because the inner value is never reachable through a shared reference, two threads can
//! never observe it at once, so `Sync` cannot cause a data race. This is the only item the
//! TPT workspace needs from the `sync_wrapper` crate (used by `axum-core`'s body type). It is
//! a clean-room replacement written for the workspace, so the dependency tree stays free of
//! Apache-2.0-only crates.
#![allow(unsafe_code)] // one pin projection, documented at the call site

use core::fmt;
use core::pin::Pin;
#[cfg(feature = "futures")]
use core::task::{Context, Poll};

/// Holds a `T` and gives access to it only through `&mut` or pinned `&mut`.
#[repr(transparent)]
pub struct SyncWrapper<T>(T);

impl<T> SyncWrapper<T> {
    /// Wrap `value`.
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// Unwrap the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }

    /// Exclusive access to the inner value.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.0
    }

    /// Pinned exclusive access to the inner value.
    pub fn get_pin_mut(self: Pin<&mut Self>) -> Pin<&mut T> {
        // SAFETY: `SyncWrapper` has no `Drop` impl and never moves its field out, so
        // projecting a pin to the field upholds the pinning contract.
        unsafe { self.map_unchecked_mut(|s| &mut s.0) }
    }
}

// SAFETY: the only access to `T` is through `&mut SyncWrapper<T>` (or a pinned one), which
// requires exclusive ownership of the wrapper. No `&T` is ever handed out, so sharing the
// wrapper across threads never lets two threads touch `T` concurrently.
unsafe impl<T> Sync for SyncWrapper<T> {}

impl<T> fmt::Debug for SyncWrapper<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncWrapper").finish_non_exhaustive()
    }
}

impl<T: Default> Default for SyncWrapper<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for SyncWrapper<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

/// With the `futures` feature, a wrapped future is a future. Polling goes through the same
/// exclusive, pinned access as everything else, so `Sync` still holds.
#[cfg(feature = "futures")]
impl<F: core::future::Future> core::future::Future for SyncWrapper<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_pin_mut().poll(cx)
    }
}

/// With the `futures` feature, a wrapped stream is a stream.
#[cfg(feature = "futures")]
impl<S: futures_core::Stream> futures_core::Stream for SyncWrapper<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_pin_mut().poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_exclusive_access_only() {
        let mut w = SyncWrapper::new(5);
        *w.get_mut() += 1;
        assert_eq!(w.into_inner(), 6);
    }

    #[test]
    fn is_sync_for_non_sync_inner() {
        fn assert_sync<T: Sync>() {}
        // `Cell` is `Send` but not `Sync`.
        assert_sync::<SyncWrapper<core::cell::Cell<u32>>>();
    }

    #[test]
    fn pinned_access_reaches_the_value() {
        let mut w = SyncWrapper::new(String::from("a"));
        let pinned = Pin::new(&mut w);
        pinned.get_pin_mut().get_mut().push('b');
        assert_eq!(w.into_inner(), "ab");
    }
}
